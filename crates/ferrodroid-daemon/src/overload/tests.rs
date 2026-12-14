use super::*;
use std::os::unix::fs::symlink;

const NS: &str = "pid:[4026532001]";

/// Feeds samples at the expected 2 s cadence.
struct Feed {
    detector: Detector,
    start: Instant,
    secs: u64,
}

impl Feed {
    fn new() -> Self {
        Self {
            detector: Detector::default(),
            start: Instant::now(),
            secs: 0,
        }
    }

    fn after(&mut self, secs: u64, sample: Sample) -> Decision {
        self.secs += secs;
        self.detector
            .observe(self.start + Duration::from_secs(self.secs), sample)
    }

    fn step(&mut self, sample: Sample) -> Decision {
        self.after(2, sample)
    }

    fn tasks(&mut self, tasks: u64) -> Decision {
        self.step(tasks_sample(tasks))
    }
}

fn tasks_sample(tasks: u64) -> Sample {
    Sample {
        tasks,
        ..Sample::default()
    }
}

fn hits(tasks: u64, limit_hits: u64) -> Sample {
    Sample {
        tasks,
        limit_hits,
        ..Sample::default()
    }
}

fn handlers(tasks: u64, pids: impl IntoIterator<Item = u32>) -> Sample {
    Sample {
        tasks,
        crash_handlers: pids.into_iter().collect(),
        ..Sample::default()
    }
}

fn is_warn(decision: &Decision) -> bool {
    matches!(decision, Decision::Warn(_))
}

fn is_pause(decision: &Decision) -> bool {
    matches!(decision, Decision::Pause(_))
}

fn reason(decision: &Decision) -> &str {
    match decision {
        Decision::Healthy => "",
        Decision::Warn(reason) | Decision::Pause(reason) => reason,
    }
}

#[test]
fn normal_boot_and_gameplay_stay_healthy() {
    let mut feed = Feed::new();
    // Boot ramp to the observed 2025-task peak, with an old limit count already present.
    for i in 0..=20 {
        assert_eq!(feed.step(hits(i * 101, 3)), Decision::Healthy, "ramp {i}");
    }
    for i in 0..300u64 {
        let tasks = if i % 50 == 7 {
            2600
        } else {
            1300 + (i * 137) % 500
        };
        assert_eq!(feed.step(hits(tasks, 3)), Decision::Healthy, "steady {i}");
    }
    // Fast but short-lived growth while a game loads stays below the growth floor.
    for tasks in (1800..=3000).step_by(300) {
        assert_eq!(feed.tasks(tasks), Decision::Healthy, "load {tasks}");
    }
}

#[test]
fn one_off_spikes_never_pause_and_alarms_recover() {
    let mut feed = Feed::new();
    for _ in 0..5 {
        feed.tasks(1500);
    }
    assert_eq!(
        feed.tasks(5000),
        Decision::Healthy,
        "a single sample above 4096"
    );
    assert_eq!(feed.tasks(1500), Decision::Healthy);

    let spike = feed.tasks(7500);
    assert!(is_warn(&spike), "{spike:?}");
    assert!(reason(&spike).contains("7500 of 8192"), "{spike:?}");
    for _ in 0..5 {
        let held = feed.tasks(1500);
        assert!(reason(&held).starts_with("recently observed: "), "{held:?}");
    }
    assert_eq!(feed.tasks(1500), Decision::Healthy, "the alarm expires");
}

#[test]
fn staying_close_to_the_budget_pauses_and_high_load_only_warns() {
    let mut feed = Feed::new();
    for _ in 0..5 {
        feed.tasks(5000);
    }
    for _ in 0..20 {
        let high = feed.tasks(5000);
        assert!(is_warn(&high), "{high:?}");
    }
    assert!(is_warn(&feed.tasks(7200)));
    let close = feed.tasks(7300);
    assert!(is_pause(&close), "{close:?}");
    assert!(reason(&close).contains("7300 of 8192"), "{close:?}");
    assert!(reason(&close).contains("consecutive"), "{close:?}");

    // Recovery: once the count drops, only the held warning remains, then nothing.
    let mut feed = Feed::new();
    feed.tasks(7300);
    assert!(is_pause(&feed.tasks(7300)));
    assert!(is_warn(&feed.tasks(2000)));
    for _ in 0..5 {
        feed.tasks(2000);
    }
    assert_eq!(feed.tasks(2000), Decision::Healthy);
}

