//! Guest ownership across daemon restarts.
//!
//! Every instance this daemon reserves gets an ownership record in
//! `<runtime_dir>/lifecycle/<id>.json` until its resources are confirmed released. A daemon
//! started later finds the records an earlier run left behind. It never adopts or kills the
//! guest they describe: while the guest's processes or mounts may remain, operations that
//! could conflict with them are refused. Only confirmed absence counts: anything that cannot
//! be read is treated as possibly still there. Once nothing of the guest is left, the stale
//! record is dropped and the instance can be started again.

use anyhow::{Context, Result, anyhow};
use ferrodroid_core::{InstanceConfig, validation};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cgroups::{InstanceCgroup, parse_cgroup_events};
use crate::container::{ProcIdentity, parse_proc_stat};

const RECORD_DIR: &str = "lifecycle";
const RECORD_SUFFIX: &str = ".json";
const TEMP_SUFFIX: &str = ".tmp";
const RECORD_VERSION: u32 = 1;
/// Records are a few KiB; anything larger is not ours.
const MAX_RECORD_BYTES: u64 = 64 * 1024;

/// Identifies one daemon run. Records written by any other run are not ours.
pub(crate) fn daemon_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let start_ticks =
        ProcIdentity::capture(Path::new("/proc"), pid).map_or(0, |process| process.start_ticks);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{pid}-{start_ticks}-{nanos}-{sequence}")
}

/// What one daemon run reserved for an instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct OwnershipRecord {
    pub version: u32,
    /// Token of the daemon run that reserved the instance.
    pub daemon: String,
    pub daemon_pid: u32,
    pub config: InstanceConfig,
    /// Android init, once spawned.
    pub init: Option<ProcIdentity>,
}

impl OwnershipRecord {
    pub fn new(daemon: &str, config: &InstanceConfig, init: Option<ProcIdentity>) -> Self {
        Self {
            version: RECORD_VERSION,
            daemon: daemon.to_string(),
            daemon_pid: std::process::id(),
            config: config.clone(),
            init,
        }
    }

    /// Checks a record before anything in it is used. The reasons are short and contain no
    /// paths: they end up in client messages.
    fn validate(&self, id: &str) -> Result<(), String> {
        if self.version != RECORD_VERSION {
            return Err("unsupported record version".into());
        }
        if self.config.id != id || validation::validate_instance_id(id).is_err() {
            return Err("record names another or an invalid instance".into());
        }
        if !validation::SLOT_RANGE.contains(&self.config.network.slot) {
            return Err("record holds an invalid network slot".into());
        }
        if validation::validate_instance_config(&self.config).is_err() {
            return Err("record holds an invalid instance configuration".into());
        }
        if self.init.is_some_and(|init| init.pid == 0) {
            return Err("record holds an invalid process".into());
        }
        Ok(())
    }
}

/// Ownership records below the runtime directory (a tmpfs, so a reboot clears them). The
/// directory and every record belong to the daemon user and are private to it.
#[derive(Debug, Clone)]
pub(crate) struct RecordStore {
    dir: PathBuf,
    owner: u32,
}

impl RecordStore {
    pub fn new(runtime_dir: &Path) -> Self {
        Self {
            dir: runtime_dir.join(RECORD_DIR),
            owner: nix::unistd::geteuid().as_raw(),
        }
    }

