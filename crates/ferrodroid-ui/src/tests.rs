use super::*;
use egui::{Event, PointerButton, RawInput, pos2, vec2};
use ferrodroid_core::{BackendKind, FerroPaths, InstanceMetrics, InstanceStatus};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

fn sample() -> UiSnapshot {
    let instances = (1..=4)
        .map(|i| {
            let mut cfg =
                InstanceConfig::new(format!("guest-{i}"), "test", i, DevicePreset::Pixel8Pro);
            cfg.data_template = Some("epic7-base".into());
            cfg
        })
        .collect();
    UiSnapshot {
        instances,
        daemon_online: true,
        status_available: true,
        last_refresh: Some(Instant::now()),
        ..Default::default()
    }
}

fn running(id: &str) -> InstanceStatus {
    InstanceStatus {
        id: id.into(),
        name: id.into(),
        backend: BackendKind::LinuxContainer,
        state: InstanceState::Running,
        recovery: None,
        ip_address: String::new(),
        adb_port: 0,
        wayland_socket: None,
        metrics: InstanceMetrics::default(),
    }
}

#[test]
fn unowned_guest_offers_recovery_instead_of_cleanup() {
    let mut snap = sample();
    let mut guest = running("guest-1");
    guest.state = InstanceState::Failed;
    guest.recovery = Some("Save progress and reboot.".into());
    snap.live_status.insert(guest.id.clone(), guest);
    assert!(snap.has_active_instances());
    assert!(!snap.has_managed_instances());
    assert!(!snap.can_start("guest-1"));
    assert_eq!(super::home::status(&snap, "guest-1").0, "Recovery needed");
    assert_eq!(
        super::library::control_label(&snap, "guest-1"),
        Some("Recovery")
    );
}

#[test]
fn actions_use_confirmed_state_and_existing_members() {
    let mut snap = sample();
    let ids = ["guest-1", "guest-3", "missing"].map(String::from).into();
    let action = |s: &UiSnapshot| Selection::new(s, &ids).action;
    assert_eq!(
        action(&snap),
        NextAction::Launch(vec!["guest-1".into(), "guest-3".into()])
    );
    snap.live_status
        .insert("guest-3".into(), running("guest-3"));
    assert_eq!(action(&snap), NextAction::Launch(vec!["guest-1".into()]));
    snap.live_status
        .insert("guest-1".into(), running("guest-1"));
    assert_eq!(action(&snap), NextAction::Recover);
    snap.compositor_online = true;
    assert_eq!(action(&snap), NextAction::Display);
    for state in [
        InstanceState::Failed,
        InstanceState::Frozen,
        InstanceState::Starting,
        InstanceState::Stopping,
    ] {
        snap.live_status.get_mut("guest-1").unwrap().state = state;
        assert_eq!(action(&snap), NextAction::Manage);
    }
    snap.status_available = false;
    assert_eq!(action(&snap), NextAction::Retry);
    snap.daemon_online = false;
    assert_eq!(action(&snap), NextAction::StartEngine);
    assert_eq!(
        Selection::new(&snap, &["missing".into()].into()).action,
        NextAction::Select
    );
}

#[test]
fn summary_follows_the_selected_guests() {
    let mut snap = sample();
    snap.instances[0].data_template = None;
    snap.instances[0].display.width = 1920;
    let mut ids: groups::Members = ["guest-3".into(), "guest-4".into()].into();
    assert_eq!(
        Selection::new(&snap, &ids).template.as_deref(),
        Some("epic7-base")
    );
    ids.insert("guest-1".into());
    let summary = Selection::new(&snap, &ids);
    assert_eq!(summary.template, None);
    assert!(summary.summary.contains("Multiple templates"));
    assert!(summary.summary.contains("Mixed resolutions"));
}

