//! Safety checks shared by the `ferrodroid` CLI and the `ferrodroid-ui` launcher.
//! The rules:
//! * When `ferrodroidd` answers, its instance list is authoritative: every affected
//!   instance must be `stopped` (or unknown to the daemon).
//! * When nothing listens on the daemon socket (missing or stale socket), the daemon is
//!   offline and no container can be managed. The operation may continue offline.
//! * When the daemon may be running but its answer cannot be confirmed (permission denied,
//!   timeout, malformed or error reply), the state is ambiguous and the operation is refused.
//! * In every case `/proc/self/mountinfo` must not show a mount below, or an OverlayFS layer
//!   taken from, an affected instance or template directory.

use crate::{
    DaemonRequest, DaemonResponse, FerroPaths, InstanceConfig, InstanceState, InstanceStatus,
    config::sanitize_id,
};
use anyhow::{Result, anyhow, bail};
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Upper bound for read-only state queries made before a destructive operation.
pub const STATE_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MOUNTINFO: &str = "/proc/self/mountinfo";

/// Why an RPC did not produce a daemon answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcFailure {
    /// Nothing listens on the socket: the daemon is not running.
    Offline(String),
    /// The request was not delivered, but a daemon may still be running.
    NotDelivered(String),
    /// The request may have reached the daemon, but no valid answer arrived.
    /// Its outcome is unknown.
    Unconfirmed(String),
}

impl fmt::Display for RpcFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Offline(r) => write!(f, "ferrodroidd is not running ({r})"),
            Self::NotDelivered(r) => write!(f, "could not reach ferrodroidd ({r})"),
            Self::Unconfirmed(r) => write!(
                f,
                "ferrodroidd did not confirm the request ({r}); its outcome is unknown"
            ),
        }
    }
}

impl std::error::Error for RpcFailure {}

fn classify_connect_error(socket: &Path, err: &std::io::Error) -> RpcFailure {
    match err.kind() {
        ErrorKind::NotFound => {
            RpcFailure::Offline(format!("no daemon socket at {}", socket.display()))
        }
        ErrorKind::ConnectionRefused => RpcFailure::Offline(format!(
            "nothing is listening on {} (stale socket)",
            socket.display()
        )),
        // No daemon can bind a path beyond the `sun_path` limit, so nothing listens there.
        ErrorKind::InvalidInput => RpcFailure::Offline(format!(
            "{} cannot be used as a socket path ({err})",
            socket.display()
        )),
        ErrorKind::PermissionDenied => RpcFailure::NotDelivered(format!(
            "permission denied on {}; the daemon may be running for another user",
            socket.display()
        )),
        _ => RpcFailure::NotDelivered(format!("{}: {err}", socket.display())),
    }
}

/// Sends one line-delimited JSON request and waits for one answer.
///
/// `timeout` bounds the wait for the answer; `None` waits indefinitely.
pub fn rpc_call(
    socket: &Path,
    req: &DaemonRequest,
    timeout: Option<Duration>,
) -> std::result::Result<DaemonResponse, RpcFailure> {
    let mut payload = serde_json::to_string(req)
        .map_err(|e| RpcFailure::NotDelivered(format!("could not encode request: {e}")))?;
    payload.push('\n');

    let mut stream = UnixStream::connect(socket).map_err(|e| classify_connect_error(socket, &e))?;
    stream
        .set_read_timeout(timeout)
        .and_then(|()| stream.set_write_timeout(Some(WRITE_TIMEOUT)))
        .map_err(|e| RpcFailure::NotDelivered(format!("could not configure socket: {e}")))?;

    stream
        .write_all(payload.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| RpcFailure::Unconfirmed(format!("sending failed: {e}")))?;

    let mut line = String::new();
    match BufReader::new(stream).read_line(&mut line) {
        Ok(_) => {}
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            return Err(RpcFailure::Unconfirmed(
                "no answer before the timeout".into(),
            ));
        }
        Err(e) => {
            return Err(RpcFailure::Unconfirmed(format!(
                "reading the answer failed: {e}"
            )));
        }
    }
    if line.trim().is_empty() {
        return Err(RpcFailure::Unconfirmed(
            "connection closed without an answer".into(),
        ));
    }
    serde_json::from_str(&line)
        .map_err(|e| RpcFailure::Unconfirmed(format!("malformed answer: {e}")))
}

