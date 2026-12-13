use anyhow::{Context, Result, bail};
use ferrodroid_core::ResourceLimits;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

pub mod coverage;

use coverage::LimitFiles;

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const FERRO_SLICE: &str = "ferrodroid";

/// How long `remove` keeps killing and retrying while the kernel still reports the cgroup busy.
const REMOVE_RETRY_WINDOW: Duration = Duration::from_secs(3);
const REMOVE_RETRY_STEP: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct InstanceCgroup {
    pub path: PathBuf,
}

impl InstanceCgroup {
    pub fn for_instance(instance_id: &str) -> Self {
        Self::under_root(Path::new(CGROUP_ROOT), instance_id)
    }

    /// Same layout as `for_instance`, rooted somewhere else (used by tests with plain directories).
    pub fn under_root(cgroup_root: &Path, instance_id: &str) -> Self {
        Self {
            path: cgroup_root.join(FERRO_SLICE).join(instance_id),
        }
    }

    /// The instance cgroup as `/proc/<pid>/cgroup` shows it, e.g. `/ferrodroid/<id>`.
    pub fn proc_path(instance_id: &str) -> String {
        format!("/{FERRO_SLICE}/{instance_id}")
    }

    fn slice_dir(&self) -> &Path {
        self.path.parent().unwrap_or(&self.path)
    }

    /// Path of the `cgroup.procs` interface file. Writing `0` to it moves the writer itself.
    pub fn procs_path(&self) -> PathBuf {
        self.path.join("cgroup.procs")
    }

    /// Creates `/sys/fs/cgroup/ferrodroid/<instance_id>`, enables the cpu, memory and pids
    /// controllers on the parent slice and applies the instance's limits. Fails unless the
    /// task budget and the configured `memory.max` read back as written: a guest never boots
    /// without them.
    pub fn create_and_configure(&self, limits: &ResourceLimits) -> Result<()> {
        let slice_dir = self.slice_dir().to_path_buf();
        fs::create_dir_all(&slice_dir)
            .with_context(|| format!("failed to create cgroup slice {}", slice_dir.display()))?;

        // One controller per write, so a missing cpu controller cannot keep pids or memory
        // from being enabled. Already active controllers accept the write again.
        let subtree_ctl = slice_dir.join("cgroup.subtree_control");
        for controller in ["+cpu", "+memory", "+pids"] {
            if let Err(err) = fs::write(&subtree_ctl, controller) {
                debug!(%err, controller, "could not enable controller on the ferrodroid slice");
            }
        }

        fs::create_dir_all(&self.path)
            .with_context(|| format!("failed to create instance cgroup {}", self.path.display()))?;

        self.apply_limits(limits)?;
        let violations = coverage::containment_violations(limits, &self.read_limit_files());
        if !violations.is_empty() {
            bail!(
                "refusing to boot without resource containment in {}: {}. Check that the memory and pids controllers are enabled in {}",
                self.path.display(),
                violations.join("; "),
                subtree_ctl.display()
            );
        }
        Ok(())
    }

    /// Writes every limit explicitly (`max` when unlimited, so a reused cgroup keeps no stale
    /// value), then reads them back. Failures are logged and show up in status as mismatches;
    /// they do not stop the guest from starting.
    pub fn apply_limits(&self, limits: &ResourceLimits) -> Result<()> {
        let wanted = LimitFiles::expected(limits);
        for (file, value) in [
            ("pids.max", &wanted.pids_max),
            ("memory.high", &wanted.memory_high),
            ("memory.max", &wanted.memory_max),
            ("cpu.max", &wanted.cpu_max),
        ] {
            let Some(value) = value else { continue };
            if let Err(err) = fs::write(self.path.join(file), value) {
                warn!(%err, cgroup = %self.path.display(), "failed to set {file}");
            }
        }
        for mismatch in coverage::check_limits(limits, &self.read_limit_files()).mismatches {
            warn!(cgroup = %self.path.display(), "resource limit readback: {mismatch}");
        }
        Ok(())
    }

    /// Current `cpu.max`, `memory.high`, `memory.max` and `pids.max` contents.
    pub fn read_limit_files(&self) -> LimitFiles {
        let read = |file: &str| fs::read_to_string(self.path.join(file)).ok();
        LimitFiles {
            cpu_max: read("cpu.max"),
            memory_high: read("memory.high"),
            memory_max: read("memory.max"),
            pids_max: read("pids.max"),
            pids_current: read("pids.current"),
        }
    }

