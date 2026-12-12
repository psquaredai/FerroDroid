//! Guest ownership across daemon restarts.
//!
//! Every instance this daemon reserves gets an ownership record in
//! `<runtime_dir>/lifecycle/<id>.json` until its resources are confirmed released. A daemon
//! started later finds the records an earlier run left behind. It never adopts or kills the
//! guest they describe: while the guest's processes or mounts remain, operations that could
//! conflict with them are refused with a recovery procedure. Once nothing of the guest is
//! left, the stale record is dropped and the instance can be started again.

use anyhow::{Context, Result};
use ferrodroid_core::InstanceConfig;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cgroups::InstanceCgroup;
use crate::container::ProcIdentity;

const RECORD_DIR: &str = "lifecycle";
const RECORD_SUFFIX: &str = ".json";
const RECORD_VERSION: u32 = 1;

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
}

/// Ownership records below the runtime directory (a tmpfs, so a reboot clears them).
#[derive(Debug, Clone)]
pub(crate) struct RecordStore {
    dir: PathBuf,
}

impl RecordStore {
    pub fn new(runtime_dir: &Path) -> Self {
        Self {
            dir: runtime_dir.join(RECORD_DIR),
        }
    }

    pub fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}{RECORD_SUFFIX}"))
    }

    /// Replaces the record atomically, readable by root only.
    pub fn write(&self, record: &OwnershipRecord) -> Result<()> {
        let id = &record.config.id;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .with_context(|| format!("failed to create {}", self.dir.display()))?;
        let payload = serde_json::to_vec_pretty(record).context("failed to encode record")?;
        let temp = self.dir.join(format!(".{id}{RECORD_SUFFIX}.tmp"));
        let path = self.path(id);
        let written = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)
            .and_then(|mut file| file.write_all(&payload))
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

    /// `Ok(None)` without a record; `Err` with a reason when the record cannot be used.
    pub fn load(&self, id: &str) -> Result<Option<OwnershipRecord>, String> {
        let path = self.path(id);
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
        };
        let record: OwnershipRecord = serde_json::from_slice(&raw)
            .map_err(|err| format!("cannot parse {}: {err}", path.display()))?;
        if record.version != RECORD_VERSION || record.config.id != id {
            return Err(format!(
                "{} has an unexpected version or instance id",
                path.display()
            ));
        }
        Ok(Some(record))
    }

    /// Instance IDs that have a record, sorted. Temporary files are skipped.
    pub fn ids(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut ids: Vec<String> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| !name.starts_with('.'))
            .filter_map(|name| name.strip_suffix(RECORD_SUFFIX).map(str::to_string))
            .filter(|id| ferrodroid_core::validation::validate_instance_id(id).is_ok())
            .collect();
        ids.sort();
        ids
    }
}

/// A cgroup that still holds a guest's processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CgroupEvidence {
    pub path: PathBuf,
    /// `false` when the cgroup exists but its state could not be read.
    pub confirmed: bool,
}

/// What is still present on the host of a guest this daemon does not own. Gathered without
/// changing anything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Evidence {
    /// Android init from the record, still alive with the same start time.
    pub init: Option<u32>,
    pub cgroup: Option<CgroupEvidence>,
    /// Mount points below the instance runtime directory, deepest first.
    pub mounts: Vec<PathBuf>,
    /// Checks that could not be completed. Each counts as possible guest state.
    pub unknown: Vec<String>,
}

impl Evidence {
    pub fn is_empty(&self) -> bool {
        self.init.is_none()
            && self.cgroup.is_none()
            && self.mounts.is_empty()
            && self.unknown.is_empty()
    }

    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(pid) = self.init {
            parts.push(format!("Android init (pid {pid}) is still running"));
        }
        if let Some(cgroup) = &self.cgroup {
            parts.push(if cgroup.confirmed {
                format!("cgroup {} still contains processes", cgroup.path.display())
            } else {
                format!(
                    "cgroup {} exists and its state is unreadable",
                    cgroup.path.display()
                )
            });
        }
        for mount in &self.mounts {
            parts.push(format!("{} is still mounted", mount.display()));
        }
        parts.extend(self.unknown.iter().cloned());
        parts.join("; ")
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

/// Looks for a guest's process, populated cgroup and mounts. Read-only.
pub(crate) fn probe(
    roots: &ProbeRoots,
    instance_id: &str,
    instance_runtime_dir: &Path,
    init: Option<ProcIdentity>,
) -> Evidence {
    let mut evidence = Evidence {
        init: init
            .filter(|process| process.is_alive(&roots.proc_root))
            .map(|process| process.pid),
        ..Evidence::default()
    };

    let cgroup = InstanceCgroup::under_root(&roots.cgroup_root, instance_id);
    if cgroup.path.is_dir() {
        match cgroup.is_populated() {
            Some(false) => {}
            Some(true) => {
                evidence.cgroup = Some(CgroupEvidence {
                    path: cgroup.path,
                    confirmed: true,
                });
            }
            None => {
                evidence.cgroup = Some(CgroupEvidence {
                    path: cgroup.path,
                    confirmed: false,
                });
            }
        }
    }

    match fs::read_to_string(&roots.mountinfo) {
        Ok(table) => evidence.mounts = mounts_below(&table, instance_runtime_dir),
        Err(err) => evidence.unknown.push(format!(
            "mounts below {} cannot be checked ({}: {err})",
            instance_runtime_dir.display(),
            roots.mountinfo.display()
        )),
    }
    evidence
}

/// Mount points at or below `dir` in a `/proc/<pid>/mountinfo` table, deepest first.
pub(crate) fn mounts_below(mountinfo: &str, dir: &Path) -> Vec<PathBuf> {
    let mut mounts: Vec<PathBuf> = mountinfo
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .map(unescape_mount_path)
        .filter(|mount| mount.starts_with(dir))
        .collect();
    mounts.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });
    mounts.dedup();
    mounts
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

