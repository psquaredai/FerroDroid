//! Read-only overload detection for one running guest.
//!
//! `read_sample` takes a cheap snapshot of the instance cgroup: the task count and the
//! cumulative number of forks the task budget rejected come from two small cgroupfs files, so
//! they stay available under any load. Android crash handlers (`crash_dump32`, `crash_dump64`)
//! are found by walking `cgroup.procs` of the instance cgroup and its children, reading only
//! `comm` and the PID namespace link of each listed process. Nothing scans all of `/proc` or
//! reads PSS, and nothing is written.
//!
//! `Detector` turns a stream of samples taken about every 2 s into `Healthy`, `Warn` or
//! `Pause`. Thresholds, derived from the 8192-task budget and from a normal Android boot that
//! peaked at 2025 tasks and then ran at 1300-1800:
//!
//! | Signal | Warn | Pause |
//! |---|---|---|
//! | Tasks in use | >= 4096 on two consecutive samples, or one sample >= 7168 | >= 7168 on two consecutive samples |
//! | Task growth: >= 100/s over 5-8 s, every step growing, no step > 60% of it | at >= 3072 tasks | at >= 4096 tasks and the budget is reached within 30 s at that rate |
//! | Forks rejected by the budget (`pids.events` `max`) | new rejections since the previous sample | new rejections now and in another interval within 20 s |
//! | SurfaceFlinger replacements in the last 30 s | 2 | 4 |
//! | Distinct new crash handler PIDs within 60 s | >= 6 | >= 48, or >= 16 at >= 4096 tasks, with a new one in this sample |
//!
//! Assumptions and limits:
//! - Only increases seen between two samples count, so rejections before the first sample, or
//!   from before a gap of more than 10 s, never raise an alarm. A gap of more than 10 s or a
//!   clock that goes backwards discards all evidence and alarms, as a new detector would.
//! - A handler PID is counted once, when it first appears, and forgotten 60 s after it was last
//!   seen. Handlers already running in the first sample after a start, reset or gap are not
//!   counted, so one stuck or persistent handler cannot keep an alarm alive.
//! - Handlers that start and exit between two samples are missed. Crash counts are therefore a
//!   lower bound; a crash storm that leaves handlers waiting is seen reliably.
//! - The cgroup walk is capped (directories, depth, PIDs and 250 ms, checked every 256 PIDs or
//!   directory entries, also inside one large directory). A capped walk returns the
//!   handlers found so far: a lower bound can only make a pause less likely, never cause one.
//! - Memory pressure (`memory.high`) is deliberately ignored: it throttles a guest without
//!   endangering the host and is normal while games load.
//! - Alarms are not latched: a reason disappears with its evidence. The last alarm is still
//!   reported as a warning for 10 s so a guest does not flap between states.

use crate::cgroups::InstanceCgroup;
use crate::cgroups::coverage::GUEST_TASK_LIMIT;
use anyhow::{Context, Result, bail};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::debug;

const LIMIT: u64 = GUEST_TASK_LIMIT;
/// About twice the normal boot peak of 2025 tasks.
const WARN_TASKS: u64 = LIMIT / 2;
/// 1024 tasks below the hard budget.
const PAUSE_TASKS: u64 = LIMIT - LIMIT / 8;
/// About 1.5 times the normal boot peak; fast growth below it is treated as startup.
const GROWTH_WARN_TASKS: u64 = LIMIT * 3 / 8;
const FAST_GROWTH_PER_SEC: u64 = 100;
const GROWTH_SPAN_MIN: Duration = Duration::from_secs(5);
const GROWTH_SPAN_MAX: Duration = Duration::from_secs(8);
/// A larger single step is a one-off jump, not sustained growth.
const MAX_STEP_SHARE_PERCENT: u64 = 60;
const GROWTH_PAUSE_ETA_SECS: u64 = 30;
const LIMIT_WINDOW: Duration = Duration::from_secs(20);
const LIMIT_PAUSE_INTERVALS: usize = 2;
const CRASH_WINDOW: Duration = Duration::from_secs(60);
const CRASH_WARN: usize = 6;
const CRASH_PAUSE: usize = 48;
const CRASH_PAUSE_AT_WARN_TASKS: usize = 16;
/// Five missed samples at the expected 2 s cadence.
const MAX_GAP: Duration = Duration::from_secs(10);
const ALARM_HOLD: Duration = Duration::from_secs(10);
const HISTORY_LEN: usize = 32;
const HISTORY_AGE: Duration = Duration::from_secs(30);
/// Tracked handler PIDs; a guest cannot run more tasks than this.
const MAX_TRACKED_HANDLERS: usize = LIMIT as usize;

