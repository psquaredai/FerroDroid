//! Wayland socket selection shared by the `ferrodroid` CLI and the `ferrodroid-ui` launcher.
use anyhow::{Result, bail};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// Socket name used by `ferrodroid compositor` unless `--socket-name` is given.
pub const DEFAULT_COMPOSITOR_SOCKET: &str = "ferrodroid-0";

/// Reserved for launcher-managed, one-profile displays. Using the validated
/// instance ID keeps socket names stable across launches and independent of order.
pub fn profile_socket(id: &str) -> Result<String> {
    crate::validation::validate_instance_id(id).map_err(anyhow::Error::msg)?;
    Ok(format!("fd-win-{id}"))
}

pub fn window_profile(socket: &str) -> Option<&str> {
    let id = socket.strip_prefix("fd-win-")?;
    crate::validation::validate_instance_id(id).ok()?;
    Some(id)
}

/// Serialize the launcher's socket lookup + Android start with display shutdown.
/// Rebinding the same pathname cannot repair an already mounted socket inode.
pub fn display_lock_file(display: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .mode(0o600)
        .write(true)
        .open(display.with_extension("launch"))?;
    Ok(file)
}

pub fn try_display_lock(display: &Path) -> Result<std::fs::File> {
    let file = display_lock_file(display)?;
    file.try_lock()?;
    Ok(file)
}

/// Where a started instance should render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayTarget<'a> {
    /// No display attachment.
    Headless,
    /// A Wayland socket chosen by the user (absolute path or name inside the runtime dir).
    Explicit(&'a str),
    /// The FerroDroid compositor listening on this socket name.
    Compositor(&'a str),
}

/// `$XDG_RUNTIME_DIR`, if it is set to an absolute path.
pub fn runtime_dir_from_env() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Resolves a socket name inside `runtime_dir`, or a path containing `/`.
pub fn socket_path(runtime_dir: Option<&Path>, name_or_path: &str) -> Result<PathBuf> {
    let value = name_or_path.trim();
    if value.is_empty() || value == "." || value == ".." {
        bail!("invalid Wayland socket `{name_or_path}`");
    }
    if value.contains('/') {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Ok(path);
        }
        return Ok(std::env::current_dir()?.join(path));
    }
    match runtime_dir {
        Some(dir) => Ok(dir.join(value)),
        None => bail!(
            "XDG_RUNTIME_DIR is not set, so the Wayland socket `{value}` cannot be located; \
             pass an absolute --wayland-socket path or use --headless"
        ),
    }
}