#[test]
fn group_edits_do_not_overwrite_other_groups() {
    let mut groups = Groups::default();
    let ids: groups::Members = ["guest-1".into(), "guest-4".into()].into();
    groups.edit(None, "Evening run", ids.clone()).unwrap();
    groups.edit(None, "Other", ids.clone()).unwrap();
    let before = groups.clone();
    assert!(
        groups
            .edit(Some("Other"), " Evening run ", ids.clone())
            .is_err()
    );
    assert!(
        groups
            .edit(Some("Other"), "Empty", Default::default())
            .is_err()
    );
    assert_eq!(groups, before);
    groups.edit(Some("Other"), " Morning ", ids).unwrap();
    assert!(groups.saved.contains_key("Morning"));
    assert!(!groups.saved.contains_key("Other"));
    groups.selected.clear();
    assert_eq!(groups.visible().len(), 2);
    groups.choose("Evening run");
    assert_eq!(groups.selected.len(), 2);
}

#[test]
fn home_clicks_persist_selection_and_dispatch_only_checked_guests() {
    let ctx = egui::Context::default();
    apply_launcher_theme(&ctx);
    let snap = sample();
    let root = std::env::temp_dir().join(format!(
        "ferro-launcher-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    let (tx, rx) = mpsc::channel();
    let bridge = BackendBridge {
        tx,
        state: Arc::new(Mutex::new(snap.clone())),
        paths: FerroPaths::from_root(root.clone(), root.join("runtime")),
    };
    let mut app = FerroDroidApp::with_bridge(Previews::new(&ctx), bridge);
    let frame = |app: &mut FerroDroidApp, events: Vec<Event>| {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1586., 992.))),
            events,
            ..Default::default()
        };
        ctx.run(input, |ctx| app.render(ctx, &snap))
    };
    let click = |app: &mut FerroDroidApp, pos: Pos2| {
        for pressed in [true, false] {
            frame(
                app,
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
        frame(app, vec![]);
    };
    frame(&mut app, vec![]);
    frame(&mut app, vec![]);
    assert_eq!(app.groups.selected.len(), 4);
    // Find actual egui labels to include popup and modal interactions in the smoke test.
    let click_label = |app: &mut FerroDroidApp, label: &str| {
        let output = frame(app, vec![]);
        let pos = output
            .shapes
            .iter()
            .rev()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.pos + t.galley.size() / 2.)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing widget {label}"));
        click(app, pos);
    };
    click_label(&mut app, "guest-1");
    assert_eq!(app.groups.selected.len(), 3);
    assert_eq!(app.groups.visible().len(), 4);
    click_label(&mut app, "Launch 3");
    let UiAction::StartInstances { ids, .. } = rx.try_recv().unwrap() else {
        panic!("expected a launch")
    };
    assert_eq!(ids, ["guest-2", "guest-3", "guest-4"]);
    assert_eq!(Groups::load(&root).unwrap().unwrap(), app.groups);
    click_label(&mut app, "Save group");
    let form = app.editor.as_mut().expect("group editor open");
    form.name = "Evening run".into();
    assert_eq!(form.members.len(), 3);
    click_label(&mut app, "Save group");
    assert!(app.editor.is_none());
    assert_eq!(app.groups.active.as_deref(), Some("Evening run"));
    assert_eq!(Groups::load(&root).unwrap().unwrap(), app.groups);
    frame(&mut app, vec![]);
    click_label(&mut app, "Evening run");
    click_label(&mut app, "Select first 2");
    assert_eq!(app.groups.selected.len(), 2);
    click_label(&mut app, "Evening run");
    assert_eq!(app.groups.selected.len(), 3);
    let output = frame(&mut app, vec![]);
    let row = output
        .shapes
        .iter()
        .find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == "guest-2" => {
                Some(t.pos.y + t.galley.size().y / 2.)
            }
            _ => None,
        })
        .unwrap();
    click(&mut app, pos2(1586. - 55. * 1.16, row));
    click_label(&mut app, "Launch");
    let UiAction::StartInstances { ids, .. } = rx.try_recv().unwrap() else {
        panic!("expected a single launch")
    };
    assert_eq!(ids, ["guest-2"]);
    assert_eq!(app.groups.selected.len(), 3);
    click_label(&mut app, "All instances");
    assert_eq!(app.tab, NavTab::Instances);
    click_label(&mut app, "Evening run");
    assert_eq!(app.tab, NavTab::Home);
    click_label(&mut app, "Manage");
    assert_eq!(app.tab, NavTab::Templates);
    assert!(rx.try_recv().is_err());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn partial_freeze_warns_and_keeps_resume_available() {
    use ferrodroid_core::backend::{LimitReadback, ResourceCoverage};
    let mut snap = sample();
    let mut guest = running("guest-1");
    guest.state = InstanceState::Frozen;
    guest.metrics.coverage = Some(Box::new(ResourceCoverage {
        guest_processes: 3,
        in_instance_cgroup: 2,
        partially_frozen: true,
        limits: Some(LimitReadback {
            cpu_quota_percent: Some(200),
            memory_max_mb: Some(4096),
            pids_current: Some(7500),
            pids_max: Some(8192),
            ..Default::default()
        }),
        warnings: vec!["One process is outside.".into()],
        ..Default::default()
    }));
    snap.live_status.insert(guest.id.clone(), guest);
    assert_eq!(super::home::status(&snap, "guest-1").0, "Partial freeze");
    assert_eq!(
        super::library::control_label(&snap, "guest-1"),
        Some("Resume")
    );
    let details = super::home::resource_details(&snap, "guest-1");
    for expected in [
        "2 of 3",
        "CPU 200%",
        "RAM 4096 MiB",
        "7500/8192 tasks",
        "One process is outside.",
    ] {
        assert!(details.contains(expected), "{details}");
    }
}