    /// An offline desktop client cannot inspect our private directory. Only rmdir
    /// can confirm and remove an empty directory without risking a pending record.
    pub fn remove_empty_dir(&self) -> io::Result<()> {
        if self.check_dir() == Ok(true) {
            match fs::remove_dir(&self.dir) {
                Err(e)
                    if !matches!(
                        e.kind(),
                        io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound
                    ) =>
                {
                    return Err(e);
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}{RECORD_SUFFIX}"))
    }

    /// `Ok(false)` if the directory does not exist. Fails unless it is a real directory owned
    /// by the daemon user and closed to everybody else.
    fn check_dir(&self) -> Result<bool, String> {
        let meta = match fs::symlink_metadata(&self.dir) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(format!("the record directory is unreadable ({err})")),
        };
        if !meta.file_type().is_dir() {
            return Err("the record directory is not a directory".into());
        }
        if meta.uid() != self.owner {
            return Err("the record directory belongs to another user".into());
        }
        if meta.mode() & 0o077 != 0 {
            return Err("the record directory is open to other users".into());
        }
        Ok(true)
    }

    /// Creates the directory with mode 0700, or tightens one the daemon user already owns.
    fn ensure_dir(&self) -> Result<()> {
        match self.check_dir() {
            Ok(true) => return Ok(()),
            Ok(false) => {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&self.dir)
                    .with_context(|| format!("failed to create {}", self.dir.display()))?;
            }
            Err(_) => {}
        }
        let meta = fs::symlink_metadata(&self.dir)
            .with_context(|| format!("failed to inspect {}", self.dir.display()))?;
        if meta.file_type().is_dir() && meta.uid() == self.owner && meta.mode() & 0o077 != 0 {
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("failed to restrict {}", self.dir.display()))?;
        }
        self.check_dir()
            .map(|_| ())
            .map_err(|reason| anyhow!("{reason}: {}", self.dir.display()))
    }

    /// Replaces the record atomically. The temporary file is always new: an existing file
    /// or symbolic link is never opened, followed or truncated.
    pub fn write(&self, record: &OwnershipRecord) -> Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = &record.config.id;
        record
            .validate(id)
            .map_err(|reason| anyhow!("refusing to write an invalid record: {reason}"))?;
        self.ensure_dir()?;
        let payload = serde_json::to_vec_pretty(record).context("failed to encode record")?;
        if payload.len() as u64 > MAX_RECORD_BYTES {
            anyhow::bail!("ownership record exceeds the read limit");
        }
        let temp = self.dir.join(format!(
            ".{id}{RECORD_SUFFIX}.{}.{}{TEMP_SUFFIX}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let path = self.path(id);
        // Only clean up a temporary file we actually created.
        let mut file =
            create_private_file(&temp).context("cannot create temporary ownership record")?;
        let written = file
            .write_all(&payload)
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(&temp, &path));
        if let Err(err) = written {
            let _ = fs::remove_file(&temp);
            return Err(err)
                .with_context(|| format!("failed to write ownership record {}", path.display()));
        }
        Ok(())
    }

    /// Removes the record; a missing record counts as removed.
    pub fn remove(&self, id: &str) -> Result<()> {
        let path = self.path(id);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("failed to remove {}", path.display())),
        }
    }

    /// `Ok(None)` without a record; `Err` with a short reason when a record exists but
    /// cannot be trusted. Symbolic links, foreign or loosely protected files and invalid
    /// contents are all rejected.
    pub fn load(&self, id: &str) -> Result<Option<OwnershipRecord>, String> {
        if validation::validate_instance_id(id).is_err() {
            return Err("invalid instance id".into());
        }
        if !self.check_dir()? {
            return Ok(None);
        }
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(self.path(id))
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                return Err("the record is a symbolic link".into());
            }
            Err(err) => return Err(format!("the record is unreadable ({err})")),
        };
        let meta = file
            .metadata()
            .map_err(|err| format!("the record is unreadable ({err})"))?;
        if !meta.file_type().is_file() {
            return Err("the record is not a regular file".into());
        }
        if meta.uid() != self.owner {
            return Err("the record belongs to another user".into());
        }
        if meta.mode() & 0o077 != 0 {
            return Err("the record is open to other users".into());
        }
        if meta.len() > MAX_RECORD_BYTES {
            return Err("the record is too large".into());
        }
        let mut raw = Vec::new();
        file.take(MAX_RECORD_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(|err| format!("the record is unreadable ({err})"))?;
        let record: OwnershipRecord =
            serde_json::from_slice(&raw).map_err(|_| "the record is malformed".to_string())?;
        record.validate(id)?;
        Ok(Some(record))
    }

    /// Instance IDs that have a record, sorted. A missing directory means no records. An
    /// unreadable directory, an unreadable entry or an entry that is neither a record nor
    /// one of our temporary files is an error: no record may be overlooked.
    pub fn ids(&self) -> Result<Vec<String>, String> {
        if !self.check_dir()? {
            return Ok(Vec::new());
        }
        let entries = fs::read_dir(&self.dir)
            .map_err(|err| format!("the record directory is unreadable ({err})"))?;
        let mut ids = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|err| format!("the record directory is unreadable ({err})"))?;
            let Ok(name) = entry.file_name().into_string() else {
                return Err("the record directory holds an unexpected entry".into());
            };
            if name.starts_with('.') && name.ends_with(TEMP_SUFFIX) {
                // An interrupted write; the record it was meant to replace is still there.
                continue;
            }
            match name.strip_suffix(RECORD_SUFFIX) {
                Some(id) if validation::validate_instance_id(id).is_ok() => {
                    ids.push(id.to_string());
                }
                _ => return Err("the record directory holds an unexpected entry".into()),
            }
        }
        ids.sort();
        Ok(ids)
    }
}

