//! Safety checks shared by the `ferrodroid` CLI and the `ferrodroid-ui` launcher.
//! The rules:
//! * When `ferrodroidd` answers, its instance list is authoritative: every affected
//!   instance must be `stopped` (or unknown to the daemon).
//! * When the daemon may be running but its answer cannot be confirmed (permission denied,
//!   timeout, malformed or error reply), the operation is refused.
//! * When nothing listens on the daemon socket (missing or stale socket), no daemon manages
//!   guests, but a guest of an earlier run may still be alive: `ferrodroidd` exits without
//!   stopping its guests. The operation continues offline only when the host shows no such
//!   guest: no ownership record below `<runtime_dir>/lifecycle` and no populated guest
//!   cgroup. Unreadable records block the operation.
//! * In every case `/proc/self/mountinfo` must not show a mount below, or an OverlayFS layer
//!   taken from, an affected instance or template directory.
//!
//! Blocked operations never suggest killing processes, forcing unmounts or deleting records.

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
        DaemonResponse::DiskUsage { .. } => "disk_usage",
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

fn read_mountinfo(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// Directory of the ownership records that `ferrodroidd` keeps below the runtime directory
/// for every guest until its resources are confirmed released.
pub const RECORD_DIR: &str = "lifecycle";
const RECORD_SUFFIX: &str = ".json";
const RECORD_TEMP_SUFFIX: &str = ".tmp";
/// Guest cgroups live in `<cgroup root>/ferrodroid/<instance id>`.
const GUEST_SLICE: &str = "ferrodroid";
/// Host interfaces the guard reads. Tests point them at disposable fixtures.
#[derive(Debug, Clone)]
pub struct HostRoots {
    pub mountinfo: PathBuf,
    pub cgroup_root: PathBuf,
}

impl HostRoots {
    pub fn system() -> Self {
        Self {
            mountinfo: PathBuf::from(MOUNTINFO),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
        }
    }
}

/// Which leftovers of an earlier daemon run block an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftoverScope {
    /// Only guests of the affected instances.
    Instances,
    /// Any guest, because the operation touches data (a template) that any guest may use.
    Any,
}

/// What the host shows of guests when `ferrodroidd` gives no authoritative answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Leftovers {
    /// Confirmed traces of a guest that may still run.
    pub found: Vec<String>,
    /// Checks that could not confirm absence.
    pub uncertain: Vec<String>,
}

/// Looks for guests an earlier `ferrodroidd` run may have left behind, without changing
/// anything: ownership records in `records_dir` and populated guest cgroups.
///
/// The daemon removes a record only after the guest's processes, mounts and cgroup are gone,
/// so a record means a guest may still run. The record directory is private to the daemon
/// user. If it exists but cannot be listed, the guest state is uncertain.
pub fn find_leftovers(
    records_dir: &Path,
    cgroup_root: &Path,
    ids: &[String],
    scope: LeftoverScope,
) -> Leftovers {
    let mut out = Leftovers::default();
    let wanted = |id: &str| scope == LeftoverScope::Any || ids.iter().any(|i| i == id);

    match record_ids(records_dir) {
        Ok(found) => {
            for id in found.iter().filter(|id| wanted(id.as_str())) {
                out.found.push(format!(
                    "instance `{id}` still has an ownership record of an earlier ferrodroidd run"
                ));
            }
        }
        Err(reason) => out.uncertain.push(reason),
    }

    let slice = cgroup_root.join(GUEST_SLICE);
    let candidates: Vec<String> = match scope {
        LeftoverScope::Instances => ids.to_vec(),
        LeftoverScope::Any => match fs::read_dir(&slice) {
            Ok(entries) => {
                let mut names = Vec::new();
                for entry in entries {
                    match entry.and_then(|e| Ok((e.file_type()?, e.file_name()))) {
                        Ok((kind, name)) if kind.is_dir() => {
                            names.push(name.to_string_lossy().into_owned());
                        }
                        Ok((kind, _)) if kind.is_file() => {}
                        Ok(_) => out.uncertain.push("unexpected guest cgroup entry".into()),
                        Err(e) => {
                            out.uncertain
                                .push(format!("the guest cgroups cannot be listed ({e})"));
                        }
                    }
                }
                names.sort();
                names
            }
            Err(e) if e.kind() == ErrorKind::NotFound && cgroup_root.is_dir() => Vec::new(),
            Err(e) => {
                out.uncertain
                    .push(format!("the guest cgroups cannot be listed ({e})"));
                Vec::new()
            }
        },
    };
    for id in candidates {
        match cgroup_populated(cgroup_root, &id) {
            Some(false) => {}
            Some(true) => out.found.push(format!(
                "the cgroup of instance `{id}` still contains processes"
            )),
            None => out
                .uncertain
                .push(format!("the cgroup of instance `{id}` cannot be checked")),
        }
    }
    out
}