/// Renders the launcher offline at a fixed window size and records painted text.
struct Harness {
    ctx: egui::Context,
    app: FerroDroidApp,
    rx: mpsc::Receiver<UiAction>,
    size: egui::Vec2,
}

impl Harness {
    fn new(size: egui::Vec2) -> Self {
        let ctx = egui::Context::default();
        apply_launcher_theme(&ctx);
        let (tx, rx) = mpsc::channel();
        // No group file is read or written: nothing below changes the selection.
        let root = std::env::temp_dir().join(format!("ferro-alerts-test-{}", std::process::id()));
        let bridge = BackendBridge {
            tx,
            state: Arc::new(Mutex::new(sample())),
            paths: FerroPaths::from_root(root.clone(), root.join("runtime")),
        };
        let app = FerroDroidApp::with_bridge(Previews::new(&ctx), bridge);
        Self { ctx, app, rx, size }
    }

    /// Visible text shapes sorted top to bottom, with the centre of their visible part and
    /// whether they are shown whole.
    fn frame(&mut self, snap: &UiSnapshot, events: Vec<Event>) -> Vec<(String, Pos2, bool)> {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            events,
            ..Default::default()
        };
        let app = &mut self.app;
        let output = self.ctx.run(input, |ctx| app.render(ctx, snap));
        let mut labels: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => {
                    let rect = Rect::from_min_size(t.pos, t.galley.size());
                    let shown = rect.intersect(s.clip_rect);
                    let whole = s.clip_rect.contains_rect(rect);
                    shown
                        .is_positive()
                        .then(|| (t.galley.text().to_owned(), shown.center(), whole))
                }
                _ => None,
            })
            .collect();
        labels.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
        labels
    }

    fn click(&mut self, snap: &UiSnapshot, pos: Pos2) {
        for pressed in [true, false] {
            self.frame(
                snap,
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
    }
}

/// Positions of texts that are shown whole, so a clipped title or button does not count.
fn find(labels: &[(String, Pos2, bool)], text: &str) -> Vec<Pos2> {
    labels
        .iter()
        .filter(|(t, _, whole)| *whole && t == text)
        .map(|(_, p, _)| *p)
        .collect()
}

/// Four guests with protection notices: paused, pause failed and two warnings.
fn overloaded(message: impl Fn(&str) -> String) -> UiSnapshot {
    use ferrodroid_core::backend::{ProtectionState, ProtectionStatus};
    let mut snap = sample();
    for (id, state, protection) in [
        ("guest-1", InstanceState::Frozen, ProtectionState::Paused),
        (
            "guest-2",
            InstanceState::Running,
            ProtectionState::PauseFailed,
        ),
        ("guest-3", InstanceState::Running, ProtectionState::Warning),
        ("guest-4", InstanceState::Running, ProtectionState::Warning),
    ] {
        let mut guest = running(id);
        guest.state = state;
        guest.metrics.protection = Some(Box::new(ProtectionStatus {
            state: protection,
            message: message(id),
        }));
        snap.live_status.insert(id.into(), guest);
    }
    snap
}

#[test]
fn missing_overload_counters_do_not_report_high_load() {
    use ferrodroid_core::backend::{ProtectionState, ProtectionStatus};
    let mut snap = sample();
    let mut guest = running("guest-1");
    guest.metrics.protection = Some(Box::new(ProtectionStatus {
        state: ProtectionState::Unavailable,
        message: "Cannot read task counters.".into(),
    }));
    snap.live_status.insert(guest.id.clone(), guest);
    assert_eq!(super::home::status(&snap, "guest-1").0, "Unmonitored ⚠");
    let mut ui = Harness::new(vec2(1100., 640.));
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    assert_eq!(
        find(&labels, "Overload protection unavailable  ·  guest-1").len(),
        1
    );
    assert!(!labels.iter().any(|(t, ..)| t.contains("High load")));
}

#[test]
fn overload_alerts_name_guests_keep_controls_and_clear_when_healthy() {
    let mut ui = Harness::new(vec2(1586., 992.));
    let mut snap = overloaded(|id| format!("{id}: 7900 of 8192 tasks."));
    let low = "Started 1 of 3 instance(s). Failed: guest-2: Low host memory. Only 900 MiB available. Free some RAM and retry. Skipped 1 after the low memory refusal: guest-3.";
    snap.status_banner = Some((true, low.into()));
    for (id, label) in [
        ("guest-1", "Auto-paused"),
        ("guest-2", "Overloaded ⚠"),
        ("guest-3", "High load ⚠"),
    ] {
        assert_eq!(super::home::status(&snap, id).0, label);
    }
    assert_eq!(
        super::library::control_label(&snap, "guest-1"),
        Some("Resume")
    );
    assert!(super::home::resource_details(&snap, "guest-1").contains("7900 of 8192"));

    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    // The most urgent guests are listed by name with the reason in view; the rest are counted.
    for text in [
        "Overload, automatic pause failed  ·  guest-2",
        "Paused automatically  ·  guest-1",
        "High load  ·  guest-3",
        "guest-1: 7900 of 8192 tasks.",
        "1 more guest needs attention.",
        low,
    ] {
        assert_eq!(find(&labels, text).len(), 1, "{text}");
    }
    assert!(!labels.iter().any(|(t, ..)| t == "High load  ·  guest-4"));
    let rows = find(&labels, "Stop");
    assert_eq!(rows.len(), 3);
    assert!(rows[0].y < find(&labels, "Paused automatically  ·  guest-1")[0].y);
    assert_eq!(find(&labels, "Resume").len(), 1);
    let manage = find(&labels, "Manage guests")[0];

    // A daemon-paused guest keeps Resume and the normal, unforced Stop.
    ui.click(&snap, find(&labels, "Resume")[0]);
    assert!(matches!(ui.rx.try_recv(), Ok(UiAction::ThawInstance(id)) if id == "guest-1"));
    ui.click(&snap, rows[1]);
    assert!(matches!(
        ui.rx.try_recv(),
        Ok(UiAction::StopInstance { id, force: false }) if id == "guest-1"
    ));
    ui.click(&snap, rows[0]);
    assert!(matches!(
        ui.rx.try_recv(),
        Ok(UiAction::StopInstance { id, force: false }) if id == "guest-2"
    ));
    // The page below the alerts keeps working.
    ui.click(&snap, manage);
    assert_eq!(ui.app.tab, NavTab::Instances);
    assert!(ui.rx.try_recv().is_err());

    // Busy work disables the alert controls.
    snap.busy_message = Some("Stopping `guest-2`...".into());
    ui.click(&snap, rows[0]);
    assert!(ui.rx.try_recv().is_err());
    snap.busy_message = None;

    // Healthy or unknown snapshots remove every notice.
    let mut unknown = snap.clone();
    unknown.status_available = false;
    for guest in snap.live_status.values_mut() {
        guest.metrics.protection = None;
    }
    for s in [&snap, &unknown] {
        let labels = ui.frame(s, vec![]);
        assert!(
            !labels
                .iter()
                .any(|(t, ..)| t.contains("automatically") || t.contains("need attention")),
            "{labels:?}"
        );
    }
    assert_eq!(super::home::status(&snap, "guest-1").0, "Frozen");
}

#[test]
fn long_alerts_and_refusals_scroll_and_keep_main_controls_reachable() {
    let mut ui = Harness::new(vec2(1100., 640.));
    let mut snap = overloaded(|id| format!("{id} spawned too many tasks. ").repeat(12));
    let skipped: Vec<_> = (5..=60).map(|i| format!("guest-{i}")).collect();
    let refusal = format!(
        "Started 0 of 57 instance(s). Failed: guest-1: {} Skipped 56 after the low memory refusal: {}.",
        "Low host memory. Only 900 MiB available. Free some RAM and retry.".repeat(6),
        skipped.join(", ")
    );
    snap.status_banner = Some((true, refusal.clone()));
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    // The most urgent guest and the counted remainder stay in view at the top.
    let title = find(&labels, "Overload, automatic pause failed  ·  guest-2");
    assert_eq!(title.len(), 1, "{labels:?}");
    assert!(title[0].y < 200., "{title:?}");
    assert_eq!(find(&labels, "1 more guest needs attention.").len(), 1);
    // The group action between the scrolling notices is visible and works.
    let manage = find(&labels, "Manage guests");
    assert_eq!(manage.len(), 1, "{labels:?}");
    ui.click(&snap, manage[0]);
    assert_eq!(ui.app.tab, NavTab::Instances);
    // The refusal scrolls inside its own area and can still be dismissed.
    assert!(labels.iter().any(|(t, ..)| t == &refusal));
    let dismiss = find(&labels, "Dismiss");
    assert_eq!(dismiss.len(), 1);
    assert!(dismiss[0].y > 640. * 0.5, "{dismiss:?}");
    ui.click(&snap, dismiss[0]);
    let labels = ui.frame(&snap, vec![]);
    assert!(!labels.iter().any(|(t, ..)| t == &refusal));
}

#[test]
fn preview_toggle_and_selection_are_independent_at_minimum_size() {
    let mut ui = Harness::new(vec2(880., 580.));
    let snap = sample();
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    let selected = ui.app.groups.selected.clone();
    for label in [
        "Separate windows",
        "Live previews",
        "Launch 4",
        "Save group",
        "RAM",
        "Profile disk",
        "Disk usage",
        "Refresh",
        "Resolution",
        "guest-4",
    ] {
        assert_eq!(find(&labels, label).len(), 1, "{label}");
    }
    let toggle = find(&labels, "Live previews")[0];
    ui.click(&snap, toggle);
    let compact = ui.frame(&snap, vec![]);
    assert!(!ui.app.previews.enabled);
    assert!(find(&compact, "Preview").is_empty());
    assert_eq!(ui.app.groups.selected, selected);
    ui.click(&snap, toggle);
    assert!(ui.app.previews.enabled);
    assert!(ui.rx.try_recv().is_err());
}

#[test]
fn unchanged_settings_preserve_custom_limits_and_arm_properties() {
    let mut ui = Harness::new(vec2(880., 580.));
    let mut snap = sample();
    let cfg = &mut snap.instances[0];
    cfg.resources.memory_max_mb = 4120;
    cfg.resources.memory_high_mb = 1248;
    cfg.resources.cpu_quota_percent = 225;
    cfg.extra_props.clear();
    ui.app.editing_instance = Some(cfg.clone());
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "Save changes")[0]);
    let UiAction::SaveInstanceConfig(updated) = ui.rx.try_recv().unwrap() else {
        panic!("expected instance settings")
    };
    assert_eq!(
        serde_json::to_value(updated).unwrap(),
        serde_json::to_value(&snap.instances[0]).unwrap()
    );
}

