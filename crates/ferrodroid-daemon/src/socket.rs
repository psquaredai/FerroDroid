//! Safe creation of the daemon's Unix socket.
//!
//! The socket must live in a directory that only root or the daemon's own UID can modify, so no
//! other user can replace it or plant symlinks. A lock file next to the socket serialises daemon
//! startup. An existing socket is replaced only when nobody answers on it, so a second start never
//! disrupts a running daemon. The socket is created in a private staging directory, restricted to
//! mode 0600 and the client UID, and only then moved into place.

use anyhow::{Context, Result, anyhow, bail};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::ErrorKind;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use tracing::{info, warn};

/// `sun_path` holds 108 bytes including the terminating NUL.
pub const MAX_SOCKET_PATH_BYTES: usize = 107;

/// Mode of the bound socket: only its owner (the client UID) and root may connect.
pub const SOCKET_MODE: u32 = 0o600;

/// True if any `/`-separated segment is `.` or `..`, or the path ends in `/`.
///
/// `Path::components` silently drops inner `.` segments, so this works on the raw bytes.
pub fn has_dot_segments(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    (bytes.ends_with(b"/") && bytes != b"/")
        || bytes
            .split(|b| *b == b'/')
            .any(|seg| seg == b"." || seg == b"..")
        || path
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
}

/// Exit status when another daemon already serves the socket. The systemd unit lists it in
/// `RestartPreventExitStatus`, so a competing start fails once instead of restarting forever.
pub const EXIT_ALREADY_RUNNING: u8 = 75;

/// Another daemon holds the lock or answers on the socket. Nothing was changed.
#[derive(Debug)]
pub struct AlreadyRunning {
    detail: String,
}

impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; refusing to start a second daemon", self.detail)
    }
}

impl std::error::Error for AlreadyRunning {}

/// Checks the socket path's form without touching the filesystem.
pub fn check_socket_path_form(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("daemon socket path {} must be absolute", path.display());
    }
    if has_dot_segments(path) {
        bail!(
            "daemon socket path {} must not contain `.` or `..` components",
            path.display()
        );
    }
    let Some(name) = path.file_name() else {
        bail!("daemon socket path {} has no file name", path.display());
    };
    if name.as_bytes().starts_with(b".") {
        bail!(
            "daemon socket file name in {} must not start with `.`",
            path.display()
        );
    }
    if path.as_os_str().len() > MAX_SOCKET_PATH_BYTES {
        bail!(
            "daemon socket path {} is longer than {MAX_SOCKET_PATH_BYTES} bytes",
            path.display()
        );
    }
    Ok(())
}

/// Verifies that `dir` and all its ancestors can only be changed by root or `euid`.
///
/// `dir` itself must be owned by `euid` (or root) and must not be group- or world-writable.
/// Ancestors may be shared only if they carry the sticky bit, like `/tmp`.
pub fn check_trusted_dir(dir: &Path, euid: u32) -> Result<()> {
    let canonical = dir
        .canonicalize()
        .with_context(|| format!("cannot resolve socket directory {}", dir.display()))?;
    for (depth, ancestor) in canonical.ancestors().enumerate() {
        let meta = std::fs::symlink_metadata(ancestor)
            .with_context(|| format!("cannot inspect {}", ancestor.display()))?;
        if !meta.is_dir() {
            bail!("{} is not a directory", ancestor.display());
        }
        if meta.uid() != 0 && meta.uid() != euid {
            bail!(
                "{} is owned by UID {}; the daemon socket needs a directory controlled only by root or UID {euid}",
                ancestor.display(),
                meta.uid()
            );
        }
        let mode = meta.mode();
        if mode & 0o022 != 0 {
            let sticky = mode & 0o1000 != 0;
            if depth == 0 || !sticky {
                bail!(
                    "{} is writable by other users (mode {:o}); choose a private socket directory",
                    ancestor.display(),
                    mode & 0o7777
                );
            }
        }
    }
    Ok(())
}