/// Short name of a response variant for error messages.
pub fn response_kind(resp: &DaemonResponse) -> &'static str {
    match resp {
        DaemonResponse::Pong { .. } => "pong",
        DaemonResponse::Doctor { .. } => "doctor",
        DaemonResponse::InstanceStatus { .. } => "instance_status",
        DaemonResponse::InstanceList { .. } => "instance_list",
        DaemonResponse::ExecOutput { .. } => "exec_output",
        DaemonResponse::Ok { .. } => "ok",
        DaemonResponse::Error { .. } => "error",
    }
}

/// What the daemon told us about running instances.
#[derive(Debug, Clone)]
pub enum DaemonView {
    /// The daemon answered with its instance list.
    Online(Vec<InstanceStatus>),
    /// Nothing listens on the daemon socket.
    Offline(String),
    /// The daemon may be running, but its answer could not be confirmed.
    Unknown(String),
}

pub fn query_daemon(socket: &Path, timeout: Duration) -> DaemonView {
    match rpc_call(socket, &DaemonRequest::ListInstances, Some(timeout)) {
        Ok(DaemonResponse::InstanceList { instances }) => DaemonView::Online(instances),
        Ok(DaemonResponse::Error { message }) => {
            DaemonView::Unknown(format!("ferrodroidd could not list instances: {message}"))
        }
        Ok(other) => DaemonView::Unknown(format!(
            "ferrodroidd sent an unexpected `{}` answer to the instance list request",
            response_kind(&other)
        )),
        Err(RpcFailure::Offline(reason)) => DaemonView::Offline(reason),
        Err(other) => DaemonView::Unknown(other.to_string()),
    }
}

/// Only `stopped` is safe for destructive storage operations.
pub fn is_active(state: InstanceState) -> bool {
    !matches!(state, InstanceState::Stopped)
}

fn state_label(state: InstanceState) -> &'static str {
    match state {
        InstanceState::Stopped => "stopped",
        InstanceState::Starting => "starting",
        InstanceState::Running => "running",
        InstanceState::Frozen => "frozen",
        InstanceState::Stopping => "stopping",
        InstanceState::Failed => "in a failed state",
    }
}

fn unescape_mountinfo(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let value = u32::from(bytes[i + 1] - b'0') * 64
                + u32::from(bytes[i + 2] - b'0') * 8
                + u32::from(bytes[i + 3] - b'0');
            if let Ok(byte) = u8::try_from(value) {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn expand_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(roots.len() * 2);
    for root in roots {
        out.push(root.clone());
        if let Ok(canonical) = fs::canonicalize(root)
            && canonical != *root
        {
            out.push(canonical);
        }
    }
    out
}

/// Lists mounts in `mountinfo` that sit below one of `roots` or use one of them as an
/// OverlayFS layer (`lowerdir`, `upperdir`, `workdir`).
pub fn mounts_referencing(mountinfo: &str, roots: &[PathBuf]) -> Vec<String> {
    let roots = expand_roots(roots);
    let under_root = |p: &str| {
        let path = Path::new(p);
        path.is_absolute() && roots.iter().any(|r| path.starts_with(r))
    };

    let mut hits = Vec::new();
    for line in mountinfo.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let Some(sep) = fields.iter().position(|f| *f == "-") else {
            continue;
        };
        let Some(mount_point) = fields.get(4).map(|f| unescape_mountinfo(f)) else {
            continue;
        };
        let fs_type = fields.get(sep + 1).copied().unwrap_or("?");
        if under_root(&mount_point) {
            hits.push(format!("{mount_point} ({fs_type})"));
            continue;
        }
        let Some(super_opts) = fields.get(sep + 3) else {
            continue;
        };
        let uses_layer = super_opts.split(',').any(|opt| {
            let Some((key, value)) = opt.split_once('=') else {
                return false;
            };
            matches!(key, "lowerdir" | "upperdir" | "workdir" | "datadir")
                && value
                    .split(':')
                    .map(unescape_mountinfo)
                    .any(|layer| under_root(&layer))
        });
        if uses_layer {
            hits.push(format!("{mount_point} ({fs_type} layer)"));
        }
    }
    hits
}