#[test]
fn focused_raid_shortcut_requires_confirmation_for_the_matching_source() {
    let mut ui = Harness::new(vec2(880., 580.));
    let mut snap = sample();
    snap.instances[1].data_template = None;
    snap.instances[2].data_template = None;
    let mut guest = running("guest-3");
    guest.metrics.pid = Some(42);
    snap.source_games
        .insert(guest.id.clone(), vec!["com.plarium.raidlegends".into()]);
    snap.live_status.insert(guest.id.clone(), guest);
    ui.app.capture_pid = Some(42);
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    assert_eq!(ui.app.capture_form.source_instance, "guest-3");
    assert_eq!(ui.app.capture_form.name, "raid-base");
    assert!(ui.rx.try_recv().is_err());
    ui.click(&snap, find(&labels, "Stop & capture template")[0]);
    let UiAction::CaptureTemplate {
        source_instance,
        stop_pid,
        overwrite,
        ..
    } = ui.rx.try_recv().unwrap()
    else {
        panic!("expected template capture")
    };
    assert_eq!(source_instance, "guest-3");
    assert_eq!(stop_pid, Some(42));
    assert!(!overwrite);
    ui.app.capture_pid = Some(99);
    ui.frame(&snap, vec![]);
    assert!(!ui.app.capture_form.open);
    snap.instances[2].data_template = Some("shared".into());
    ui.app.capture_pid = Some(42);
    ui.frame(&snap, vec![]);
    assert!(!ui.app.capture_form.open);
    assert!(ui.rx.try_recv().is_err());
}

