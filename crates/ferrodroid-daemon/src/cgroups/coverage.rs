//! Which guest processes the instance cgroup actually covers.
//!
//! Android `init` moves most processes into `uid_*/pid_*` cgroups of its own, which can lie
//! outside `/ferrodroid/<instance>`. CPU time, `cpu.max`, `memory.max` and the freezer act
//! only on the instance cgroup, so every figure taken from it must say how much of the guest
//! it covers. Guest membership comes from the recorded PID namespace, which follows a process
//! wherever it moves. Everything here only reads `/proc` and cgroupfs.

use super::parse_pss_kb;
use ferrodroid_core::ResourceLimits;
use ferrodroid_core::backend::{LimitReadback, MemorySource, ResourceCoverage};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// `cpu.max` period written for every instance.
pub const CPU_PERIOD_USEC: u64 = 100_000;
/// Provisional per-guest task budget (including threads). Validate on real Android
/// workloads before release. Multiple guests can still exhaust host resources.
pub const GUEST_TASK_LIMIT: u64 = 8192;
const MIB: u64 = 1024 * 1024;
/// Outside cgroups named in status and errors.
const LISTED_OUTSIDE_CGROUPS: usize = 3;

/// A running guest: its PID namespace (`/proc/<pid>/ns/pid` link text) and the cgroup path
/// of its instance cgroup as `/proc/<pid>/cgroup` shows it (for example `/ferrodroid/a`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestTarget {
    pub namespace: PathBuf,
    pub cgroup: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanDepth {
    /// Process state and cgroup only; cheap enough to run before a freeze.
    Membership,
    /// Also PSS from `smaps_rollup` and CPU time from `stat`, for status.
    Full,
}

/// What one scan found in one guest PID namespace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuestSample {
    /// Live guest processes inside the instance cgroup or a child of it.
    pub inside: u32,
    /// Live guest processes in other cgroups.
    pub outside: u32,
    /// Guest processes whose state or cgroup could not be read.
    pub unreadable: u32,
    /// At least one process could not be attributed to a PID namespace.
    pub incomplete_scan: bool,
    /// Processes that exited or became zombies during the scan.
    pub vanished: u32,
    /// Outside cgroup paths with their process counts.
    pub outside_cgroups: BTreeMap<String, u32>,
    /// Processes in the instance cgroup that are not in the guest PID namespace. `None` when
    /// not checked (status) or when the cgroup could not be listed.
    pub foreign_in_cgroup: Option<u32>,
    pub pss_kb: u64,
    pub pss_sampled: u32,
    /// Live processes whose `smaps_rollup` could not be read.
    pub pss_unreadable: u32,
    /// `utime + stime + cutime + cstime` of every guest process read, in microseconds.
    pub cpu_usec: u64,
    pub cpu_sampled: u32,
}

impl GuestSample {
    /// Live guest processes seen, whatever their cgroup.
    pub fn processes(&self) -> u32 {
        self.inside
            .saturating_add(self.outside)
            .saturating_add(self.unreadable)
    }

    /// Every live guest process is known to be inside the instance cgroup.
    pub fn cgroup_complete(&self) -> bool {
        !self.incomplete_scan && self.processes() > 0 && self.outside == 0 && self.unreadable == 0
    }