/// `Some(false)` only when the guest cgroup is confirmed missing or empty.
fn cgroup_populated(cgroup_root: &Path, id: &str) -> Option<bool> {
    let dir = cgroup_root.join(GUEST_SLICE).join(id);
    match fs::symlink_metadata(&dir) {
        // Missing only counts when the cgroup hierarchy itself is there.
        Err(e) if e.kind() == ErrorKind::NotFound => cgroup_root.is_dir().then_some(false),
        Err(_) => None,
        Ok(meta) if !meta.file_type().is_dir() => None,
        Ok(_) => {
            let events = fs::read_to_string(dir.join("cgroup.events")).ok()?;
            events
                .lines()
                .find_map(|line| line.strip_prefix("populated "))
                .and_then(|value| match value.trim() {
                    "0" => Some(false),
                    "1" => Some(true),
                    _ => None,
                })
        }
    }
}

/// Instance IDs with an ownership record, including interrupted record writes.
fn record_ids(dir: &Path) -> std::result::Result<Vec<String>, String> {
    let unreadable = |detail: String| {
        format!(
            "the ownership records of earlier ferrodroidd runs in {} cannot be checked ({detail})",
            dir.display()
        )
    };
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(unreadable(e.to_string())),
    };
    if !meta.file_type().is_dir() {
        return Err(unreadable("not a directory".into()));
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            return Err(unreadable(
                "they belong to the daemon and this account cannot read them".into(),
            ));
        }
        Err(e) => return Err(unreadable(e.to_string())),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| unreadable(e.to_string()))?;
        let name = entry.file_name();
        if !entry
            .file_type()
            .map_err(|e| unreadable(e.to_string()))?
            .is_file()
        {
            return Err(unreadable(format!("unexpected entry {name:?}")));
        }
        let name = name.to_string_lossy();
        let id = match name.strip_suffix(RECORD_SUFFIX) {
            Some(id) => id,
            // `.<id>.json.<pid>.<n>.tmp`: an interrupted write that may have been a first record.
            None => name
                .strip_suffix(RECORD_TEMP_SUFFIX)
                .and_then(|rest| rest.strip_prefix('.'))
                .and_then(|rest| rest.rsplit_once(".json."))
                .map(|(id, _)| id)
                .ok_or_else(|| unreadable(format!("unexpected entry {name:?}")))?,
        };
        if crate::validation::validate_instance_id(id).is_err() {
            return Err(unreadable(format!("unexpected entry {name:?}")));
        }
        ids.push(id.to_string());
    }
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// Decides whether a destructive operation may run.
///
/// `ids` are instances that must not be active; `roots` are directories that must not be
/// mounted or used as mount layers. `mountinfo` is `None` when it could not be read.
/// `leftovers` is what the host shows of guests left by an earlier daemon run; it only
/// counts when `ferrodroidd` gives no authoritative answer.
pub fn evaluate(
    view: &DaemonView,
    mountinfo: Option<&str>,
    leftovers: &Leftovers,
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
        DaemonView::Unknown(reason) => {
            bail!(
                "cannot {action}: the state of {} could not be confirmed ({reason}). \
                 Nothing was changed. Retry once ferrodroidd answers; if it serves another \
                 account, run the operation from that account.",
                if ids.is_empty() {
                    "the engine".into()
                } else {
                    quoted_list(ids)
                }
            );
        }
        DaemonView::Offline(reason) => {
            if !leftovers.found.is_empty() {
                bail!(
                    "cannot {action}: ferrodroidd gives no instance list ({reason}), but a \
                     guest of an earlier ferrodroidd run may still use this data ({}). \
                     Nothing was changed. {START_DAEMON_ADVICE}",
                    leftovers.found.join("; ")
                );
            }
            if !leftovers.uncertain.is_empty() {
                bail!(
                    "cannot {action}: ferrodroidd gives no instance list ({reason}), and a \
                     guest of an earlier ferrodroidd run cannot be ruled out ({}). \
                     Nothing was changed. {START_DAEMON_ADVICE}",
                    leftovers.uncertain.join("; ")
                );
            }
        }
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
        None => bail!(
            "cannot {action}: {MOUNTINFO} is unreadable, so it cannot be verified that nothing is mounted. Nothing was changed."
        ),
    }
    Ok(())
}