/// Checks that `path` is a Unix socket with a listener behind it.
pub fn probe_socket(path: &Path) -> std::result::Result<(), String> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("the socket does not exist".into());
        }
        Err(e) => return Err(e.to_string()),
    };
    if !meta.file_type().is_socket() {
        return Err("the path is not a socket".into());
    }
    match UnixStream::connect(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            Err("nothing is listening (stale socket)".into())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Picks the Wayland socket handed to `ferrodroidd`, or `None` for headless starts.
pub fn resolve_display(
    target: DisplayTarget<'_>,
    runtime_dir: Option<&Path>,
) -> Result<Option<PathBuf>> {
    match target {
        DisplayTarget::Headless => Ok(None),
        DisplayTarget::Explicit(value) => {
            let path = socket_path(runtime_dir, value)?;
            if let Err(reason) = probe_socket(&path) {
                bail!("Wayland socket {} is not usable: {reason}", path.display());
            }
            Ok(Some(path))
        }
        DisplayTarget::Compositor(name) => {
            let path = socket_path(runtime_dir, name)?;
            if let Err(reason) = probe_socket(&path) {
                bail!(
                    "no FerroDroid compositor is reachable at {} ({reason}). Start it with \
                     `ferrodroid compositor --socket-name {name}`, or pass --headless to start \
                     without a display. Nothing was started.",
                    path.display()
                );
            }
            Ok(Some(path))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn closing_a_window_cannot_race_a_new_launch_of_that_profile() {
        let dir = TempDir::new();
        let a = dir.0.join(profile_socket("raid-1").unwrap());
        let b = dir.0.join(profile_socket("raid-2").unwrap());
        let grid = dir.0.join(DEFAULT_COMPOSITOR_SOCKET);
        let starting_grid = display_lock_file(&grid).unwrap();
        starting_grid.try_lock_shared().unwrap();
        assert!(try_display_lock(&grid).is_err());
        drop(starting_grid);
        assert!(try_display_lock(&grid).is_ok());
        let starting = try_display_lock(&a).unwrap();
        assert!(try_display_lock(&a).is_err());
        assert!(try_display_lock(&b).is_ok());
        drop(starting);
        assert!(try_display_lock(&a).is_ok());
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "fd-wl-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn default_compositor_socket_is_selected_when_listening() {
        let dir = TempDir::new();
        let _listener = UnixListener::bind(dir.0.join(DEFAULT_COMPOSITOR_SOCKET)).unwrap();
        let resolved = resolve_display(
            DisplayTarget::Compositor(DEFAULT_COMPOSITOR_SOCKET),
            Some(&dir.0),
        )
        .unwrap();
        assert_eq!(resolved, Some(dir.0.join(DEFAULT_COMPOSITOR_SOCKET)));
    }

    #[test]
    fn missing_or_stale_compositor_is_an_error() {
        let dir = TempDir::new();
        let err = resolve_display(DisplayTarget::Compositor("ferrodroid-0"), Some(&dir.0))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("does not exist") && err.contains("--headless"),
            "{err}"
        );

        drop(UnixListener::bind(dir.0.join("ferrodroid-0")).unwrap());
        let err = resolve_display(DisplayTarget::Compositor("ferrodroid-0"), Some(&dir.0))
            .unwrap_err()
            .to_string();
        assert!(err.contains("stale"), "{err}");
    }

    #[test]
    fn explicit_socket_name_and_path_resolve() {
        let dir = TempDir::new();
        let _other = UnixListener::bind(dir.0.join("wayland-9")).unwrap();
        let by_name = resolve_display(DisplayTarget::Explicit("wayland-9"), Some(&dir.0)).unwrap();
        assert_eq!(by_name, Some(dir.0.join("wayland-9")));

        let abs = dir.0.join("wayland-9");
        let by_path =
            resolve_display(DisplayTarget::Explicit(abs.to_str().unwrap()), None).unwrap();
        assert_eq!(by_path, Some(abs));

        std::fs::write(dir.0.join("plain"), b"x").unwrap();
        let err = resolve_display(DisplayTarget::Explicit("plain"), Some(&dir.0))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a socket"), "{err}");
    }

    #[test]
    fn headless_needs_no_socket_and_names_need_a_runtime_dir() {
        assert_eq!(
            resolve_display(DisplayTarget::Headless, None).unwrap(),
            None
        );
        let err = resolve_display(DisplayTarget::Compositor("ferrodroid-0"), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("XDG_RUNTIME_DIR"), "{err}");
        assert!(socket_path(Some(Path::new("/run/user/1")), "..").is_err());
    }
}

/// Versioned, local-only thumbnail stream. One connection yields at most MAX
/// records: little-endian Android init PID followed by tightly packed RGBA8.
pub mod preview {
    pub const WIDTH: usize = 192;
    pub const HEIGHT: usize = 108;
    pub const BYTES: usize = WIDTH * HEIGHT * 4;
    pub const MAX: usize = 16;

    pub fn path(display: &std::path::Path) -> std::path::PathBuf {
        // ListeningSocket replaces the extension when creating its lockfile.
        let mut name = std::ffi::OsString::from("thumb-v1-");
        name.push(display.file_name().unwrap_or_default());
        display.with_file_name(name)
    }
}

#[test]
fn thumbnail_listener_has_its_own_lockfile() {
    for name in ["ferrodroid-0", "example.test"] {
        let display = Path::new("/run/user/1000").join(name);
        assert_ne!(
            display.with_extension("lock"),
            preview::path(&display).with_extension("lock")
        );
    }
}