    /// The most common outside cgroups, for messages.
    pub fn top_outside_cgroups(&self) -> Vec<String> {
        let mut paths: Vec<(&String, &u32)> = self.outside_cgroups.iter().collect();
        paths.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        paths
            .into_iter()
            .take(LISTED_OUTSIDE_CGROUPS)
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Why freezing the instance cgroup would not freeze exactly this guest, or `None` when
    /// it is safe: every guest process is inside and nothing else is.
    pub fn freeze_blocker(&self) -> Option<String> {
        let mut reasons = Vec::new();
        if self.incomplete_scan {
            reasons.push("the process namespace scan was incomplete".into());
        }
        if self.processes() == 0 {
            reasons.push("no live process was found in its PID namespace".to_string());
        }
        if self.outside > 0 {
            reasons.push(format!(
                "{} of {} guest processes run outside the instance cgroup (in {}), so freezing would stop only part of the guest",
                self.outside,
                self.processes(),
                self.outside_list()
            ));
        }
        if self.unreadable > 0 {
            reasons.push(format!(
                "the cgroup of {} guest processes could not be read",
                self.unreadable
            ));
        }
        match self.foreign_in_cgroup {
            Some(0) => {}
            Some(foreign) => reasons.push(format!(
                "{foreign} processes in the instance cgroup do not belong to the guest and would be frozen too"
            )),
            None => {
                reasons.push("the processes in the instance cgroup could not be listed".into())
            }
        }
        (!reasons.is_empty()).then(|| reasons.join("; "))
    }

    fn outside_list(&self) -> String {
        let top = self.top_outside_cgroups();
        let more = self.outside_cgroups.len().saturating_sub(top.len());
        let mut text = top.join(", ");
        if more > 0 {
            text.push_str(&format!(" and {more} more"));
        }
        text
    }
}

/// Samples several guests in a single pass over `proc_root`. A guest without any process
/// found is absent from the result. Processes that exit mid-scan count as `vanished` and are
/// never mistaken for uncovered ones.
pub fn scan_guests(
    proc_root: &Path,
    targets: &[GuestTarget],
    depth: ScanDepth,
    clock_ticks: u64,
) -> HashMap<PathBuf, GuestSample> {
    let mut samples: HashMap<PathBuf, GuestSample> = HashMap::new();
    if targets.is_empty() {
        return samples;
    }
    let wanted: HashMap<&Path, &str> = targets
        .iter()
        .map(|t| (t.namespace.as_path(), t.cgroup.as_str()))
        .collect();
    let Ok(entries) = fs::read_dir(proc_root) else {
        return samples;
    };
    let mut incomplete = false;
    for entry in entries {
        let Ok(entry) = entry else {
            incomplete = true;
            continue;
        };
        let name = entry.file_name();
        let is_pid = name
            .to_str()
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
        if !is_pid {
            continue;
        }
        let pid_dir = entry.path();
        let namespace = match fs::read_link(pid_dir.join("ns/pid")) {
            Ok(ns) => ns,
            Err(err) if is_gone(&err) => continue,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        let Some(&cgroup) = wanted.get(namespace.as_path()) else {
            continue;
        };
        let sample = samples.entry(namespace).or_default();
        sample_process(&pid_dir, cgroup, depth, clock_ticks, sample);
    }
    if incomplete {
        for sample in samples.values_mut() {
            sample.incomplete_scan = true;
        }
    }
    samples
}

fn sample_process(
    pid_dir: &Path,
    cgroup: &str,
    depth: ScanDepth,
    clock_ticks: u64,
    sample: &mut GuestSample,
) {
    let stat = match fs::read_to_string(pid_dir.join("stat")) {
        Ok(stat) => stat,
        Err(err) if is_gone(&err) => {
            sample.vanished += 1;
            return;
        }
        Err(_) => {
            sample.unreadable += 1;
            return;
        }
    };
    let Some((state, ticks)) = parse_stat_cpu(&stat) else {
        sample.unreadable += 1;
        return;
    };
    if depth == ScanDepth::Full {
        // A zombie's time moves to its parent's `cutime` once reaped; count it until then.
        sample.cpu_usec = sample
            .cpu_usec
            .saturating_add(ticks_to_usec(ticks, clock_ticks));
        sample.cpu_sampled += 1;
    }
    if is_exited(state) {
        sample.vanished += 1;
        return;
    }

    match fs::read_to_string(pid_dir.join("cgroup")) {
        Ok(text) => match parse_cgroup_v2_path(&text) {
            Some(path) if in_subtree(path, cgroup) => sample.inside += 1,
            Some(path) => {
                sample.outside += 1;
                *sample.outside_cgroups.entry(path.to_string()).or_default() += 1;
            }
            None => sample.unreadable += 1,
        },
        Err(err) if is_gone(&err) => {
            sample.vanished += 1;
            return;
        }
        Err(_) => sample.unreadable += 1,
    }

    if depth == ScanDepth::Full {
        let pss = fs::read_to_string(pid_dir.join("smaps_rollup"))
            .ok()
            .as_deref()
            .and_then(parse_pss_kb);
        match pss {
            Some(kb) => {
                sample.pss_kb = sample.pss_kb.saturating_add(kb);
                sample.pss_sampled += 1;
            }
            // An exit right after the cgroup read leaves an empty `smaps_rollup`.
            None if still_running(pid_dir) => sample.pss_unreadable += 1,
            None => {}
        }
    }
}

/// Counts PIDs listed in the instance cgroup that are not in the guest PID namespace.
/// PIDs that exited since the listing are ignored; unreadable ones count as foreign.
pub fn count_foreign(proc_root: &Path, namespace: &Path, cgroup_pids: &[u32]) -> u32 {
    let foreign = cgroup_pids
        .iter()
        .filter(
            |pid| match fs::read_link(proc_root.join(pid.to_string()).join("ns/pid")) {
                Ok(link) => link != namespace,
                Err(err) => !is_gone(&err),
            },
        )
        .count();
    u32::try_from(foreign).unwrap_or(u32::MAX)
}

/// The cgroup v2 path (`0::<path>` line) of a `/proc/<pid>/cgroup` file.
pub fn parse_cgroup_v2_path(text: &str) -> Option<&str> {
    text.lines().find_map(|line| {
        let path = line.strip_prefix("0::")?.trim_end();
        let path = path.strip_suffix(" (deleted)").unwrap_or(path);
        path.starts_with('/').then_some(path)
    })
}

/// True when `path` is `root` or lies below it (`/ferrodroid/ab` is not below `/ferrodroid/a`).
pub fn in_subtree(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// `(state, utime + stime + cutime + cstime)` in clock ticks from a `/proc/<pid>/stat` line.
pub fn parse_stat_cpu(stat: &str) -> Option<(char, u64)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // fields[0] is field 3 (state); utime..cstime are fields 14..=17.
    let state = fields.first()?.chars().next()?;
    let mut ticks: u64 = 0;
    for index in 11..=14 {
        let value: i64 = fields.get(index)?.parse().ok()?;
        ticks = ticks.saturating_add(u64::try_from(value).unwrap_or(0));
    }
    Some((state, ticks))
}

fn ticks_to_usec(ticks: u64, clock_ticks: u64) -> u64 {
    ticks.saturating_mul(1_000_000) / clock_ticks.max(1)
}

fn is_exited(state: char) -> bool {
    matches!(state, 'Z' | 'X' | 'x')
}

fn is_gone(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH)
}

fn still_running(pid_dir: &Path) -> bool {
    fs::read_to_string(pid_dir.join("stat"))
        .ok()
        .as_deref()
        .and_then(parse_stat_cpu)
        .is_some_and(|(state, _)| !is_exited(state))
}

// ---------------------------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------------------------

/// Raw limit files of an instance cgroup; `None` where a file could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LimitFiles {
    pub cpu_max: Option<String>,
    pub memory_high: Option<String>,
    pub memory_max: Option<String>,
    pub pids_max: Option<String>,
    pub pids_current: Option<String>,
}