#[test]
fn raid_template_launch_targets_only_its_stopped_profiles() {
    let mut ui = Harness::new(vec2(880., 580.));
    let mut snap = sample();
    for cfg in &mut snap.instances[..3] {
        cfg.data_template = Some("custom".into());
    }
    snap.live_status
        .insert("guest-2".into(), running("guest-2"));
    snap.templates.push(ferrodroid_images::TemplateManifest {
        name: "custom".into(),
        description: String::new(),
        source_instance: "source".into(),
        base_image: "test".into(),
        sanitized_identity: true,
        installer_sha256: None,
        game_packages: vec!["com.plarium.raidlegends".into()],
        data_base: Default::default(),
    });
    ui.app.tab = NavTab::Templates;
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "Launch RAID (2)")[0]);
    let UiAction::StartInstances {
        ids,
        game: Some((template, game)),
        ..
    } = ui.rx.try_recv().unwrap()
    else {
        panic!("expected profile launch")
    };
    assert_eq!(ids, ["guest-1", "guest-3"]);
    assert_eq!(template, "custom");
    assert_eq!(game.id, "raid");

    ui.click(&snap, find(&labels, "Create profiles…")[0]);
    ui.frame(&snap, vec![]);
    let form = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&form, "Create 4 instances")[0]);
    let UiAction::CreateBatch(params) = ui.rx.try_recv().unwrap() else {
        panic!("expected new profiles")
    };
    assert_eq!(params.template.as_deref(), Some("custom"));
    assert_eq!(params.count, 4);
    assert_eq!(ui.app.tab, NavTab::Templates);
}

