//! Waydroid may submit frames without waiting for wl_surface.frame. Pace the
//! active app in each background Android guest as well. Never block rendering
//! on /proc, the daemon, or Android's activity manager.
use anyhow::{Context, Result, bail};
use ferrodroid_core::{DaemonRequest, DaemonResponse, guard::rpc_call};
use smithay::reexports::wayland_server::{
    DisplayHandle, Resource, protocol::wl_surface::WlSurface,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};
use tracing::{debug, warn};

type Scene = BTreeSet<u32>;
pub(crate) struct GuestFps {
    sender: Option<mpsc::Sender<Scene>>,
    last: Scene,
    worker: Option<thread::JoinHandle<()>>,
}

impl GuestFps {
    pub fn new(daemon: PathBuf, display: PathBuf, fps: u32) -> Self {
        let (sender, rx) = mpsc::channel();
        let worker = thread::spawn(move || run(rx, &daemon, &display, fps));
        Self {
            sender: Some(sender),
            last: Scene::new(),
            worker: Some(worker),
        }
    }
    pub fn update(
        &mut self,
        dh: &DisplayHandle,
        surfaces: &[WlSurface],
        focus: usize,
        enabled: bool,
    ) {
        let peers = if enabled && surfaces.len() > 1 {
            let pids = surfaces
                .iter()
                .map(|s| s.client()?.get_credentials(dh).ok()?.pid.try_into().ok())
                .collect::<Vec<_>>();
            background(&pids, focus)
        } else {
            Scene::new()
        };
        if peers != self.last {
            self.last = peers.clone();
            if let Some(tx) = &self.sender {
                let _ = tx.send(peers);
            }
        }
    }
}

impl Drop for GuestFps {
    fn drop(&mut self) {
        // Disconnect wakes the worker to remove all overrides before exiting.
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn background(pids: &[Option<u32>], focus: usize) -> Scene {
    let Some(Some(fg)) = pids.get(focus) else {
        return Scene::new();
    };
    pids.iter()
        .flatten()
        .copied()
        .filter(|pid| pid != fg)
        .collect()
}

// SO_PEERCRED gives the PID in the compositor's namespace. Walk to Android
// init and use its PID in the parent (daemon) namespace, even for nested tests.
// An unknown or non-container peer must never be guessed from tile order.
pub(crate) fn init_pid(root: &Path, mut pid: u32) -> Option<u32> {
    for _ in 0..12 {
        let status = std::fs::read_to_string(root.join(pid.to_string()).join("status")).ok()?;
        let ns = status.lines().find_map(|l| l.strip_prefix("NSpid:"))?;
        let mut ids = ns.split_whitespace().rev();
        if ids.next()? == "1" {
            return ids.next()?.parse().ok();
        }
        pid = status
            .lines()
            .find_map(|l| l.strip_prefix("PPid:"))?
            .trim()
            .parse()
            .ok()?;
        if pid <= 1 {
            return None;
        }
    }
    None
}

fn top_uid(output: &str) -> Option<u32> {
    // Android 13 reports app=ProcessRecord{... 1234:package/u0a148}.
    // Ignore system processes, isolated services, and secondary Android users.
    let line = output
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("app=ProcessRecord{"))?;
    let app: u32 = line
        .rsplit_once("/u0a")?
        .1
        .strip_suffix('}')?
        .parse()
        .ok()?;
    (app < 10000).then(|| 10000 + app)
}

struct Guest<'a> {
    daemon: &'a Path,
    id: &'a str,
}
impl Guest<'_> {
    fn exec(&self, args: &[&str]) -> Result<String> {
        let req = DaemonRequest::Exec {
            instance_id: self.id.to_owned(),
            args: args.iter().map(|s| s.to_string()).collect(),
        };
        match rpc_call(self.daemon, &req, Some(Duration::from_secs(2)))? {
            DaemonResponse::ExecOutput {
                exit_code: 0,
                stdout,
                ..
            } => Ok(stdout),
            DaemonResponse::Error { message } => bail!("{message}"),
            _ => bail!("Android frame rate command failed"),
        }
    }
    fn foreground(&self) -> Result<Option<u32>> {
        let text = self.exec(&[
            "/system/bin/sh",
            "-c",
            "getprop ro.build.version.sdk; dumpsys activity top-resumed | grep -m1 'app=ProcessRecord' || :",
        ])?;
        if text.lines().next() != Some("33") {
            bail!("guest frame pacing requires Android 13");
        }
        Ok(top_uid(&text))
    }
    fn limit(&self, uid: u32, fps: u32) -> Result<()> {
        // AOSP Android 13 SurfaceFlinger::onTransact, case 1039. This
        // per-UID override lives only in SurfaceFlinger. Zero removes it.
        let reply = self.exec(&[
            "/system/bin/service",
            "call",
            "SurfaceFlinger",
            "1039",
            "i32",
            &uid.to_string(),
            "f",
            &fps.to_string(),
        ])?;
        if !reply.contains("Parcel(NULL)") {
            bail!("SurfaceFlinger rejected frame rate override");
        }
        debug!(instance=%self.id,uid,fps,"set guest frame rate");
        Ok(())
    }
}