impl LimitFiles {
    /// The files exactly as `InstanceCgroup::apply_limits` writes them.
    pub fn expected(limits: &ResourceLimits) -> Self {
        Self {
            cpu_max: Some(cpu_max_setting(limits.cpu_quota_percent)),
            memory_high: Some(memory_setting(limits.memory_high_mb)),
            memory_max: Some(memory_setting(limits.memory_max_mb)),
            pids_max: Some(GUEST_TASK_LIMIT.to_string()),
            pids_current: None,
        }
    }
}

/// `cpu.max` value for a quota in percent of one core; 0 means unlimited.
pub fn cpu_max_setting(percent: u32) -> String {
    if percent == 0 {
        format!("max {CPU_PERIOD_USEC}")
    } else {
        let quota = u64::from(percent).saturating_mul(CPU_PERIOD_USEC) / 100;
        format!("{quota} {CPU_PERIOD_USEC}")
    }
}

/// `memory.high` / `memory.max` value for a size in MiB; 0 means unlimited.
pub fn memory_setting(mb: u64) -> String {
    if mb == 0 {
        "max".to_string()
    } else {
        mb.saturating_mul(MIB).to_string()
    }
}

/// `Some(None)` for unlimited, `Some(Some(percent))` for a quota, `None` if unparsable.
fn parse_cpu_max(text: &str) -> Option<Option<u32>> {
    let mut parts = text.split_whitespace();
    let quota = parts.next()?;
    let period: u64 = parts
        .next()
        .map_or(Some(CPU_PERIOD_USEC), |p| p.parse().ok())?;
    if quota == "max" {
        return Some(None);
    }
    let quota: u64 = quota.parse().ok()?;
    if period == 0 {
        return None;
    }
    let percent = quota.saturating_mul(100).div_ceil(period);
    Some(Some(u32::try_from(percent).unwrap_or(u32::MAX)))
}

/// `Some(None)` for `max`, `Some(Some(n))` for a number, `None` if unparsable.
fn parse_max_or_number(text: &str) -> Option<Option<u64>> {
    match text.trim() {
        "max" => Some(None),
        value => value.parse().ok().map(Some),
    }
}

fn describe_cpu(percent: Option<u32>) -> String {
    percent.map_or_else(|| "unlimited".to_string(), |p| format!("{p}% of one core"))
}

fn describe_bytes(bytes: Option<u64>) -> String {
    match bytes {
        None => "unlimited".to_string(),
        Some(b) if b % MIB == 0 => format!("{} MiB", b / MIB),
        Some(b) => format!("{b} bytes"),
    }
}

/// Compares limits read back from the instance cgroup with the configuration.
pub fn check_limits(configured: &ResourceLimits, files: &LimitFiles) -> LimitReadback {
    let mut readback = LimitReadback {
        pids_current: files
            .pids_current
            .as_deref()
            .and_then(|v| v.trim().parse().ok()),
        ..LimitReadback::default()
    };

    let expected_cpu = (configured.cpu_quota_percent > 0).then_some(configured.cpu_quota_percent);
    match files.cpu_max.as_deref().and_then(parse_cpu_max) {
        Some(actual) => {
            readback.cpu_quota_percent = actual;
            if actual != expected_cpu {
                readback.mismatches.push(format!(
                    "cpu.max allows {}, but {} is configured",
                    describe_cpu(actual),
                    describe_cpu(expected_cpu)
                ));
            }
        }
        None if expected_cpu.is_some() => readback.mismatches.push(format!(
            "cpu.max could not be read, so the configured CPU limit of {} may not apply",
            describe_cpu(expected_cpu)
        )),
        None => {}
    }

    for (name, file, mb, slot) in [
        (
            "memory.high",
            &files.memory_high,
            configured.memory_high_mb,
            &mut readback.memory_high_mb,
        ),
        (
            "memory.max",
            &files.memory_max,
            configured.memory_max_mb,
            &mut readback.memory_max_mb,
        ),
    ] {
        let expected = (mb > 0).then(|| mb.saturating_mul(MIB));
        match file.as_deref().and_then(parse_max_or_number) {
            Some(actual) => {
                *slot = actual.map(|bytes| bytes / MIB);
                if actual != expected {
                    readback.mismatches.push(format!(
                        "{name} is {}, but {} is configured",
                        describe_bytes(actual),
                        describe_bytes(expected)
                    ));
                }
            }
            None if expected.is_some() => readback.mismatches.push(format!(
                "{name} could not be read, so the configured limit of {} may not apply",
                describe_bytes(expected)
            )),
            None => {}
        }
    }

    match files.pids_max.as_deref().and_then(parse_max_or_number) {
        Some(actual) => {
            readback.pids_max = actual;
            if actual != Some(GUEST_TASK_LIMIT) {
                readback.mismatches.push(format!(
                    "pids.max is {}, but the guest task budget is {GUEST_TASK_LIMIT}",
                    actual.map_or_else(|| "unlimited".to_string(), |n| n.to_string())
                ));
            }
        }
        None => readback.mismatches.push(format!(
            "pids.max could not be read, so the guest task budget of {GUEST_TASK_LIMIT} may not apply"
        )),
    }
    readback
}