#[test]
fn capture_defaults_to_a_stopped_standalone_source() {
    let mut ui = Harness::new(vec2(880., 580.));
    let mut snap = sample();
    snap.instances[1].data_template = None;
    snap.instances[2].data_template = None;
    snap.live_status
        .insert("guest-2".into(), running("guest-2"));
    ui.app.capture_from(&snap, None);
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, *find(&labels, "Capture template").last().unwrap());
    let UiAction::CaptureTemplate {
        source_instance,
        name,
        overwrite,
        ..
    } = ui.rx.try_recv().unwrap()
    else {
        panic!("expected template capture")
    };
    assert_eq!(source_instance, "guest-3");
    assert_eq!(name, "guest-3-base");
    assert!(!overwrite);
}

#[test]
fn conflicting_batch_cannot_be_submitted() {
    let mut ui = Harness::new(vec2(880., 580.));
    let mut snap = sample();
    snap.instances.remove(0);
    ui.app.create_form = CreateFormState {
        base_name: "guest".into(),
        count: 4,
        open: true,
        ..Default::default()
    };
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "Create 4 instances")[0]);
    assert!(ui.app.create_form.open);
    assert!(ui.rx.try_recv().is_err());
    ui.click(&snap, find(&labels, "Cancel")[0]);
    assert!(!ui.app.create_form.open);
}