/// Result of probing an existing path at the socket location.
#[derive(Debug, PartialEq, Eq)]
pub enum ExistingSocket {
    Absent,
    /// A socket nobody listens on.
    Stale,
    /// A daemon answers on the socket.
    Live,
}

/// Inspects the socket path. Refuses anything that is not a socket.
pub fn probe_existing(path: &Path) -> Result<ExistingSocket> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(ExistingSocket::Absent),
        Err(err) => {
            return Err(err).with_context(|| format!("cannot inspect {}", path.display()));
        }
    };
    if !meta.file_type().is_socket() {
        bail!(
            "{} exists and is not a socket; refusing to replace it",
            path.display()
        );
    }
    match UnixStream::connect(path) {
        Ok(_) => Ok(ExistingSocket::Live),
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(libc::ECONNREFUSED) | Some(libc::ENOENT)
            ) =>
        {
            Ok(ExistingSocket::Stale)
        }
        Err(err) => Err(err).with_context(|| format!("cannot probe socket {}", path.display())),
    }
}

/// A bound daemon socket. Removes the socket on drop if it is still the one this daemon created.
#[derive(Debug)]
pub struct BoundSocket {
    listener: Option<UnixListener>,
    path: PathBuf,
    // Only the creator unlinks the socket. systemd owns activated paths.
    owned_inode: Option<(u64, u64)>,
    _lock: Flock<File>,
}

impl BoundSocket {
    /// Final socket path after resolving the parent directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Hands out the listener; the socket file stays owned by this guard.
    pub fn take_listener(&mut self) -> Result<UnixListener> {
        self.listener
            .take()
            .ok_or_else(|| anyhow!("daemon socket listener already taken"))
    }
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        let Some((dev, ino)) = self.owned_inode else {
            return;
        };
        match std::fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.dev() == dev && meta.ino() == ino => {
                if let Err(err) = std::fs::remove_file(&self.path) {
                    warn!(%err, socket = %self.path.display(), "failed to remove daemon socket");
                }
            }
            _ => {}
        }
    }
}

/// systemd supplies the listening socket as stdin (Accept=no). Keep both the
/// original descriptor and our duplicate out of exec'd helpers and guests.
pub fn from_systemd(path: &Path, euid: u32, client_uid: u32) -> Result<BoundSocket> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    let stdin = std::io::stdin();
    let fd = stdin.as_fd();
    fcntl(fd.as_raw_fd(), FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    let listener = UnixListener::from(fd.try_clone_to_owned()?);
    adopt_listener(path, euid, client_uid, listener)
}