/// Limits that must be in place before a guest may boot: the task budget always, and
/// `memory.max` when one is configured. Returns one sentence per violation.
pub fn containment_violations(configured: &ResourceLimits, files: &LimitFiles) -> Vec<String> {
    fn describe(read: Option<Option<u64>>) -> String {
        match read {
            None => "could not be read".to_string(),
            Some(None) => "is unlimited".to_string(),
            Some(Some(n)) => format!("is {n}"),
        }
    }
    let mut violations = Vec::new();
    let pids = files.pids_max.as_deref().and_then(parse_max_or_number);
    if pids != Some(Some(GUEST_TASK_LIMIT)) {
        violations.push(format!(
            "pids.max must be {GUEST_TASK_LIMIT}, but it {}",
            describe(pids)
        ));
    }
    if configured.memory_max_mb > 0 {
        let expected = configured.memory_max_mb.saturating_mul(MIB);
        let memory = files.memory_max.as_deref().and_then(parse_max_or_number);
        if memory != Some(Some(expected)) {
            violations.push(format!(
                "memory.max must be {expected} ({} MiB), but it {}",
                configured.memory_max_mb,
                describe(memory)
            ));
        }
    }
    violations
}

/// Checks the cgroup view a guest is about to boot with: its own process must sit at the root
/// of its cgroup namespace (so every cgroup Android creates stays below the instance cgroup
/// and the host hierarchy is hidden), and that root must carry a finite `pids.max`.
/// `self_cgroup` is `/proc/self/cgroup`, `pids_max` the namespace root's `pids.max`.
pub fn check_guest_cgroup_view(self_cgroup: &str, pids_max: Option<&str>) -> Result<(), String> {
    match parse_cgroup_v2_path(self_cgroup) {
        Some("/") => {}
        Some(path) => {
            return Err(format!(
                "the guest is not at the root of its own cgroup namespace (it sees {path})"
            ));
        }
        None => return Err("the guest's cgroup v2 membership could not be read".to_string()),
    }
    match pids_max.and_then(parse_max_or_number) {
        Some(Some(GUEST_TASK_LIMIT)) => Ok(()),
        Some(Some(n)) if n > 0 => Err(format!(
            "expected the guest task budget of {GUEST_TASK_LIMIT}, found {n}"
        )),
        Some(Some(_)) | Some(None) => {
            Err("the guest's cgroup has no finite task limit (pids.max)".to_string())
        }
        None => Err(
            "the guest's cgroup has no readable pids.max, so it may be the host hierarchy"
                .to_string(),
        ),
    }
}

// ---------------------------------------------------------------------------------------------
// Status report
// ---------------------------------------------------------------------------------------------

/// Guest RAM for status: PSS over the whole PID namespace when the scan produced it,
/// otherwise the instance cgroup's `memory.current` (when there is a cgroup).
pub fn guest_memory(
    sample: Option<&GuestSample>,
    cgroup_bytes: Option<impl FnOnce() -> Option<u64>>,
) -> (u64, MemorySource) {
    match (sample, cgroup_bytes) {
        (Some(s), _) if s.pss_kb > 0 => (s.pss_kb.saturating_mul(1024), MemorySource::GuestPss),
        (_, read) => match read.and_then(|get| get()) {
            Some(bytes) => (bytes, MemorySource::InstanceCgroup),
            None => (0, MemorySource::Unavailable),
        },
    }
}

