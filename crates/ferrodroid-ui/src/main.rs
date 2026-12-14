mod assets;
mod bridge;
mod dialogs;
mod games;
mod groups;
mod home;
mod library;
mod preview;
mod settings;
mod storage;
mod theme;
use groups::{GroupEditor, Groups, NextAction, Selection};

use bridge::{BackendBridge, CompositorSettings, CreateBatchParams, UiAction, UiSnapshot};
use eframe::egui;
use egui::{Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use ferrodroid_core::{
    DevicePreset, InstanceConfig, LayoutMode, backend::InstanceState, doctor::CheckStatus,
};
use ferrodroid_images::{
    ImageChannel,
    game_profile::{self, GameProfile},
};
use preview::Previews;

use theme::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum NavTab {
    Home,
    Games,
    Instances,
    Templates,
    Settings,
}

struct CreateFormState {
    open: bool,
    base_name: String,
    count: u32,
    image_name: String,
    template: Option<String>,
    preset: DevicePreset,
    res_idx: usize,
    dpi: u32,
    ram_max_mb: u64,
    cpu_quota: u32,
    eco_fps: u32,
    arm_bridge: String,
}

impl Default for CreateFormState {
    fn default() -> Self {
        Self {
            open: false,
            base_name: "game".into(),
            count: 1,
            image_name: "lineage-20-gapps-x86_64".into(),
            template: None,
            preset: DevicePreset::RogPhone8,
            res_idx: 0,
            dpi: 160,
            ram_max_mb: 4096,
            cpu_quota: 250,
            eco_fps: 10,
            arm_bridge: "libhoudini.so".into(),
        }
    }
}

impl CreateFormState {
    fn apply_game(&mut self, game: &GameProfile) {
        self.arm_bridge.clone_from(&game.arm_bridge);
        self.cpu_quota = game.cpu_percent;
        self.ram_max_mb = game.ram_mb;
    }
}

#[derive(Default)]
struct CaptureFormState {
    open: bool,
    name: String,
    source_instance: String,
    description: String,
    overwrite: bool,
}

struct FerroDroidApp {
    bridge: BackendBridge,
    previews: Previews,
    tab: NavTab,
    games: games::Library,
    groups: Groups,
    editor: Option<GroupEditor>,
    message: Option<String>,
    groups_read_only: bool,
    template_target: Option<String>,
    confirm_delete_template: Option<String>,
    compositor: CompositorSettings,
    create_form: CreateFormState,
    capture_form: CaptureFormState,
    capture_pid: Option<u32>,
    game_update: Option<(bridge::GameUpdate, bool)>,
    editing_instance: Option<InstanceConfig>,
    confirm_delete_instance: Option<String>,
    did_auto_select: bool,
    dismissed_banner: Option<String>,
}

impl FerroDroidApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_launcher_theme(&cc.egui_ctx);
        let previews = Previews::new(&cc.egui_ctx);
        let bridge = BackendBridge::spawn(cc.egui_ctx.clone());
        let mut app = Self::with_bridge(previews, bridge);
        let mut args = std::env::args().skip(1);
        match args.next().as_deref() {
            Some("--capture-pid") => app.capture_pid = args.next().and_then(|s| s.parse().ok()),
            Some("--library") => app.tab = NavTab::Games,
            _ => {}
        }
        app
    }

    fn with_bridge(previews: Previews, bridge: BackendBridge) -> Self {
        let (groups, message) = match Groups::load(&bridge.paths.data_root) {
            Ok(groups) => (groups, None),
            Err(error) => (None, Some(format!("Groups are read-only. {error:#}"))),
        };
        Self {
            did_auto_select: groups.is_some(),
            compositor: CompositorSettings {
                separate: groups.as_ref().is_some_and(|g| g.separate_windows),
                ..Default::default()
            },
            groups: groups.unwrap_or_default(),
            groups_read_only: message.is_some(),
            message,
            editor: None,
            template_target: None,
            confirm_delete_template: None,
            bridge,
            previews,
            tab: NavTab::Home,
            games: Default::default(),
            create_form: CreateFormState::default(),
            capture_form: CaptureFormState::default(),
            capture_pid: None,
            game_update: None,
            editing_instance: None,
            confirm_delete_instance: None,
            dismissed_banner: None,
        }
    }
}

fn format_ram_compact(mb: u64) -> String {
    if mb >= 1024 {
        format!("{:.1} GiB", mb as f64 / 1024.0)
    } else {
        format!("{mb} MiB")
    }
}