/// Guest state for an instance that this daemon run does not own.
#[derive(Debug, Clone)]
pub(crate) struct Leftover {
    pub id: String,
    /// The earlier run's record, when it could be read.
    pub record: Option<OwnershipRecord>,
    pub record_path: PathBuf,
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

    /// The reason plus a safe, manual recovery procedure for clients to show.
    pub fn blocked_message(&self, blocked: &str) -> String {
        let mut details = Vec::new();
        if !self.evidence.is_empty() {
            details.push(self.evidence.describe());
        }
        if let Some(err) = &self.record_error {
            details.push(format!("its ownership record is unusable ({err})"));
        }
        let mut message = format!(
            "{blocked}: instance `{}` still has guest state from an earlier ferrodroidd run that this daemon cannot prove it owns ({}). ferrodroidd does not adopt or kill unknown processes, so it leaves this guest untouched",
            self.id,
            details.join("; ")
        );
        if let Some(record) = &self.record {
            message.push_str(&format!(
                " and keeps its network slot {} (IP {}) reserved",
                record.config.network.slot,
                record.config.network.ip_address()
            ));
        }
        message.push_str(
            ". Safe recovery: save your progress in the guest if it still responds, then reboot the host, or as root",
        );

        let mut steps = Vec::new();
        if let Some(cgroup) = &self.evidence.cgroup {
            steps.push(format!(
                "stop its processes with `echo 1 | sudo tee {}/cgroup.kill`",
                cgroup.path.display()
            ));
        } else if let Some(pid) = self.evidence.init {
            steps.push(format!("stop Android init with `sudo kill -KILL {pid}`"));
        }
        if !self.evidence.mounts.is_empty() {
            let commands: Vec<String> = self
                .evidence
                .mounts
                .iter()
                .map(|mount| format!("`sudo umount {}`", mount.display()))
                .collect();
            steps.push(format!(
                "unmount its file systems, deepest first: {}",
                commands.join(", ")
            ));
        }
        if self.record_error.is_some() || !self.evidence.unknown.is_empty() {
            steps.push(format!(
                "once you have confirmed that nothing of the guest is left, delete `{}`",
                self.record_path.display()
            ));
        }
        for (index, step) in steps.iter().enumerate() {
            message.push_str(&format!(" {}. {step}", index + 1));
            message.push(if index + 1 == steps.len() { '.' } else { ';' });
        }
        if steps.is_empty() {
            message.push_str(" remove what is listed above.");
        }
        message.push_str(
            " Then retry: ferrodroidd drops the stale ownership record by itself once no guest state remains.",
        );
        message
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::tests::TestDir;
    use ferrodroid_core::DevicePreset;

    fn config(id: &str, slot: u16) -> InstanceConfig {
        let mut cfg = InstanceConfig::new(id, "test-image", slot, DevicePreset::default());
        cfg.id = id.to_string();
        cfg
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
            fs::create_dir_all(&roots.proc_root).unwrap();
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
    fn records_round_trip_and_ignore_foreign_files() {
        let dir = TestDir::new("records");
        let store = RecordStore::new(&dir.0);
        assert!(store.ids().is_empty());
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
        fs::write(dir.0.join("lifecycle/.g3.json.tmp"), b"{").unwrap();
        fs::write(dir.0.join("lifecycle/notes.txt"), b"").unwrap();
        fs::write(dir.0.join("lifecycle/..json"), b"").unwrap();
        assert_eq!(store.ids(), ["g1", "g2"]);

        let loaded = store.load("g1").unwrap().unwrap();
        assert_eq!(loaded.daemon, "run-a");
        assert_eq!(loaded.init, Some(init));
        assert_eq!(loaded.config.network.slot, 3);
        let mode = fs::metadata(store.path("g1")).unwrap().permissions();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
            0o600
        );

        store.remove("g1").unwrap();
        store.remove("g1").unwrap();
        assert_eq!(store.load("g1").unwrap().map(|r| r.daemon), None);

        fs::write(store.path("g2"), b"{broken").unwrap();
        assert!(store.load("g2").unwrap_err().contains("cannot parse"));
        // A record renamed to another instance must not be trusted.
        store
            .write(&OwnershipRecord::new("run-a", &config("g4", 5), None))
            .unwrap();
        fs::rename(store.path("g4"), store.path("g5")).unwrap();
        assert!(store.load("g5").unwrap_err().contains("unexpected"));
    }

    #[test]
    fn mount_table_parsing_handles_escapes_and_prefixes() {
        let table = "\
36 25 0:32 / /run/ferrodroid/instances/g1/rootfs rw - overlay overlay rw\n\
37 36 0:33 / /run/ferrodroid/instances/g1/rootfs/vendor rw - ext4 /dev/loop1 ro\n\
38 25 0:34 / /run/ferrodroid/instances/g10/rootfs rw - overlay overlay rw\n\
39 25 0:35 / /run/ferrodroid/instances/g1/data\\040merged rw - overlay overlay rw\n\
40 25 0:36 / /home rw - ext4 /dev/sda2 rw\n";
        let mounts = mounts_below(table, Path::new("/run/ferrodroid/instances/g1"));
        assert_eq!(
            mounts,
            [
                PathBuf::from("/run/ferrodroid/instances/g1/rootfs/vendor"),
                PathBuf::from("/run/ferrodroid/instances/g1/data merged"),
                PathBuf::from("/run/ferrodroid/instances/g1/rootfs"),
            ]
        );
        assert_eq!(unescape_mount_path("a\\134b\\0"), PathBuf::from("a\\b\\0"));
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
                confirmed: true,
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
    fn probe_ignores_empty_cgroups_and_reports_unreadable_state() {
        let host = HostFixture::new("probe-empty");
        let instance_dir = host.run().join("instances/g2");
        host.add_cgroup("g2", Some("populated 0\nfrozen 0\n"));
        let gone = ProcIdentity {
            pid: 5000,
            start_ticks: 1,
        };
        assert!(probe(&host.roots, "g2", &instance_dir, Some(gone)).is_empty());

        host.add_cgroup("g3", None);
        fs::remove_file(&host.roots.mountinfo).unwrap();
        let evidence = probe(&host.roots, "g3", &host.run().join("instances/g3"), None);
        assert_eq!(evidence.cgroup.as_ref().map(|c| c.confirmed), Some(false));
        assert_eq!(evidence.unknown.len(), 1);
        assert!(!evidence.is_empty());
    }

    #[test]
    fn blocked_message_explains_a_safe_recovery() {
        let leftover = Leftover {
            id: "g1".into(),
            record: Some(OwnershipRecord::new("old-run", &config("g1", 3), None)),
            record_path: PathBuf::from("/run/ferrodroid/lifecycle/g1.json"),
            record_error: None,
            evidence: Evidence {
                init: Some(4242),
                cgroup: Some(CgroupEvidence {
                    path: PathBuf::from("/sys/fs/cgroup/ferrodroid/g1"),
                    confirmed: true,
                }),
                mounts: vec![PathBuf::from("/run/ferrodroid/instances/g1/rootfs")],
                unknown: Vec::new(),
            },
        };
        let message = leftover.blocked_message("cannot stop");
        for expected in [
            "cannot stop: instance `g1`",
            "Android init (pid 4242) is still running",
            "does not adopt or kill unknown processes",
            "network slot 3 (IP 10.177.0.5) reserved",
            "reboot the host",
            "echo 1 | sudo tee /sys/fs/cgroup/ferrodroid/g1/cgroup.kill",
            "sudo umount /run/ferrodroid/instances/g1/rootfs",
            "drops the stale ownership record",
        ] {
            assert!(
                message.contains(expected),
                "missing {expected:?} in {message}"
            );
        }
        assert!(!message.contains("delete"), "{message}");

        let unreadable = Leftover {
            id: "g9".into(),
            record: None,
            record_path: PathBuf::from("/run/ferrodroid/lifecycle/g9.json"),
            record_error: Some("cannot parse".into()),
            evidence: Evidence::default(),
        };
        let message = unreadable.blocked_message("cannot start");
        assert!(
            message.contains("ownership record is unusable"),
            "{message}"
        );
        assert!(
            message.contains("delete `/run/ferrodroid/lifecycle/g9.json`"),
            "{message}"
        );
        assert_eq!(unreadable.slot(), None);
    }
}