/// Recovery advice for an offline daemon. Starting the daemon changes no guest: it reports
/// the guests of earlier runs and how to recover them.
const START_DAEMON_ADVICE: &str = "Start ferrodroidd (for example from the launcher) and \
     retry: it checks guests left by an earlier run and reports how to recover them.";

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

/// Queries the daemon and, when it gives no authoritative answer, the host, then evaluates.
fn check(
    host: &HostRoots,
    paths: &FerroPaths,
    view: &DaemonView,
    ids: &[String],
    roots: &[PathBuf],
    scope: LeftoverScope,
    action: &str,
) -> Result<()> {
    let mountinfo = read_mountinfo(&host.mountinfo);
    let leftovers = match view {
        DaemonView::Online(_) | DaemonView::Unknown(_) => Leftovers::default(),
        DaemonView::Offline(_) => find_leftovers(
            &paths.runtime_dir.join(RECORD_DIR),
            &host.cgroup_root,
            ids,
            scope,
        ),
    };
    evaluate(view, mountinfo.as_deref(), &leftovers, ids, roots, action)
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
    guard_instance_op_with(&HostRoots::system(), paths, socket, id, action)
}

pub fn guard_instance_op_with(
    host: &HostRoots,
    paths: &FerroPaths,
    socket: &Path,
    id: &str,
    action: &str,
) -> Result<()> {
    let view = query_daemon(socket, STATE_QUERY_TIMEOUT);
    check(
        host,
        paths,
        &view,
        &[id.to_string()],
        &instance_roots(paths, id),
        LeftoverScope::Instances,
        action,
    )
}

/// Whether two configurations of one instance select different storage layers.
fn storage_changes(before: &InstanceConfig, after: &InstanceConfig) -> bool {
    before.image_name != after.image_name
        || before.data_template != after.data_template
        || before.enable_arm_translation != after.enable_arm_translation
}

/// Guards saving an edited instance configuration.
///
/// Settings that apply on the next start pass without a check. Changing the image, the
/// template or the translation layer changes how the instance's stored data is layered,
/// so it is guarded like a rebase. The ID can never change.
pub fn guard_instance_edit(
    paths: &FerroPaths,
    socket: &Path,
    before: &InstanceConfig,
    after: &InstanceConfig,
) -> Result<()> {
    guard_instance_edit_with(&HostRoots::system(), paths, socket, before, after)
}