type Guests = BTreeMap<u32, String>;
fn resolve(daemon: &Path, display: &Path, peers: &Scene) -> Result<(Guests, Guests)> {
    let DaemonResponse::InstanceList { instances } = rpc_call(
        daemon,
        &DaemonRequest::ListInstances,
        Some(Duration::from_secs(3)),
    )?
    else {
        bail!("could not list active guests")
    };
    let all: Guests = instances
        .into_iter()
        .filter(|s| s.wayland_socket.as_deref().map(Path::new) == Some(display))
        .filter_map(|s| Some((s.metrics.pid?, s.id)))
        .collect();
    let mut desired = Guests::new();
    for peer in peers {
        if let Some(pid) = init_pid(Path::new("/proc"), *peer)
            && let Some(id) = all.get(&pid)
        {
            desired.insert(pid, id.clone());
        }
    }
    Ok((all, desired))
}

struct Applied {
    id: String,
    uid: u32,
    confirmed: bool,
}

fn update_limit(
    applied: &mut BTreeMap<u32, Applied>,
    pid: u32,
    id: &str,
    current: Option<u32>,
    fps: u32,
    mut limit: impl FnMut(u32, u32) -> Result<()>,
) -> Result<()> {
    if let Some(old) = applied.get(&pid) {
        if old.confirmed && Some(old.uid) == current {
            return Ok(());
        }
        limit(old.uid, 0)?;
        applied.remove(&pid);
    }
    if let Some(uid) = current {
        // An unconfirmed RPC may still take effect. Keep it in the cleanup
        // set and clear it before a retry or when focus returns.
        let result = limit(uid, fps);
        applied.insert(
            pid,
            Applied {
                id: id.to_owned(),
                uid,
                confirmed: result.is_ok(),
            },
        );
        result?;
    }
    Ok(())
}