fn read_mountinfo() -> Option<String> {
    fs::read_to_string(MOUNTINFO).ok()
}

/// Decides whether a destructive operation may run.
///
/// `ids` are instances that must not be active; `roots` are directories that must not be
/// mounted or used as mount layers. `mountinfo` is `None` when it could not be read.
pub fn evaluate(
    view: &DaemonView,
    mountinfo: Option<&str>,
    ids: &[String],
    roots: &[PathBuf],
    action: &str,
) -> Result<()> {
    match view {
        DaemonView::Online(list) => {
            for id in ids {
                if let Some(status) = list.iter().find(|s| &s.id == id)
                    && is_active(status.state)
                {
                    if let Some(reason) = &status.recovery {
                        bail!("cannot {action}. {reason} Nothing was changed.");
                    }
                    let hint = if matches!(status.state, InstanceState::Failed) {
                        format!("run `ferrodroid instance stop {id} --force` to clean it up first")
                    } else {
                        format!("stop it first with `ferrodroid instance stop {id}`")
                    };
                    bail!(
                        "cannot {action}: instance `{id}` is {}; {hint}. Nothing was changed.",
                        state_label(status.state)
                    );
                }
            }
        }
        DaemonView::Unknown(reason) if !ids.is_empty() => {
            bail!(
                "cannot {action}: the state of {} could not be confirmed ({reason}). \
                 Nothing was changed. Retry once ferrodroidd answers, or stop the daemon \
                 to work offline.",
                quoted_list(ids)
            );
        }
        DaemonView::Unknown(_) | DaemonView::Offline(_) => {}
    }

    if roots.is_empty() {
        return Ok(());
    }
    match mountinfo {
        Some(text) => {
            let hits = mounts_referencing(text, roots);
            if !hits.is_empty() {
                bail!(
                    "cannot {action}: data is still mounted ({}). Stop the affected instance(s) \
                     and make sure the mounts are gone. Nothing was changed.",
                    hits.join(", ")
                );
            }
        }
        None => match view {
            DaemonView::Online(_) => {}
            DaemonView::Offline(reason) | DaemonView::Unknown(reason) => bail!(
                "cannot {action}: no instance list from ferrodroidd ({reason}) and \
                 {MOUNTINFO} is unreadable, so it cannot be verified that nothing is mounted. \
                 Nothing was changed."
            ),
        },
    }
    Ok(())
}

fn quoted_list(ids: &[String]) -> String {
    ids.iter()
        .map(|id| format!("`{id}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn instance_roots(paths: &FerroPaths, id: &str) -> Vec<PathBuf> {
    vec![
        paths.instance_dir(id),
        paths.runtime_dir.join("instances").join(id),
    ]
}

fn template_matches(data_template: Option<&str>, template_id: &str) -> bool {
    data_template
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .is_some_and(|t| t == template_id || sanitize_id(t) == template_id)
}

/// Instances whose `data_template` points at `template`.
///
/// Fails if an instance configuration cannot be read, because it might depend on the template.
pub fn template_dependents(paths: &FerroPaths, template: &str) -> Result<Vec<String>> {
    let template_id = sanitize_id(template);
    let dir = paths.instances_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => bail!("cannot read instance directory {}: {e}", dir.display()),
    };

    let mut dependents = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| anyhow!("cannot read {}: {e}", dir.display()))?;
        let cfg_path = entry.path().join("instance.toml");
        if !cfg_path.exists() {
            continue;
        }
        let cfg = fs::read_to_string(&cfg_path)
            .map_err(anyhow::Error::from)
            .and_then(|raw| toml::from_str::<InstanceConfig>(&raw).map_err(anyhow::Error::from))
            .map_err(|e| {
                anyhow!(
                    "cannot read {} ({e}); it might use template `{template_id}`",
                    cfg_path.display()
                )
            })?;
        if template_matches(cfg.data_template.as_deref(), &template_id) {
            dependents.push(cfg.id);
        }
    }
    dependents.sort();
    Ok(dependents)
}