#[test]
fn sustained_fast_growth_warns_then_pauses_before_the_budget() {
    let mut feed = Feed::new();
    for _ in 0..5 {
        assert_eq!(feed.tasks(2600), Decision::Healthy);
    }
    for tasks in [2900, 3200, 3500] {
        assert_eq!(feed.tasks(tasks), Decision::Healthy, "{tasks}");
    }
    let warn = feed.tasks(3800);
    assert!(is_warn(&warn), "{warn:?}");
    assert!(
        reason(&warn).contains("grew by about 150 per second for 8 s"),
        "{warn:?}"
    );
    let pause = feed.tasks(4100);
    assert!(is_pause(&pause), "{pause:?}");
    assert!(reason(&pause).contains("4100 of 8192"), "{pause:?}");
}

#[test]
fn growth_must_be_fast_even_and_uninterrupted() {
    // Slow growth through the warning band only warns for the level reached.
    let mut feed = Feed::new();
    let mut last = Decision::Healthy;
    for tasks in (3000..6000).step_by(100) {
        last = feed.tasks(tasks);
        assert!(!is_pause(&last), "{tasks}: {last:?}");
    }
    assert!(!reason(&last).contains("grew"), "{last:?}");

    // One large jump followed by small steps is not sustained growth.
    let mut feed = Feed::new();
    for _ in 0..5 {
        feed.tasks(1500);
    }
    for tasks in [4600, 4610, 4620, 4630, 4640] {
        let decision = feed.tasks(tasks);
        assert!(!is_pause(&decision), "{tasks}: {decision:?}");
        assert!(!reason(&decision).contains("grew"), "{decision:?}");
    }

    // A flat step breaks the run.
    let mut feed = Feed::new();
    for tasks in [3000, 3600, 4200, 4200, 4800, 5400] {
        let decision = feed.tasks(tasks);
        assert!(!reason(&decision).contains("grew"), "{tasks}: {decision:?}");
    }
}

#[test]
fn only_fresh_repeated_limit_rejections_pause() {
    let mut feed = Feed::new();
    for _ in 0..3 {
        assert_eq!(feed.step(hits(1500, 500)), Decision::Healthy, "old count");
    }
    let once = feed.step(hits(1500, 501));
    assert!(is_warn(&once), "{once:?}");
    assert!(reason(&once).contains("rejected 1 new tasks"), "{once:?}");
    for _ in 0..10 {
        feed.step(hits(1500, 501));
    }
    assert_eq!(feed.step(hits(1500, 501)), Decision::Healthy);

    // A second burst 24 s after the first only warns again.
    let late = feed.step(hits(1500, 505));
    assert!(is_warn(&late), "{late:?}");
    // Rejections in two intervals within 20 s pause.
    feed.step(hits(1500, 505));
    let repeated = feed.step(hits(1500, 509));
    assert!(is_pause(&repeated), "{repeated:?}");
    assert!(
        reason(&repeated).contains("in 2 sampling intervals"),
        "{repeated:?}"
    );

    // A counter that restarts lower is a new baseline, not a rejection.
    let mut feed = Feed::new();
    feed.step(hits(1500, 900));
    assert_eq!(feed.step(hits(1500, 0)), Decision::Healthy);
    assert_eq!(feed.step(hits(1500, 0)), Decision::Healthy);
}

#[test]
fn a_persistent_or_preexisting_handler_is_not_a_storm() {
    let mut feed = Feed::new();
    feed.step(handlers(1500, []));
    for _ in 0..100 {
        assert_eq!(feed.step(handlers(1500, [4242])), Decision::Healthy);
    }

    // Handlers already running when observation starts (e.g. after a resume) are not counted.
    let mut feed = Feed::new();
    for _ in 0..40 {
        assert_eq!(feed.step(handlers(1500, 100..150)), Decision::Healthy);
    }
    // A few new crashes stay below the warning level.
    assert_eq!(feed.step(handlers(1500, 100..155)), Decision::Healthy);
}

#[test]
fn a_crash_storm_warns_early_pauses_and_then_clears() {
    let mut feed = Feed::new();
    feed.step(handlers(1800, []));
    let mut alive = Vec::new();
    for round in 1..=8u32 {
        alive.extend(round * 100..round * 100 + 6);
        let decision = feed.step(handlers(1800, alive.clone()));
        if round < 8 {
            assert!(is_warn(&decision), "round {round}: {decision:?}");
        } else {
            assert!(is_pause(&decision), "round {round}: {decision:?}");
            assert!(
                reason(&decision).contains("48 new Android crash handlers"),
                "{decision:?}"
            );
        }
    }
    // The storm stops but the handlers stay stuck: no fresh evidence, no pause.
    let mut last = Decision::Healthy;
    for _ in 0..40 {
        last = feed.step(handlers(1800, alive.clone()));
        assert!(!is_pause(&last), "{last:?}");
    }
    assert_eq!(last, Decision::Healthy, "old crashes expire");

    // Fewer crashes are enough while the task count is already high.
    let mut feed = Feed::new();
    feed.step(handlers(4500, []));
    let mut alive = Vec::new();
    let mut decisions = Vec::new();
    for round in 1..=3u32 {
        alive.extend(round * 100..round * 100 + 6);
        decisions.push(feed.step(handlers(4500, alive.clone())));
    }
    assert!(!is_pause(&decisions[1]), "{decisions:?}");
    assert!(is_pause(&decisions[2]), "{decisions:?}");
}