fn preset_label(p: DevicePreset) -> &'static str {
    match p {
        DevicePreset::RogPhone8 => "ASUS ROG Phone 8",
        DevicePreset::GalaxyS24Ultra => "Samsung Galaxy S24 Ultra",
        DevicePreset::Pixel8Pro => "Google Pixel 8 Pro",
        DevicePreset::OnePlus12 => "OnePlus 12",
        DevicePreset::Custom => "Custom Device",
    }
}

const RESOLUTIONS: &[(u32, u32, &str)] = &[
    (1280, 720, "1280 × 720 (720p)"),
    (1600, 900, "1600 × 900 (HD+)"),
    (1920, 1080, "1920 × 1080 (Full HD)"),
    (960, 540, "960 × 540 (540p)"),
];

impl eframe::App for FerroDroidApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let snap: UiSnapshot = self
            .bridge
            .state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        self.render(ctx, &snap);
    }
}

impl FerroDroidApp {
    fn render(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        if !snap.images.is_empty()
            && !snap
                .images
                .iter()
                .any(|img| img.name == self.create_form.image_name)
        {
            self.create_form.image_name = snap.images[0].name.clone();
        }

        if !self.did_auto_select && !snap.instances.is_empty() {
            self.did_auto_select = true;
            let count = snap
                .instances
                .iter()
                .filter(|i| i.data_template.is_some())
                .count()
                .clamp(1, 4);
            self.groups.quick_select(&snap.instances, count);
        }

        if snap.last_refresh.is_some()
            && let Some(pid) = self.capture_pid.take()
        {
            self.tab = NavTab::Templates;
            let source = snap
                .live_status
                .values()
                .find(|g| pid != 0 && g.metrics.pid == Some(pid));
            match source {
                Some(g) if g.id == bridge::setup::STORE => {
                    self.tab = NavTab::Games;
                    self.games.source = g.id.clone();
                    if let Some([pkg]) = snap.source_games.get(&g.id).map(Vec::as_slice) {
                        self.games.package = pkg.clone();
                    }
                    self.message = Some("Choose Import game to share only the installer. Your Google account stays in play-store.".into());
                }
                Some(g)
                    if snap
                        .instances
                        .iter()
                        .any(|i| i.id == g.id && i.data_template.is_none()) =>
                {
                    self.capture_from(snap, Some(&g.id));
                }
                Some(g) => {
                    self.message = Some(format!(
                        "Use the original standalone instance for {}.",
                        g.id
                    ));
                }
                None => {
                    self.message = Some(
                        "Could not identify the focused instance. Choose a source in Templates."
                            .into(),
                    );
                }
            }
        }

        let scale = (ctx.screen_rect().width() / 1240.).clamp(0.78, 1.16);
        self.navigation(ctx, snap, scale);
        self.previews.update(
            ctx,
            snap,
            &self.compositor.socket_name,
            matches!(self.tab, NavTab::Home | NavTab::Instances),
        );
        self.protection_alerts(ctx, snap);
        self.footer(ctx, snap, scale);
        self.messages(ctx, snap);
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(BG_CANVAS))
            .show(ctx, |ui| {
                let height = ui.available_height();
                egui::ScrollArea::vertical()
                    .id_salt(self.tab)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        match self.tab {
                            NavTab::Home => self.home(ui, snap, scale, height),
                            NavTab::Games => self.game_library(ui, snap),
                            NavTab::Instances => self.instances(ui, snap),
                            NavTab::Templates => self.templates(ui, snap),
                            NavTab::Settings => self.render_settings_view(ui, snap),
                        }
                        ui.add_space(12.);
                    });
            });

        self.group_modal(ctx, snap);
        self.render_create_modal(ctx, snap);
        self.render_edit_modal(ctx, snap);
        self.render_capture_modal(ctx, snap);
        self.render_update_modal(ctx, snap);
        self.render_delete_confirm(ctx, snap);
    }
}

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ferrodroid_ui=info".into()),
        )
        .init();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("FerroDroid — Instance Manager")
        .with_inner_size([1240.0, 776.0])
        .with_min_inner_size([880.0, 580.0]);
    if let Some(icon) = assets::window_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "FerroDroid",
        options,
        Box::new(|cc| Ok(Box::new(FerroDroidApp::new(cc)))),
    )
}

#[cfg(test)]
mod tests;