#[test]
fn game_update_requires_stopped_profiles_and_explicit_confirmation() {
    let mut ui = Harness::new(vec2(880., 580.));
    let mut snap = sample();
    snap.instances.push(InstanceConfig::new(
        "source",
        "test",
        5,
        DevicePreset::Pixel8Pro,
    ));
    snap.templates.push(ferrodroid_images::TemplateManifest {
        name: "epic7-base".into(),
        description: String::new(),
        source_instance: "source".into(),
        base_image: "test".into(),
        sanitized_identity: true,
        installer_sha256: None,
        game_packages: vec!["com.stove.epic7.google".into()],
        data_base: Default::default(),
    });
    ui.app.tab = NavTab::Templates;
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "Update game…")[0]);
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "Launch source")[0]);
    let UiAction::StartInstances { ids, .. } = ui.rx.try_recv().unwrap() else {
        panic!()
    };
    assert_eq!(ids, ["source"]);
    let confirm = "The patch is complete and the source is signed out.";
    ui.click(&snap, find(&labels, "Update 4 profiles")[0]);
    assert!(ui.rx.try_recv().is_err());
    ui.click(&snap, find(&labels, confirm)[0]);
    assert!(ui.app.game_update.as_ref().unwrap().1);
    snap.live_status
        .insert("guest-3".into(), running("guest-3"));
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "Update 4 profiles")[0]);
    assert!(ui.rx.try_recv().is_err());
    assert!(!ui.app.game_update.as_ref().unwrap().1);
    snap.live_status.clear();
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, confirm)[0]);
    ui.click(&snap, find(&labels, "Update 4 profiles")[0]);
    let UiAction::UpdateGame(update) = ui.rx.try_recv().unwrap() else {
        panic!()
    };
    assert_eq!(update.name, "epic7-base");
    assert_eq!(update.package, "com.stove.epic7.google");
    assert_eq!(update.source, "source");
    assert_eq!(
        update.profiles,
        ["guest-1", "guest-2", "guest-3", "guest-4"]
    );
    assert!(ui.app.game_update.is_none());
}

#[test]
fn play_store_shortcut_keeps_google_out_of_templates() {
    let mut ui = Harness::new(vec2(1320., 1050.));
    let mut snap = sample();
    let mut guest = running("play-store");
    guest.metrics.pid = Some(123);
    snap.live_status.insert(guest.id.clone(), guest);
    let cfg = InstanceConfig::new("play-store", "test", 7, DevicePreset::Pixel8Pro);
    assert!(!dialogs::can_capture(&snap, &cfg));
    snap.instances.push(cfg);
    ui.app.capture_pid = Some(123);
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    assert_eq!(ui.app.tab, NavTab::Games);
    assert!(!ui.app.capture_form.open);
    let sw = game_profile::game_profiles()
        .iter()
        .position(|g| g.id == "summoners-war")
        .unwrap();
    ui.click(&snap, find(&labels, "Summoners War")[0]);
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "Google Play")[0]);
    assert!(
        matches!(ui.rx.try_recv().unwrap(), UiAction::SetupGame { profile, action: bridge::setup::Setup::Store, .. } if profile.id == "summoners-war")
    );
    ui.click(&snap, find(&labels, "Import game")[0]);
    assert!(ui.rx.try_recv().is_err());
    snap.source_games.insert(
        "play-store".into(),
        vec![game_profile::game_profiles()[sw].package.clone()],
    );
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "Import game")[0]);
    assert!(
        matches!(ui.rx.try_recv().unwrap(), UiAction::SetupGame { profile, action: bridge::setup::Setup::Import { source, revision: None }, .. } if profile.id == "summoners-war" && source == "play-store")
    );
}