pub fn guard_instance_edit_with(
    host: &HostRoots,
    paths: &FerroPaths,
    socket: &Path,
    before: &InstanceConfig,
    after: &InstanceConfig,
) -> Result<()> {
    if before.id != after.id {
        bail!(
            "cannot save the settings of `{}`: the instance ID cannot be changed. Nothing was changed.",
            before.id
        );
    }
    if !storage_changes(before, after) {
        return Ok(());
    }
    guard_instance_op_with(
        host,
        paths,
        socket,
        &before.id,
        &format!("change the image or template of `{}`", before.id),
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
    guard_capture_with(
        &HostRoots::system(),
        paths,
        socket,
        source,
        template,
        overwrite,
    )
}

pub fn guard_capture_with(
    host: &HostRoots,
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
    let mut scope = LeftoverScope::Instances;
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
        // A guest of an earlier run may use the template even if no configuration names it.
        scope = LeftoverScope::Any;
    }

    let view = query_daemon(socket, STATE_QUERY_TIMEOUT);
    check(
        host,
        paths,
        &view,
        &ids,
        &roots,
        scope,
        &format!("capture template `{template_id}` from `{}`", source.id),
    )
}

/// A live Play Store supplies read-only APK handles. Only the profiles using
/// the target layer and the layer itself must be idle during publication.
pub fn guard_library_publish(paths: &FerroPaths, template: &str) -> Result<()> {
    let ids = template_dependents(paths, template)?;
    let mut roots = vec![paths.template_dir(template)];
    for id in &ids {
        roots.extend(instance_roots(paths, id));
    }
    let view = query_daemon(&paths.daemon_socket(), STATE_QUERY_TIMEOUT);
    check(
        &HostRoots::system(),
        paths,
        &view,
        &ids,
        &roots,
        LeftoverScope::Any,
        &format!("publish game installation `{template}`"),
    )
}

/// Guards deleting a template: no instance may depend on it, nothing may mount it, and
/// without an answer from the daemon at `paths.daemon_socket()` no guest of an earlier run
/// may remain.
pub fn guard_template_delete(paths: &FerroPaths, template: &str) -> Result<()> {
    guard_template_delete_with(
        &HostRoots::system(),
        paths,
        &paths.daemon_socket(),
        template,
    )
}