    /// Instant 0% CPU suspend via cgroup v2 freezer. The kernel completes the transition
    /// asynchronously; `is_frozen` reports the confirmed state.
    pub fn set_frozen(&self, frozen: bool) -> Result<()> {
        let value = if frozen { "1" } else { "0" };
        fs::write(self.path.join("cgroup.freeze"), value)
            .with_context(|| format!("failed to write cgroup.freeze={value}"))
    }

    /// Confirmed freezer state from `cgroup.events` (`frozen 1`), falling back to the requested
    /// state in `cgroup.freeze` on kernels without the field.
    pub fn is_frozen(&self) -> bool {
        if let Ok(events) = fs::read_to_string(self.path.join("cgroup.events"))
            && let Some(frozen) = parse_cgroup_events(&events).frozen
        {
            return frozen;
        }
        self.freeze_requested().unwrap_or(false)
    }

    pub fn freeze_requested(&self) -> Option<bool> {
        match fs::read_to_string(self.path.join("cgroup.freeze"))
            .ok()?
            .trim()
        {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        }
    }

    /// `Some(true)` when processes live in this cgroup or below, `None` if the cgroup is missing.
    pub fn is_populated(&self) -> Option<bool> {
        let events = fs::read_to_string(self.path.join("cgroup.events")).ok()?;
        parse_cgroup_events(&events).populated
    }

    pub fn read_memory_current_bytes(&self) -> Option<u64> {
        fs::read_to_string(self.path.join("memory.current"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
    }

    pub fn read_cpu_usage_usec(&self) -> u64 {
        let Ok(content) = fs::read_to_string(self.path.join("cpu.stat")) else {
            return 0;
        };
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("usage_usec ")
                && let Ok(v) = rest.trim().parse::<u64>()
            {
                return v;
            }
        }
        0
    }

    /// Kill every process inside the cgroup (and its descendants) via `cgroup.kill`
    /// (Linux 5.14+). Older kernels fall back to SIGKILL for each listed PID.
    /// A missing cgroup counts as success because nothing is left to kill.
    pub fn kill_all(&self) -> Result<()> {
        if !self.path.exists() {
            return Ok(());
        }
        match fs::write(self.path.join("cgroup.kill"), "1") {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound && self.path.exists() => {
                debug!("cgroup.kill unavailable, signalling listed processes individually");
                for pid in self.collect_pids() {
                    if let Ok(raw) = i32::try_from(pid) {
                        let _ = kill(Pid::from_raw(raw), Signal::SIGKILL);
                    }
                }
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err)
                .with_context(|| format!("failed to write cgroup.kill in {}", self.path.display())),
        }
    }

    /// Every PID in the instance cgroup and its children, or `None` when the cgroup cannot be
    /// listed completely. Child cgroups removed during the walk are skipped.
    pub fn list_pids(&self) -> Option<Vec<u32>> {
        let mut pids = Vec::new();
        let mut stack = vec![self.path.clone()];
        while let Some(dir) = stack.pop() {
            let is_root = dir == self.path;
            match fs::read_to_string(dir.join("cgroup.procs")) {
                Ok(procs) => {
                    for line in procs.lines() {
                        pids.push(line.trim().parse::<u32>().ok()?);
                    }
                }
                Err(err) if !is_root && err.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            }
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) if !is_root && err.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            for entry in entries {
                let entry = entry.ok()?;
                if entry.file_type().ok()?.is_dir() {
                    stack.push(entry.path());
                }
            }
        }
        Some(pids)
    }

    fn collect_pids(&self) -> Vec<u32> {
        let mut pids = Vec::new();
        let mut stack = vec![self.path.clone()];
        while let Some(dir) = stack.pop() {
            if let Ok(procs) = fs::read_to_string(dir.join("cgroup.procs")) {
                pids.extend(procs.lines().filter_map(|l| l.trim().parse::<u32>().ok()));
            }
            if let Ok(entries) = fs::read_dir(&dir) {
                stack.extend(
                    entries
                        .flatten()
                        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                        .map(|e| e.path()),
                );
            }
        }
        pids
    }

    /// Removes the instance cgroup including nested child cgroups (deepest first).
    /// A cgroup that is already gone counts as removed. While the kernel reports it busy,
    /// remaining processes are killed and removal is retried for a bounded time.
    pub fn remove(&self) -> Result<()> {
        let deadline = Instant::now() + REMOVE_RETRY_WINDOW;
        loop {
            match remove_cgroup_tree(&self.path) {
                Ok(()) => return Ok(()),
                Err(err)
                    if err.raw_os_error() == Some(libc::EBUSY) && Instant::now() < deadline =>
                {
                    let _ = self.kill_all();
                    std::thread::sleep(REMOVE_RETRY_STEP);
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("failed to remove cgroup {}", self.path.display())
                    });
                }
            }
        }
    }
}

