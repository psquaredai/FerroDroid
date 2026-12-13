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
    let mut app = FerroDroidApp::with_bridge(UiAssets::load(&ctx), bridge);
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
    click(&mut app, pos2(125., 550.));
    assert_eq!(app.groups.selected.len(), 3);
    assert_eq!(app.groups.visible().len(), 4);
    click(&mut app, pos2(160., 320.));
    let UiAction::StartInstances { ids, .. } = rx.try_recv().unwrap() else {
        panic!("expected a launch")
    };
    assert_eq!(ids, ["guest-2", "guest-3", "guest-4"]);
    assert_eq!(Groups::load(&root).unwrap().unwrap(), app.groups);
    click(&mut app, pos2(350., 320.));
    let form = app.editor.as_mut().expect("group editor open");
    form.name = "Evening run".into();
    assert_eq!(form.members.len(), 3);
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
    click_label(&mut app, "Save group");
    assert!(app.editor.is_none());
    assert_eq!(app.groups.active.as_deref(), Some("Evening run"));
    assert_eq!(Groups::load(&root).unwrap().unwrap(), app.groups);
    frame(&mut app, vec![]);
    click(&mut app, pos2(125., 190.));
    click_label(&mut app, "Select first 2");
    assert_eq!(app.groups.selected.len(), 2);
    click(&mut app, pos2(125., 190.));
    click_label(&mut app, "Evening run");
    assert_eq!(app.groups.selected.len(), 3);
    click(&mut app, pos2(372., 738.));
    click_label(&mut app, "Launch");
    let UiAction::StartInstances { ids, .. } = rx.try_recv().unwrap() else {
        panic!("expected a single launch")
    };
    assert_eq!(ids, ["guest-2"]);
    assert_eq!(app.groups.selected.len(), 3);
    click(&mut app, pos2(1480., 454.));
    assert_eq!(app.tab, NavTab::Instances);
    click(&mut app, pos2(345., 30.));
    assert_eq!(app.tab, NavTab::Home);
    click(&mut app, pos2(1470., 850.));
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