/// Creates a new file with mode 0600. Fails if anything, including a symbolic link, already
/// exists at `path`, so nothing is followed or truncated.
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    // The umask can only narrow the mode; set it exactly.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// A cgroup that may still hold a guest's processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CgroupEvidence {
    pub path: PathBuf,
}

/// What may still be present on the host of a guest this daemon does not own. Gathered
/// without changing anything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Evidence {
    /// Android init from the record, confirmed alive with the same start time.
    pub init: Option<u32>,
    /// The guest's cgroup, confirmed to contain processes.
    pub cgroup: Option<CgroupEvidence>,
    /// Mount points below the instance runtime directory, deepest first.
    pub mounts: Vec<PathBuf>,
    /// Checks that could not confirm absence. Each counts as possible guest state.
    pub unknown: Vec<String>,
}

impl Evidence {
    pub fn is_empty(&self) -> bool {
        self.init.is_none()
            && self.cgroup.is_none()
            && self.mounts.is_empty()
            && self.unknown.is_empty()
    }

    /// Short facts for client messages: no paths, PIDs or commands.
    fn describe(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if self.init.is_some() {
            parts.push("its Android init is still running".to_string());
        }
        if self.cgroup.is_some() {
            parts.push("its cgroup still contains processes".to_string());
        }
        match self.mounts.len() {
            0 => {}
            1 => parts.push("1 of its file systems is still mounted".to_string()),
            n => parts.push(format!("{n} of its file systems are still mounted")),
        }
        parts.extend(self.unknown.iter().cloned());
        parts
    }
}

/// Where host state is read from; replaced by fixture directories in tests.
#[derive(Debug, Clone)]
pub(crate) struct ProbeRoots {
    pub proc_root: PathBuf,
    pub cgroup_root: PathBuf,
    pub mountinfo: PathBuf,
}

impl ProbeRoots {
    pub fn host() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            mountinfo: PathBuf::from("/proc/self/mountinfo"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcState {
    Alive,
    Gone,
    /// The process table could not be read; the process may still exist.
    Unknown,
}

/// Whether exactly this process still runs. A recycled PID or a zombie counts as gone; a
/// missing process only when the process table itself is readable.
pub(crate) fn proc_state(proc_root: &Path, process: ProcIdentity) -> ProcState {
    match fs::read_to_string(proc_root.join(process.pid.to_string()).join("stat")) {
        Ok(stat) => match parse_proc_stat(&stat) {
            None => ProcState::Unknown,
            Some(('Z' | 'X' | 'x', _)) => ProcState::Gone,
            Some((_, start_ticks)) if start_ticks != process.start_ticks => ProcState::Gone,
            Some(_) => ProcState::Alive,
        },
        Err(err)
            if (err.kind() == io::ErrorKind::NotFound
                || err.raw_os_error() == Some(libc::ESRCH))
                && fs::symlink_metadata(proc_root.join("self")).is_ok() =>
        {
            ProcState::Gone
        }
        Err(_) => ProcState::Unknown,
    }
}

/// Looks for a guest's process, populated cgroup and mounts. Read-only. Absence is only
/// accepted when it is confirmed.
pub(crate) fn probe(
    roots: &ProbeRoots,
    instance_id: &str,
    instance_runtime_dir: &Path,
    init: Option<ProcIdentity>,
) -> Evidence {
    let mut evidence = Evidence::default();
    if let Some(init) = init {
        match proc_state(&roots.proc_root, init) {
            ProcState::Alive => evidence.init = Some(init.pid),
            ProcState::Gone => {}
            ProcState::Unknown => evidence
                .unknown
                .push("the state of its Android init cannot be read".into()),
        }
    }

    match cgroup_populated(&roots.cgroup_root, instance_id) {
        Some(false) => {}
        Some(true) => {
            evidence.cgroup = Some(CgroupEvidence {
                path: InstanceCgroup::under_root(&roots.cgroup_root, instance_id).path,
            });
        }
        None => evidence.unknown.push("its cgroup cannot be checked".into()),
    }

    match fs::read_to_string(&roots.mountinfo)
        .ok()
        .and_then(|table| mounts_below(&table, instance_runtime_dir))
    {
        Some(mounts) => evidence.mounts = mounts,
        None => evidence.unknown.push("its mounts cannot be checked".into()),
    }
    evidence
}

/// `Some(false)` only if the cgroup is confirmed missing or empty.
fn cgroup_populated(cgroup_root: &Path, instance_id: &str) -> Option<bool> {
    let cgroup = InstanceCgroup::under_root(cgroup_root, instance_id);
    match fs::symlink_metadata(&cgroup.path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // Missing only counts when the cgroup hierarchy itself is there.
            let root = fs::symlink_metadata(cgroup_root).ok()?;
            root.file_type().is_dir().then_some(false)
        }
        Err(_) => None,
        Ok(meta) if !meta.file_type().is_dir() => None,
        Ok(_) => {
            let events = fs::read_to_string(cgroup.path.join("cgroup.events")).ok()?;
            parse_cgroup_events(&events).populated
        }
    }
}

/// Mount points at or below `dir` in a `/proc/<pid>/mountinfo` table, deepest first.
/// `None` if a line cannot be parsed.
pub(crate) fn mounts_below(mountinfo: &str, dir: &Path) -> Option<Vec<PathBuf>> {
    let mut mounts = Vec::new();
    for line in mountinfo.lines().filter(|line| !line.is_empty()) {
        let mount = unescape_mount_path(line.split(' ').nth(4)?);
        if mount.starts_with(dir) {
            mounts.push(mount);
        }
    }
    mounts.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });
    mounts.dedup();
    Some(mounts)
}