/// Only directories are removed: cgroupfs interface files vanish with their directory and
/// `rmdir` never deletes regular content, so a misdirected path cannot lose data.
fn remove_cgroup_tree(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries.flatten() {
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            remove_cgroup_tree(&entry.path())?;
        }
    }
    match fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CgroupEvents {
    pub populated: Option<bool>,
    pub frozen: Option<bool>,
}

pub fn parse_cgroup_events(text: &str) -> CgroupEvents {
    let mut events = CgroupEvents::default();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(value)) = (parts.next(), parts.next()) else {
            continue;
        };
        let flag = match value {
            "0" => false,
            "1" => true,
            _ => continue,
        };
        match key {
            "populated" => events.populated = Some(flag),
            "frozen" => events.frozen = Some(flag),
            _ => {}
        }
    }
    events
}

/// True while any process under `proc_root` still belongs to the PID namespace `ns`.
pub fn namespace_has_processes(proc_root: &Path, ns: &Path) -> bool {
    let Ok(entries) = fs::read_dir(proc_root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let is_pid = name
            .to_str()
            .map(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .unwrap_or(false);
        is_pid
            && fs::read_link(entry.path().join("ns/pid"))
                .map(|link| link == ns)
                .unwrap_or(false)
    })
}

pub fn parse_pss_kb(smaps_rollup: &str) -> Option<u64> {
    smaps_rollup.lines().find_map(|line| {
        line.strip_prefix("Pss:")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
    })
}