#[test]
fn gaps_and_clock_jumps_restart_the_evidence() {
    let mut feed = Feed::new();
    feed.step(hits(7300, 10));
    let after_gap = feed.after(30, hits(7300, 50));
    assert!(is_warn(&after_gap), "{after_gap:?}");
    assert!(!reason(&after_gap).contains("rejected"), "{after_gap:?}");
    assert!(is_pause(&feed.step(hits(7300, 50))));

    // Crashes seen before a monitoring gap do not add up with one new crash after it.
    let mut feed = Feed::new();
    feed.step(handlers(1800, []));
    let mut alive: Vec<u32> = Vec::new();
    for round in 1..=8u32 {
        let count = if round == 8 { 5 } else { 6 };
        alive.extend(round * 100..round * 100 + count);
        assert!(is_warn(&feed.step(handlers(1800, alive.clone()))));
    }
    assert_eq!(alive.len(), 47);
    alive.push(9001);
    assert_eq!(
        feed.after(30, handlers(1800, alive.clone())),
        Decision::Healthy
    );
    assert!(feed.detector.handlers.values().all(|seen| !seen.counted));
    alive.push(9002);
    assert_eq!(feed.step(handlers(1800, alive.clone())), Decision::Healthy);

    let mut detector = Detector::default();
    let start = Instant::now() + Duration::from_secs(100);
    detector.observe(start, tasks_sample(7300));
    let earlier = detector.observe(start - Duration::from_secs(50), tasks_sample(7300));
    assert!(is_warn(&earlier), "{earlier:?}");
    assert!(!reason(&earlier).starts_with("recently"), "{earlier:?}");
}

#[test]
fn detector_state_stays_bounded() {
    let mut feed = Feed::new();
    let mut next_pid = 1u32;
    for i in 0..400u64 {
        let pids: Vec<u32> = (next_pid..next_pid + 300).collect();
        next_pid += 300;
        feed.step(Sample {
            tasks: 1000 + i,
            crash_handlers: pids,
            surfaceflinger: None,
            limit_hits: i,
        });
        assert!(feed.detector.history.len() <= HISTORY_LEN);
        assert!(feed.detector.handlers.len() <= MAX_TRACKED_HANDLERS);
    }
    let decision = feed.step(handlers(1000, 1_000_000..1_020_000));
    assert!(feed.detector.handlers.len() <= MAX_TRACKED_HANDLERS);
    assert!(!matches!(decision, Decision::Healthy), "{decision:?}");
}

#[test]
fn parses_the_max_event_count_only() {
    assert_eq!(parse_pids_events("max 0\n"), Some(0));
    assert_eq!(parse_pids_events("max.imposed 3\nmax 12\n"), Some(12));
    assert_eq!(parse_pids_events("max.imposed 3\n"), None);
    assert_eq!(parse_pids_events("max lots\n"), None);
    assert_eq!(parse_pids_events(""), None);
}