fn adopt_listener(
    path: &Path,
    euid: u32,
    client_uid: u32,
    listener: UnixListener,
) -> Result<BoundSocket> {
    use nix::sys::socket::{SockType, getsockopt, sockopt};
    check_socket_path_form(path)?;
    check_trusted_dir(path.parent().context("missing socket directory")?, euid)?;
    if getsockopt(&listener, sockopt::SockType)? != SockType::Stream
        || !getsockopt(&listener, sockopt::AcceptConn)?
        || listener.local_addr()?.as_pathname() != Some(path)
    {
        bail!("expected a listening Unix stream on {}", path.display());
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket()
        || meta.uid() != client_uid
        || meta.mode() & 0o777 != SOCKET_MODE
    {
        bail!(
            "{} must be a socket owned by UID {client_uid} with mode 0600",
            path.display()
        );
    }
    Ok(BoundSocket {
        listener: Some(listener),
        path: path.into(),
        owned_inode: None,
        _lock: acquire_lock(path)?,
    })
}

/// Creates the daemon socket at `requested` for a daemon running as `euid`.
///
/// When running as root and `client_uid` is not root, the socket is owned by `client_uid` with
/// mode 0600; otherwise it is owned by `euid`. Fails if another daemon holds the lock or answers on
/// the socket.
pub fn bind_daemon_socket(requested: &Path, euid: u32, client_uid: u32) -> Result<BoundSocket> {
    check_socket_path_form(requested)?;
    let parent = requested
        .parent()
        .ok_or_else(|| anyhow!("daemon socket path {} has no parent", requested.display()))?;
    let name = requested.file_name().ok_or_else(|| {
        anyhow!(
            "daemon socket path {} has no file name",
            requested.display()
        )
    })?;

    create_socket_dir(parent, euid)?;
    check_trusted_dir(parent, euid)?;
    let parent = parent.canonicalize()?;
    let path = parent.join(name);
    check_socket_path_form(&path)?;

    let lock = acquire_lock(&path)?;

    match probe_existing(&path)? {
        ExistingSocket::Absent => {}
        ExistingSocket::Stale => {
            info!(socket = %path.display(), "removing stale daemon socket");
            std::fs::remove_file(&path)
                .with_context(|| format!("failed to remove stale socket {}", path.display()))?;
        }
        ExistingSocket::Live => {
            return Err(AlreadyRunning {
                detail: format!("another ferrodroidd is already serving {}", path.display()),
            }
            .into());
        }
    }

    let owner = if euid == 0 { client_uid } else { euid };
    let listener = bind_private(&parent, &path, euid, owner)?;
    let meta = std::fs::symlink_metadata(&path)?;
    Ok(BoundSocket {
        listener: Some(listener),
        path,
        owned_inode: Some((meta.dev(), meta.ino())),
        _lock: lock,
    })
}

/// Creates missing socket directories with mode 0755 after checking the existing ancestors.
fn create_socket_dir(parent: &Path, euid: u32) -> Result<()> {
    if parent.exists() {
        return Ok(());
    }
    let existing = parent
        .ancestors()
        .find(|p| p.exists())
        .ok_or_else(|| anyhow!("no existing ancestor for {}", parent.display()))?;
    check_trusted_dir(existing, euid)?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(parent)
        .with_context(|| format!("failed to create socket directory {}", parent.display()))
}

fn lock_path(socket: &Path) -> PathBuf {
    let mut name = socket.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

fn acquire_lock(socket: &Path) -> Result<Flock<File>> {
    let path = lock_path(socket);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .with_context(|| format!("failed to open daemon lock file {}", path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("daemon lock {} is not a regular file", path.display());
    }
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => Ok(lock),
        Err((_, Errno::EWOULDBLOCK)) => Err(AlreadyRunning {
            detail: format!("another ferrodroidd holds {}", path.display()),
        }
        .into()),
        Err((_, errno)) => {
            Err(anyhow!(errno)).with_context(|| format!("failed to lock {}", path.display()))
        }
    }
}

/// Prefix of the private staging directories created next to the socket.
const STAGING_PREFIX: &str = ".fdd-staging-";
/// Name of the socket inside a staging directory.
const STAGED_SOCKET_NAME: &str = "s";
/// Counter that makes staging directory names unique within this process.
static STAGING_SEQUENCE: AtomicU32 = AtomicU32::new(0);
/// Attempts to find an unused staging directory name before giving up.
const STAGING_ATTEMPTS: u32 = 64;

/// A staging directory this process created. On drop it removes only the staged socket and the
/// then empty directory, never anything else that might be found there.
struct StagingDir {
    dir: PathBuf,
    socket: PathBuf,
}

impl StagingDir {
    /// Creates a fresh directory with mode 0700. Existing entries are never reused or removed: a
    /// name that is taken (for example left over by a crashed daemon) is skipped.
    fn create(parent: &Path) -> Result<Self> {
        let pid = std::process::id();
        for _ in 0..STAGING_ATTEMPTS {
            let seq = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!("{STAGING_PREFIX}{pid}-{seq}"));
            let socket = dir.join(STAGED_SOCKET_NAME);
            if socket.as_os_str().len() > MAX_SOCKET_PATH_BYTES {
                bail!(
                    "socket directory {} is too long: the staging socket {} would exceed {MAX_SOCKET_PATH_BYTES} bytes",
                    parent.display(),
                    socket.display()
                );
            }
            match DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Self { dir, socket }),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(err).with_context(|| format!("failed to create {}", dir.display()));
                }
            }
        }
        bail!(
            "could not find a free staging directory name in {}",
            parent.display()
        )
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        // After a successful rename the staged name no longer exists, so this cannot touch the
        // published socket.
        match std::fs::remove_file(&self.socket) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                warn!(%err, path = %self.socket.display(), "failed to remove staged socket")
            }
        }
        if let Err(err) = std::fs::remove_dir(&self.dir) {
            warn!(%err, path = %self.dir.display(), "failed to remove staging directory");
        }
    }
}