#[test]
fn library_uses_only_selected_players_and_keeps_quick_launch_separate() {
    let mut ui = Harness::new(vec2(1024., 760.));
    let mut snap = sample();
    for player in &mut snap.instances[..3] {
        player.data_template = Some("raid-clean".into());
    }
    snap.live_status
        .insert("guest-2".into(), running("guest-2"));
    snap.templates.push(ferrodroid_images::TemplateManifest {
        name: "raid-clean".into(),
        description: String::new(),
        source_instance: "play-store".into(),
        base_image: "test".into(),
        sanitized_identity: true,
        installer_sha256: Some("a".repeat(64)),
        game_packages: vec!["com.plarium.raidlegends".into()],
        data_base: Default::default(),
    });
    ui.frame(&snap, vec![]);
    let previous = ui.app.groups.selected.clone();
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "Game library")[0]);
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "RAID")[0]);
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "All stopped")[0]);
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "Launch selected (2)")[0]);
    let UiAction::StartInstances {
        ids,
        game: Some((template, game)),
        ..
    } = ui.rx.try_recv().unwrap()
    else {
        panic!()
    };
    assert_eq!(ids, ["guest-1", "guest-3"]);
    assert_eq!(template, "raid-clean");
    assert_eq!(game.id, "raid");
    assert_eq!(previous, ui.app.groups.selected);
    ui.click(&snap, find(&labels, "Open")[0]);
    assert!(matches!(ui.rx.try_recv().unwrap(),UiAction::OpenGame{id,..} if id=="guest-2"));
    ui.click(&snap, find(&labels, "+ Create profiles")[0]);
    assert_eq!(ui.app.create_form.template.as_deref(), Some("raid-clean"));
    assert_eq!(ui.app.create_form.count, 1);
    assert_eq!(ui.app.create_form.ram_max_mb, game.ram_mb);
    ui.frame(&snap, vec![]);
    let form = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&form, "Create")[0]);
    assert!(
        matches!(ui.rx.try_recv().unwrap(),UiAction::CreateBatch(p) if p.template.as_deref()==Some("raid-clean"))
    );
    assert_eq!(ui.app.tab, NavTab::Games);
}

#[test]
fn separate_windows_choice_survives_reopen_and_applies_to_single_launch() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = Harness::new(vec2(1024., 760.));
    let snap = sample();
    ui.app.bridge.paths.data_root = dir.path().to_path_buf();
    ui.frame(&snap, vec![]);
    let labels = ui.frame(&snap, vec![]);
    assert!(!ui.app.compositor.separate);
    ui.click(&snap, find(&labels, "Separate windows")[0]);
    assert!(ui.app.compositor.separate);
    ui.app = FerroDroidApp::with_bridge(Previews::new(&ui.ctx), ui.app.bridge);
    ui.app.launch(vec!["guest-1".into()]);
    let UiAction::StartInstances {
        compositor, ids, ..
    } = ui.rx.try_recv().unwrap()
    else {
        panic!()
    };
    assert!(compositor.separate);
    assert_eq!(ids, ["guest-1"]);
    ui.app.tab = NavTab::Games;
    let labels = ui.frame(&snap, vec![]);
    ui.click(&snap, find(&labels, "Separate windows")[0]);
    assert!(!ui.app.compositor.separate);
    assert!(!Groups::load(dir.path()).unwrap().unwrap().separate_windows);
}

#[test]
fn another_live_window_does_not_hide_an_unreachable_display() {
    let mut snap = sample();
    let mut guest = running("guest-1");
    let path = "/run/user/1000/fd-win-guest-1";
    guest.wayland_socket = Some(path.to_owned());
    snap.live_status.insert(guest.id.clone(), guest);
    snap.compositor_online = true;
    let selected = ["guest-1".to_string()].into_iter().collect();
    assert_eq!(Selection::new(&snap, &selected).action, NextAction::Recover);
    snap.compositor_online = false;
    snap.profile_displays.insert("guest-1".into(), path.into());
    assert_eq!(Selection::new(&snap, &selected).action, NextAction::Display);
    assert!(snap.any_display_online());
    assert!(!snap.display_online_for("guest-2"));
}
