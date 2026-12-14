//! Keep dispatching Wayland events while the user confirms and Android stops.
//! A guest mounts this listener's inode and cannot reconnect to a replacement.
use anyhow::{Context, Result, bail, ensure};
use ferrodroid_core::{
    DaemonRequest, DaemonResponse, InstanceState, InstanceStatus,
    guard::{self, DaemonView},
    wayland,
};
use std::{
    fs::File,
    io::ErrorKind,
    path::Path,
    process::Command,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) enum Close {
    #[default]
    Idle,
    Pending(JoinHandle<Result<Option<File>>>),
    Draining(File, Instant),
}

impl Close {
    pub fn pending(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    pub fn request(&mut self, daemon: &Path, display: &Path, has_surfaces: bool) {
        if self.pending() {
            return;
        }
        let daemon = daemon.to_owned();
        let display = display.to_owned();
        *self = Self::Pending(thread::spawn(move || {
            close(&daemon, &display, has_surfaces, confirm)
        }));
    }

    /// The caller holds the returned lock until the listener has been dropped.
    pub fn poll(&mut self, has_surfaces: bool) -> Result<Option<File>> {
        *self = match std::mem::take(self) {
            Self::Pending(job) if job.is_finished() => {
                match job
                    .join()
                    .map_err(|_| anyhow::anyhow!("Shutdown worker exited"))??
                {
                    Some(lock) => Self::Draining(lock, Instant::now()),
                    None => Self::Idle,
                }
            }
            Self::Draining(lock, _) if !has_surfaces => return Ok(Some(lock)),
            Self::Draining(_, since) if since.elapsed() >= Duration::from_secs(5) => {
                bail!("A Wayland client is still attached");
            }
            state => state,
        };
        Ok(None)
    }
}

fn attached(daemon: &Path, display: &Path, allow_offline: bool) -> Result<Vec<InstanceStatus>> {
    match guard::query_daemon(daemon, guard::STATE_QUERY_TIMEOUT) {
        DaemonView::Online(mut guests) => {
            guests.retain(|g| {
                guard::is_active(g.state)
                    && g.wayland_socket.as_deref().map(Path::new) == Some(display)
            });
            guests.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(guests)
        }
        DaemonView::Offline(_) if allow_offline => Ok(Vec::new()),
        DaemonView::Offline(reason) | DaemonView::Unknown(reason) => bail!("{reason}"),
    }
}

fn close(
    daemon: &Path,
    display: &Path,
    has_surfaces: bool,
    ask: impl FnOnce(&[InstanceStatus]) -> Result<bool>,
) -> Result<Option<File>> {
    // Wait off the render thread if X was pressed during startup.
    let lock = wayland::display_lock_file(display)?;
    lock.lock()?;
    let guests = attached(daemon, display, !has_surfaces)?;
    if guests.is_empty() {
        ensure!(
            !has_surfaces,
            "No matching Android instance found. Check the launcher."
        );
        return Ok(Some(lock));
    }
    let profile = display
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(wayland::window_profile);
    if let Some(id) = profile {
        ensure!(
            guests.len() == 1 && guests[0].id == id,
            "Profile window ownership changed"
        );
    } else if !ask(&guests)? {
        return Ok(None);
    }

    for target in &guests {
        // A dialog can remain open while the launcher stops or replaces a guest.
        let current = attached(daemon, display, false)?;
        let Some(g) = current.iter().find(|g| g.id == target.id) else {
            continue;
        };
        ensure!(
            target.metrics.pid.is_none() || g.metrics.pid == target.metrics.pid,
            "{} restarted. Close the window again to retry.",
            target.id
        );
        if g.state == InstanceState::Stopping {
            continue;
        }
        let request = DaemonRequest::StopInstance {
            instance_id: g.id.clone(),
            force: false,
        };
        match guard::rpc_call(daemon, &request, Some(Duration::from_secs(60)))? {
            DaemonResponse::Ok { .. } => {}
            DaemonResponse::Error { message } => bail!("{}: {message}", g.id),
            _ => bail!("Could not confirm shutdown of {}", g.id),
        }
    }

    let start = Instant::now();
    loop {
        let remaining = attached(daemon, display, false)?;
        if remaining.is_empty() {
            return Ok(Some(lock));
        }
        ensure!(
            remaining.iter().all(|g| g.state == InstanceState::Stopping)
                && start.elapsed() < Duration::from_secs(60),
            "Android is still attached. Check the launcher."
        );
        thread::sleep(Duration::from_millis(300));
    }
}

fn confirm(guests: &[InstanceStatus]) -> Result<bool> {
    let ids = guests
        .iter()
        .map(|g| g.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let title = "FerroDroid — Close shared display";
    let question = format!(
        "Stop all instances in this window and close it?\n\n{ids}\n\nUnsaved progress may be lost."
    );
    let status = match Command::new("kdialog")
        .args([
            "--title",
            title,
            "--yes-label",
            "Stop and close",
            "--no-label",
            "Cancel",
            "--warningyesno",
            &question,
        ])
        .status()
    {
        Err(err) if err.kind() == ErrorKind::NotFound => Command::new("zenity")
            .args([
                "--question",
                "--default-cancel",
                "--no-markup",
                "--title",
                title,
                "--ok-label",
                "Stop and close",
                "--cancel-label",
                "Cancel",
                "--text",
                &question,
            ])
            .status(),
        result => result,
    }
    .context("Cannot show confirmation. Install kdialog or zenity, or use Stop in the launcher.")?;
    match status.code() {
        Some(0) => Ok(true),
        // KDialog returns 2 when the dialog itself is closed via X or Escape.
        Some(1 | 2) => Ok(false),
        _ => bail!("Confirmation was interrupted"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrodroid_core::{BackendKind, InstanceMetrics};
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::{UnixListener, UnixStream},
    };

    fn guest(display: &Path, id: &str, pid: u32) -> InstanceStatus {
        InstanceStatus {
            id: id.into(),
            name: id.into(),
            backend: BackendKind::LinuxContainer,
            state: InstanceState::Running,
            recovery: None,
            ip_address: String::new(),
            adb_port: 0,
            wayland_socket: Some(display.display().to_string()),
            metrics: InstanceMetrics {
                pid: Some(pid),
                ..Default::default()
            },
        }
    }

    /// The caller connects once more without sending a command to end the mock.
    fn with_daemon(
        reply: impl FnMut(DaemonRequest) -> DaemonResponse + Send,
        run: impl FnOnce(&Path),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&path).unwrap();
        thread::scope(|scope| {
            let mut reply = reply;
            let worker = scope.spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let mut line = String::new();
                    if BufReader::new(&stream).read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    let response = reply(serde_json::from_str(&line).unwrap());
                    writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
                }
            });
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&path)));
            drop(UnixStream::connect(&path));
            worker.join().unwrap();
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
        });
    }

    #[test]
    fn separate_window_stops_only_its_profile_and_waits_for_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let display = dir.path().join("fd-win-raid-1");
        let mut instances = vec![
            guest(&display, "raid-1", 42),
            guest(Path::new("/other"), "raid-2", 43),
        ];
        let mut stops = 0;
        with_daemon(
            |req| match req {
                DaemonRequest::ListInstances => DaemonResponse::InstanceList {
                    instances: instances.clone(),
                },
                DaemonRequest::StopInstance {
                    instance_id,
                    force: false,
                } if instance_id == "raid-1" => {
                    instances.remove(0);
                    stops += 1;
                    DaemonResponse::Ok {
                        message: "stopped".into(),
                    }
                }
                _ => panic!("{req:?}"),
            },
            |daemon| {
                let mut close = Close::Idle;
                close.request(daemon, &display, true);
                close.request(daemon, &display, true);
                let start = Instant::now();
                while matches!(close, Close::Pending(_)) {
                    assert!(close.poll(true).unwrap().is_none());
                    assert!(start.elapsed() < Duration::from_secs(3));
                    thread::sleep(Duration::from_millis(1));
                }
                assert!(close.poll(true).unwrap().is_none());
                assert!(wayland::try_display_lock(&display).is_err());
                let lease = close.poll(false).unwrap().unwrap();
                assert!(wayland::try_display_lock(&display).is_err());
                drop(lease);
                assert!(wayland::try_display_lock(&display).is_ok());
            },
        );
        assert_eq!(stops, 1);
    }

    #[test]
    fn grid_can_cancel_or_stop_only_the_confirmed_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let display = dir.path().join("ferrodroid-0");
        let mut instances = vec![
            guest(&display, "b", 20),
            guest(&display, "a", 10),
            guest(Path::new("/other"), "c", 30),
        ];
        instances[0].state = InstanceState::Frozen;
        let mut stops = Vec::new();
        with_daemon(
            |req| match req {
                DaemonRequest::ListInstances => DaemonResponse::InstanceList {
                    instances: instances.clone(),
                },
                DaemonRequest::StopInstance {
                    instance_id,
                    force: false,
                } => {
                    instances.retain(|g| g.id != instance_id);
                    stops.push(instance_id);
                    DaemonResponse::Ok {
                        message: "ok".into(),
                    }
                }
                _ => panic!("{req:?}"),
            },
            |daemon| {
                for accept in [false, true] {
                    let result = close(daemon, &display, true, |guests| {
                        assert_eq!(
                            guests.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(),
                            ["a", "b"]
                        );
                        Ok(accept)
                    })
                    .unwrap();
                    assert_eq!(result.is_some(), accept);
                }
            },
        );
        assert_eq!(stops, ["a", "b"]);
    }

    #[test]
    fn wrong_owner_restarted_guest_and_stop_failure_keep_window_open() {
        let dir = tempfile::tempdir().unwrap();
        for case in ["wrong", "restarted", "failed"] {
            let display = dir.path().join(if case == "restarted" {
                "grid"
            } else {
                "fd-win-a"
            });
            let mut queries = 0;
            with_daemon(
                |req| match req {
                    DaemonRequest::ListInstances => {
                        queries += 1;
                        let id = if case == "wrong" { "b" } else { "a" };
                        let pid = if case == "restarted" { queries } else { 77 };
                        DaemonResponse::InstanceList {
                            instances: vec![guest(&display, id, pid)],
                        }
                    }
                    DaemonRequest::StopInstance { force: false, .. } if case == "failed" => {
                        DaemonResponse::Error {
                            message: "stop refused".into(),
                        }
                    }
                    _ => panic!("{req:?}"),
                },
                |daemon| assert!(close(daemon, &display, true, |_| Ok(true)).is_err()),
            );
        }
    }

    #[test]
    fn offline_display_only_exits_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let display = dir.path().join("grid");
        let daemon = dir.path().join("missing");
        assert!(close(&daemon, &display, true, |_| panic!()).is_err());
        assert!(
            close(&daemon, &display, false, |_| panic!())
                .unwrap()
                .is_some()
        );
    }
}