/// Binds in a private staging directory, fixes owner and mode, then moves the socket into place.
fn bind_private(parent: &Path, path: &Path, euid: u32, owner: u32) -> Result<UnixListener> {
    let staging = StagingDir::create(parent)?;
    let listener = UnixListener::bind(&staging.socket)
        .with_context(|| format!("failed to bind daemon socket {}", path.display()))?;
    std::fs::set_permissions(
        &staging.socket,
        std::fs::Permissions::from_mode(SOCKET_MODE),
    )?;
    if euid == 0 && owner != 0 {
        std::os::unix::fs::lchown(&staging.socket, Some(owner), Some(0))
            .with_context(|| format!("failed to hand socket to UID {owner}"))?;
    }
    std::fs::rename(&staging.socket, path)
        .with_context(|| format!("failed to move socket into {}", path.display()))?;
    Ok(listener)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Private temporary directory removed on drop.
    pub(crate) struct TestDir(pub PathBuf);

    impl TestDir {
        pub(crate) fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            // Short base keeps socket paths under the sun_path limit.
            let base = Path::new("/tmp");
            let base = if check_trusted_dir(base, nix::unistd::geteuid().as_raw()).is_ok() {
                base.to_path_buf()
            } else {
                std::env::temp_dir()
            };
            let dir = base.join(format!(
                "fdd-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn euid() -> u32 {
        nix::unistd::geteuid().as_raw()
    }

    #[test]
    fn activation_validates_listener_and_keeps_systemd_socket_on_exit() {
        let dir = TestDir::new("activate");
        let path = dir.0.join("daemon.sock");
        let original = UnixListener::bind(&path).unwrap();
        let adopt = || adopt_listener(&path, euid(), euid(), original.try_clone().unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(adopt().is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(adopt_listener(&path, euid(), euid() + 1, original.try_clone().unwrap()).is_err());
        assert!(
            adopt_listener(
                &dir.0.join("wrong"),
                euid(),
                euid(),
                original.try_clone().unwrap()
            )
            .is_err()
        );
        let bound = adopt().unwrap();
        assert!(adopt().unwrap_err().is::<AlreadyRunning>());
        drop(bound);
        assert!(path.exists());
        let mut next = adopt().unwrap();
        let _client = UnixStream::connect(&path).unwrap();
        next.take_listener().unwrap().accept().unwrap();
    }

    #[test]
    fn rejects_malformed_socket_paths() {
        assert!(check_socket_path_form(Path::new("daemon.sock")).is_err());
        assert!(check_socket_path_form(Path::new("/run/ferrodroid/../etc/daemon.sock")).is_err());
        assert!(check_socket_path_form(Path::new("/run/./ferrodroid/daemon.sock")).is_err());
        assert!(check_socket_path_form(Path::new("/run/ferrodroid/.hidden")).is_err());
        assert!(check_socket_path_form(Path::new("/")).is_err());
        assert!(check_socket_path_form(Path::new("/run/ferrodroid/")).is_err());
        let long = format!("/run/{}/daemon.sock", "x".repeat(120));
        assert!(check_socket_path_form(Path::new(&long)).is_err());
        assert!(check_socket_path_form(Path::new("/run/ferrodroid/daemon.sock")).is_ok());
    }

    #[test]
    fn binds_private_socket_with_restricted_mode() {
        let dir = TestDir::new("bind");
        let path = dir.0.join("d.sock");
        let bound = bind_daemon_socket(&path, euid(), euid()).unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.mode() & 0o777, SOCKET_MODE);
        assert_eq!(meta.uid(), euid());
        assert!(lock_path(&path).exists());
        // No staging leftovers.
        assert_eq!(staging_entries(&dir.0), Vec::<String>::new());
        drop(bound);
        assert!(!path.exists(), "socket is removed on shutdown");
    }

    #[test]
    fn refuses_world_writable_socket_directory() {
        let dir = TestDir::new("ww");
        let shared = dir.0.join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = bind_daemon_socket(&shared.join("d.sock"), euid(), euid()).unwrap_err();
        assert!(
            format!("{err:#}").contains("writable by other users"),
            "{err:#}"
        );

        // Shared ancestors without the sticky bit are rejected too.
        let nested = shared.join("inner");
        std::fs::create_dir(&nested).unwrap();
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(bind_daemon_socket(&nested.join("d.sock"), euid(), euid()).is_err());

        // With the sticky bit, a private child directory is acceptable.
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let bound = bind_daemon_socket(&nested.join("d.sock"), euid(), euid()).unwrap();
        drop(bound);
    }

    #[test]
    fn refuses_directory_owned_by_another_user() {
        // `/` is owned by root; pretending to be a different non-root UID must fail.
        if euid() == 0 {
            return;
        }
        let dir = TestDir::new("own");
        let other = euid().wrapping_add(1);
        assert!(check_trusted_dir(&dir.0, other).is_err());
        assert!(check_trusted_dir(&dir.0, euid()).is_ok());
    }

    #[test]
    fn creates_missing_socket_directory_privately() {
        let dir = TestDir::new("mk");
        let path = dir.0.join("a/b/d.sock");
        let bound = bind_daemon_socket(&path, euid(), euid()).unwrap();
        let meta = std::fs::metadata(dir.0.join("a/b")).unwrap();
        assert_eq!(meta.mode() & 0o022, 0);
        drop(bound);
    }

    #[test]
    fn replaces_stale_socket_but_not_other_files() {
        let dir = TestDir::new("stale");
        let path = dir.0.join("d.sock");
        {
            let _stale = UnixListener::bind(&path).unwrap();
        }
        assert_eq!(probe_existing(&path).unwrap(), ExistingSocket::Stale);
        let bound = bind_daemon_socket(&path, euid(), euid()).unwrap();
        assert_eq!(probe_existing(&path).unwrap(), ExistingSocket::Live);
        drop(bound);

        std::fs::write(&path, b"keep").unwrap();
        let err = bind_daemon_socket(&path, euid(), euid()).unwrap_err();
        assert!(format!("{err:#}").contains("not a socket"), "{err:#}");
        assert_eq!(std::fs::read(&path).unwrap(), b"keep");

        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", &path).unwrap();
        assert!(bind_daemon_socket(&path, euid(), euid()).is_err());
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn duplicate_startup_keeps_running_daemon() {
        let dir = TestDir::new("dup");
        let path = dir.0.join("d.sock");
        let first = bind_daemon_socket(&path, euid(), euid()).unwrap();
        let first_ino = std::fs::symlink_metadata(&path).unwrap().ino();

        let err = bind_daemon_socket(&path, euid(), euid()).unwrap_err();
        assert!(format!("{err:#}").contains("refusing to start a second daemon"));
        assert!(err.downcast_ref::<AlreadyRunning>().is_some());
        assert_eq!(std::fs::symlink_metadata(&path).unwrap().ino(), first_ino);
        assert!(
            UnixStream::connect(&path).is_ok(),
            "first daemon still reachable"
        );

        // A live socket without a lock holder (e.g. an older daemon) is not replaced either.
        std::fs::remove_file(&path).unwrap();
        let other = dir.0.join("o.sock");
        let _foreign = UnixListener::bind(&other).unwrap();
        std::fs::rename(&other, &path).unwrap();
        drop(first);
        assert!(
            path.exists(),
            "foreign socket is not removed by the old guard"
        );
        let err = bind_daemon_socket(&path, euid(), euid()).unwrap_err();
        assert!(format!("{err:#}").contains("already serving"), "{err:#}");
        assert!(err.downcast_ref::<AlreadyRunning>().is_some());
        assert!(UnixStream::connect(&path).is_ok());
    }

    fn staging_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(STAGING_PREFIX))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn keeps_foreign_staging_entries() {
        let dir = TestDir::new("foreign");
        let path = dir.0.join("d.sock");
        // Entries that look like staging directories, including the name this process would pick
        // next and the old fixed name, must survive untouched.
        let pid = std::process::id();
        let next = STAGING_SEQUENCE.load(Ordering::Relaxed);
        let mut planted = vec![".d.sock.staging".to_string()];
        for seq in next..next + 4 {
            planted.push(format!("{STAGING_PREFIX}{pid}-{seq}"));
        }
        for name in &planted {
            let entry = dir.0.join(name);
            std::fs::create_dir(&entry).unwrap();
            std::fs::write(entry.join("keep"), b"foreign").unwrap();
        }
        let file_entry = dir.0.join(format!("{STAGING_PREFIX}file"));
        std::fs::write(&file_entry, b"foreign").unwrap();

        let bound = bind_daemon_socket(&path, euid(), euid()).unwrap();
        for name in &planted {
            assert_eq!(
                std::fs::read(dir.0.join(name).join("keep")).unwrap(),
                b"foreign"
            );
        }
        assert_eq!(std::fs::read(&file_entry).unwrap(), b"foreign");
        let mut expected: Vec<String> = planted
            .iter()
            .filter(|n| n.starts_with(STAGING_PREFIX))
            .cloned()
            .chain([format!("{STAGING_PREFIX}file")])
            .collect();
        expected.sort();
        assert_eq!(
            staging_entries(&dir.0),
            expected,
            "only own staging dir is removed"
        );
        drop(bound);
    }

    #[test]
    fn staging_cleanup_after_failed_bind_leaves_no_trace() {
        let dir = TestDir::new("fail");
        let staging = StagingDir::create(&dir.0).unwrap();
        let staged_dir = staging.dir.clone();
        // A foreign file placed inside our directory is not deleted by the cleanup.
        std::fs::write(staged_dir.join("other"), b"x").unwrap();
        let _listener = UnixListener::bind(&staging.socket).unwrap();
        drop(staging);
        assert!(staged_dir.join("other").exists());
        assert!(!staged_dir.join(STAGED_SOCKET_NAME).exists());
        std::fs::remove_file(staged_dir.join("other")).unwrap();

        // Without foreign content, nothing of the staging directory remains.
        let staging = StagingDir::create(&dir.0).unwrap();
        let staged_dir = staging.dir.clone();
        drop(staging);
        assert!(!staged_dir.exists());
    }

    #[test]
    fn rejects_directory_too_long_for_staging_socket() {
        let dir = TestDir::new("len");
        // The final socket path fits, but the staging socket path does not.
        let base_len = dir.0.as_os_str().len() + 1;
        let staging_len = STAGING_PREFIX.len() + 24 + 1 + STAGED_SOCKET_NAME.len();
        let sub_len = MAX_SOCKET_PATH_BYTES - base_len - 3;
        assert!(base_len + sub_len + staging_len > MAX_SOCKET_PATH_BYTES);
        let sub = dir.0.join("x".repeat(sub_len));
        let path = sub.join("d");
        assert!(path.as_os_str().len() <= MAX_SOCKET_PATH_BYTES);
        check_socket_path_form(&path).unwrap();

        let err = bind_daemon_socket(&path, euid(), euid()).unwrap_err();
        assert!(format!("{err:#}").contains("too long"), "{err:#}");
        assert!(!path.exists());
        assert_eq!(staging_entries(&sub), Vec::<String>::new());
    }
}