pub fn guard_template_delete_with(
    host: &HostRoots,
    paths: &FerroPaths,
    socket: &Path,
    template: &str,
) -> Result<()> {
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
    let view = query_daemon(socket, STATE_QUERY_TIMEOUT);
    check(
        host,
        paths,
        &view,
        &[],
        &[paths.template_dir(&template_id)],
        LeftoverScope::Any,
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

    const CLEAR: Leftovers = Leftovers {
        found: Vec::new(),
        uncertain: Vec::new(),
    };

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
        let err = evaluate(&view, Some(""), &CLEAR, &ids(&["a"]), &[], "delete").unwrap_err();
        assert!(err.to_string().contains("`a` is running"), "{err}");
        let err = evaluate(&view, Some(""), &CLEAR, &ids(&["c"]), &[], "delete").unwrap_err();
        assert!(err.to_string().contains("frozen"), "{err}");
        let err = evaluate(&view, Some(""), &CLEAR, &ids(&["d"]), &[], "delete").unwrap_err();
        assert!(err.to_string().contains("--force"), "{err}");
        evaluate(
            &view,
            Some(""),
            &CLEAR,
            &ids(&["b", "unknown"]),
            &[],
            "delete",
        )
        .unwrap();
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
        let err = evaluate(&view, Some(""), &CLEAR, &ids(&["guest"]), &[], "rebase").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("earlier session"));
        assert!(!message.contains("--force"));
    }

    #[test]
    fn unknown_state_blocks_but_offline_allows() {
        let unknown = DaemonView::Unknown("timeout".into());
        let err = evaluate(&unknown, Some(""), &CLEAR, &ids(&["a"]), &[], "delete").unwrap_err();
        assert!(err.to_string().contains("could not be confirmed"), "{err}");
        evaluate(&unknown, Some(""), &CLEAR, &[], &[], "delete").unwrap_err();

        let offline = DaemonView::Offline("no socket".into());
        evaluate(
            &offline,
            Some(""),
            &CLEAR,
            &ids(&["a"]),
            &[PathBuf::from("/x")],
            "delete",
        )
        .unwrap();
        let err = evaluate(
            &offline,
            None,
            &CLEAR,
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
            &CLEAR,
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

    /// Disposable host: data and runtime directories, a cgroup tree and a mount table.
    struct Host {
        _dir: TempDir,
        paths: FerroPaths,
        roots: HostRoots,
        sock: PathBuf,
    }

    impl Host {
        fn new(tag: &str) -> Self {
            let dir = TempDir::new(tag);
            let paths = FerroPaths::from_root(dir.0.join("data"), dir.0.join("run"));
            let cgroup_root = dir.0.join("cgroup");
            fs::create_dir_all(&cgroup_root).unwrap();
            let mountinfo = dir.0.join("mountinfo");
            fs::write(
                &mountinfo,
                "22 1 0:21 / / rw,relatime - ext4 /dev/root rw\n",
            )
            .unwrap();
            let sock = dir.0.join("daemon.sock");
            Self {
                roots: HostRoots {
                    mountinfo,
                    cgroup_root,
                },
                paths,
                sock,
                _dir: dir,
            }
        }

        fn records(&self) -> PathBuf {
            self.paths.runtime_dir.join(RECORD_DIR)
        }

        fn add_record(&self, id: &str) {
            fs::create_dir_all(self.records()).unwrap();
            fs::write(self.records().join(format!("{id}.json")), "{}").unwrap();
        }

        fn guest_cgroup(&self, id: &str, populated: bool) {
            let dir = self.roots.cgroup_root.join(GUEST_SLICE).join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("cgroup.events"),
                format!("populated {}\nfrozen 0\n", u8::from(populated)),
            )
            .unwrap();
        }

        fn delete(&self, id: &str) -> Result<()> {
            guard_instance_op_with(
                &self.roots,
                &self.paths,
                &self.sock,
                id,
                &format!("delete instance `{id}`"),
            )
        }

        fn delete_template(&self, name: &str) -> Result<()> {
            guard_template_delete_with(&self.roots, &self.paths, &self.sock, name)
        }
    }

    /// Recovery advice must never ask to kill, force, unmount or remove anything.
    fn assert_safe_advice(message: &str) {
        assert!(
            !message.split_whitespace().any(|token| token == "rm"),
            "{message}"
        );
        for word in ["kill", "--force", "umount", "unmount", "remove the record"] {
            assert!(!message.contains(word), "unsafe advice `{word}`: {message}");
        }
    }

    /// Root ignores file modes, so permission fixtures do not apply to it.
    fn is_root() -> bool {
        fs::metadata("/proc/self")
            .map(|m| std::os::unix::fs::MetadataExt::uid(&m) == 0)
            .unwrap_or(false)
    }

    /// Restores a directory's mode on drop, so fixtures can always be cleaned up.
    struct ModeGuard(PathBuf, u32);

    impl ModeGuard {
        fn set(path: &Path, mode: u32) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let old = fs::metadata(path).unwrap().permissions().mode() & 0o7777;
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            Self(path.to_path_buf(), old)
        }
    }

    impl Drop for ModeGuard {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
        }
    }

    const STOPPED_GAME_1: &str = "{\"status\":\"instance_list\",\"instances\":[{\"id\":\"game-1\",\
        \"name\":\"game-1\",\"backend\":\"linux_container\",\"state\":\"stopped\",\
        \"ip_address\":\"10.0.0.2\",\"adb_port\":5555,\"wayland_socket\":null,\"metrics\":\
        {\"memory_current_bytes\":0,\"cpu_usage_usec\":0,\"pid\":null,\"current_fps\":0.0}}]}\n";

    #[test]
    fn template_dependents_and_delete_guard() {
        let host = Host::new("deps");
        let paths = &host.paths;
        assert!(template_dependents(paths, "base").unwrap().is_empty());

        write_instance(paths, "acct-1", Some("base"));
        write_instance(paths, "acct-2", Some("Base"));
        write_instance(paths, "solo", None);
        write_instance(paths, "other", Some("base-2"));
        assert_eq!(
            template_dependents(paths, "base").unwrap(),
            ids(&["acct-1", "acct-2"])
        );

        fs::create_dir_all(paths.template_dir("base")).unwrap();
        let err = host.delete_template("base").unwrap_err();
        assert!(err.to_string().contains("`acct-1`"), "{err}");

        fs::create_dir_all(paths.template_dir("unused")).unwrap();
        host.delete_template("unused").unwrap();

        // An unreadable configuration makes the dependency ambiguous.
        let broken = paths.instance_dir("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("instance.toml"), "not = [valid").unwrap();
        let err = host.delete_template("unused").unwrap_err();
        assert!(err.to_string().contains("might use template"), "{err}");
    }

    #[test]
    fn capture_guard_rejects_derived_existing_and_active() {
        let host = Host::new("capture");
        let (paths, sock, roots) = (&host.paths, &host.sock, &host.roots);
        let capture = |source: &InstanceConfig, overwrite: bool| {
            guard_capture_with(roots, paths, sock, source, "base", overwrite)
        };

        let mut derived = InstanceConfig::new("child", "img", 1, DevicePreset::Pixel8Pro);
        derived.data_template = Some("base".into());
        let err = capture(&derived, false).unwrap_err();
        assert!(err.to_string().contains("derived"), "{err}");

        let master = InstanceConfig::new("master", "img", 2, DevicePreset::Pixel8Pro);
        // Daemon offline, nothing mounted, no existing template: allowed.
        capture(&master, false).unwrap();

        fs::create_dir_all(paths.template_dir("base")).unwrap();
        let err = capture(&master, false).unwrap_err();
        assert!(err.to_string().contains("--overwrite"), "{err}");

        // Replacement while a dependent is running is refused.
        write_instance(paths, "acct-1", Some("base"));
        let server = serve_once(
            sock,
            Some(
                "{\"status\":\"instance_list\",\"instances\":[{\"id\":\"acct-1\",\"name\":\"acct-1\",\
                 \"backend\":\"linux_container\",\"state\":\"running\",\"ip_address\":\"10.0.0.2\",\
                 \"adb_port\":5555,\"wayland_socket\":null,\"metrics\":{\"memory_current_bytes\":0,\
                 \"cpu_usage_usec\":0,\"pid\":null,\"current_fps\":0.0}}]}\n",
            ),
        );
        let err = capture(&master, true).unwrap_err();
        server.join().unwrap();
        assert!(err.to_string().contains("`acct-1` is running"), "{err}");

        // Offline replacement with stopped dependents is a legitimate workflow.
        let _ = fs::remove_file(sock);
        capture(&master, true).unwrap();

        // Replacing a template is refused offline while any guest of an earlier run remains,
        // even one whose configuration no longer names the template.
        host.add_record("renamed");
        let err = capture(&master, true).unwrap_err();
        assert!(err.to_string().contains("`renamed`"), "{err}");
        assert_safe_advice(&err.to_string());
        // A new template only needs the source instance to be free.
        guard_capture_with(roots, paths, sock, &master, "fresh", false).unwrap();
    }

    #[test]
    fn instance_guard_offline_allows_and_unknown_blocks() {
        let host = Host::new("inst");
        host.delete("game-1").unwrap();

        let server = serve_once(&host.sock, Some("garbage\n"));
        let err = host.delete("game-1").unwrap_err();
        server.join().unwrap();
        assert!(err.to_string().contains("could not be confirmed"), "{err}");
        assert!(!err.to_string().contains("stop the daemon"), "{err}");
        assert_safe_advice(&err.to_string());
    }

    #[test]
    fn fresh_install_works_offline() {
        let host = Host::new("fresh");
        assert!(!host.paths.runtime_dir.exists());
        host.delete("game-1").unwrap();
        fs::create_dir_all(host.paths.template_dir("base")).unwrap();
        host.delete_template("base").unwrap();
        let src = InstanceConfig::new("master", "img", 2, DevicePreset::Pixel8Pro);
        guard_capture_with(&host.roots, &host.paths, &host.sock, &src, "base", true).unwrap();

        // An empty, readable record directory and an empty slice are just as clean.
        fs::create_dir_all(host.records()).unwrap();
        fs::create_dir_all(host.roots.cgroup_root.join(GUEST_SLICE)).unwrap();
        host.delete("game-1").unwrap();
        host.delete_template("base").unwrap();
    }

    #[test]
    fn missing_socket_with_leftover_record_blocks_affected_instance() {
        let host = Host::new("record");
        host.add_record("game-1");
        let err = host.delete("game-1").unwrap_err().to_string();
        assert!(err.contains("ownership record"), "{err}");
        assert!(err.contains("Nothing was changed"), "{err}");
        assert!(err.contains("Start ferrodroidd"), "{err}");
        assert_safe_advice(&err);

        // Other instances stay usable offline.
        host.delete("game-2").unwrap();
        // A template may be used by any guest of an earlier run.
        fs::create_dir_all(host.paths.template_dir("base")).unwrap();
        let err = host.delete_template("base").unwrap_err().to_string();
        assert!(err.contains("`game-1`"), "{err}");

        // An interrupted first record write counts as well.
        let host = Host::new("record-tmp");
        fs::create_dir_all(host.records()).unwrap();
        fs::write(host.records().join(".game-1.json.42.0.tmp"), "").unwrap();
        assert!(host.delete("game-1").is_err());
        host.delete("game-2").unwrap();
    }

    #[test]
    fn stale_socket_with_live_guest_cgroup_blocks() {
        let host = Host::new("cgroup");
        drop(UnixListener::bind(&host.sock).unwrap());
        host.guest_cgroup("game-1", true);
        let err = host.delete("game-1").unwrap_err().to_string();
        assert!(err.contains("still contains processes"), "{err}");
        assert_safe_advice(&err);
        fs::create_dir_all(host.paths.template_dir("base")).unwrap();
        assert!(host.delete_template("base").is_err());

        // An empty cgroup left behind holds no guest.
        host.guest_cgroup("game-1", false);
        host.delete("game-1").unwrap();
        host.delete_template("base").unwrap();
    }

    #[test]
    fn uncertain_host_state_blocks_offline() {
        // The record path is not a directory.
        let host = Host::new("unc-file");
        fs::create_dir_all(&host.paths.runtime_dir).unwrap();
        fs::write(host.records(), "").unwrap();
        let err = host.delete("game-1").unwrap_err().to_string();
        assert!(err.contains("cannot be ruled out"), "{err}");
        assert_safe_advice(&err);

        // An entry that is not a record.
        let host = Host::new("unc-entry");
        fs::create_dir_all(host.records()).unwrap();
        fs::write(host.records().join("notes.txt"), "").unwrap();
        assert!(host.delete("game-1").is_err());

        // A guest cgroup whose state cannot be read.
        let host = Host::new("unc-cgroup");
        fs::create_dir_all(host.roots.cgroup_root.join(GUEST_SLICE).join("game-1")).unwrap();
        let err = host.delete("game-1").unwrap_err().to_string();
        assert!(err.contains("cannot be checked"), "{err}");

        // No cgroup hierarchy at all: absence of the guest cgroup proves nothing.
        let host = Host::new("unc-root");
        fs::remove_dir(&host.roots.cgroup_root).unwrap();
        assert!(host.delete("game-1").is_err());
    }

    #[test]
    fn unreadable_record_directory_always_blocks() {
        if is_root() {
            eprintln!("skipped: root can read any directory");
            return;
        }
        let host = Host::new("unreadable");
        host.add_record("game-1");
        let records = host.records();
        {
            let _closed = ModeGuard::set(&records, 0o000);
            let err = host.delete("game-2").unwrap_err().to_string();
            assert!(err.contains("cannot read them"), "{err}");
            assert_safe_advice(&err);
        }

        fs::remove_file(records.join("game-1.json")).unwrap();
        let _closed = ModeGuard::set(&records, 0o000);
        let err = host.delete("game-2").unwrap_err().to_string();
        assert!(err.contains("cannot read them"), "{err}");
    }

    #[test]
    fn online_daemon_is_authoritative_and_recovery_unblocks() {
        let host = Host::new("recover");
        host.add_record("game-1");
        host.guest_cgroup("game-1", true);
        assert!(host.delete("game-1").is_err());

        // Started again, the daemon checks the earlier run itself; its answer decides.
        let server = serve_once(&host.sock, Some(STOPPED_GAME_1));
        host.delete("game-1").unwrap();
        server.join().unwrap();
        let _ = fs::remove_file(&host.sock);

        // Once the earlier guest is gone and its record dropped, offline work resumes.
        fs::remove_file(host.records().join("game-1.json")).unwrap();
        host.guest_cgroup("game-1", false);
        host.delete("game-1").unwrap();
    }

    #[test]
    fn unknown_daemon_blocks_templates() {
        let unknown = DaemonView::Unknown("permission denied".into());
        let found = Leftovers {
            found: vec!["instance `x` still has an ownership record".into()],
            uncertain: Vec::new(),
        };
        let err = evaluate(&unknown, Some(""), &found, &[], &[], "delete template `t`")
            .unwrap_err()
            .to_string();
        assert!(err.contains("permission denied"), "{err}");
        assert_safe_advice(&err);
        // An online daemon is authoritative; host traces are its business.
        evaluate(
            &DaemonView::Online(Vec::new()),
            Some(""),
            &found,
            &ids(&["x"]),
            &[],
            "delete",
        )
        .unwrap();
    }

    #[test]
    fn foreign_daemon_socket_is_denied_and_blocks() {
        if is_root() {
            eprintln!("skipped: root may connect to any socket");
            return;
        }
        // A socket this account may not use, like one owned by another desktop user.
        let host = Host::new("denied");
        let _listener = UnixListener::bind(&host.sock).unwrap();
        let _closed = ModeGuard::set(&host.sock, 0o000);
        let view = query_daemon(&host.sock, Duration::from_secs(1));
        assert!(
            matches!(&view, DaemonView::Unknown(r) if r.contains("permission denied")),
            "{view:?}"
        );
        let err = host.delete("game-1").unwrap_err().to_string();
        assert!(err.contains("another account"), "{err}");
        assert_safe_advice(&err);
    }

    #[test]
    fn own_daemon_socket_is_allowed() {
        let host = Host::new("allowed");
        let server = serve_once(&host.sock, Some(STOPPED_GAME_1));
        host.delete("game-1").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn edit_guard_checks_only_storage_changes() {
        let host = Host::new("edit");
        host.add_record("game-1");
        let before = InstanceConfig::new("game-1", "img", 1, DevicePreset::Pixel8Pro);
        let edit = |after: &InstanceConfig| {
            guard_instance_edit_with(&host.roots, &host.paths, &host.sock, &before, after)
        };

        // Settings for the next start never touch stored data.
        let mut settings = before.clone();
        settings.name = "Main account".into();
        settings.display.dpi += 40;
        edit(&settings).unwrap();

        let changes: [fn(&mut InstanceConfig); 3] = [
            |c| c.image_name = "other".into(),
            |c| c.data_template = Some("base".into()),
            |c| c.enable_arm_translation = !c.enable_arm_translation,
        ];
        for change in changes {
            let mut after = before.clone();
            change(&mut after);
            let err = edit(&after).unwrap_err().to_string();
            assert!(err.contains("image or template"), "{err}");
            assert_safe_advice(&err);
        }

        let mut renamed = before.clone();
        renamed.id = "game-9".into();
        assert!(edit(&renamed).unwrap_err().to_string().contains("ID"));

        // Without leftovers the storage change is allowed offline.
        fs::remove_file(host.records().join("game-1.json")).unwrap();
        let mut after = before.clone();
        after.image_name = "other".into();
        edit(&after).unwrap();
    }
}
