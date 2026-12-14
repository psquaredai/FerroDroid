pub mod setup;
use anyhow::{Context, Result, anyhow};
use ferrodroid_core::{
    DevicePreset, FerroPaths, InstanceConfig, LayoutMode,
    backend::{InstanceState, InstanceStatus, ProtectionState, ProtectionStatus},
    doctor::DiagnosticReport,
    protocol::{DaemonRequest, DaemonResponse, LOW_HOST_MEMORY},
};
use ferrodroid_core::{
    guard::{self, RpcFailure},
    wayland,
};
use ferrodroid_images::game_profile::GameProfile;
use ferrodroid_images::{
    ImageChannel, ImageManifest, ImageStore, InstanceStore, TemplateManifest, TemplateStore,
    download_lineage_image, install_libhoudini_overlay, install_libndk_overlay,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Booting can take a while; a missing answer within this window is reported as unconfirmed.
const START_TIMEOUT: Duration = Duration::from_secs(120);
/// Stop, freeze and thaw are quicker but may wait for Android to shut down.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
const QUERY_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct CompositorSettings {
    pub socket_name: String,
    pub mode: LayoutMode,
    pub separate: bool,
    pub focused_fps: u32,
    pub eco_fps: u32,
}

impl Default for CompositorSettings {
    fn default() -> Self {
        Self {
            socket_name: wayland::DEFAULT_COMPOSITOR_SOCKET.into(),
            mode: LayoutMode::MultiGrid,
            separate: false,
            focused_fps: 60,
            eco_fps: 10,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CreateBatchParams {
    pub base_name: String,
    pub count: u32,
    pub image_name: String,
    pub template: Option<String>,
    pub preset: DevicePreset,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub ram_max_mb: u64,
    pub cpu_quota_percent: u32,
    pub eco_fps: u32,
    pub arm_bridge: String, // "libhoudini.so" | "libndk_translation.so"
}

#[derive(Debug, Clone)]
pub struct GameUpdate {
    pub name: String,
    pub source: String,
    pub package: String,
    pub profiles: Vec<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code, clippy::large_enum_variant)]
pub enum UiAction {
    Refresh,
    StartDaemon,
    OpenCompositor(CompositorSettings),
    SetupGame {
        profile: &'static GameProfile,
        action: setup::Setup,
        compositor: CompositorSettings,
    },
    StartInstances {
        ids: Vec<String>,
        game: Option<(String, &'static GameProfile)>,
        compositor: CompositorSettings,
    },
    OpenGame {
        id: String,
        template: String,
        profile: &'static GameProfile,
    },
    StopInstance {
        id: String,
        force: bool,
    },
    StopAllRunning,
    FreezeInstance(String),
    ThawInstance(String),
    CreateBatch(CreateBatchParams),
    SaveInstanceConfig(InstanceConfig),
    DeleteInstance(String),
    CaptureTemplate {
        name: String,
        source_instance: String,
        description: String,
        overwrite: bool,
        stop_pid: Option<u32>,
    },
    UpdateGame(GameUpdate),
    DeleteTemplate(String),
    DownloadBaseImage(ImageChannel),
    InstallArm64(String),
    RunDoctor,
}

#[derive(Debug, Clone, Default)]
pub struct UiSnapshot {
    pub disk: crate::storage::DiskSnapshot,
    pub daemon_online: bool,
    pub status_available: bool,
    pub status_error: Option<String>,
    pub daemon_pid: Option<u32>,
    pub daemon_version: Option<String>,
    pub compositor_online: bool,
    pub profile_displays: HashMap<String, PathBuf>,
    pub has_arm64_overlay: bool,
    pub instances: Vec<InstanceConfig>,
    pub source_games: HashMap<String, Vec<String>>,
    pub live_status: HashMap<String, InstanceStatus>,
    pub templates: Vec<TemplateManifest>,
    pub images: Vec<ImageManifest>,
    pub doctor: Option<DiagnosticReport>,
    pub busy_message: Option<String>,
    pub status_banner: Option<(bool, String)>, // (is_error, message)
    pub last_refresh: Option<Instant>,
}

impl UiSnapshot {
    fn update_guest_status(&mut self, view: Option<guard::DaemonView>) {
        self.live_status.clear();
        self.status_available = false;
        self.status_error = None;
        match view {
            Some(guard::DaemonView::Online(guests)) => {
                self.status_available = true;
                self.live_status
                    .extend(guests.into_iter().map(|g| (g.id.clone(), g)));
            }
            Some(guard::DaemonView::Unknown(reason) | guard::DaemonView::Offline(reason)) => {
                self.status_error = Some(reason);
            }
            None => {}
        }
    }

    pub fn display_online_for(&self, id: &str) -> bool {
        if self
            .live_status
            .get(id)
            .and_then(|g| g.wayland_socket.as_deref())
            .and_then(|socket| Path::new(socket).file_name()?.to_str())
            .and_then(wayland::window_profile)
            .is_some()
        {
            self.profile_displays.contains_key(id)
        } else {
            self.compositor_online
        }
    }

    pub fn any_display_online(&self) -> bool {
        self.compositor_online || !self.profile_displays.is_empty()
    }

    pub fn can_start(&self, id: &str) -> bool {
        self.daemon_online
            && self.status_available
            && self
                .live_status
                .get(id)
                .is_none_or(|s| s.state == InstanceState::Stopped)
    }

    pub fn has_active_instances(&self) -> bool {
        self.live_status.values().any(|s| guard::is_active(s.state))
    }

    pub fn recovery(&self, id: &str) -> Option<&str> {
        self.live_status.get(id)?.recovery.as_deref()
    }

    pub fn has_managed_instances(&self) -> bool {
        self.live_status
            .values()
            .any(|s| guard::is_active(s.state) && s.recovery.is_none())
    }

    /// Overload protection reported for a live guest. Older daemons never report it, and
    /// each refresh replaces it, so a healthy snapshot clears it.
    pub fn protection(&self, id: &str) -> Option<&ProtectionStatus> {
        let guest = self.live_status.get(id)?;
        if !self.daemon_online || !self.status_available || guest.state == InstanceState::Stopped {
            return None;
        }
        guest.metrics.protection.as_deref()
    }

    /// Guests with a protection notice, most urgent first.
    pub fn protection_alerts(&self) -> Vec<(&InstanceStatus, &ProtectionStatus)> {
        let mut alerts: Vec<_> = self
            .live_status
            .values()
            .filter_map(|g| Some((g, self.protection(&g.id)?)))
            .collect();
        let rank = |p: &ProtectionStatus| match p.state {
            ProtectionState::PauseFailed => 0,
            ProtectionState::Paused => 1,
            ProtectionState::Warning => 2,
            ProtectionState::Unavailable => 3,
        };
        alerts.sort_by(|a, b| rank(a.1).cmp(&rank(b.1)).then_with(|| a.0.id.cmp(&b.0.id)));
        alerts
    }

    pub fn total_memory_mb(&self) -> u64 {
        self.live_status
            .values()
            .map(|s| s.metrics.memory_current_bytes / (1024 * 1024))
            .sum()
    }
}

pub struct BackendBridge {
    pub tx: mpsc::Sender<UiAction>,
    pub state: Arc<Mutex<UiSnapshot>>,
    pub paths: FerroPaths,
}

impl BackendBridge {
    pub fn spawn(ctx: egui::Context) -> Self {
        let paths = FerroPaths::discover();
        let state = Arc::new(Mutex::new(UiSnapshot::default()));
        let (tx, rx) = mpsc::channel::<UiAction>();

        let worker_state = Arc::clone(&state);
        let worker_paths = paths.clone();
        std::thread::spawn(move || {
            let mut last_poll = Instant::now() - Duration::from_secs(10);
            let mut socket_name = wayland::DEFAULT_COMPOSITOR_SOCKET.to_string();

            // Run initial local doctor check & data load immediately.
            let initial_doctor = DiagnosticReport::collect();
            if let Ok(mut g) = worker_state.lock() {
                g.doctor = Some(initial_doctor);
            }
            refresh_snapshot(&worker_paths, &socket_name, &worker_state);
            crate::storage::schedule(&worker_paths, &worker_state, &ctx, false);
            ctx.request_repaint();

            loop {
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(action) => {
                        if let UiAction::OpenCompositor(ref cs)
                        | UiAction::SetupGame {
                            compositor: ref cs, ..
                        }
                        | UiAction::StartInstances {
                            compositor: ref cs, ..
                        } = action
                        {
                            socket_name = cs.socket_name.clone();
                        }
                        let scan = matches!(
                            action,
                            UiAction::Refresh
                                | UiAction::CaptureTemplate { .. }
                                | UiAction::UpdateGame(_)
                                | UiAction::SetupGame { .. }
                                | UiAction::SaveInstanceConfig(_)
                        );
                        handle_action(action, &worker_paths, &socket_name, &worker_state, &ctx);
                        refresh_snapshot(&worker_paths, &socket_name, &worker_state);
                        crate::storage::schedule(&worker_paths, &worker_state, &ctx, scan);
                        last_poll = Instant::now();
                        ctx.request_repaint();
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if last_poll.elapsed() >= Duration::from_millis(1500) {
                            refresh_snapshot(&worker_paths, &socket_name, &worker_state);
                            crate::storage::schedule(&worker_paths, &worker_state, &ctx, false);
                            last_poll = Instant::now();
                            ctx.request_repaint();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        Self { tx, state, paths }
    }

    pub fn send(&self, action: UiAction) {
        let _ = self.tx.send(action);
    }
}

fn set_busy(state: &Arc<Mutex<UiSnapshot>>, msg: Option<String>, ctx: &egui::Context) {
    if let Ok(mut g) = state.lock() {
        g.busy_message = msg;
    }
    ctx.request_repaint();
}

fn set_banner(state: &Arc<Mutex<UiSnapshot>>, is_error: bool, msg: impl Into<String>) {
    if let Ok(mut g) = state.lock() {
        g.status_banner = Some((is_error, msg.into()));
    }
}

fn handle_action(
    action: UiAction,
    paths: &FerroPaths,
    socket_name: &str,
    state: &Arc<Mutex<UiSnapshot>>,
    ctx: &egui::Context,
) {
    match action {
        UiAction::Refresh => {}
        UiAction::RunDoctor => {
            set_busy(state, Some("Running system diagnostics...".into()), ctx);
            let (report, source) =
                match send_daemon_request(&paths.daemon_socket(), &DaemonRequest::Doctor) {
                    Ok(DaemonResponse::Doctor { report }) => (report, "from ferrodroidd"),
                    _ => (
                        DiagnosticReport::collect(),
                        "locally (ferrodroidd did not answer)",
                    ),
                };
            if let Ok(mut g) = state.lock() {
                g.doctor = Some(report);
            }
            set_banner(
                state,
                false,
                format!("System diagnostics updated {source}."),
            );
            set_busy(state, None, ctx);
        }
        UiAction::StartDaemon => {
            set_busy(
                state,
                Some("Waiting for PolicyKit authorization to start ferrodroidd...".into()),
                ctx,
            );
            match spawn_daemon_pkexec(paths) {
                Ok(()) => {
                    // Wait up to 8s for socket to come online after user approves pkexec.
                    let mut online = false;
                    for _ in 0..32 {
                        std::thread::sleep(Duration::from_millis(250));
                        if send_daemon_request(&paths.daemon_socket(), &DaemonRequest::Ping).is_ok()
                        {
                            online = true;
                            break;
                        }
                    }
                    if online {
                        set_banner(state, false, "ferrodroidd daemon is online.");
                    } else {
                        set_banner(
                            state,
                            true,
                            "ferrodroidd did not come online yet (check PolicyKit prompt).",
                        );
                    }
                }
                Err(err) => set_banner(state, true, format!("Failed to start daemon: {err}")),
            }
            set_busy(state, None, ctx);
        }
        UiAction::SetupGame {
            profile,
            action,
            compositor,
        } => {
            set_busy(state, Some(format!("Preparing {}…", profile.name)), ctx);
            match setup::run(paths, &compositor, profile, action) {
                Ok(msg) => set_banner(state, false, msg),
                Err(err) => set_banner(
                    state,
                    true,
                    format!("{} setup failed: {err:#}", profile.name),
                ),
            }
            set_busy(state, None, ctx);
        }
        UiAction::OpenCompositor(cs) => {
            set_busy(
                state,
                Some("Launching FerroDroid Wayland compositor...".into()),
                ctx,
            );
            match ensure_compositor_running(&cs) {
                Ok(sock) => set_banner(
                    state,
                    false,
                    format!("Compositor ready on {}", sock.display()),
                ),
                Err(err) => set_banner(state, true, format!("Compositor launch failed: {err}")),
            }
            set_busy(state, None, ctx);
        }
        UiAction::OpenGame {
            id,
            template,
            profile,
        } => {
            let result = (|| -> Result<()> {
                let config = InstanceStore::new(paths.clone()).load(&id)?;
                anyhow::ensure!(
                    config.data_template.as_ref() == Some(&template),
                    "Profile changed"
                );
                let tpl = TemplateStore::new(paths.clone()).get(&template)?;
                let socket = paths.daemon_socket();
                let DaemonResponse::InstanceStatus { instance } = send_daemon_request(
                    &socket,
                    &DaemonRequest::GetStatus {
                        instance_id: id.clone(),
                    },
                )?
                else {
                    anyhow::bail!("Cannot confirm profile state")
                };
                anyhow::ensure!(
                    instance.id == id
                        && instance.state == InstanceState::Running
                        && instance.recovery.is_none(),
                    "Profile is not running"
                );
                open_game(
                    &socket,
                    &id,
                    instance.metrics.pid,
                    profile,
                    tpl.installer_sha256
                        .as_deref()
                        .map_or(Launch::Play, Launch::Library),
                )
            })();
            if let Err(e) = result {
                set_banner(
                    state,
                    true,
                    format!("Could not open {}: {e:#}", profile.name),
                );
            }
        }
        UiAction::StartInstances {
            ids,
            compositor,
            game,
        } => {
            if ids.is_empty() {
                set_banner(state, true, "Select at least one instance to start.");
                return;
            }
            set_busy(
                state,
                Some(format!("Starting {} instance(s)...", ids.len())),
                ctx,
            );

            let store = InstanceStore::new(paths.clone());
            let mut games = Vec::new();
            let tally = launch_each(&ids, |i, id| {
                set_busy(
                    state,
                    Some(format!("Booting `{id}` ({}/{})...", i + 1, ids.len())),
                    ctx,
                );
                let cfg = match store.load(id) {
                    Ok(cfg) => cfg,
                    Err(err) => return Outcome::Failed(err.to_string()),
                };
                if let Some((template, _)) = &game
                    && cfg.data_template.as_ref() != Some(template)
                {
                    return Outcome::Failed("Profile template changed. Refresh and retry.".into());
                }
                let (display, _launch_lock) = match ensure_instance_display(&compositor, id) {
                    Ok(path) => path,
                    Err(err) => {
                        return Outcome::Failed(format!("Could not launch display: {err:#}"));
                    }
                };
                let template = cfg.data_template.clone();
                let result = guard::rpc_call(
                    &paths.daemon_socket(),
                    &DaemonRequest::StartInstance {
                        config: cfg,
                        wayland_socket: Some(display.to_string_lossy().into_owned()),
                    },
                    Some(START_TIMEOUT),
                );
                if let Some(template) = template
                    && let Ok(DaemonResponse::InstanceStatus { instance }) = &result
                    && instance.state == InstanceState::Running
                    && instance.id == id
                {
                    let socket = paths.daemon_socket();
                    let id = id.to_owned();
                    let pid = instance.metrics.pid;
                    let requested = game.as_ref().map(|(_, profile)| *profile);
                    let templates = TemplateStore::new(paths.clone());
                    // Read after boot, when the mounted layer cannot be replaced.
                    games.push(std::thread::spawn(move || {
                        let result = (|| -> Result<()> {
                            let tpl = templates.get(&template)?;
                            if let Some(hash) = &tpl.installer_sha256 {
                                let profile =
                                    tpl.single_game().context("Unsupported game installer")?;
                                anyhow::ensure!(
                                    requested.is_none_or(|g| g.package == profile.package),
                                    "Game installation changed"
                                );
                                open_game(&socket, &id, pid, profile, Launch::Library(hash))
                            } else if let Some(profile) = requested {
                                open_game(&socket, &id, pid, profile, Launch::Play)
                            } else {
                                Ok(())
                            }
                        })();
                        result.map_err(|e| format!("{id}: {e}"))
                    }));
                }
                let outcome = classify_start(result);
                if matches!(outcome, Outcome::Confirmed(_)) && i + 1 < ids.len() {
                    std::thread::sleep(Duration::from_millis(800));
                }
                outcome
            });

            let hint = if compositor.separate {
                "in separate windows. Move and resize each window to arrange your profiles."
            } else {
                "in the shared display. Press F9 to switch between grid and single view."
            };
            let (is_error, msg) = tally.summary(ids.len(), hint);
            set_banner(state, is_error, msg);
            if !games.is_empty() {
                // Keep stop and overload controls responsive during Android boot.
                let state = Arc::clone(state);
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let errors: Vec<_> = games
                        .into_iter()
                        .filter_map(|job| {
                            job.join()
                                .unwrap_or_else(|_| Err("Game launch interrupted".into()))
                                .err()
                        })
                        .collect();
                    if !errors.is_empty() {
                        set_banner(
                            &state,
                            true,
                            format!("Could not open game. {}", errors.join(" | ")),
                        );
                        ctx.request_repaint();
                    }
                });
            }
            set_busy(state, None, ctx);
        }
        UiAction::StopInstance { id, force } => {
            set_busy(state, Some(format!("Stopping `{id}`...")), ctx);
            let result = guard::rpc_call(
                &paths.daemon_socket(),
                &DaemonRequest::StopInstance {
                    instance_id: id.clone(),
                    force,
                },
                Some(CONTROL_TIMEOUT),
            );
            report_control("Stop", &id, result, state);
            set_busy(state, None, ctx);
        }
        UiAction::StopAllRunning => {
            set_busy(state, Some("Stopping all running instances...".into()), ctx);
            let running_ids: Vec<String> = state
                .lock()
                .ok()
                .map(|g| active_ids(&g.live_status))
                .unwrap_or_default();
            if running_ids.is_empty() {
                set_banner(state, false, "No running instances to stop.");
                set_busy(state, None, ctx);
                return;
            }
            let mut stopped = 0usize;
            let mut errors = Vec::new();
            let mut unconfirmed = Vec::new();
            for id in &running_ids {
                let result = guard::rpc_call(
                    &paths.daemon_socket(),
                    &DaemonRequest::StopInstance {
                        instance_id: id.clone(),
                        force: false,
                    },
                    Some(CONTROL_TIMEOUT),
                );
                match classify_control(result) {
                    Outcome::Confirmed(_) => stopped += 1,
                    Outcome::Failed(msg) => errors.push(format!("{id}: {msg}")),
                    Outcome::Unknown(msg) => unconfirmed.push(format!("{id}: {msg}")),
                }
            }
            let (is_error, msg) = batch_summary(
                "Stopped",
                stopped,
                running_ids.len(),
                &errors,
                &unconfirmed,
                "",
            );
            set_banner(state, is_error, msg);
            set_busy(state, None, ctx);
        }
        UiAction::FreezeInstance(id) => {
            set_busy(state, Some(format!("Freezing `{id}`...")), ctx);
            let result = guard::rpc_call(
                &paths.daemon_socket(),
                &DaemonRequest::FreezeInstance {
                    instance_id: id.clone(),
                },
                Some(CONTROL_TIMEOUT),
            );
            report_control("Freeze", &id, result, state);
            set_busy(state, None, ctx);
        }
        UiAction::ThawInstance(id) => {
            set_busy(state, Some(format!("Resuming `{id}`...")), ctx);
            let result = guard::rpc_call(
                &paths.daemon_socket(),
                &DaemonRequest::ThawInstance {
                    instance_id: id.clone(),
                },
                Some(CONTROL_TIMEOUT),
            );
            report_control("Resume", &id, result, state);
            set_busy(state, None, ctx);
        }
        UiAction::CreateBatch(params) => {
            set_busy(
                state,
                Some(format!("Creating {} instance(s)...", params.count)),
                ctx,
            );
            let store = InstanceStore::new(paths.clone());
            let mut created = Vec::new();
            let mut err_msg = None;
            let count = params.count.clamp(1, 16);

            for idx in 1..=count {
                let name = if count == 1 {
                    params.base_name.trim().to_string()
                } else {
                    format!("{}-{idx}", params.base_name.trim())
                };
                match store.create_configured(&name, &params.image_name, params.preset, |cfg| {
                    cfg.data_template = params.template.clone();
                    cfg.display.width = params.width;
                    cfg.display.height = params.height;
                    cfg.display.dpi = params.dpi;
                    cfg.resources.memory_max_mb = params.ram_max_mb;
                    cfg.resources.memory_high_mb = (params.ram_max_mb * 3 / 4).max(1024);
                    cfg.resources.cpu_quota_percent = params.cpu_quota_percent;
                    cfg.eco_mode.background_fps = params.eco_fps;
                    if !params.arm_bridge.is_empty() {
                        cfg.extra_props.insert(
                            "ro.dalvik.vm.native.bridge".into(),
                            params.arm_bridge.clone(),
                        );
                    }
                }) {
                    Ok(cfg) => {
                        created.push(cfg.id);
                    }
                    Err(err) => {
                        err_msg = Some(err.to_string());
                        break;
                    }
                }
            }

            if let Some(err) = err_msg {
                set_banner(
                    state,
                    true,
                    format!("Created {} before error: {err}", created.len()),
                );
            } else {
                set_banner(
                    state,
                    false,
                    format!(
                        "Created {} instance(s): {}",
                        created.len(),
                        created.join(", ")
                    ),
                );
            }
            set_busy(state, None, ctx);
        }
        UiAction::SaveInstanceConfig(cfg) => {
            let store = InstanceStore::new(paths.clone());
            let saved = store.load(&cfg.id).and_then(|stored| {
                guard::guard_instance_edit(paths, &paths.daemon_socket(), &stored, &cfg)?;
                store.save(&cfg)
            });
            match saved {
                Ok(()) => set_banner(
                    state,
                    false,
                    format!("Saved settings for `{}` (applies on next start).", cfg.id),
                ),
                Err(err) => set_banner(state, true, format!("Failed to save config: {err}")),
            }
        }
        UiAction::DeleteInstance(id) => {
            set_busy(state, Some(format!("Deleting `{id}`...")), ctx);
            if let Err(err) = guard::guard_instance_op(
                paths,
                &paths.daemon_socket(),
                &id,
                &format!("delete instance `{id}`"),
            ) {
                set_banner(state, true, err.to_string());
                set_busy(state, None, ctx);
                return;
            }
            let store = InstanceStore::new(paths.clone());
            match store.delete(&id) {
                Ok(()) => set_banner(state, false, format!("Deleted instance `{id}`.")),
                Err(err) => set_banner(state, true, format!("Delete failed: {err}")),
            }
            set_busy(state, None, ctx);
        }
        UiAction::CaptureTemplate {
            name,
            source_instance,
            description,
            overwrite,
            stop_pid,
        } => {
            if source_instance == setup::STORE {
                set_banner(
                    state,
                    true,
                    "Open Game library to import only the game APKs.",
                );
                return;
            }
            if let Some(pid) = stop_pid {
                set_busy(
                    state,
                    Some(format!("Stopping `{source_instance}` before capture…")),
                    ctx,
                );
                if let Err(err) = stop_for_capture(paths, &source_instance, pid) {
                    set_banner(state, true, format!("Capture cancelled: {err}"));
                    set_busy(state, None, ctx);
                    return;
                }
            }
            set_busy(
                state,
                Some(format!(
                    "Capturing Game-Template `{name}` from `{source_instance}` via PolicyKit (Btrfs Reflink)..."
                )),
                ctx,
            );
            // Check before asking for PolicyKit authorization; the privileged CLI checks again.
            let precheck = InstanceStore::new(paths.clone())
                .load(&source_instance)
                .and_then(|src| {
                    guard::guard_capture(paths, &paths.daemon_socket(), &src, &name, overwrite)
                });
            if let Err(err) = precheck {
                set_banner(state, true, format!("Template capture refused: {err}"));
                set_busy(state, None, ctx);
                return;
            }
            match run_template_capture_pkexec(
                paths,
                &name,
                &source_instance,
                &description,
                overwrite,
            ) {
                Ok(msg) => set_banner(state, false, msg),
                Err(err) => set_banner(state, true, format!("Template capture failed: {err}")),
            }
            set_busy(state, None, ctx);
        }
        UiAction::UpdateGame(update) => {
            let count = update.profiles.len();
            set_busy(
                state,
                Some(format!("Updating {} and {count} profiles…", update.name)),
                ctx,
            );
            let result = InstanceStore::new(paths.clone())
                .load(&update.source)
                .and_then(|src| {
                    guard::guard_capture(paths, &paths.daemon_socket(), &src, &update.name, true)?;
                    let mut cmd = template_command(paths);
                    cmd.args([
                        "update",
                        &update.name,
                        "--from",
                        &update.source,
                        "--package",
                        &update.package,
                    ]);
                    for id in &update.profiles {
                        cmd.args(["--expect-profile", id]);
                    }
                    run_template_command(cmd)
                });
            match result {
                Ok(()) => set_banner(
                    state,
                    false,
                    format!(
                        "Updated {} from {} for {count} profile(s).",
                        update.name, update.source
                    ),
                ),
                Err(err) => set_banner(state, true, format!("Game update failed: {err:#}")),
            }
            set_busy(state, None, ctx);
        }
        UiAction::DeleteTemplate(name) => {
            if let Err(err) = guard::guard_template_delete(paths, &name) {
                set_banner(state, true, err.to_string());
                return;
            }
            let tstore = TemplateStore::new(paths.clone());
            match tstore.delete(&name) {
                Ok(()) => set_banner(state, false, format!("Deleted template `{name}`.")),
                Err(err) => set_banner(
                    state,
                    true,
                    format!("Delete template failed (may need sudo if captured as root): {err}"),
                ),
            }
        }
        UiAction::DownloadBaseImage(channel) => {
            let (name, label) = match channel {
                ImageChannel::Gapps => ("lineage-20-gapps-x86_64", "LineageOS 20 (GAPPS)"),
                ImageChannel::Vanilla => ("lineage-20-vanilla-x86_64", "LineageOS 20 (Vanilla)"),
            };
            set_busy(
                state,
                Some(format!(
                    "Downloading {label} system & vendor images (~1.2 GB)..."
                )),
                ctx,
            );
            match download_lineage_image(paths, name, channel) {
                Ok(manifest) => set_banner(
                    state,
                    false,
                    format!(
                        "Installed Android {} base image `{}`.",
                        manifest.android_version, manifest.name
                    ),
                ),
                Err(err) => set_banner(state, true, format!("Image download failed: {err}")),
            }
            set_busy(state, None, ctx);
        }
        UiAction::InstallArm64(engine) => {
            let is_houdini = engine == "houdini";
            let label = if is_houdini {
                "libhoudini"
            } else {
                "libndk_translation"
            };
            set_busy(
                state,
                Some(format!(
                    "Downloading & installing Android 13 {label} (~70 MB)..."
                )),
                ctx,
            );
            let res = if is_houdini {
                install_libhoudini_overlay(paths)
            } else {
                install_libndk_overlay(paths)
            };
            match res {
                Ok(_) => set_banner(
                    state,
                    false,
                    format!("Installed ARM64 translation layer ({label})."),
                ),
                Err(err) => set_banner(state, true, format!("ARM64 install failed: {err}")),
            }
            set_busy(state, None, ctx);
        }
    }
    let _ = socket_name;
}

fn refresh_snapshot(paths: &FerroPaths, socket_name: &str, state: &Arc<Mutex<UiSnapshot>>) {
    let inst_store = InstanceStore::new(paths.clone());
    let tpl_store = TemplateStore::new(paths.clone());
    let img_store = ImageStore::new(paths.clone());

    let instances = inst_store.list().unwrap_or_default();
    let source_games = instances
        .iter()
        .filter(|i| i.data_template.is_none())
        .filter_map(|i| {
            let games =
                ferrodroid_images::template_store::installed_games(&paths.instance_data_dir(&i.id))
                    .ok()?;
            (!games.is_empty()).then(|| (i.id.clone(), games))
        })
        .collect();
    let templates = tpl_store.list().unwrap_or_default();
    let images = img_store.list_images().unwrap_or_default();

    let (daemon_online, daemon_pid, daemon_version) =
        match send_daemon_request(&paths.daemon_socket(), &DaemonRequest::Ping) {
            Ok(DaemonResponse::Pong { version, pid, .. }) => (true, Some(pid), Some(version)),
            _ => (false, None, None),
        };

    let view = daemon_online.then(|| guard::query_daemon(&paths.daemon_socket(), QUERY_TIMEOUT));

    let compositor_online = wayland_socket_path(socket_name)
        .map(|sock| wayland::probe_socket(&sock).is_ok())
        .unwrap_or(false);
    let mut profile_displays = HashMap::new();
    if let Some(guard::DaemonView::Online(guests)) = &view {
        for guest in guests {
            if guard::is_active(guest.state)
                && let Some(path) = profile_display(guest)
                && wayland::probe_socket(&path).is_ok()
            {
                profile_displays.insert(guest.id.clone(), path);
            }
        }
    }
    let has_arm64_overlay = paths.overlays_dir().join("libhoudini").exists()
        || paths.overlays_dir().join("libndk_translation").exists();

    if let Ok(mut g) = state.lock() {
        g.daemon_online = daemon_online;
        g.update_guest_status(view);
        g.daemon_pid = daemon_pid;
        g.daemon_version = daemon_version;
        g.compositor_online = compositor_online;
        g.profile_displays = profile_displays;
        g.has_arm64_overlay = has_arm64_overlay;
        g.instances = instances;
        g.source_games = source_games;
        g.templates = templates;
        g.images = images;
        g.last_refresh = Some(Instant::now());
    }
}

pub fn send_daemon_request(socket_path: &Path, req: &DaemonRequest) -> Result<DaemonResponse> {
    guard::rpc_call(socket_path, req, Some(QUERY_TIMEOUT)).map_err(|e| anyhow!(e))
}

/// Result of one daemon request, split by what is known about its effect.
#[derive(Debug)]
enum Outcome {
    /// The daemon confirmed the change.
    Confirmed(String),
    /// The daemon refused it, or it was never delivered.
    Failed(String),
    /// The request may have been applied, but no valid confirmation arrived.
    Unknown(String),
}

fn classify_failure(failure: RpcFailure) -> Outcome {
    match failure {
        RpcFailure::Unconfirmed(_) => Outcome::Unknown(format!("{failure} — check its status")),
        other => Outcome::Failed(other.to_string()),
    }
}

fn classify_start(result: std::result::Result<DaemonResponse, RpcFailure>) -> Outcome {
    match result {
        Ok(DaemonResponse::InstanceStatus { instance }) => match instance.state {
            InstanceState::Failed | InstanceState::Stopped | InstanceState::Stopping => {
                Outcome::Failed(format!("ferrodroidd reports it as {:?}", instance.state))
            }
            _ => Outcome::Confirmed(format!("`{}` is {:?}", instance.id, instance.state)),
        },
        Ok(DaemonResponse::Error { message }) => Outcome::Failed(message),
        Ok(other) => Outcome::Unknown(format!(
            "unexpected `{}` answer from ferrodroidd — check its status",
            guard::response_kind(&other)
        )),
        Err(failure) => classify_failure(failure),
    }
}

fn classify_control(result: std::result::Result<DaemonResponse, RpcFailure>) -> Outcome {
    match result {
        Ok(DaemonResponse::Ok { message }) => Outcome::Confirmed(message),
        Ok(DaemonResponse::Error { message }) => Outcome::Failed(message),
        Ok(other) => Outcome::Unknown(format!(
            "unexpected `{}` answer from ferrodroidd — check its status",
            guard::response_kind(&other)
        )),
        Err(failure) => classify_failure(failure),
    }
}

fn report_control(
    verb: &str,
    id: &str,
    result: std::result::Result<DaemonResponse, RpcFailure>,
    state: &Arc<Mutex<UiSnapshot>>,
) {
    match classify_control(result) {
        Outcome::Confirmed(message) => set_banner(state, false, message),
        Outcome::Failed(message) => {
            set_banner(state, true, format!("{verb} `{id}` failed: {message}"))
        }
        Outcome::Unknown(message) => set_banner(
            state,
            true,
            format!("{verb} `{id}` not confirmed: {message}"),
        ),
    }
}

/// Instances the daemon reports in any state other than `stopped`.
fn active_ids(live: &HashMap<String, InstanceStatus>) -> Vec<String> {
    let mut ids: Vec<String> = live
        .values()
        .filter(|s| guard::is_active(s.state) && s.recovery.is_none())
        .map(|s| s.id.clone())
        .collect();
    ids.sort();
    ids
}

/// The daemon's host memory admission check refuses a launch with this prefix.
fn is_low_memory(message: &str) -> bool {
    message.trim_start().starts_with(LOW_HOST_MEMORY)
}

#[derive(Debug, Default)]
struct LaunchTally {
    started: usize,
    errors: Vec<String>,
    unconfirmed: Vec<String>,
    /// Guests not attempted because the host reported low memory.
    skipped: Vec<String>,
}

impl LaunchTally {
    fn summary(&self, total: usize, success_suffix: &str) -> (bool, String) {
        let (is_error, mut msg) = batch_summary(
            "Started",
            self.started,
            total,
            &self.errors,
            &self.unconfirmed,
            success_suffix,
        );
        if !self.skipped.is_empty() {
            msg.push_str(&format!(
                " Skipped {} after the low memory refusal: {}.",
                self.skipped.len(),
                self.skipped.join(", ")
            ));
        }
        (is_error || !self.skipped.is_empty(), msg)
    }
}

/// Starts guests in order. A low memory refusal ends the batch, so the launcher does not
/// keep adding load while the host is short of memory; the rest can be retried later.
fn launch_each(ids: &[String], mut start: impl FnMut(usize, &str) -> Outcome) -> LaunchTally {
    let mut tally = LaunchTally::default();
    for (i, id) in ids.iter().enumerate() {
        match start(i, id) {
            Outcome::Confirmed(_) => tally.started += 1,
            Outcome::Failed(msg) => {
                let low_memory = is_low_memory(&msg);
                tally.errors.push(format!("{id}: {msg}"));
                if low_memory {
                    tally.skipped = ids[i + 1..].to_vec();
                    break;
                }
            }
            Outcome::Unknown(msg) => tally.unconfirmed.push(format!("{id}: {msg}")),
        }
    }
    tally
}

/// Banner text for a batch: only confirmed successes are counted.
fn batch_summary(
    verb: &str,
    confirmed: usize,
    total: usize,
    errors: &[String],
    unconfirmed: &[String],
    success_suffix: &str,
) -> (bool, String) {
    if errors.is_empty() && unconfirmed.is_empty() {
        let mut msg = format!("{verb} {confirmed} instance(s)");
        if !success_suffix.is_empty() {
            msg.push(' ');
            msg.push_str(success_suffix);
        } else {
            msg.push('.');
        }
        return (false, msg);
    }
    let mut msg = format!("{verb} {confirmed} of {total} instance(s).");
    if !errors.is_empty() {
        msg.push_str(&format!(" Failed: {}.", errors.join(" | ")));
    }
    if !unconfirmed.is_empty() {
        msg.push_str(&format!(" Unconfirmed: {}.", unconfirmed.join(" | ")));
    }
    (true, msg)
}

fn find_sibling_binary(name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join(name);
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from(name)
}

/// Only contact preview sockets owned by our display naming scheme.
fn profile_display(status: &InstanceStatus) -> Option<PathBuf> {
    let path = wayland_socket_path(&wayland::profile_socket(&status.id).ok()?).ok()?;
    (Path::new(status.wayland_socket.as_deref()?) == path).then_some(path)
}

fn wayland_socket_path(socket_name: &str) -> Result<PathBuf> {
    wayland::socket_path(wayland::runtime_dir_from_env().as_deref(), socket_name)
}

impl CompositorSettings {
    fn for_instance(&self, id: &str) -> Result<Self> {
        let mut settings = self.clone();
        if self.separate {
            settings.socket_name = wayland::profile_socket(id)?;
            settings.mode = LayoutMode::SingleWindows;
        }
        Ok(settings)
    }
}

fn ensure_instance_display(
    settings: &CompositorSettings,
    id: &str,
) -> Result<(PathBuf, std::fs::File)> {
    let settings = settings.for_instance(id)?;
    let path = wayland_socket_path(&settings.socket_name)?;
    let lease = wayland::try_display_lock(&path)
        .context("Display is starting or closing. Retry in a moment.")?;
    Ok((ensure_compositor_running(&settings)?, lease))
}

fn ensure_compositor_running(settings: &CompositorSettings) -> Result<PathBuf> {
    let sock = wayland_socket_path(&settings.socket_name)?;
    if wayland::probe_socket(&sock).is_ok() {
        return Ok(sock);
    }

    let cli_bin = find_sibling_binary("ferrodroid");
    let mode_arg = match settings.mode {
        LayoutMode::MultiGrid => "grid",
        LayoutMode::SingleWindows => "single",
    };

    info!(bin = %cli_bin.display(), socket = %settings.socket_name, "spawning FerroDroid compositor");
    let mut child = Command::new(&cli_bin)
        .args([
            "compositor",
            "--socket-name",
            &settings.socket_name,
            "--mode",
            mode_arg,
            "--fps",
            &settings.focused_fps.to_string(),
            "--eco-fps",
            &settings.eco_fps.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to spawn `{}`", cli_bin.display()))?;

    // Reap each display process once its profile has stopped.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(120));
        if wayland::probe_socket(&sock).is_ok() {
            return Ok(sock);
        }
    }
    Err(anyhow!(
        "timed out waiting for compositor socket {}",
        sock.display()
    ))
}

fn spawn_daemon_pkexec(paths: &FerroPaths) -> Result<()> {
    let daemon_bin = find_sibling_binary("ferrodroidd");
    Command::new("pkexec")
        .arg(&daemon_bin)
        .arg("--data-dir")
        .arg(&paths.data_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to launch pkexec {}", daemon_bin.display()))?;
    Ok(())
}

const LAUNCH_SCRIPT: &str = include_str!("bridge/launch.sh");

enum Launch<'a> {
    Play,
    Store,
    Install(&'a str),
    Library(&'a str),
}

/// Run the wait inside the newly started guest. Stopping that Android
/// namespace also cancels the pending launch, even if its ID is reused.
fn open_game(
    socket: &Path,
    id: &str,
    pid: Option<u32>,
    profile: &GameProfile,
    launch: Launch<'_>,
) -> Result<()> {
    let (mode, argument) = match launch {
        Launch::Play => ("play", ""),
        Launch::Store => ("store", ""),
        Launch::Install(dir) => ("install", dir),
        Launch::Library(hash) => ("library", hash),
    };
    let script = LAUNCH_SCRIPT;
    let req = DaemonRequest::Exec {
        instance_id: id.into(),
        args: [
            "/system/bin/sh",
            "-c",
            script,
            "launch",
            &profile.package,
            &profile.activity,
            mode,
            argument,
        ]
        .map(String::from)
        .into(),
    };
    // Android init may still be mounting /system. Only retry if the shell
    // itself never ran, and only for the same running guest.
    let mut reply = guard::rpc_call(socket, &req, Some(START_TIMEOUT))?;
    for _ in 0..10 {
        if !matches!(&reply, DaemonResponse::ExecOutput { exit_code: 127, stderr, .. }
            if stderr.contains("failed to execute /system/bin/sh"))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
        let check = DaemonRequest::GetStatus {
            instance_id: id.into(),
        };
        anyhow::ensure!(
            matches!(send_daemon_request(socket, &check)?,
            DaemonResponse::InstanceStatus { instance } if instance.id == id
                && instance.state == InstanceState::Running && pid.is_some() && instance.metrics.pid == pid),
            "Profile stopped or restarted during boot"
        );
        reply = guard::rpc_call(socket, &req, Some(START_TIMEOUT))?;
    }
    match reply {
        DaemonResponse::ExecOutput {
            exit_code: 0,
            stdout,
            stderr,
        } if stdout.contains("Starting: Intent")
            && !stdout.contains("Error")
            && !stderr.contains("Error") =>
        {
            Ok(())
        }
        DaemonResponse::ExecOutput {
            exit_code: 125,
            stdout,
            stderr,
        } => Err(anyhow!(
            "Android could not install {}: {} {}",
            profile.name,
            stdout.trim(),
            stderr.trim()
        )),
        DaemonResponse::ExecOutput { exit_code: 124, .. } => Err(anyhow!(
            "Android or {} was not ready after 90 seconds",
            profile.name
        )),
        DaemonResponse::Error { message } => Err(anyhow!(message)),
        _ => Err(anyhow!(
            "Android did not confirm the launch. Open the game in the profile."
        )),
    }
}

fn stop_for_capture(paths: &FerroPaths, id: &str, pid: u32) -> Result<()> {
    let source = InstanceStore::new(paths.clone()).load(id)?;
    let socket = paths.daemon_socket();
    let current = send_daemon_request(&socket, &DaemonRequest::ListInstances)?;
    anyhow::ensure!(
        source.data_template.is_none()
            && matches!(current, DaemonResponse::InstanceList { instances }
            if instances.iter().any(|g| g.id == id && g.state == InstanceState::Running
                && g.recovery.is_none() && g.metrics.pid == Some(pid))),
        "Source changed. Check its status and reopen template capture."
    );
    let stop = DaemonRequest::StopInstance {
        instance_id: id.into(),
        force: false,
    };
    match classify_control(guard::rpc_call(&socket, &stop, Some(CONTROL_TIMEOUT))) {
        Outcome::Confirmed(_) => Ok(()),
        Outcome::Unknown(msg) | Outcome::Failed(msg) => {
            Err(anyhow!("Could not confirm stop of `{id}`: {msg}"))
        }
    }
}

fn template_command(paths: &FerroPaths) -> Command {
    let cli_bin = find_sibling_binary("ferrodroid");
    let mut cmd = Command::new("pkexec");
    cmd.arg(&cli_bin)
        .arg("--data-dir")
        .arg(&paths.data_root)
        // pkexec clears the environment; keep the daemon socket the UI checked against.
        .arg("--runtime-dir")
        .arg(&paths.runtime_dir)
        .arg("template");
    cmd
}

fn run_template_command(mut cmd: Command) -> Result<()> {
    let out = cmd
        .output()
        .context("failed to run pkexec template operation")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        warn!(%stderr, status = ?out.status, "template operation failed");
        return Err(anyhow!(
            "{}",
            pkexec_failure_message(out.status.code(), &stderr)
        ));
    }
    Ok(())
}

fn run_template_capture_pkexec(
    paths: &FerroPaths,
    name: &str,
    source_instance: &str,
    description: &str,
    overwrite: bool,
) -> Result<String> {
    let mut cmd = template_command(paths);
    cmd.args([
        "capture",
        name,
        "--from",
        source_instance,
        "--description",
        description,
    ]);
    if overwrite {
        cmd.arg("--overwrite");
    }

    run_template_command(cmd)?;
    Ok(format!(
        "Captured shared Game-Template `{name}` from `{source_instance}`!"
    ))
}

/// pkexec exits with 126 when authorization is dismissed or denied and 127 when it
/// cannot run the program; otherwise the status comes from `ferrodroid` itself.
fn pkexec_failure_message(code: Option<i32>, stderr: &str) -> String {
    let stderr = stderr.trim();
    match (code, stderr.is_empty()) {
        (Some(126), true) => "authorization was dismissed or denied".into(),
        (Some(127), true) => "pkexec could not run the ferrodroid CLI; nothing was changed".into(),
        (_, false) => stderr.to_string(),
        (Some(code), true) => format!("the operation exited with status {code} without output"),
        (None, true) => "the operation was terminated by a signal".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrodroid_core::{BackendKind, InstanceMetrics};

    #[test]
    fn separate_displays_are_stable_across_batch_order_and_do_not_replace_grid() {
        let mut settings = CompositorSettings::default();
        let grid = settings.for_instance("raid-1").unwrap();
        assert_eq!(
            grid.socket_name,
            settings.for_instance("raid-2").unwrap().socket_name
        );
        settings.separate = true;
        let a = settings.for_instance("raid-1").unwrap();
        let b = settings.for_instance("raid-2").unwrap();
        assert_ne!(a.socket_name, b.socket_name);
        assert_ne!(a.socket_name, grid.socket_name);
        assert_eq!(a.mode, LayoutMode::SingleWindows);
        assert_eq!(wayland::window_profile(&a.socket_name), Some("raid-1"));
        assert_eq!(
            a.socket_name,
            settings.for_instance("raid-1").unwrap().socket_name
        );
        assert_eq!(settings.socket_name, grid.socket_name);
        assert!(settings.for_instance("../escape").is_err());
        assert!(wayland::window_profile("fd-win-../../foo").is_none());
    }

    pub(super) fn status(id: &str, state: InstanceState) -> InstanceStatus {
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

    #[test]
    fn ownership_scan_failure_blocks_launch_and_keeps_recovery_advice_until_refresh() {
        let mut snap = UiSnapshot {
            daemon_online: true,
            ..Default::default()
        };
        snap.update_guest_status(Some(guard::DaemonView::Online(vec![status(
            "a",
            InstanceState::Running,
        )])));
        let advice = "Cannot check guest ownership. Save progress and retry after reboot.";
        snap.update_guest_status(Some(guard::DaemonView::Unknown(advice.into())));
        assert_eq!(snap.status_error.as_deref(), Some(advice));
        assert!(snap.live_status.is_empty());
        assert!(!snap.can_start("a"));
        snap.update_guest_status(Some(guard::DaemonView::Online(vec![])));
        assert!(snap.status_error.is_none());
        assert!(snap.can_start("a"));
    }

    #[test]
    fn launch_requires_confirmed_inactive_state() {
        let mut snap = UiSnapshot {
            daemon_online: true,
            ..Default::default()
        };
        assert!(!snap.can_start("a"));
        snap.status_available = true;
        assert!(snap.can_start("a"));
        for state in [
            InstanceState::Starting,
            InstanceState::Running,
            InstanceState::Frozen,
            InstanceState::Stopping,
            InstanceState::Failed,
        ] {
            snap.live_status.insert("a".into(), status("a", state));
            assert!(!snap.can_start("a"));
            assert!(snap.has_active_instances());
        }
        snap.live_status
            .insert("a".into(), status("a", InstanceState::Stopped));
        assert!(snap.can_start("a"));
        assert!(!snap.has_active_instances());
    }

    #[test]
    fn start_counts_only_confirmed_live_states() {
        let ok = Ok(DaemonResponse::InstanceStatus {
            instance: status("a", InstanceState::Starting),
        });
        assert!(matches!(classify_start(ok), Outcome::Confirmed(_)));
        let failed = Ok(DaemonResponse::InstanceStatus {
            instance: status("a", InstanceState::Failed),
        });
        assert!(matches!(classify_start(failed), Outcome::Failed(_)));
        let wrong = Ok(DaemonResponse::Ok {
            message: "x".into(),
        });
        assert!(matches!(classify_start(wrong), Outcome::Unknown(_)));
        let timeout = Err(RpcFailure::Unconfirmed("timeout".into()));
        assert!(matches!(classify_start(timeout), Outcome::Unknown(_)));
        let offline = Err(RpcFailure::Offline("no socket".into()));
        assert!(matches!(classify_start(offline), Outcome::Failed(_)));
    }

    #[test]
    fn control_requests_need_an_ok_answer() {
        let ok = Ok(DaemonResponse::Ok {
            message: "stopped".into(),
        });
        assert!(matches!(classify_control(ok), Outcome::Confirmed(m) if m == "stopped"));
        let err = Ok(DaemonResponse::Error {
            message: "busy".into(),
        });
        assert!(matches!(classify_control(err), Outcome::Failed(m) if m == "busy"));
        let odd = Ok(DaemonResponse::InstanceList { instances: vec![] });
        assert!(matches!(classify_control(odd), Outcome::Unknown(_)));
        let lost = Err(RpcFailure::Unconfirmed("closed".into()));
        assert!(matches!(classify_control(lost), Outcome::Unknown(_)));
    }

    #[test]
    fn stop_all_targets_only_active_instances() {
        let mut live = HashMap::new();
        for (id, st) in [
            ("b", InstanceState::Running),
            ("a", InstanceState::Frozen),
            ("c", InstanceState::Stopped),
            ("d", InstanceState::Failed),
        ] {
            live.insert(id.to_string(), status(id, st));
        }
        let mut unowned = status("e", InstanceState::Failed);
        unowned.recovery = Some("Restart required".into());
        live.insert("e".to_string(), unowned);
        assert_eq!(active_ids(&live), vec!["a", "b", "d"]);
    }

    #[test]
    fn batch_summary_is_honest() {
        let (err, msg) = batch_summary("Started", 2, 2, &[], &[], "into Multi-Grid.");
        assert!(!err);
        assert_eq!(msg, "Started 2 instance(s) into Multi-Grid.");

        let (err, msg) = batch_summary(
            "Stopped",
            1,
            3,
            &["b: busy".into()],
            &["c: no answer".into()],
            "",
        );
        assert!(err);
        assert!(msg.starts_with("Stopped 1 of 3"), "{msg}");
        assert!(msg.contains("Failed: b: busy") && msg.contains("Unconfirmed: c: no answer"));
    }

    #[test]
    fn low_memory_refusal_ends_a_launch_batch_and_keeps_earlier_starts() {
        let ids: Vec<String> = ["a", "b", "c", "d", "e"].map(String::from).into();
        let low = "Low host memory. Only 900 MiB available. Free some RAM and retry.";
        let mut attempted = Vec::new();
        let tally = launch_each(&ids, |_, id| {
            attempted.push(id.to_owned());
            match id {
                "a" => Outcome::Confirmed("a is Starting".into()),
                "b" => Outcome::Failed("busy".into()),
                _ => Outcome::Failed(low.into()),
            }
        });
        assert_eq!(attempted, ["a", "b", "c"]);
        assert_eq!(tally.started, 1);
        assert_eq!(tally.skipped, ["d", "e"]);
        let (err, msg) = tally.summary(ids.len(), "into Multi-Grid.");
        assert!(err);
        assert!(msg.starts_with("Started 1 of 5"), "{msg}");
        assert!(msg.contains(&format!("c: {low}")), "{msg}");
        assert!(
            msg.ends_with("Skipped 2 after the low memory refusal: d, e."),
            "{msg}"
        );

        // Other refusals and a low memory refusal on the last guest skip nothing.
        let tally = launch_each(&ids[3..], |_, id| match id {
            "d" => Outcome::Unknown("timeout".into()),
            _ => Outcome::Failed(low.into()),
        });
        assert!(tally.skipped.is_empty());
        assert_eq!((tally.unconfirmed.len(), tally.errors.len()), (1, 1));
        assert!(!tally.summary(2, "").1.contains("Skipped"));
        let tally = launch_each(&ids[..2], |_, id| Outcome::Confirmed(id.into()));
        assert_eq!(tally.summary(2, "").1, "Started 2 instance(s).");
        assert!(!is_low_memory("instance a: busy. Low host memory."));
    }

    #[test]
    fn protection_alerts_are_ordered_and_clear_with_healthy_or_unknown_status() {
        let mut snap = UiSnapshot {
            daemon_online: true,
            ..Default::default()
        };
        let guest = |id: &str, state, p: Option<ProtectionState>| {
            let mut g = status(id, state);
            g.metrics.protection = p.map(|state| {
                Box::new(ProtectionStatus {
                    state,
                    message: format!("{id} notice"),
                })
            });
            g
        };
        snap.update_guest_status(Some(guard::DaemonView::Online(vec![
            guest("b", InstanceState::Running, Some(ProtectionState::Warning)),
            guest("c", InstanceState::Frozen, Some(ProtectionState::Paused)),
            guest("a", InstanceState::Running, Some(ProtectionState::Warning)),
            guest(
                "d",
                InstanceState::Running,
                Some(ProtectionState::PauseFailed),
            ),
            guest("e", InstanceState::Stopped, Some(ProtectionState::Paused)),
            guest("f", InstanceState::Running, None),
        ])));
        let order: Vec<_> = snap
            .protection_alerts()
            .iter()
            .map(|(g, _)| g.id.as_str())
            .collect();
        assert_eq!(order, ["d", "c", "a", "b"]);
        assert_eq!(snap.protection("c").unwrap().message, "c notice");
        snap.update_guest_status(Some(guard::DaemonView::Unknown("lost".into())));
        assert!(snap.protection_alerts().is_empty());
        // An older daemon omits the field entirely.
        let old: InstanceStatus = serde_json::from_value(serde_json::json!({
            "id": "c", "name": "c", "backend": "linux_container", "state": "frozen",
            "recovery": null, "ip_address": "", "adb_port": 0, "wayland_socket": null,
            "metrics": {"memory_current_bytes": 0, "cpu_usage_usec": 0, "pid": null, "current_fps": 0.0}
        }))
        .unwrap();
        snap.update_guest_status(Some(guard::DaemonView::Online(vec![old])));
        assert!(snap.protection_alerts().is_empty());
    }

    #[test]
    fn pkexec_failures_are_explained() {
        assert!(pkexec_failure_message(Some(126), "").contains("dismissed"));
        assert!(pkexec_failure_message(Some(127), " ").contains("could not run"));
        assert_eq!(
            pkexec_failure_message(Some(1), "Error: busy\n"),
            "Error: busy"
        );
        assert!(pkexec_failure_message(Some(3), "").contains("status 3"));
        assert!(pkexec_failure_message(None, "").contains("signal"));
    }
}
