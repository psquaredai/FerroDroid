//! Wayland clients cannot read or set their global position. Ask Plasma's
//! window manager to track this process's one window for its lifetime only.
use anyhow::{Context, Result, ensure};
use dbus::{
    blocking::Connection,
    channel::{MatchingReceiver, Sender},
    message::MatchRule,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use tracing::warn;

const KWIN: &str = "org.kde.KWin";
const SCRIPTING: &str = "org.kde.kwin.Scripting";
const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Deserialize, Serialize, PartialEq)]
struct Geometry {
    output: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl Geometry {
    fn parse(raw: &str) -> Option<Self> {
        let g: Self = serde_json::from_str(raw).ok()?;
        ((64..=32768).contains(&g.width)
            && (64..=32768).contains(&g.height)
            && g.output.len() <= 256)
            .then_some(g)
    }

    fn save(&self, path: &Path) -> Result<()> {
        let parent = path.parent().context("missing placement directory")?;
        fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut file, self)?;
        file.persist(path)?;
        Ok(())
    }
}

pub(crate) struct Tracker {
    stop: mpsc::Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Tracker {
    pub fn start(root: &Path, id: &str) -> Self {
        let path = root.join("windows").join(format!("{id}.json"));
        let (stop, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            if let Err(e) = watch(path, rx) {
                warn!("KWin window placement unavailable: {e:#}");
            }
        });
        Self {
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for Tracker {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn watch(path: PathBuf, stop: mpsc::Receiver<()>) -> Result<()> {
    let bus = Connection::new_session()?;
    let (owner,): (String,) = bus
        .with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", TIMEOUT)
        .method_call("org.freedesktop.DBus", "GetNameOwner", (KWIN,))?;
    let rule = MatchRule::new_method_call()
        .with_sender(owner)
        .with_path("/Window")
        .with_interface("org.ferrodroid.Window")
        .with_member("Moved");
    let (send, positions) = mpsc::channel();
    bus.start_receive(
        rule,
        Box::new(move |message, conn| {
            if let Some(g) = message.get1::<&str>().and_then(Geometry::parse) {
                let _ = send.send(g);
            }
            let _ = conn.send(message.method_return());
            true
        }),
    );

    let saved = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| Geometry::parse(&raw));
    let pid = std::process::id();
    let name = format!("ferrodroid-window-{pid}");
    let mut script = tempfile::Builder::new().suffix(".js").tempfile()?;
    writeln!(
        script,
        "const targetPid = {pid}; const receiver = '{}'; const saved = {};",
        bus.unique_name(),
        serde_json::to_string(&saved)?
    )?;
    script.write_all(include_bytes!("placement.js"))?;
    let scripting = bus.with_proxy(KWIN, "/Scripting", TIMEOUT);
    let (id,): (i32,) = scripting.method_call(
        SCRIPTING,
        "loadScript",
        (
            script.path().to_str().context("invalid script path")?,
            &name,
        ),
    )?;
    ensure!(id >= 0, "could not load window placement script");
    let result = (|| -> Result<()> {
        let proxy = bus.with_proxy(KWIN, format!("/Scripting/Script{id}"), TIMEOUT);
        let (): () = proxy.method_call("org.kde.kwin.Script", "run", ())?;
        let mut last = saved;
        let mut pending = None;
        let mut changed = Instant::now();
        loop {
            bus.process(Duration::from_millis(100))?;
            if let Some(g) = positions.try_iter().last() {
                pending = Some(g);
                changed = Instant::now();
            }
            let stopping = stop.try_recv().is_ok();
            if (stopping || changed.elapsed() >= Duration::from_millis(250))
                && let Some(g) = pending.take()
                && last.as_ref() != Some(&g)
            {
                g.save(&path)?;
                last = Some(g);
            }
            if stopping {
                return Ok(());
            }
        }
    })();
    let _: Result<(bool,), _> = scripting.method_call(SCRIPTING, "unloadScript", (&name,));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn geometry_is_atomic_and_independent_per_profile() {
        let dir = tempfile::tempdir().unwrap();
        let read = |id| Geometry::parse(&fs::read_to_string(dir.path().join(id)).unwrap()).unwrap();
        let mut g = Geometry {
            output: "DP-2".into(),
            x: -5,
            y: 1,
            width: 900,
            height: 600,
        };
        g.save(&dir.path().join("a")).unwrap();
        g.x = 45;
        g.save(&dir.path().join("b")).unwrap();
        assert_eq!(read("a").x, -5);
        assert_eq!(read("b"), g);
        g.height = 0;
        assert!(Geometry::parse(&serde_json::to_string(&g).unwrap()).is_none());
        assert!(Geometry::parse("invalid").is_none());
    }
}