const CRASH_HANDLER_NAMES: [&[u8]; 2] = [b"crash_dump32", b"crash_dump64"];
/// Android creates `uid_*/pid_*` below the instance cgroup, about one directory per process.
const MAX_CGROUP_DIRS: usize = 2 * LIMIT as usize;
const MAX_CGROUP_DEPTH: usize = 8;
const MAX_LISTED_PIDS: usize = 2 * LIMIT as usize;
const WALK_BUDGET: Duration = Duration::from_millis(250);
/// PIDs or directory entries handled between two clock reads during the walk.
const DEADLINE_STRIDE: usize = 256;

/// One snapshot of a guest's instance cgroup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Sample {
    /// `pids.current`: tasks (threads included) in the instance cgroup and its children.
    pub tasks: u64,
    /// Sorted PIDs of crash handlers that run inside the guest PID namespace.
    pub crash_handlers: Vec<u32>,
    /// Host PID of Android's display service. Missing samples are not restarts.
    pub surfaceflinger: Option<u32>,
    /// `max` from `pids.events`: cumulative forks rejected by the task budget.
    pub limit_hits: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Healthy,
    Warn(String),
    Pause(String),
}

/// Reads one sample. Processes that exit during the walk, and child cgroups removed meanwhile,
/// are skipped. A missing or malformed interface file, an unusable process table or a sample
/// in which most processes could not be inspected is an error.
pub(crate) fn read_sample(
    group: &InstanceCgroup,
    proc_root: &Path,
    namespace: &Path,
) -> Result<Sample> {
    let meta = fs::symlink_metadata(&group.path)
        .with_context(|| format!("instance cgroup {} is unavailable", group.path.display()))?;
    if !meta.is_dir() {
        bail!("{} is not a cgroup directory", group.path.display());
    }
    let limit_hits = parse_pids_events(&read_interface(&group.path, "pids.events")?)
        .with_context(|| format!("pids.events in {} has no max count", group.path.display()))?;
    let current = read_interface(&group.path, "pids.current")?;
    let tasks = current.trim().parse().with_context(|| {
        format!(
            "unexpected pids.current {current:?} in {}",
            group.path.display()
        )
    })?;
    fs::symlink_metadata(proc_root.join("self"))
        .with_context(|| format!("process table {} is unavailable", proc_root.display()))?;
    let (crash_handlers, surfaceflinger) = find_guest_services(&group.path, proc_root, namespace)?;
    Ok(Sample {
        tasks,
        crash_handlers,
        surfaceflinger,
        limit_hits,
    })
}

fn read_interface(dir: &Path, file: &str) -> Result<String> {
    fs::read_to_string(dir.join(file))
        .with_context(|| format!("failed to read {file} in {}", dir.display()))
}

fn parse_pids_events(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        match (parts.next(), parts.next(), parts.next()) {
            (Some("max"), Some(count), None) => count.parse().ok(),
            _ => None,
        }
    })
}

/// Walks `cgroup.procs` of `root` and its child cgroups without following symlinks.
fn find_guest_services(
    root: &Path,
    proc_root: &Path,
    namespace: &Path,
) -> Result<(Vec<u32>, Option<u32>)> {
    let mut surfaceflinger = None;
    let deadline = Instant::now() + WALK_BUDGET;
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let (mut dirs, mut listed, mut unreadable) = (0usize, 0usize, 0usize);
    let mut truncated = false;
    let mut handlers = Vec::new();
    'walk: while let Some((dir, depth)) = stack.pop() {
        if dirs >= MAX_CGROUP_DIRS || Instant::now() >= deadline {
            truncated = true;
            break;
        }
        dirs += 1;
        let gone = |err: &io::Error| depth > 0 && err.kind() == io::ErrorKind::NotFound;
        let procs = match fs::read_to_string(dir.join("cgroup.procs")) {
            Ok(procs) => procs,
            Err(err) if gone(&err) => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to list processes in {}", dir.display()));
            }
        };
        for line in procs.lines() {
            let pid: u32 = line
                .trim()
                .parse()
                .with_context(|| format!("unexpected entry {line:?} in {}", dir.display()))?;
            if listed >= MAX_LISTED_PIDS
                || (listed % DEADLINE_STRIDE == 0 && Instant::now() >= deadline)
            {
                truncated = true;
                break 'walk;
            }
            listed += 1;
            match guest_service(proc_root, pid, namespace) {
                Ok(Some(Service::CrashHandler)) => handlers.push(pid),
                Ok(Some(Service::SurfaceFlinger)) => surfaceflinger = Some(pid),
                Ok(None) => {}
                Err(()) => unreadable += 1,
            }
        }
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if gone(&err) => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to list child cgroups of {}", dir.display()));
            }
        };
        for (seen, entry) in entries.enumerate() {
            if seen % DEADLINE_STRIDE == DEADLINE_STRIDE - 1 && Instant::now() >= deadline {
                truncated = true;
                break 'walk;
            }
            let Ok(entry) = entry else { continue };
            // `file_type` does not follow symlinks, so the walk stays inside this cgroup.
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if depth >= MAX_CGROUP_DEPTH || dirs + stack.len() >= MAX_CGROUP_DIRS {
                truncated = true;
            } else {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    if unreadable > 0 && unreadable * 2 >= listed {
        bail!("{unreadable} of {listed} guest processes could not be inspected");
    }
    if truncated {
        debug!(
            cgroup = %root.display(),
            dirs, listed, "crash handler walk stopped at its bound; counts are a lower bound"
        );
    }
    handlers.sort_unstable();
    handlers.dedup();
    Ok((handlers, surfaceflinger))
}

enum Service {
    CrashHandler,
    SurfaceFlinger,
}

/// `Ok(None)` for processes that are gone, other programs and processes outside the guest;
/// `Err` when a live process could not be inspected.
fn guest_service(proc_root: &Path, pid: u32, namespace: &Path) -> Result<Option<Service>, ()> {
    let vanished = |err: &io::Error| {
        err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH)
    };
    let dir = proc_root.join(pid.to_string());
    let mut comm = [0u8; 32];
    let len = match File::open(dir.join("comm")).and_then(|mut f| f.read(&mut comm)) {
        Ok(len) => len,
        Err(err) if vanished(&err) => return Ok(None),
        Err(_) => return Err(()),
    };
    let name = comm[..len].strip_suffix(b"\n").unwrap_or(&comm[..len]);
    let service = if CRASH_HANDLER_NAMES.contains(&name) {
        Service::CrashHandler
    } else if name == b"surfaceflinger" {
        Service::SurfaceFlinger
    } else {
        return Ok(None);
    };
    match fs::read_link(dir.join("ns/pid")) {
        Ok(link) => Ok((link == namespace).then_some(service)),
        Err(err) if vanished(&err) => Ok(None),
        Err(_) => Err(()),
    }
}