fn run(rx: mpsc::Receiver<Scene>, daemon: &Path, display: &Path, fps: u32) {
    let mut peers = Scene::new();
    let mut desired = Guests::new();
    let mut applied = BTreeMap::<u32, Applied>::new();
    let mut refresh = false;
    let mut warned = false;
    loop {
        let mut quit = false;
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(scene) => {
                peers = rx.try_iter().last().unwrap_or(scene);
                refresh = true;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                peers.clear();
                refresh = true;
                quit = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let mut sync = || -> Result<()> {
            if refresh {
                if peers.is_empty() && applied.is_empty() {
                    desired.clear();
                    refresh = false;
                    return Ok(());
                }
                let (all, next) = resolve(daemon, display, &peers)?;
                applied.retain(|pid, old| all.get(pid) == Some(&old.id));
                desired = next;
                refresh = desired.len() != peers.len();
            }
            let mut failed = None;
            // Undo old limits before applying any new ones on a focus change.
            for pid in applied.keys().copied().collect::<Vec<_>>() {
                if desired.contains_key(&pid) {
                    continue;
                }
                let old = &applied[&pid];
                match (Guest {
                    daemon,
                    id: &old.id,
                })
                .limit(old.uid, 0)
                {
                    Ok(()) => {
                        applied.remove(&pid);
                    }
                    Err(e) => {
                        refresh = true;
                        failed = Some(e);
                    }
                }
            }
            for (&pid, id) in &desired {
                let guest = Guest { daemon, id };
                let result = guest
                    .foreground()
                    .and_then(|current| {
                        update_limit(&mut applied, pid, id, current, fps, |uid, rate| {
                            guest.limit(uid, rate)
                        })
                    })
                    .with_context(|| format!("guest {id}"));
                if let Err(e) = result {
                    failed = Some(e);
                    refresh = true;
                }
            }
            if let Some(err) = failed {
                return Err(err);
            }
            Ok(())
        };
        match sync() {
            Err(err) if !warned => {
                warn!("guest Eco pacing unavailable: {err:#}");
                warned = true;
            }
            Ok(()) => warned = false,
            _ => (),
        }
        if quit {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_switch_resets_the_old_uid_and_deduplicates_polling() {
        let mut applied = BTreeMap::new();
        let mut calls = Vec::new();
        for uid in [Some(10111), Some(10111), Some(10222), None] {
            update_limit(&mut applied, 1, "guest", uid, 10, |u, f| {
                calls.push((u, f));
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(calls, [(10111, 10), (10111, 0), (10222, 10), (10222, 0)]);
        assert!(applied.is_empty());
    }

    #[test]
    fn unconfirmed_change_is_cleared_before_retry() {
        let mut applied = BTreeMap::new();
        let failed = update_limit(&mut applied, 1, "guest", Some(10111), 10, |_, _| {
            bail!("timeout")
        });
        assert!(failed.is_err());
        let mut calls = Vec::new();
        update_limit(&mut applied, 1, "guest", Some(10111), 10, |u, f| {
            calls.push((u, f));
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, [(10111, 0), (10111, 10)]);
        assert!(applied[&1].confirmed);
    }

    #[test]
    fn focus_excludes_every_surface_of_the_same_peer() {
        let pids = [Some(8), Some(9), Some(8), None, Some(9)];
        assert_eq!(background(&pids, 0), Scene::from([9]));
        assert_eq!(background(&pids, 1), Scene::from([8]));
        assert!(background(&pids, 3).is_empty());
        assert!(background(&pids, 5).is_empty());
    }

    #[test]
    fn only_regular_owner_apps_get_overrides() {
        let record = |suffix: &str| {
            top_uid(&format!(
                "33\n    app=ProcessRecord{{1a2b 123:game/{suffix}}}\n"
            ))
        };
        assert_eq!(record("u0a148"), Some(10148));
        for other in [
            "1000",
            "u1a0",
            "u0i23",
            "u0a10000",
            "u0a4294967295",
            "u0a15:foo",
        ] {
            assert_eq!(record(other), None);
        }
        assert_eq!(top_uid("unavailable"), None);
    }

    #[test]
    fn nested_android_init_is_identified_in_daemon_namespace() {
        let root = std::env::temp_dir().join(format!("fd-proc-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        for (pid, status) in [
            (344, "PPid: 300\nNSpid: 344 73 45"),
            (300, "PPid: 290\nNSpid: 300 29 1"),
            (17, "PPid: 1\nNSpid: 17"),
        ] {
            let dir = root.join(pid.to_string());
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("status"), status).unwrap();
        }
        assert_eq!(init_pid(&root, 344), Some(29));
        assert_eq!(init_pid(&root, 17), None);
        assert_eq!(init_pid(&root, 404), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