/// A plain-directory instance cgroup and process table.
struct Fixture {
    root: PathBuf,
    group: InstanceCgroup,
    proc_root: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "ferrodroid-overload-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        let group = InstanceCgroup::under_root(&root.join("cgroup"), "guest");
        let proc_root = root.join("proc");
        fs::create_dir_all(&group.path).unwrap();
        fs::create_dir_all(proc_root.join("self")).unwrap();
        fs::write(group.path.join("pids.current"), "1834\n").unwrap();
        fs::write(group.path.join("pids.events"), "max 7\n").unwrap();
        fs::write(group.path.join("cgroup.procs"), "").unwrap();
        Self {
            root,
            group,
            proc_root,
        }
    }

    fn process(&self, pid: u32, comm: &str, namespace: &str) {
        let dir = self.proc_root.join(pid.to_string());
        fs::create_dir_all(dir.join("ns")).unwrap();
        fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
        symlink(namespace, dir.join("ns/pid")).unwrap();
    }

    fn procs(&self, cgroup: &str, pids: &str) {
        let dir = self.group.path.join(cgroup);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cgroup.procs"), pids).unwrap();
    }

    fn read(&self) -> Result<Sample> {
        read_sample(&self.group, &self.proc_root, Path::new(NS))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn samples_tasks_rejections_and_guest_crash_handlers() {
    let fx = Fixture::new("sample");
    fx.procs("", "10\n11\n12\n13\n");
    fx.process(12, "surfaceflinger", NS);
    fx.process(13, "surfaceflinger", "pid:[999]");
    fx.process(10, "init", NS);
    fx.process(11, "crash_dump64", NS);
    fx.procs("uid_1000/pid_20", "20\n21\n22\n23\n");
    fx.procs("uid_1000", "");
    fx.process(20, "crash_dump32", NS);
    fx.process(21, "crash_dump32", "pid:[999]");
    fx.process(23, "crash_dump", NS);
    // 22 exited after it was listed; the child cgroup below was removed during the walk.
    fs::create_dir_all(fx.group.path.join("uid_0/pid_5")).unwrap();
    fx.procs("uid_0", "");

    // A symlink inside the cgroup tree is not followed.
    let outside = fx.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("cgroup.procs"), "30\n").unwrap();
    fx.process(30, "crash_dump64", NS);
    symlink(&outside, fx.group.path.join("link")).unwrap();

    // Cgroups deeper than the walk bound are not visited.
    let deep = (1..=MAX_CGROUP_DEPTH + 1)
        .map(|level| format!("d{level}"))
        .collect::<Vec<_>>();
    for level in 1..=deep.len() {
        fx.procs(&deep[..level].join("/"), "");
    }
    fx.procs(&deep[..MAX_CGROUP_DEPTH].join("/"), "41\n");
    fx.procs(&deep.join("/"), "40\n");
    fx.process(40, "crash_dump32", NS);
    fx.process(41, "crash_dump32", NS);

    let sample = fx.read().unwrap();
    assert_eq!(
        sample,
        Sample {
            tasks: 1834,
            crash_handlers: vec![11, 20, 41],
            surfaceflinger: Some(12),
            limit_hits: 7,
        }
    );
}

#[test]
fn broken_samples_are_errors() {
    let fx = Fixture::new("missing-current");
    fs::remove_file(fx.group.path.join("pids.current")).unwrap();
    assert!(fx.read().is_err());

    let fx = Fixture::new("bad-current");
    fs::write(fx.group.path.join("pids.current"), "lots\n").unwrap();
    assert!(fx.read().is_err());

    let fx = Fixture::new("bad-events");
    fs::write(fx.group.path.join("pids.events"), "max.imposed 3\n").unwrap();
    assert!(fx.read().is_err());

    let fx = Fixture::new("bad-procs");
    fx.procs("uid_0", "");
    fx.procs("uid_0/pid_1", "12\nnot-a-pid\n");
    let err = format!("{:#}", fx.read().unwrap_err());
    assert!(err.contains("not-a-pid"), "{err}");

    let fx = Fixture::new("no-proc");
    fs::remove_dir_all(fx.proc_root.join("self")).unwrap();
    assert!(fx.read().is_err());

    let fx = Fixture::new("no-cgroup");
    fs::remove_dir_all(&fx.group.path).unwrap();
    assert!(fx.read().is_err());

    let fx = Fixture::new("linked-cgroup");
    let real = fx.root.join("real");
    fs::rename(&fx.group.path, &real).unwrap();
    symlink(&real, &fx.group.path).unwrap();
    assert!(
        fx.read().is_err(),
        "the instance cgroup itself must not be a link"
    );
}

#[test]
fn a_few_uninspectable_processes_are_tolerated() {
    let fx = Fixture::new("unreadable");
    fx.procs("", "50\n51\n52\n");
    fx.process(50, "crash_dump64", NS);
    fx.process(51, "surfaceflinger", NS);
    // A `comm` that cannot be read stands for a live process that could not be inspected.
    fs::create_dir_all(fx.proc_root.join("52/comm")).unwrap();
    assert_eq!(fx.read().unwrap().crash_handlers, vec![50]);

    fs::remove_dir_all(fx.proc_root.join("51")).unwrap();
    fs::create_dir_all(fx.proc_root.join("51/comm")).unwrap();
    let err = format!("{:#}", fx.read().unwrap_err());
    assert!(err.contains("2 of 3 guest processes"), "{err}");
}

#[test]
fn display_restart_loop_pauses_before_crash_helpers_accumulate() {
    let mut feed = Feed::new();
    let display = |pid| Sample {
        surfaceflinger: Some(pid),
        ..tasks_sample(1100)
    };
    for _ in 0..15 {
        assert!(matches!(feed.step(display(100)), Decision::Healthy));
        assert!(matches!(feed.tasks(1000), Decision::Healthy));
    }
    assert!(matches!(feed.step(display(200)), Decision::Healthy));
    assert!(is_warn(&feed.step(display(300))));
    assert!(is_warn(&feed.step(display(400))));
    let event = feed.step(display(500));
    assert!(matches!(event, Decision::Pause(_)));
    assert!(reason(&event).contains("SurfaceFlinger"));
    assert!(matches!(feed.after(12, display(600)), Decision::Healthy));
}