#[derive(Debug, Clone, Copy)]
struct Point {
    at: Instant,
    surfaceflinger: Option<u32>,
    tasks: u64,
    /// Forks rejected since the previous point.
    limit_delta: u64,
}

#[derive(Debug, Clone, Copy)]
struct SeenHandler {
    first: Instant,
    last: Instant,
    /// False for handlers that were already running when observation (re)started.
    counted: bool,
}

/// Overload state of one guest generation. Replace it with `Detector::default()` whenever the
/// guest restarts or resumes after a pause.
#[derive(Debug, Default)]
pub(crate) struct Detector {
    history: VecDeque<Point>,
    limit_hits: Option<u64>,
    handlers: HashMap<u32, SeenHandler>,
    alarm: Option<(Instant, String)>,
}

impl Detector {
    pub(crate) fn observe(&mut self, now: Instant, mut sample: Sample) -> Decision {
        // After a gap or a clock jump nothing earlier is current: start over as a new detector.
        let restart = self
            .history
            .back()
            .is_none_or(|last| now < last.at || now.duration_since(last.at) > MAX_GAP);
        if restart {
            *self = Self::default();
        }

        let limit_delta = self
            .limit_hits
            .map_or(0, |prev| sample.limit_hits.saturating_sub(prev));
        self.limit_hits = Some(sample.limit_hits);
        self.history.push_back(Point {
            at: now,
            surfaceflinger: sample.surfaceflinger,
            tasks: sample.tasks,
            limit_delta,
        });
        while self.history.len() > HISTORY_LEN
            || self
                .history
                .front()
                .is_some_and(|p| now.duration_since(p.at) > HISTORY_AGE)
        {
            self.history.pop_front();
        }

        sample.crash_handlers.sort_unstable();
        sample.crash_handlers.dedup();
        self.handlers
            .retain(|_, seen| now.duration_since(seen.last) <= CRASH_WINDOW);
        let mut fresh = 0usize;
        for &pid in &sample.crash_handlers {
            if let Some(seen) = self.handlers.get_mut(&pid) {
                seen.last = now;
            } else if self.handlers.len() < MAX_TRACKED_HANDLERS {
                let counted = !restart;
                self.handlers.insert(
                    pid,
                    SeenHandler {
                        first: now,
                        last: now,
                        counted,
                    },
                );
                fresh += usize::from(counted);
            }
        }
        let recent = self
            .handlers
            .values()
            .filter(|s| s.counted && now.duration_since(s.first) <= CRASH_WINDOW)
            .count();

        let tasks = sample.tasks;
        let mut pause = Vec::new();
        let mut warn = Vec::new();

        // A lost Wayland listener causes hwcomposer -> SurfaceFlinger ->
        // zygote -> media restarts while the task count can still look normal.
        // Count distinct replacements, never a missed scan or a single crash.
        if let Some(current) = sample.surfaceflinger {
            let previous: std::collections::HashSet<_> = self
                .history
                .iter()
                .filter_map(|p| p.surfaceflinger)
                .filter(|pid| *pid != current)
                .collect();
            let restarts = previous.len();
            if restarts >= 2 {
                let reason = format!(
                    "Android SurfaceFlinger restarted at least {restarts} times within {} s. Check the display connection and restart the instance",
                    HISTORY_AGE.as_secs()
                );
                if restarts >= 4 {
                    pause.push(reason);
                } else {
                    warn.push(reason);
                }
            }
        }
        let previous = self.history.iter().rev().nth(1).map(|p| p.tasks);
        if tasks >= PAUSE_TASKS && previous.is_some_and(|p| p >= PAUSE_TASKS) {
            pause.push(format!(
                "{tasks} of {LIMIT} guest tasks in use on consecutive samples"
            ));
        } else if tasks >= PAUSE_TASKS
            || (tasks >= WARN_TASKS && previous.is_some_and(|p| p >= WARN_TASKS))
        {
            warn.push(format!("{tasks} of {LIMIT} guest tasks in use"));
        }

        if let Some((per_sec, span)) = self.sustained_growth() {
            let reason = format!(
                "guest tasks grew by about {per_sec} per second for {} s to {tasks} of {LIMIT}",
                span.as_secs()
            );
            let room = LIMIT.saturating_sub(tasks);
            if tasks >= WARN_TASKS && room <= per_sec.saturating_mul(GROWTH_PAUSE_ETA_SECS) {
                pause.push(reason);
            } else if tasks >= GROWTH_WARN_TASKS {
                warn.push(reason);
            }
        }

        if limit_delta > 0 {
            let intervals = self
                .history
                .iter()
                .filter(|p| p.limit_delta > 0 && now.duration_since(p.at) <= LIMIT_WINDOW)
                .count();
            if intervals >= LIMIT_PAUSE_INTERVALS {
                pause.push(format!(
                    "the {LIMIT}-task budget rejected new tasks in {intervals} sampling intervals within {} s ({limit_delta} since the previous sample)",
                    LIMIT_WINDOW.as_secs()
                ));
            } else {
                warn.push(format!(
                    "the {LIMIT}-task budget rejected {limit_delta} new tasks since the previous sample"
                ));
            }
        }

        if recent >= CRASH_WARN {
            let reason = format!(
                "{recent} new Android crash handlers (crash_dump32/crash_dump64) within {} s, {} running now",
                CRASH_WINDOW.as_secs(),
                sample.crash_handlers.len()
            );
            let storm = recent >= CRASH_PAUSE
                || (recent >= CRASH_PAUSE_AT_WARN_TASKS && tasks >= WARN_TASKS);
            if fresh > 0 && storm {
                pause.push(reason);
            } else {
                warn.push(reason);
            }
        }

        if !pause.is_empty() {
            let reason = pause.join("; ");
            self.alarm = Some((now, reason.clone()));
            return Decision::Pause(reason);
        }
        if !warn.is_empty() {
            let reason = warn.join("; ");
            self.alarm = Some((now, reason.clone()));
            return Decision::Warn(reason);
        }
        match &self.alarm {
            Some((at, reason)) if now.duration_since(*at) <= ALARM_HOLD => {
                Decision::Warn(format!("recently observed: {reason}"))
            }
            _ => {
                self.alarm = None;
                Decision::Healthy
            }
        }
    }