/// Guards an operation that rewrites or copies one instance's storage
/// (delete, clone source, rebase).
pub fn guard_instance_op(paths: &FerroPaths, socket: &Path, id: &str, action: &str) -> Result<()> {
    let view = query_daemon(socket, STATE_QUERY_TIMEOUT);
    evaluate(
        &view,
        read_mountinfo().as_deref(),
        &[id.to_string()],
        &instance_roots(paths, id),
        action,
    )
}

/// Guards capturing `source` into `template`, including replacement of an existing template.
pub fn guard_capture(
    paths: &FerroPaths,
    socket: &Path,
    source: &InstanceConfig,
    template: &str,
    overwrite: bool,
) -> Result<()> {
    let template_id = sanitize_id(template);
    if let Some(base) = source.data_template.as_deref() {
        bail!(
            "cannot capture `{}`: it is derived from template `{base}`. Capturing derived \
             instances is not supported yet; capture a standalone instance instead.",
            source.id
        );
    }

    let mut ids = vec![source.id.clone()];
    let mut roots = instance_roots(paths, &source.id);
    let template_dir = paths.template_dir(&template_id);
    if template_dir.exists() {
        if !overwrite {
            bail!("template `{template_id}` already exists (pass --overwrite to replace it)");
        }
        let dependents = template_dependents(paths, &template_id)
            .map_err(|e| anyhow!("cannot replace template `{template_id}`: {e}"))?;
        for dep in dependents {
            roots.extend(instance_roots(paths, &dep));
            if !ids.contains(&dep) {
                ids.push(dep);
            }
        }
        roots.push(template_dir);
    }

    let view = query_daemon(socket, STATE_QUERY_TIMEOUT);
    evaluate(
        &view,
        read_mountinfo().as_deref(),
        &ids,
        &roots,
        &format!("capture template `{template_id}` from `{}`", source.id),
    )
}