/// Builds the coverage report of one running guest from its status scan.
pub fn build_coverage(
    sample: Option<&GuestSample>,
    memory_source: MemorySource,
    frozen: bool,
    limits: Option<LimitReadback>,
) -> ResourceCoverage {
    let empty = GuestSample::default();
    let scanned = sample.is_some();
    let s = sample.unwrap_or(&empty);
    let cgroup_complete = s.cgroup_complete();
    let memory_complete = match memory_source {
        MemorySource::GuestPss => !s.incomplete_scan && s.pss_unreadable == 0 && s.unreadable == 0,
        MemorySource::InstanceCgroup => cgroup_complete,
        MemorySource::Unavailable => false,
    };

    let mut warnings = Vec::new();
    if s.incomplete_scan {
        warnings.push(
            "Some process namespaces could not be read. Guest resource use may be higher.".into(),
        );
    }
    if !scanned {
        warnings.push(
            "The guest's processes could not be scanned, so CPU time, limits and the freezer may cover only part of the guest."
                .to_string(),
        );
    }
    if s.outside > 0 {
        warnings.push(format!(
            "{} of {} guest processes run outside the instance cgroup (in {}). Its CPU time, CPU and memory limits and the freezer do not cover them.",
            s.outside,
            s.processes(),
            s.outside_list()
        ));
    }
    if s.unreadable > 0 {
        warnings.push(format!(
            "The cgroup of {} guest processes could not be read, so their coverage is unknown.",
            s.unreadable
        ));
    }
    match memory_source {
        MemorySource::GuestPss if s.pss_unreadable > 0 => warnings.push(format!(
            "RAM misses {} guest processes whose memory could not be read.",
            s.pss_unreadable
        )),
        MemorySource::InstanceCgroup if !cgroup_complete => warnings.push(
            "RAM comes from the instance cgroup and misses guest processes outside it.".to_string(),
        ),
        MemorySource::Unavailable => {
            warnings.push("RAM use of the guest could not be measured.".to_string())
        }
        _ => {}
    }
    let partially_frozen = frozen && !cgroup_complete;
    if partially_frozen {
        let who = if s.outside > 0 {
            format!("{} guest processes outside it keep running", s.outside)
        } else {
            "it may not hold every guest process".to_string()
        };
        warnings.push(format!(
            "The instance cgroup is frozen, but {who}. Thaw the instance to resume the whole guest."
        ));
    }
    if let Some(limits) = &limits {
        if let (Some(used), Some(max)) = (limits.pids_current, limits.pids_max)
            && used >= max - max / 10
        {
            warnings.push(format!("Using {used} of {max} tasks, including threads. Save progress and stop this guest if usage keeps rising."));
        }
        warnings.extend(limits.mismatches.iter().map(|m| format!("Limit: {m}.")));
    }

    ResourceCoverage {
        guest_processes: s.processes(),
        in_instance_cgroup: s.inside,
        outside_instance_cgroup: s.outside,
        unreadable_processes: s.unreadable,
        outside_cgroups: s.top_outside_cgroups(),
        cgroup_complete,
        memory_source,
        memory_complete,
        guest_cpu_usec: (s.cpu_sampled > 0).then_some(s.cpu_usec),
        partially_frozen,
        limits,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ferrodroid-coverage-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Simulated `/proc/<pid>` entry. `None` leaves the file out, as after an exit.
    struct FakePid<'a> {
        pid: &'a str,
        ns: &'a str,
        state: char,
        ticks: u64,
        cgroup: Option<&'a str>,
        pss_kb: Option<u64>,
    }

    impl FakePid<'_> {
        fn write(&self, root: &Path) {
            let dir = root.join(self.pid);
            fs::create_dir_all(dir.join("ns")).unwrap();
            symlink(self.ns, dir.join("ns/pid")).unwrap();
            // utime stime cutime cstime = ticks 0 0 0 (fields 14..=17).
            fs::write(
                dir.join("stat"),
                format!(
                    "{} (app (x) y) {} 1 1 1 0 -1 0 0 0 0 0 {} 0 0 0 20 0 1 0 4242 0 0\n",
                    self.pid, self.state, self.ticks
                ),
            )
            .unwrap();
            if let Some(cgroup) = self.cgroup {
                fs::write(dir.join("cgroup"), cgroup).unwrap();
            }
            if let Some(kb) = self.pss_kb {
                fs::write(
                    dir.join("smaps_rollup"),
                    format!("00400000-7ffd [rollup]\nRss: {} kB\nPss: {kb} kB\n", kb * 2),
                )
                .unwrap();
            }
        }
    }

    fn pid<'a>(pid: &'a str, ns: &'a str, cgroup: &'a str) -> FakePid<'a> {
        FakePid {
            pid,
            ns,
            state: 'S',
            ticks: 10,
            cgroup: Some(cgroup),
            pss_kb: Some(100),
        }
    }

    fn target(ns: &str, id: &str) -> GuestTarget {
        GuestTarget {
            namespace: PathBuf::from(ns),
            cgroup: format!("/ferrodroid/{id}"),
        }
    }

    #[test]
    fn parses_cgroup_paths_and_subtrees() {
        assert_eq!(
            parse_cgroup_v2_path("12:cpu:/x\n0::/ferrodroid/a\n"),
            Some("/ferrodroid/a")
        );
        assert_eq!(
            parse_cgroup_v2_path("0::/uid_0/pid_1 (deleted)\n"),
            Some("/uid_0/pid_1")
        );
        assert_eq!(parse_cgroup_v2_path("4:memory:/legacy\n"), None);
        assert_eq!(parse_cgroup_v2_path("0::\n"), None);
        assert!(in_subtree("/ferrodroid/a", "/ferrodroid/a"));
        assert!(in_subtree("/ferrodroid/a/uid_0/pid_5", "/ferrodroid/a"));
        assert!(!in_subtree("/ferrodroid/ab", "/ferrodroid/a"));
        assert!(!in_subtree("/uid_1000/pid_5", "/ferrodroid/a"));
    }

    #[test]
    fn parses_stat_cpu_times_after_the_command_name() {
        let stat = "7 (a) b) S 1 1 1 0 -1 0 0 0 0 0 5 6 7 8 20 0 1 0 99 0 0\n";
        assert_eq!(parse_stat_cpu(stat), Some(('S', 26)));
        assert_eq!(parse_stat_cpu("7 (a) S 1 2"), None);
        assert_eq!(ticks_to_usec(250, 100), 2_500_000);
        assert_eq!(ticks_to_usec(1, 0), 1_000_000);
    }

    #[test]
    fn one_scan_reports_coverage_for_several_guests() {
        let root = temp_dir("scan");
        let a = "pid:[1]";
        let b = "pid:[2]";
        pid("100", a, "0::/ferrodroid/a\n").write(&root);
        pid("101", a, "0::/ferrodroid/a/uid_0/pid_3\n").write(&root);
        pid("102", a, "0::/uid_10057/pid_12\n").write(&root);
        pid("103", a, "0::/uid_10057/pid_13\n").write(&root);
        pid("104", a, "0::/uid_1000/pid_14\n").write(&root);
        // Prefix of another instance must not count as inside.
        pid("105", a, "0::/ferrodroid/ab\n").write(&root);
        // Cgroup v1 only: unknown.
        pid("106", a, "4:memory:/x\n").write(&root);
        // Exited between readlink and the cgroup read.
        FakePid {
            cgroup: None,
            pss_kb: None,
            ..pid("107", a, "")
        }
        .write(&root);
        // Zombie: counted as vanished, its CPU time still counts.
        FakePid {
            state: 'Z',
            ticks: 5,
            pss_kb: None,
            ..pid("108", a, "0::/uid_0/pid_1\n")
        }
        .write(&root);
        // Alive but smaps unreadable.
        FakePid {
            pss_kb: None,
            ..pid("109", a, "0::/ferrodroid/a\n")
        }
        .write(&root);
        pid("200", b, "0::/ferrodroid/b\n").write(&root);
        // Guest b process in guest a's cgroup is outside for b.
        pid("201", b, "0::/ferrodroid/a\n").write(&root);
        pid("300", "pid:[3]", "0::/ferrodroid/c\n").write(&root);
        fs::create_dir_all(root.join("self")).unwrap();

        let samples = scan_guests(
            &root,
            &[target(a, "a"), target(b, "b"), target("pid:[9]", "gone")],
            ScanDepth::Full,
            100,
        );
        let sa = &samples[Path::new(a)];
        assert_eq!(sa.inside, 3);
        assert_eq!(sa.outside, 4);
        assert_eq!(sa.unreadable, 1);
        assert_eq!(sa.vanished, 2);
        assert_eq!(sa.processes(), 8);
        assert!(!sa.cgroup_complete());
        assert_eq!(sa.outside_cgroups.get("/uid_10057/pid_12"), Some(&1));
        assert_eq!(sa.pss_sampled, 7);
        assert_eq!(sa.pss_unreadable, 1);
        assert_eq!(sa.pss_kb, 700);
        // Nine readable stats at 10 ticks plus the zombie at 5; 100 ticks per second.
        assert_eq!(sa.cpu_sampled, 10);
        assert_eq!(sa.cpu_usec, (9 * 10 + 5) * 10_000);
        let sb = &samples[Path::new(b)];
        assert_eq!((sb.inside, sb.outside), (1, 1));
        assert!(!samples.contains_key(Path::new("pid:[9]")));
        assert!(!samples.contains_key(Path::new("pid:[3]")));

        let membership = scan_guests(&root, &[target(b, "b")], ScanDepth::Membership, 100);
        let mb = &membership[Path::new(b)];
        assert_eq!(
            (mb.inside, mb.outside, mb.pss_kb, mb.cpu_sampled),
            (1, 1, 0, 0)
        );

        assert!(scan_guests(&root, &[], ScanDepth::Full, 100).is_empty());
        assert!(
            scan_guests(
                &root.join("missing"),
                &[target(a, "a")],
                ScanDepth::Full,
                100
            )
            .is_empty()
        );

        assert_eq!(count_foreign(&root, Path::new(b), &[200, 201, 999]), 0);
        assert_eq!(count_foreign(&root, Path::new(b), &[200, 100, 300]), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_namespace_probe_blocks_freeze_and_marks_metrics_partial() {
        let root = temp_dir("bad-ns");
        pid("100", "pid:[1]", "0::/ferrodroid/a\n").write(&root);
        fs::create_dir_all(root.join("101/ns/pid")).unwrap();
        let samples = scan_guests(&root, &[target("pid:[1]", "a")], ScanDepth::Full, 100);
        let sample = &samples[Path::new("pid:[1]")];
        assert!(!sample.cgroup_complete());
        assert!(sample.freeze_blocker().unwrap().contains("incomplete"));
        let report = build_coverage(Some(sample), MemorySource::GuestPss, false, None);
        assert!(!report.memory_complete);
        assert_eq!(
            guest_memory(None, Some(|| None)),
            (0, MemorySource::Unavailable)
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn freeze_is_blocked_unless_exactly_the_guest_is_covered() {
        let mut sample = GuestSample {
            inside: 4,
            foreign_in_cgroup: Some(0),
            ..GuestSample::default()
        };
        assert_eq!(sample.freeze_blocker(), None);

        sample.foreign_in_cgroup = None;
        assert!(
            sample
                .freeze_blocker()
                .unwrap()
                .contains("could not be listed")
        );
        sample.foreign_in_cgroup = Some(2);
        assert!(
            sample
                .freeze_blocker()
                .unwrap()
                .contains("2 processes in the instance cgroup")
        );
        sample.foreign_in_cgroup = Some(0);

        for path in [
            "/uid_1/pid_1",
            "/uid_2/pid_2",
            "/uid_3/pid_3",
            "/uid_4/pid_4",
        ] {
            sample.outside += 1;
            sample.outside_cgroups.insert(path.into(), 1);
        }
        let text = sample.freeze_blocker().unwrap();
        assert!(text.contains("4 of 8 guest processes"), "{text}");
        assert!(
            text.contains("/uid_1/pid_1, /uid_2/pid_2, /uid_3/pid_3 and 1 more"),
            "{text}"
        );

        let unreadable = GuestSample {
            inside: 1,
            unreadable: 1,
            foreign_in_cgroup: Some(0),
            ..GuestSample::default()
        };
        assert!(
            unreadable
                .freeze_blocker()
                .unwrap()
                .contains("could not be read")
        );
        assert!(
            GuestSample::default()
                .freeze_blocker()
                .unwrap()
                .contains("no live process")
        );
    }

    #[test]
    fn limit_settings_round_trip_through_readback() {
        let limits = ResourceLimits::default();
        let readback = check_limits(&limits, &LimitFiles::expected(&limits));
        assert!(readback.mismatches.is_empty(), "{:?}", readback.mismatches);
        assert_eq!(readback.cpu_quota_percent, Some(limits.cpu_quota_percent));
        assert_eq!(readback.memory_high_mb, Some(limits.memory_high_mb));
        assert_eq!(readback.memory_max_mb, Some(limits.memory_max_mb));
        assert_eq!(cpu_max_setting(200), "200000 100000");
        assert_eq!(cpu_max_setting(0), "max 100000");
        assert_eq!(memory_setting(0), "max");

        let unlimited = ResourceLimits {
            memory_high_mb: 0,
            memory_max_mb: 0,
            cpu_quota_percent: 0,
            low_ram_mode: false,
        };
        let readback = check_limits(&unlimited, &LimitFiles::expected(&unlimited));
        assert!(readback.mismatches.is_empty());
        assert_eq!(readback.cpu_quota_percent, None);
        assert_eq!(readback.pids_max, Some(GUEST_TASK_LIMIT));
        // Unreadable files only matter for limits that apply; the task budget always does.
        let missing = check_limits(&unlimited, &LimitFiles::default()).mismatches;
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(missing[0].starts_with("pids.max could not be read"));
    }

    #[test]
    fn limit_mismatches_and_unreadable_files_are_reported() {
        let limits = ResourceLimits::default();
        let files = LimitFiles {
            cpu_max: Some("max 100000\n".into()),
            memory_high: None,
            memory_max: Some(format!("{}\n", 1024 * MIB)),
            pids_max: Some("8192\n".into()),
            pids_current: Some("8000\n".into()),
        };
        let readback = check_limits(&limits, &files);
        assert_eq!(readback.cpu_quota_percent, None);
        assert_eq!(readback.memory_max_mb, Some(1024));
        assert_eq!(
            readback.mismatches,
            vec![
                "cpu.max allows unlimited, but 200% of one core is configured".to_string(),
                "memory.high could not be read, so the configured limit of 2048 MiB may not apply"
                    .to_string(),
                "memory.max is 1024 MiB, but 3072 MiB is configured".to_string(),
            ]
        );
        let odd = check_limits(
            &limits,
            &LimitFiles {
                cpu_max: Some("50000 100000".into()),
                ..LimitFiles::expected(&limits)
            },
        );
        assert_eq!(odd.cpu_quota_percent, Some(50));
        assert_eq!(odd.mismatches.len(), 1);
        assert!(
            check_limits(
                &limits,
                &LimitFiles {
                    cpu_max: Some("garbage".into()),
                    ..LimitFiles::expected(&limits)
                }
            )
            .mismatches[0]
                .contains("could not be read")
        );
    }

    #[test]
    fn boot_requires_a_task_budget_and_the_configured_memory_ceiling() {
        let limits = ResourceLimits::default();
        assert!(containment_violations(&limits, &LimitFiles::expected(&limits)).is_empty());

        let unlimited_tasks = LimitFiles {
            pids_max: Some("max\n".into()),
            ..LimitFiles::expected(&limits)
        };
        assert_eq!(
            containment_violations(&limits, &unlimited_tasks),
            vec!["pids.max must be 8192, but it is unlimited".to_string()]
        );
        let check = check_limits(&limits, &unlimited_tasks);
        assert_eq!(check.pids_max, None);
        assert_eq!(
            check.mismatches,
            vec!["pids.max is unlimited, but the guest task budget is 8192".to_string()]
        );

        let nothing = containment_violations(&limits, &LimitFiles::default());
        assert_eq!(nothing.len(), 2, "{nothing:?}");
        assert!(nothing[0].contains("could not be read"));
        assert!(nothing[1].starts_with("memory.max must be 3221225472 (3072 MiB)"));

        let unlimited_memory = ResourceLimits {
            memory_max_mb: 0,
            ..ResourceLimits::default()
        };
        let files = LimitFiles {
            memory_max: Some("max".into()),
            ..LimitFiles::expected(&limits)
        };
        assert!(containment_violations(&unlimited_memory, &files).is_empty());
        assert_eq!(containment_violations(&limits, &files).len(), 1);
    }

    #[test]
    fn guest_must_see_only_its_own_limited_cgroup() {
        assert_eq!(check_guest_cgroup_view("0::/\n", Some("8192\n")), Ok(()));
        // Without a cgroup namespace the guest would see its host path.
        assert!(
            check_guest_cgroup_view("0::/ferrodroid/a\n", Some("8192"))
                .unwrap_err()
                .contains("/ferrodroid/a")
        );
        assert!(check_guest_cgroup_view("4:pids:/\n", Some("8192")).is_err());
        assert!(
            check_guest_cgroup_view("0::/\n", Some("max"))
                .unwrap_err()
                .contains("finite")
        );
        assert!(check_guest_cgroup_view("0::/\n", Some("0")).is_err());
        assert!(check_guest_cgroup_view("0::/\n", Some("65536")).is_err());
        // The host root cgroup has no pids.max file.
        assert!(
            check_guest_cgroup_view("0::/\n", None)
                .unwrap_err()
                .contains("host")
        );
    }

    #[test]
    fn task_budget_warning_counts_threads() {
        let mut files = LimitFiles::expected(&ResourceLimits::default());
        files.pids_current = Some("8000\n".into());
        let limits = check_limits(&ResourceLimits::default(), &files);
        let report = build_coverage(None, MemorySource::Unavailable, false, Some(limits));
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("8000 of 8192 tasks"))
        );
    }

    #[test]
    fn coverage_report_names_every_gap() {
        let complete = GuestSample {
            inside: 3,
            pss_kb: 10,
            pss_sampled: 3,
            cpu_usec: 50,
            cpu_sampled: 3,
            ..GuestSample::default()
        };
        let report = build_coverage(Some(&complete), MemorySource::GuestPss, true, None);
        assert!(report.cgroup_complete && report.memory_complete);
        assert!(!report.partially_frozen);
        assert_eq!(report.guest_cpu_usec, Some(50));
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        let mut partial = complete.clone();
        partial.outside = 2;
        partial.outside_cgroups.insert("/uid_10057/pid_9".into(), 2);
        let limits = LimitReadback {
            mismatches: vec!["memory.max is unlimited, but 3072 MiB is configured".into()],
            ..LimitReadback::default()
        };
        let report = build_coverage(Some(&partial), MemorySource::GuestPss, true, Some(limits));
        assert!(!report.cgroup_complete);
        assert!(report.memory_complete, "PSS follows the namespace");
        assert!(report.partially_frozen);
        assert_eq!(report.outside_cgroups, vec!["/uid_10057/pid_9".to_string()]);
        let text = report.warnings.join("\n");
        assert!(
            text.contains("2 of 5 guest processes run outside"),
            "{text}"
        );
        assert!(
            text.contains("2 guest processes outside it keep running"),
            "{text}"
        );
        assert!(text.contains("Limit: memory.max is unlimited"), "{text}");

        let report = build_coverage(Some(&partial), MemorySource::InstanceCgroup, false, None);
        assert!(!report.memory_complete);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.starts_with("RAM comes from the instance cgroup"))
        );

        let report = build_coverage(None, MemorySource::InstanceCgroup, true, None);
        assert_eq!(report.guest_processes, 0);
        assert!(!report.cgroup_complete && !report.memory_complete && report.partially_frozen);
        assert_eq!(report.guest_cpu_usec, None);
        let text = report.warnings.join("\n");
        assert!(text.contains("could not be scanned"), "{text}");
        assert!(text.contains("may not hold every guest process"), "{text}");
    }

    #[test]
    fn memory_prefers_guest_pss_and_falls_back_honestly() {
        let sample = GuestSample {
            pss_kb: 2,
            ..GuestSample::default()
        };
        assert_eq!(
            guest_memory(Some(&sample), Some(|| Some(9))),
            (2048, MemorySource::GuestPss)
        );
        assert_eq!(
            guest_memory(Some(&GuestSample::default()), Some(|| Some(9))),
            (9, MemorySource::InstanceCgroup)
        );
        assert_eq!(
            guest_memory(None, None::<fn() -> Option<u64>>),
            (0, MemorySource::Unavailable)
        );
    }
}