/// Decodes the octal escapes (`\040` for a space) the kernel uses in mountinfo paths.
fn unescape_mount_path(field: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && let Some(digits) = bytes.get(i + 1..i + 4)
            && digits.iter().all(|b| (b'0'..=b'7').contains(b))
        {
            let value = digits
                .iter()
                .fold(0u32, |acc, digit| acc * 8 + u32::from(digit - b'0'));
            if let Ok(byte) = u8::try_from(value) {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// The advice every blocked operation ends with. It changes nothing on the host by itself
/// and never asks to kill processes, force unmounts or delete records.
const SAFE_RECOVERY: &str = "If you can, save your progress and stop your other guests normally. When ready, reboot the computer and try again. If still blocked, keep the instance data as it is and report the problem.";

/// Guest state for an instance that this daemon run does not own.
#[derive(Debug, Clone)]
pub(crate) struct Leftover {
    pub id: String,
    /// The earlier run's record, when it could be read and validated.
    pub record: Option<OwnershipRecord>,
    /// Why an existing record could not be used.
    pub record_error: Option<String>,
    pub evidence: Evidence,
}

impl Leftover {
    /// The network slot the earlier run reserved, if known.
    pub fn slot(&self) -> Option<u16> {
        self.record
            .as_ref()
            .map(|record| record.config.network.slot)
    }

    /// The reason plus brief, safe recovery advice for clients to show.
    pub fn blocked_message(&self, blocked: &str) -> String {
        let mut facts = self.evidence.describe();
        if let Some(err) = &self.record_error {
            facts.push(format!("its ownership record cannot be used: {err}"));
        }
        let mut message = format!(
            "{blocked}: instance `{}` may still be running from an earlier ferrodroidd run, and this daemon cannot prove it owns it ({})",
            self.id,
            facts.join("; ")
        );
        if let Some(record) = &self.record {
            message.push_str(&format!(
                ". Its network slot {} stays reserved",
                record.config.network.slot
            ));
        }
        message.push_str(". ");
        message.push_str(SAFE_RECOVERY);
        message
    }
}

/// The message for an operation refused because the ownership records cannot be checked.
pub(crate) fn scan_blocked_message(blocked: &str, reason: &str) -> String {
    format!(
        "{blocked}: the guest ownership records of earlier ferrodroidd runs cannot be checked ({reason}), so a guest that may still be running cannot be ruled out. {SAFE_RECOVERY}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::tests::TestDir;
    use ferrodroid_core::DevicePreset;
    use std::os::unix::fs::symlink;

    fn config(id: &str, slot: u16) -> InstanceConfig {
        let mut cfg = InstanceConfig::new(id, "test-image", slot, DevicePreset::default());
        cfg.id = id.to_string();
        cfg
    }

    fn is_root() -> bool {
        nix::unistd::geteuid().is_root()
    }

    /// Host fixture: a fake `/proc`, cgroup tree and mount table in a temporary directory.
    struct HostFixture {
        dir: TestDir,
        roots: ProbeRoots,
    }

    impl HostFixture {
        fn new(tag: &str) -> Self {
            let dir = TestDir::new(tag);
            let roots = ProbeRoots {
                proc_root: dir.0.join("proc"),
                cgroup_root: dir.0.join("cgroup"),
                mountinfo: dir.0.join("mountinfo"),
            };
            fs::create_dir_all(roots.proc_root.join("self")).unwrap();
            fs::create_dir_all(&roots.cgroup_root).unwrap();
            fs::write(&roots.mountinfo, "").unwrap();
            Self { dir, roots }
        }

        fn run(&self) -> PathBuf {
            self.dir.0.join("run")
        }

        fn add_process(&self, pid: u32, start_ticks: u64) {
            let dir = self.roots.proc_root.join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("stat"),
                format!(
                    "{pid} (init) S 0 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start_ticks} 0 0"
                ),
            )
            .unwrap();
        }

        fn add_cgroup(&self, id: &str, events: Option<&str>) {
            let dir = self.roots.cgroup_root.join("ferrodroid").join(id);
            fs::create_dir_all(&dir).unwrap();
            if let Some(events) = events {
                fs::write(dir.join("cgroup.events"), events).unwrap();
            }
        }

        fn set_mounts(&self, mount_points: &[&str]) {
            let table: String = mount_points
                .iter()
                .enumerate()
                .map(|(i, point)| {
                    format!(
                        "{} 1 0:{i} / {point} rw,relatime shared:1 - overlay overlay rw\n",
                        40 + i
                    )
                })
                .collect();
            fs::write(&self.roots.mountinfo, table).unwrap();
        }
    }

    #[test]
    fn orderly_shutdown_only_removes_empty_record_directories() {
        let dir = TestDir::new("orderly");
        let store = RecordStore::new(&dir.0);
        store.remove_empty_dir().unwrap();
        fs::create_dir(&store.dir).unwrap();
        fs::set_permissions(&store.dir, fs::Permissions::from_mode(0o700)).unwrap();
        let pending = store.dir.join(".g1.json.1.0.tmp");
        fs::write(&pending, b"{").unwrap();
        store.remove_empty_dir().unwrap();
        assert!(pending.is_file());
        fs::remove_file(pending).unwrap();
        store.remove_empty_dir().unwrap();
        assert!(!store.dir.exists());
    }

    #[test]
    fn records_round_trip_privately() {
        let dir = TestDir::new("records");
        let store = RecordStore::new(&dir.0);
        assert_eq!(store.ids(), Ok(Vec::new()), "missing directory: no records");
        let init = ProcIdentity {
            pid: 42,
            start_ticks: 7,
        };
        store
            .write(&OwnershipRecord::new("run-a", &config("g1", 3), Some(init)))
            .unwrap();
        store
            .write(&OwnershipRecord::new("run-a", &config("g2", 4), None))
            .unwrap();
        // Our own interrupted writes are skipped.
        fs::write(dir.0.join("lifecycle/.g3.json.1.2.tmp"), b"{").unwrap();
        assert_eq!(store.ids().unwrap(), ["g1", "g2"]);

        let loaded = store.load("g1").unwrap().unwrap();
        assert_eq!(loaded.daemon, "run-a");
        assert_eq!(loaded.init, Some(init));
        assert_eq!(loaded.config.network.slot, 3);
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&store.path("g1")), 0o600);
        assert_eq!(mode(&dir.0.join("lifecycle")), 0o700);

        store.remove("g1").unwrap();
        store.remove("g1").unwrap();
        assert!(store.load("g1").unwrap().is_none());
    }

    #[test]
    fn scans_fail_closed_on_unexpected_entries() {
        let dir = TestDir::new("scan");
        let store = RecordStore::new(&dir.0);
        store
            .write(&OwnershipRecord::new("run-a", &config("g1", 3), None))
            .unwrap();
        for name in ["notes.txt", "..json", "bad id.json"] {
            let path = dir.0.join("lifecycle").join(name);
            fs::write(&path, b"").unwrap();
            assert!(
                store.ids().unwrap_err().contains("unexpected entry"),
                "{name}"
            );
            fs::remove_file(&path).unwrap();
        }
        assert_eq!(store.ids().unwrap(), ["g1"]);

        // A lifecycle path that is not a private directory blocks the scan.
        fs::set_permissions(dir.0.join("lifecycle"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(store.ids().unwrap_err().contains("open to other users"));
        assert!(
            store
                .load("g1")
                .unwrap_err()
                .contains("open to other users")
        );
        // Writing tightens a directory the daemon user owns.
        store
            .write(&OwnershipRecord::new("run-a", &config("g1", 3), None))
            .unwrap();
        assert_eq!(store.ids().unwrap(), ["g1"]);

        let file_dir = TestDir::new("scan-file");
        fs::write(file_dir.0.join("lifecycle"), b"").unwrap();
        let store = RecordStore::new(&file_dir.0);
        assert!(store.ids().unwrap_err().contains("not a directory"));

        let link_dir = TestDir::new("scan-link");
        symlink(dir.0.join("lifecycle"), link_dir.0.join("lifecycle")).unwrap();
        let store = RecordStore::new(&link_dir.0);
        assert!(store.ids().unwrap_err().contains("not a directory"));
        assert!(store.load("g1").is_err());

        if !is_root() {
            let locked = TestDir::new("scan-locked");
            let store = RecordStore::new(&locked.0);
            store
                .write(&OwnershipRecord::new("run-a", &config("g1", 3), None))
                .unwrap();
            fs::set_permissions(&locked.0, fs::Permissions::from_mode(0o000)).unwrap();
            let err = store.ids().unwrap_err();
            fs::set_permissions(&locked.0, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(err.contains("unreadable"), "{err}");
        }
    }

    #[test]
    fn untrusted_or_invalid_records_are_rejected() {
        let dir = TestDir::new("untrusted");
        let store = RecordStore::new(&dir.0);
        store
            .write(&OwnershipRecord::new("run-a", &config("g1", 3), None))
            .unwrap();
        let target = dir.0.join("elsewhere.json");
        fs::copy(store.path("g1"), &target).unwrap();

        fs::remove_file(store.path("g1")).unwrap();
        symlink(&target, store.path("g1")).unwrap();
        assert!(store.load("g1").unwrap_err().contains("symbolic link"));

        fs::remove_file(store.path("g1")).unwrap();
        fs::copy(&target, store.path("g1")).unwrap();
        fs::set_permissions(store.path("g1"), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            store
                .load("g1")
                .unwrap_err()
                .contains("open to other users")
        );

        fs::remove_file(store.path("g1")).unwrap();
        fs::create_dir(store.path("g1")).unwrap();
        fs::set_permissions(store.path("g1"), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(store.load("g1").unwrap_err().contains("not a regular file"));
        fs::remove_dir(store.path("g1")).unwrap();

        let write_raw = |id: &str, raw: &[u8]| {
            let path = store.path(id);
            let _ = fs::remove_file(&path);
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .unwrap()
                .write_all(raw)
                .unwrap();
        };
        write_raw("g2", b"{broken");
        assert!(store.load("g2").unwrap_err().contains("malformed"));

        let mut record = OwnershipRecord::new("run-a", &config("g3", 3), None);
        record.config.network.slot = 250;
        write_raw("g3", &serde_json::to_vec(&record).unwrap());
        assert!(
            store
                .load("g3")
                .unwrap_err()
                .contains("invalid network slot")
        );

        // A record renamed to another instance must not be trusted.
        let record = OwnershipRecord::new("run-a", &config("g4", 5), None);
        write_raw("g5", &serde_json::to_vec(&record).unwrap());
        assert!(store.load("g5").unwrap_err().contains("another"));

        assert!(
            store
                .load("../g1")
                .unwrap_err()
                .contains("invalid instance id")
        );
        let mut bad = OwnershipRecord::new("run-a", &config("g6", 6), None);
        bad.config.network.slot = 0;
        assert!(store.write(&bad).is_err());
        assert!(!store.path("g6").exists());
    }

    #[test]
    fn oversized_record_never_replaces_a_readable_one() {
        let dir = TestDir::new("record-size");
        let store = RecordStore::new(&dir.0);
        let mut record = OwnershipRecord::new("first", &config("g1", 1), None);
        store.write(&record).unwrap();
        record.daemon = "a".repeat(MAX_RECORD_BYTES as usize);
        assert!(store.write(&record).is_err());
        assert_eq!(store.load("g1").unwrap().unwrap().daemon, "first");
    }

    #[test]
    fn record_writes_never_follow_or_truncate_existing_files() {
        let dir = TestDir::new("no-follow");
        let store = RecordStore::new(&dir.0);
        store
            .write(&OwnershipRecord::new("run-a", &config("g1", 3), None))
            .unwrap();
        let victim = dir.0.join("victim");
        fs::write(&victim, b"keep me").unwrap();
        // Temporary files are always new: a planted link or file is refused, not followed
        // or truncated.
        let planted = dir.0.join("lifecycle/.planted.tmp");
        symlink(&victim, &planted).unwrap();
        let err = create_private_file(&planted).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        fs::remove_file(&planted).unwrap();
        fs::write(&planted, b"existing").unwrap();
        assert!(create_private_file(&planted).is_err());
        assert_eq!(fs::read(&planted).unwrap(), b"existing");
        fs::remove_file(&planted).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"keep me");

        // A planted record link is replaced, not written through.
        fs::remove_file(store.path("g1")).unwrap();
        symlink(&victim, store.path("g1")).unwrap();
        store
            .write(&OwnershipRecord::new("run-b", &config("g1", 3), None))
            .unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"keep me");
        let meta = fs::symlink_metadata(store.path("g1")).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(store.load("g1").unwrap().unwrap().daemon, "run-b");
        let leftovers: Vec<_> = fs::read_dir(dir.0.join("lifecycle"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "no temporary files left: {leftovers:?}");
    }

    #[test]
    fn mount_table_parsing_handles_escapes_and_prefixes() {
        let table = "\
36 25 0:32 / /run/ferrodroid/instances/g1/rootfs rw - overlay overlay rw\n\
37 36 0:33 / /run/ferrodroid/instances/g1/rootfs/vendor rw - ext4 /dev/loop1 ro\n\
38 25 0:34 / /run/ferrodroid/instances/g10/rootfs rw - overlay overlay rw\n\
39 25 0:35 / /run/ferrodroid/instances/g1/data\\040merged rw - overlay overlay rw\n\
40 25 0:36 / /home rw - ext4 /dev/sda2 rw\n";
        let mounts = mounts_below(table, Path::new("/run/ferrodroid/instances/g1")).unwrap();
        assert_eq!(
            mounts,
            [
                PathBuf::from("/run/ferrodroid/instances/g1/rootfs/vendor"),
                PathBuf::from("/run/ferrodroid/instances/g1/data merged"),
                PathBuf::from("/run/ferrodroid/instances/g1/rootfs"),
            ]
        );
        assert_eq!(unescape_mount_path("a\\134b\\0"), PathBuf::from("a\\b\\0"));
        assert_eq!(mounts_below("36 25 0:32 /\n", Path::new("/run")), None);
    }

    #[test]
    fn probe_finds_live_init_populated_cgroup_and_mounts() {
        let host = HostFixture::new("probe-live");
        let instance_dir = host.run().join("instances/g1");
        host.add_process(4242, 900);
        host.add_cgroup("g1", Some("populated 1\nfrozen 0\n"));
        let rootfs = instance_dir.join("rootfs");
        host.set_mounts(&[rootfs.to_str().unwrap(), "/home"]);

        let init = ProcIdentity {
            pid: 4242,
            start_ticks: 900,
        };
        let evidence = probe(&host.roots, "g1", &instance_dir, Some(init));
        assert_eq!(evidence.init, Some(4242));
        assert_eq!(
            evidence.cgroup,
            Some(CgroupEvidence {
                path: host.roots.cgroup_root.join("ferrodroid/g1"),
            })
        );
        assert_eq!(evidence.mounts, [rootfs]);
        assert!(evidence.unknown.is_empty());

        // A recycled PID with another start time is not the guest.
        let recycled = ProcIdentity {
            pid: 4242,
            start_ticks: 901,
        };
        assert_eq!(
            probe(&host.roots, "g1", &instance_dir, Some(recycled)).init,
            None
        );
    }

    #[test]
    fn probe_confirms_absence_only_when_state_is_readable() {
        let host = HostFixture::new("probe-absent");
        let instance_dir = host.run().join("instances/g2");
        host.add_cgroup("g2", Some("populated 0\nfrozen 0\n"));
        let gone = ProcIdentity {
            pid: 5000,
            start_ticks: 1,
        };
        assert!(probe(&host.roots, "g2", &instance_dir, Some(gone)).is_empty());
        assert!(probe(&host.roots, "absent", &instance_dir, None).is_empty());

        let unknown = |roots: &ProbeRoots, id: &str, init: Option<ProcIdentity>| {
            probe(roots, id, &instance_dir, init).unknown
        };
        // Unparsable or unreadable process state.
        fs::create_dir_all(host.roots.proc_root.join("5001")).unwrap();
        fs::write(host.roots.proc_root.join("5001/stat"), "garbage").unwrap();
        let odd = ProcIdentity {
            pid: 5001,
            start_ticks: 1,
        };
        assert_eq!(proc_state(&host.roots.proc_root, odd), ProcState::Unknown);
        fs::create_dir_all(host.roots.proc_root.join("5002/stat")).unwrap();
        let unreadable = ProcIdentity {
            pid: 5002,
            start_ticks: 1,
        };
        assert_eq!(
            unknown(&host.roots, "g2", Some(unreadable)),
            ["the state of its Android init cannot be read"]
        );
        // Without a readable process table a missing PID proves nothing.
        let no_proc = ProbeRoots {
            proc_root: host.dir.0.join("no-proc"),
            ..host.roots.clone()
        };
        assert_eq!(proc_state(&no_proc.proc_root, gone), ProcState::Unknown);

        // Cgroups: unreadable events, a non-directory and a missing hierarchy.
        host.add_cgroup("g3", None);
        assert_eq!(
            unknown(&host.roots, "g3", None),
            ["its cgroup cannot be checked"]
        );
        host.add_cgroup("g4", Some("frozen 0\n"));
        assert_eq!(
            unknown(&host.roots, "g4", None),
            ["its cgroup cannot be checked"]
        );
        fs::write(host.roots.cgroup_root.join("ferrodroid/g5"), b"").unwrap();
        assert_eq!(
            unknown(&host.roots, "g5", None),
            ["its cgroup cannot be checked"]
        );
        let no_cgroups = ProbeRoots {
            cgroup_root: host.dir.0.join("no-cgroup"),
            ..host.roots.clone()
        };
        assert_eq!(
            unknown(&no_cgroups, "g2", None),
            ["its cgroup cannot be checked"]
        );
        if !is_root() {
            let slice = host.roots.cgroup_root.join("ferrodroid");
            fs::set_permissions(&slice, fs::Permissions::from_mode(0o000)).unwrap();
            let found = unknown(&host.roots, "g2", None);
            fs::set_permissions(&slice, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(found, ["its cgroup cannot be checked"]);
        }

        // Mount table: malformed or unreadable.
        fs::write(&host.roots.mountinfo, "36 25 0:32\n").unwrap();
        assert_eq!(
            unknown(&host.roots, "g2", None),
            ["its mounts cannot be checked"]
        );
        fs::remove_file(&host.roots.mountinfo).unwrap();
        let evidence = probe(&host.roots, "g2", &instance_dir, None);
        assert_eq!(evidence.unknown, ["its mounts cannot be checked"]);
        assert!(!evidence.is_empty());
    }

    #[test]
    fn blocked_messages_give_safe_advice_only() {
        let leftover = Leftover {
            id: "g1".into(),
            record: Some(OwnershipRecord::new("old-run", &config("g1", 3), None)),
            record_error: None,
            evidence: Evidence {
                init: Some(4242),
                cgroup: Some(CgroupEvidence {
                    path: PathBuf::from("/sys/fs/cgroup/ferrodroid/g1"),
                }),
                mounts: vec![
                    PathBuf::from("/run/ferrodroid/instances/g1/rootfs/vendor"),
                    PathBuf::from("/run/ferrodroid/instances/g1/rootfs"),
                ],
                unknown: Vec::new(),
            },
        };
        let unreadable = Leftover {
            id: "g9".into(),
            record: None,
            record_error: Some("the record is malformed".into()),
            evidence: Evidence {
                unknown: vec!["its mounts cannot be checked".into()],
                ..Evidence::default()
            },
        };
        let messages = [
            leftover.blocked_message("cannot stop"),
            unreadable.blocked_message("cannot start"),
            scan_blocked_message(
                "cannot list instances",
                "the record directory is unreadable",
            ),
        ];
        for message in &messages {
            for expected in [
                "save your progress",
                "stop your other guests normally",
                "reboot the computer",
                "keep the instance data as it is",
            ] {
                assert!(
                    message.contains(expected),
                    "missing {expected:?} in {message}"
                );
            }
            for forbidden in [
                "sudo", "kill", "umount", "unmount", "rm ", "delete `", "rmdir", "/run/", "/sys/",
                "4242", "`echo",
            ] {
                assert!(
                    !message.contains(forbidden),
                    "unsafe {forbidden:?} in {message}"
                );
            }
        }
        for expected in [
            "cannot stop: instance `g1` may still be running",
            "its Android init is still running",
            "its cgroup still contains processes",
            "2 of its file systems are still mounted",
            "network slot 3 stays reserved",
        ] {
            assert!(messages[0].contains(expected), "missing {expected:?}");
        }
        assert!(
            messages[1].contains("its ownership record cannot be used: the record is malformed")
        );
        assert!(messages[1].contains("its mounts cannot be checked"));
        assert_eq!(unreadable.slot(), None);
    }
}