    /// Growth rate per second over the last 5-8 s when every step grew and no single step
    /// carried most of it.
    fn sustained_growth(&self) -> Option<(u64, Duration)> {
        let newest = self.history.back()?;
        let start = self
            .history
            .iter()
            .position(|p| newest.at.duration_since(p.at) <= GROWTH_SPAN_MAX)?;
        let oldest = self.history[start];
        let span = newest.at.duration_since(oldest.at);
        if span < GROWTH_SPAN_MIN || self.history.len() - start < 3 {
            return None;
        }
        let total = newest.tasks.checked_sub(oldest.tasks)?;
        let mut largest = 0;
        for (a, b) in self
            .history
            .range(start..)
            .zip(self.history.range(start + 1..))
        {
            let step = b.tasks.checked_sub(a.tasks).filter(|&step| step > 0)?;
            largest = largest.max(step);
        }
        let span_ms = u64::try_from(span.as_millis()).unwrap_or(u64::MAX);
        let per_sec = total.saturating_mul(1000) / span_ms;
        let even = largest.saturating_mul(100) <= total.saturating_mul(MAX_STEP_SHARE_PERCENT);
        (per_sec >= FAST_GROWTH_PER_SEC && even).then_some((per_sec, span))
    }
}

#[cfg(test)]
mod tests;