/// Rejects a cgroup that still has processes from an earlier daemon run, so a new start
/// never unmounts or reuses resources of a container that is still alive.
pub fn ensure_not_orphaned(cgroup: &InstanceCgroup) -> Result<()> {
    if cgroup.is_populated() == Some(true) {
        bail!(
            "cgroup {} still contains processes from an earlier run; stop them before starting this instance again",
            cgroup.path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ferrodroid-cgroups-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_proc(root: &Path, pid: &str, ns: &str) {
        let dir = root.join(pid);
        fs::create_dir_all(dir.join("ns")).unwrap();
        symlink(ns, dir.join("ns/pid")).unwrap();
    }

    #[test]
    fn parses_pss_line_only() {
        let text = "Rss: 900 kB\nPss_Anon: 7 kB\nPss:   1234 kB\nPss_File: 3 kB\n";
        assert_eq!(parse_pss_kb(text), Some(1234));
        assert_eq!(parse_pss_kb("Rss: 1 kB\n"), None);
    }

    #[test]
    fn finds_live_namespaces() {
        let root = temp_dir("ns");
        fake_proc(&root, "100", "pid:[1]");
        fs::create_dir_all(root.join("self")).unwrap();
        assert!(namespace_has_processes(&root, Path::new("pid:[1]")));
        assert!(!namespace_has_processes(&root, Path::new("pid:[9]")));
        assert!(!namespace_has_processes(
            &root.join("missing"),
            Path::new("pid:[1]")
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn applies_limits_explicitly_and_reads_them_back() {
        let root = temp_dir("limits");
        let cg = InstanceCgroup::under_root(&root, "inst-l");
        let limits = ResourceLimits::default();
        cg.create_and_configure(&limits).unwrap();
        assert_eq!(
            fs::read_to_string(cg.path.join("cpu.max")).unwrap(),
            "200000 100000"
        );
        assert_eq!(
            fs::read_to_string(cg.path.join("pids.max")).unwrap(),
            "8192"
        );
        let readback = coverage::check_limits(&limits, &cg.read_limit_files());
        assert!(readback.mismatches.is_empty(), "{:?}", readback.mismatches);

        // A later unlimited start must not keep the earlier values.
        let unlimited = ResourceLimits {
            memory_high_mb: 0,
            memory_max_mb: 0,
            cpu_quota_percent: 0,
            low_ram_mode: false,
        };
        cg.apply_limits(&unlimited).unwrap();
        assert_eq!(
            fs::read_to_string(cg.path.join("memory.max")).unwrap(),
            "max"
        );
        assert!(
            coverage::check_limits(&unlimited, &cg.read_limit_files())
                .mismatches
                .is_empty()
        );

        // A write the kernel refuses shows up as a readback mismatch, not as success.
        if !nix::unistd::geteuid().is_root() {
            use std::os::unix::fs::PermissionsExt;
            let cpu_max = cg.path.join("cpu.max");
            fs::set_permissions(&cpu_max, fs::Permissions::from_mode(0o444)).unwrap();
            cg.apply_limits(&limits).unwrap();
            let readback = coverage::check_limits(&limits, &cg.read_limit_files());
            assert_eq!(readback.cpu_quota_percent, None);
            assert_eq!(readback.mismatches.len(), 1, "{:?}", readback.mismatches);
            assert!(readback.mismatches[0].starts_with("cpu.max allows unlimited"));
            fs::set_permissions(&cpu_max, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_to_configure_a_guest_without_task_or_memory_limits() {
        if nix::unistd::geteuid().is_root() {
            return; // Root ignores the read-only mode that simulates a refused write.
        }
        use std::os::unix::fs::PermissionsExt;
        let root = temp_dir("contain");
        let limits = ResourceLimits::default();
        for (file, stale) in [("pids.max", "max\n"), ("memory.max", "max\n")] {
            let cg = InstanceCgroup::under_root(&root, "inst-c");
            let _ = fs::remove_dir_all(&cg.path);
            fs::create_dir_all(&cg.path).unwrap();
            let path = cg.path.join(file);
            fs::write(&path, stale).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
            let err = format!("{:#}", cg.create_and_configure(&limits).unwrap_err());
            assert!(err.contains("refusing to boot"), "{err}");
            assert!(err.contains(&format!("{file} must be")), "{err}");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        // A missing interface file (controller not enabled) is refused as well.
        let cg = InstanceCgroup::under_root(&root, "inst-d");
        fs::create_dir_all(cg.path.join("pids.max")).unwrap();
        let err = format!("{:#}", cg.create_and_configure(&limits).unwrap_err());
        assert!(
            err.contains("pids.max must be 8192, but it could not be read"),
            "{err}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lists_cgroup_pids_including_children() {
        let root = temp_dir("pids");
        let cg = InstanceCgroup::under_root(&root, "inst-p");
        assert_eq!(cg.list_pids(), None, "missing cgroup cannot be listed");
        fs::create_dir_all(cg.path.join("uid_0/pid_1")).unwrap();
        fs::write(cg.path.join("cgroup.procs"), "10\n11\n").unwrap();
        fs::write(cg.path.join("uid_0/cgroup.procs"), "").unwrap();
        fs::write(cg.path.join("uid_0/pid_1/cgroup.procs"), "12\n").unwrap();
        let mut pids = cg.list_pids().unwrap();
        pids.sort_unstable();
        assert_eq!(pids, vec![10, 11, 12]);
        fs::write(cg.path.join("uid_0/cgroup.procs"), "junk\n").unwrap();
        assert_eq!(cg.list_pids(), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unreadable_freeze_request_is_distinct_from_thawed() {
        let root = temp_dir("freezer-request");
        let cg = InstanceCgroup::under_root(&root, "guest");
        fs::create_dir_all(&cg.path).unwrap();
        assert_eq!(cg.freeze_requested(), None);
        fs::write(cg.path.join("cgroup.freeze"), "invalid").unwrap();
        assert_eq!(cg.freeze_requested(), None);
        for requested in [true, false] {
            cg.set_frozen(requested).unwrap();
            assert_eq!(cg.freeze_requested(), Some(requested));
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn parses_cgroup_events() {
        let ev = parse_cgroup_events("populated 1\nfrozen 0\n");
        assert_eq!(
            ev,
            CgroupEvents {
                populated: Some(true),
                frozen: Some(false)
            }
        );
        assert_eq!(parse_cgroup_events("garbage\n"), CgroupEvents::default());
    }

    #[test]
    fn removes_nested_cgroup_dirs_and_is_idempotent() {
        let root = temp_dir("remove");
        let cg = InstanceCgroup::under_root(&root, "inst-a");
        fs::create_dir_all(cg.path.join("child/grandchild")).unwrap();
        cg.remove().unwrap();
        assert!(!cg.path.exists());
        assert!(root.join(FERRO_SLICE).exists());
        cg.remove().unwrap();
        cg.kill_all().unwrap();
        assert_eq!(cg.is_populated(), None);
        ensure_not_orphaned(&cg).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn populated_cgroup_counts_as_orphan() {
        let root = temp_dir("orphan");
        let cg = InstanceCgroup::under_root(&root, "inst-b");
        fs::create_dir_all(&cg.path).unwrap();
        fs::write(cg.path.join("cgroup.events"), "populated 1\nfrozen 1\n").unwrap();
        assert!(ensure_not_orphaned(&cg).is_err());
        assert!(cg.is_frozen());
        fs::write(cg.path.join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
        ensure_not_orphaned(&cg).unwrap();
        assert!(!cg.is_frozen());
        let _ = fs::remove_dir_all(&root);
    }
}
