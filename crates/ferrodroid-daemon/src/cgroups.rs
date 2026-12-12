use anyhow::{Context, Result, bail};
use ferrodroid_core::ResourceLimits;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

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

    fn slice_dir(&self) -> &Path {
        self.path.parent().unwrap_or(&self.path)
    }

    /// Path of the `cgroup.procs` interface file. Writing `0` to it moves the writer itself.
    pub fn procs_path(&self) -> PathBuf {
        self.path.join("cgroup.procs")
    }

    /// Creates `/sys/fs/cgroup/ferrodroid/<instance_id>`, enables cpu/memory controllers on the
    /// parent slice, and applies the instance's configured resource limits.
    pub fn create_and_configure(&self, limits: &ResourceLimits) -> Result<()> {
        let slice_dir = self.slice_dir().to_path_buf();
        fs::create_dir_all(&slice_dir)
            .with_context(|| format!("failed to create cgroup slice {}", slice_dir.display()))?;

        // Enable controllers in parent slice (best-effort if already enabled or restricted).
        let subtree_ctl = slice_dir.join("cgroup.subtree_control");
        if let Err(err) = fs::write(&subtree_ctl, "+cpu +memory +pids") {
            debug!(%err, "could not write cgroup.subtree_control on slice (may already be active)");
        }

        fs::create_dir_all(&self.path)
            .with_context(|| format!("failed to create instance cgroup {}", self.path.display()))?;

        self.apply_limits(limits)?;
        Ok(())
    }

    pub fn apply_limits(&self, limits: &ResourceLimits) -> Result<()> {
        if limits.memory_high_mb > 0 {
            let bytes = limits.memory_high_mb.saturating_mul(1024 * 1024);
            if let Err(err) = fs::write(self.path.join("memory.high"), bytes.to_string()) {
                warn!(%err, "failed to set memory.high");
            }
        }

        if limits.memory_max_mb > 0 {
            let bytes = limits.memory_max_mb.saturating_mul(1024 * 1024);
            if let Err(err) = fs::write(self.path.join("memory.max"), bytes.to_string()) {
                warn!(%err, "failed to set memory.max");
            }
        }

        if limits.cpu_quota_percent > 0 {
            // Period = 100_000 usec (100ms). 200% = 200_000 usec per 100_000 usec period.
            let period_usec: u64 = 100_000;
            let quota_usec: u64 = (limits.cpu_quota_percent as u64) * 1_000;
            let spec = format!("{quota_usec} {period_usec}");
            if let Err(err) = fs::write(self.path.join("cpu.max"), spec) {
                warn!(%err, "failed to set cpu.max");
            }
        }

        Ok(())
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
        self.freeze_requested()
    }

    pub fn freeze_requested(&self) -> bool {
        fs::read_to_string(self.path.join("cgroup.freeze"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false)
    }

    /// `Some(true)` when processes live in this cgroup or below, `None` if the cgroup is missing.
    pub fn is_populated(&self) -> Option<bool> {
        let events = fs::read_to_string(self.path.join("cgroup.events")).ok()?;
        parse_cgroup_events(&events).populated
    }

    pub fn read_memory_current_bytes(&self) -> u64 {
        fs::read_to_string(self.path.join("memory.current"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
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

/// Aggregated Proportional Set Size of every process found in one PID namespace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NamespacePss {
    pub pss_kb: u64,
    /// Processes whose `smaps_rollup` contributed to `pss_kb`.
    pub sampled: u32,
    /// Processes that matched the namespace but exited (or became unreadable) mid-scan.
    pub vanished: u32,
}

impl NamespacePss {
    /// PSS in bytes when the scan produced a usable value, otherwise `fallback()`
    /// (normally the cgroup's `memory.current`).
    pub fn bytes_or_else(sample: Option<&Self>, fallback: impl FnOnce() -> u64) -> u64 {
        match sample {
            Some(s) if s.pss_kb > 0 => s.pss_kb.saturating_mul(1024),
            _ => fallback(),
        }
    }
}

/// Computes PSS for several container PID namespaces in a single pass over `proc_root`.
///
/// PSS divides shared library / OverlayFS pages fairly across instances and also follows
/// processes that Android `init` migrated into other cgroups. Processes that exit while the
/// scan runs are skipped and counted in `vanished`; a namespace without any readable
/// process is simply absent or zero so callers can fall back to `memory.current`.
pub fn sample_namespace_pss(
    proc_root: &Path,
    namespaces: &[PathBuf],
) -> HashMap<PathBuf, NamespacePss> {
    let mut totals: HashMap<PathBuf, NamespacePss> = HashMap::new();
    if namespaces.is_empty() {
        return totals;
    }
    let wanted: HashSet<&Path> = namespaces.iter().map(PathBuf::as_path).collect();
    let Ok(entries) = fs::read_dir(proc_root) else {
        return totals;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str() else {
            continue;
        };
        if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let pid_dir = entry.path();
        let Ok(ns) = fs::read_link(pid_dir.join("ns/pid")) else {
            continue;
        };
        if !wanted.contains(ns.as_path()) {
            continue;
        }
        let slot = totals.entry(ns).or_default();
        match fs::read_to_string(pid_dir.join("smaps_rollup"))
            .ok()
            .as_deref()
            .and_then(parse_pss_kb)
        {
            Some(kb) => {
                slot.pss_kb = slot.pss_kb.saturating_add(kb);
                slot.sampled += 1;
            }
            None => slot.vanished += 1,
        }
    }
    totals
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

    fn fake_proc(root: &Path, pid: &str, ns: &str, pss_kb: Option<u64>) {
        let dir = root.join(pid);
        fs::create_dir_all(dir.join("ns")).unwrap();
        symlink(ns, dir.join("ns/pid")).unwrap();
        if let Some(kb) = pss_kb {
            fs::write(
                dir.join("smaps_rollup"),
                format!(
                    "00400000-7ffd [rollup]\nRss:  {}\nPss:  {kb} kB\nPss_Anon: 1 kB\n",
                    kb * 2
                ),
            )
            .unwrap();
        }
    }

    #[test]
    fn parses_pss_line_only() {
        let text = "Rss: 900 kB\nPss_Anon: 7 kB\nPss:   1234 kB\nPss_File: 3 kB\n";
        assert_eq!(parse_pss_kb(text), Some(1234));
        assert_eq!(parse_pss_kb("Rss: 1 kB\n"), None);
    }

    #[test]
    fn samples_several_namespaces_in_one_scan_and_tolerates_exits() {
        let root = temp_dir("pss");
        fake_proc(&root, "100", "pid:[1]", Some(1000));
        fake_proc(&root, "101", "pid:[1]", Some(500));
        fake_proc(&root, "102", "pid:[1]", None); // exited between readlink and smaps read
        fake_proc(&root, "200", "pid:[2]", Some(42));
        fake_proc(&root, "300", "pid:[3]", Some(9999)); // not requested
        fs::create_dir_all(root.join("self")).unwrap();

        let a = PathBuf::from("pid:[1]");
        let b = PathBuf::from("pid:[2]");
        let gone = PathBuf::from("pid:[9]");
        let totals = sample_namespace_pss(&root, &[a.clone(), b.clone(), gone.clone()]);

        assert_eq!(
            totals.get(&a),
            Some(&NamespacePss {
                pss_kb: 1500,
                sampled: 2,
                vanished: 1
            })
        );
        assert_eq!(totals.get(&b).map(|s| s.pss_kb), Some(42));
        assert!(!totals.contains_key(&gone));
        assert!(!totals.contains_key(Path::new("pid:[3]")));

        assert_eq!(
            NamespacePss::bytes_or_else(totals.get(&a), || 7),
            1500 * 1024
        );
        assert_eq!(NamespacePss::bytes_or_else(totals.get(&gone), || 7), 7);
        assert!(namespace_has_processes(&root, &a));
        assert!(!namespace_has_processes(&root, &gone));
        assert!(sample_namespace_pss(&root, &[]).is_empty());
        assert!(sample_namespace_pss(&root.join("missing"), &[a]).is_empty());
        let _ = fs::remove_dir_all(&root);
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