/// Guards deleting a template: no instance may depend on it and nothing may mount it.
pub fn guard_template_delete(paths: &FerroPaths, template: &str) -> Result<()> {
    let template_id = sanitize_id(template);
    let action = format!("delete template `{template_id}`");
    let dependents =
        template_dependents(paths, &template_id).map_err(|e| anyhow!("cannot {action}: {e}"))?;
    if !dependents.is_empty() {
        bail!(
            "cannot {action}: it is used by {}. Delete those instances first. Nothing was changed.",
            quoted_list(&dependents)
        );
    }
    // No instance depends on the template, so the daemon state is irrelevant; a stray
    // mount of the template directory still blocks the deletion.
    evaluate(
        &DaemonView::Offline("not queried; no instance depends on the template".into()),
        read_mountinfo().as_deref(),
        &[],
        &[paths.template_dir(&template_id)],
        &action,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BackendKind, DevicePreset, InstanceMetrics};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "fd-guard-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn status(id: &str, state: InstanceState) -> InstanceStatus {
        InstanceStatus {
            id: id.into(),
            name: id.into(),
            backend: BackendKind::LinuxContainer,
            state,
            recovery: None,
            ip_address: "10.0.0.2".into(),
            adb_port: 5555,
            wayland_socket: None,
            metrics: InstanceMetrics::default(),
        }
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// Serves exactly one connection with `reply` (if any) after reading one request line.
    fn serve_once(path: &Path, reply: Option<&'static str>) -> std::thread::JoinHandle<()> {
        let listener = UnixListener::bind(path).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("\"cmd\""));
            if let Some(reply) = reply {
                let mut stream = stream;
                stream.write_all(reply.as_bytes()).unwrap();
            }
        })
    }

    #[test]
    fn missing_socket_is_offline() {
        let dir = TempDir::new("missing");
        let view = query_daemon(&dir.0.join("daemon.sock"), Duration::from_secs(1));
        assert!(matches!(view, DaemonView::Offline(_)), "{view:?}");
    }

    #[test]
    fn stale_socket_is_offline() {
        let dir = TempDir::new("stale");
        let sock = dir.0.join("daemon.sock");
        drop(UnixListener::bind(&sock).unwrap());
        assert!(sock.exists());
        let view = query_daemon(&sock, Duration::from_secs(1));
        assert!(matches!(view, DaemonView::Offline(_)), "{view:?}");
    }

    #[test]
    fn overlong_socket_path_is_offline() {
        let long = PathBuf::from("/").join("x".repeat(200)).join("daemon.sock");
        let view = query_daemon(&long, Duration::from_secs(1));
        assert!(matches!(view, DaemonView::Offline(_)), "{view:?}");
    }

    #[test]
    fn instance_list_is_online() {
        let dir = TempDir::new("online");
        let sock = dir.0.join("daemon.sock");
        let server = serve_once(
            &sock,
            Some("{\"status\":\"instance_list\",\"instances\":[]}\n"),
        );
        let view = query_daemon(&sock, Duration::from_secs(5));
        server.join().unwrap();
        assert!(
            matches!(view, DaemonView::Online(ref l) if l.is_empty()),
            "{view:?}"
        );
    }

    #[test]
    fn ambiguous_answers_are_unknown() {
        let cases: [(Option<&'static str>, &str); 4] = [
            (None, "closed without an answer"),
            (Some("not json\n"), "malformed"),
            (
                Some("{\"status\":\"error\",\"message\":\"boom\"}\n"),
                "boom",
            ),
            (
                Some("{\"status\":\"ok\",\"message\":\"x\"}\n"),
                "unexpected `ok`",
            ),
        ];
        for (reply, expected) in cases {
            let dir = TempDir::new("ambiguous");
            let sock = dir.0.join("daemon.sock");
            let server = serve_once(&sock, reply);
            let view = query_daemon(&sock, Duration::from_secs(5));
            server.join().unwrap();
            match view {
                DaemonView::Unknown(reason) => assert!(reason.contains(expected), "{reason}"),
                other => panic!("expected Unknown for {reply:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn silent_daemon_times_out_as_unconfirmed() {
        let dir = TempDir::new("timeout");
        let sock = dir.0.join("daemon.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(600));
            drop(stream);
        });
        let result = rpc_call(
            &sock,
            &DaemonRequest::ListInstances,
            Some(Duration::from_millis(150)),
        );
        server.join().unwrap();
        assert!(
            matches!(result, Err(RpcFailure::Unconfirmed(_))),
            "{result:?}"
        );
    }

    #[test]
    fn active_instances_block_and_stopped_pass() {
        let view = DaemonView::Online(vec![
            status("a", InstanceState::Running),
            status("b", InstanceState::Stopped),
            status("c", InstanceState::Frozen),
            status("d", InstanceState::Failed),
        ]);
        let err = evaluate(&view, Some(""), &ids(&["a"]), &[], "delete").unwrap_err();
        assert!(err.to_string().contains("`a` is running"), "{err}");
        let err = evaluate(&view, Some(""), &ids(&["c"]), &[], "delete").unwrap_err();
        assert!(err.to_string().contains("frozen"), "{err}");
        let err = evaluate(&view, Some(""), &ids(&["d"]), &[], "delete").unwrap_err();
        assert!(err.to_string().contains("--force"), "{err}");
        evaluate(&view, Some(""), &ids(&["b", "unknown"]), &[], "delete").unwrap();
    }

    #[test]
    fn recovery_survives_rpc_and_never_suggests_forcing_an_unowned_guest() {
        let mut guest = status("guest", InstanceState::Failed);
        let old = serde_json::to_value(&guest).unwrap();
        assert!(old.get("recovery").is_none());
        assert!(
            serde_json::from_value::<InstanceStatus>(old)
                .unwrap()
                .recovery
                .is_none()
        );
        guest.recovery = Some("Guest belongs to an earlier session.".into());
        let json = serde_json::to_vec(&guest).unwrap();
        let view = DaemonView::Online(vec![serde_json::from_slice(&json).unwrap()]);
        let err = evaluate(&view, Some(""), &ids(&["guest"]), &[], "rebase").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("earlier session"));
        assert!(!message.contains("--force"));
    }

    #[test]
    fn unknown_state_blocks_but_offline_allows() {
        let unknown = DaemonView::Unknown("timeout".into());
        let err = evaluate(&unknown, Some(""), &ids(&["a"]), &[], "delete").unwrap_err();
        assert!(err.to_string().contains("could not be confirmed"), "{err}");
        evaluate(&unknown, Some(""), &[], &[], "delete").unwrap();

        let offline = DaemonView::Offline("no socket".into());
        evaluate(
            &offline,
            Some(""),
            &ids(&["a"]),
            &[PathBuf::from("/x")],
            "delete",
        )
        .unwrap();
        let err = evaluate(
            &offline,
            None,
            &ids(&["a"]),
            &[PathBuf::from("/x")],
            "delete",
        )
        .unwrap_err();
        assert!(err.to_string().contains("unreadable"), "{err}");
    }

    const MOUNTINFO_FIXTURE: &str = "\
22 1 0:21 / / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw,ssd
90 22 0:50 / /run/fd/instances/game-1/rootfs rw,relatime - overlay overlay rw,lowerdir=/run/fd/base-images/img/system-ro,upperdir=/data/fd/instances/game-1/overlay-upper,workdir=/data/fd/instances/game-1/overlay-work
91 22 0:51 / /run/fd/instances/game-2/data-merged rw,relatime - overlay overlay rw,lowerdir=/data/fd/templates/my\\040base/data-base,upperdir=/data/fd/instances/game-2/data-upper,workdir=/data/fd/instances/game-2/data-work
92 22 0:52 / /mnt/game-10 rw - ext4 /dev/sdb1 rw
";

    #[test]
    fn mounts_are_matched_by_path_components_and_layers() {
        let hits = mounts_referencing(
            MOUNTINFO_FIXTURE,
            &[PathBuf::from("/data/fd/instances/game-1")],
        );
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].contains("game-1/rootfs"));

        // Mount point match below the runtime directory.
        let hits = mounts_referencing(
            MOUNTINFO_FIXTURE,
            &[PathBuf::from("/run/fd/instances/game-2")],
        );
        assert_eq!(hits.len(), 1, "{hits:?}");

        // Template used as escaped lowerdir.
        let hits = mounts_referencing(
            MOUNTINFO_FIXTURE,
            &[PathBuf::from("/data/fd/templates/my base")],
        );
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].contains("layer"));

        // `game-1` must not match `game-10`, and unrelated roots match nothing.
        assert!(mounts_referencing(MOUNTINFO_FIXTURE, &[PathBuf::from("/mnt/game-1")]).is_empty());
        assert!(
            mounts_referencing(
                MOUNTINFO_FIXTURE,
                &[PathBuf::from("/data/fd/instances/game")]
            )
            .is_empty()
        );
    }

    #[test]
    fn lingering_mount_blocks_even_when_daemon_reports_stopped() {
        let view = DaemonView::Online(vec![status("game-1", InstanceState::Stopped)]);
        let err = evaluate(
            &view,
            Some(MOUNTINFO_FIXTURE),
            &ids(&["game-1"]),
            &[PathBuf::from("/data/fd/instances/game-1")],
            "delete instance `game-1`",
        )
        .unwrap_err();
        assert!(err.to_string().contains("still mounted"), "{err}");
    }

    fn write_instance(paths: &FerroPaths, name: &str, template: Option<&str>) {
        let mut cfg = InstanceConfig::new(name, "img", 1, DevicePreset::Pixel8Pro);
        cfg.data_template = template.map(str::to_string);
        let dir = paths.instance_dir(&cfg.id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("instance.toml"),
            toml::to_string_pretty(&cfg).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn template_dependents_and_delete_guard() {
        let dir = TempDir::new("deps");
        let paths = FerroPaths::from_root(dir.0.join("data"), dir.0.join("run"));
        assert!(template_dependents(&paths, "base").unwrap().is_empty());

        write_instance(&paths, "acct-1", Some("base"));
        write_instance(&paths, "acct-2", Some("Base"));
        write_instance(&paths, "solo", None);
        write_instance(&paths, "other", Some("base-2"));
        assert_eq!(
            template_dependents(&paths, "base").unwrap(),
            ids(&["acct-1", "acct-2"])
        );

        fs::create_dir_all(paths.template_dir("base")).unwrap();
        let err = guard_template_delete(&paths, "base").unwrap_err();
        assert!(err.to_string().contains("`acct-1`"), "{err}");

        fs::create_dir_all(paths.template_dir("unused")).unwrap();
        guard_template_delete(&paths, "unused").unwrap();

        // An unreadable configuration makes the dependency ambiguous.
        let broken = paths.instance_dir("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("instance.toml"), "not = [valid").unwrap();
        let err = guard_template_delete(&paths, "unused").unwrap_err();
        assert!(err.to_string().contains("might use template"), "{err}");
    }

    #[test]
    fn capture_guard_rejects_derived_existing_and_active() {
        let dir = TempDir::new("capture");
        let paths = FerroPaths::from_root(dir.0.join("data"), dir.0.join("run"));
        let sock = dir.0.join("daemon.sock");

        let mut derived = InstanceConfig::new("child", "img", 1, DevicePreset::Pixel8Pro);
        derived.data_template = Some("base".into());
        let err = guard_capture(&paths, &sock, &derived, "new", false).unwrap_err();
        assert!(err.to_string().contains("derived"), "{err}");

        let master = InstanceConfig::new("master", "img", 2, DevicePreset::Pixel8Pro);
        // Daemon offline, nothing mounted, no existing template: allowed.
        guard_capture(&paths, &sock, &master, "base", false).unwrap();

        fs::create_dir_all(paths.template_dir("base")).unwrap();
        let err = guard_capture(&paths, &sock, &master, "base", false).unwrap_err();
        assert!(err.to_string().contains("--overwrite"), "{err}");

        // Replacement while a dependent is running is refused.
        write_instance(&paths, "acct-1", Some("base"));
        let server = serve_once(
            &sock,
            Some(
                "{\"status\":\"instance_list\",\"instances\":[{\"id\":\"acct-1\",\"name\":\"acct-1\",\
                 \"backend\":\"linux_container\",\"state\":\"running\",\"ip_address\":\"10.0.0.2\",\
                 \"adb_port\":5555,\"wayland_socket\":null,\"metrics\":{\"memory_current_bytes\":0,\
                 \"cpu_usage_usec\":0,\"pid\":null,\"current_fps\":0.0}}]}\n",
            ),
        );
        let err = guard_capture(&paths, &sock, &master, "base", true).unwrap_err();
        server.join().unwrap();
        assert!(err.to_string().contains("`acct-1` is running"), "{err}");

        // Offline replacement with stopped dependents is a legitimate workflow.
        let _ = fs::remove_file(&sock);
        guard_capture(&paths, &sock, &master, "base", true).unwrap();
    }

    #[test]
    fn instance_guard_offline_allows_and_unknown_blocks() {
        let dir = TempDir::new("inst");
        let paths = FerroPaths::from_root(dir.0.join("data"), dir.0.join("run"));
        let sock = dir.0.join("daemon.sock");
        guard_instance_op(&paths, &sock, "game-1", "delete instance `game-1`").unwrap();

        let server = serve_once(&sock, Some("garbage\n"));
        let err =
            guard_instance_op(&paths, &sock, "game-1", "delete instance `game-1`").unwrap_err();
        server.join().unwrap();
        assert!(err.to_string().contains("could not be confirmed"), "{err}");
    }
}
