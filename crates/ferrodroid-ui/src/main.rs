mod assets;
mod bridge;
mod groups;
mod home;
mod library;
mod theme;
use groups::{GroupEditor, Groups, NextAction, Selection};

use assets::UiAssets;
use bridge::{BackendBridge, CompositorSettings, CreateBatchParams, UiAction, UiSnapshot};
use eframe::egui;
use egui::{Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use ferrodroid_core::{
    DevicePreset, InstanceConfig, LayoutMode, backend::InstanceState, doctor::CheckStatus,
};
use ferrodroid_images::ImageChannel;

use theme::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum NavTab {
    Home,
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

struct CaptureFormState {
    open: bool,
    name: String,
    source_instance: String,
    description: String,
    overwrite: bool,
}

impl Default for CaptureFormState {
    fn default() -> Self {
        Self {
            open: false,
            name: "mygame-base".into(),
            source_instance: "master".into(),
            description: "Patched shared game assets".into(),
            overwrite: false,
        }
    }
}

struct FerroDroidApp {
    bridge: BackendBridge,
    assets: UiAssets,
    tab: NavTab,
    groups: Groups,
    editor: Option<GroupEditor>,
    message: Option<String>,
    groups_read_only: bool,
    template_target: Option<String>,
    confirm_delete_template: Option<String>,
    compositor: CompositorSettings,
    create_form: CreateFormState,
    capture_form: CaptureFormState,
    editing_instance: Option<InstanceConfig>,
    confirm_delete_instance: Option<String>,
    did_auto_select: bool,
    dismissed_banner: Option<String>,
}

impl FerroDroidApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_launcher_theme(&cc.egui_ctx);
        let assets = UiAssets::load(&cc.egui_ctx);
        let bridge = BackendBridge::spawn(cc.egui_ctx.clone());
        Self::with_bridge(assets, bridge)
    }

    fn with_bridge(assets: UiAssets, bridge: BackendBridge) -> Self {
        let (groups, message) = match Groups::load(&bridge.paths.data_root) {
            Ok(groups) => (groups, None),
            Err(error) => (None, Some(format!("Groups are read-only. {error:#}"))),
        };
        Self {
            did_auto_select: groups.is_some(),
            groups: groups.unwrap_or_default(),
            groups_read_only: message.is_some(),
            message,
            editor: None,
            template_target: None,
            confirm_delete_template: None,
            bridge,
            assets,
            tab: NavTab::Home,
            compositor: CompositorSettings::default(),
            create_form: CreateFormState::default(),
            capture_form: CaptureFormState::default(),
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
    (1280, 720, "1280 × 720 (720p Recommended)"),
    (1600, 900, "1600 × 900 (HD+)"),
    (1920, 1080, "1920 × 1080 (Full HD)"),
    (960, 540, "960 × 540 (Ultra-Light)"),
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

        let scale = (ctx.screen_rect().width() / 1586.).clamp(0.725, 1.15);
        self.navigation(ctx, snap, scale);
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
                            NavTab::Instances => self.instances(ui, snap),
                            NavTab::Templates => self.templates(ui, snap),
                            NavTab::Settings => self.render_settings_view(ui, snap),
                        }
                        ui.add_space(12.);
                    });
            });

        self.group_modal(ctx, snap);
        self.render_create_modal(ctx, snap);
        self.render_edit_modal(ctx);
        self.render_capture_modal(ctx, snap);
        self.render_delete_confirm(ctx);
    }
}

impl FerroDroidApp {
    fn render_onboarding_wizard(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        let has_image = !snap.images.is_empty();
        let has_arm64 = snap.has_arm64_overlay;
        let is_busy = snap.busy_message.is_some();

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Quick Setup")
                    .font(bold(18.))
                    .color(TEXT_PRIMARY)
                    .strong(),
            );
            ui.label(
                RichText::new("Choose an image and create your first guest.")
                    .font(FontId::proportional(13.0))
                    .color(TEXT_MUTED),
            );
        });
        ui.add_space(12.0);

        let avail_w = ui.available_width();
        let cols = if avail_w >= 880.0 { 3 } else { 1 };
        let gap = 16.0;
        let card_w = (avail_w - gap * (cols as f32 - 1.0)) / cols as f32;
        let card_h = 200.0;

        let render_step_1 = |ui: &mut egui::Ui, app: &mut Self| {
            let border = if has_image {
                Color32::from_rgba_unmultiplied(52, 211, 153, 130)
            } else {
                Color32::from_rgba_unmultiplied(249, 115, 22, 160)
            };
            surface_card(border, BG_CARD).show(ui, |ui| {
                ui.set_min_height(card_h - 32.0);
                ui.horizontal(|ui| {
                    if has_image {
                        status_pill(ui, "✓ Installed", STATUS_ONLINE);
                    } else {
                        status_pill(ui, "Step 1", ACCENT_AMBER_LIGHT);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("~1.2 GB").color(TEXT_MUTED).small());
                    });
                });
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Android 13 Base Image")
                        .font(FontId::proportional(15.5))
                        .color(TEXT_PRIMARY)
                        .strong(),
                );
                ui.label(
                    RichText::new(
                        "LineageOS 20 (x86_64). Choose GAPPS for Google Play Store or Vanilla for clean AOSP.",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_SECONDARY),
                );
                ui.add_space(10.0);
                if let Some(img) = snap.images.first() {
                    ui.label(
                        RichText::new(format!("Ready: {}", img.name))
                            .font(FontId::proportional(11.5))
                            .color(STATUS_ONLINE),
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let gapps_btn = if !has_image {
                        primary_cta("Download GAPPS")
                    } else {
                        secondary_action("Re-download GAPPS")
                    };
                    if ui.add_enabled(!is_busy, gapps_btn).clicked() {
                        app.dismissed_banner = None;
                        app.bridge
                            .send(UiAction::DownloadBaseImage(ImageChannel::Gapps));
                    }
                    if ui
                        .add_enabled(!is_busy, secondary_action("Vanilla"))
                        .clicked()
                    {
                        app.dismissed_banner = None;
                        app.bridge
                            .send(UiAction::DownloadBaseImage(ImageChannel::Vanilla));
                    }
                });
            });
        };

        let render_step_2 = |ui: &mut egui::Ui, app: &mut Self| {
            let border = if has_arm64 {
                Color32::from_rgba_unmultiplied(52, 211, 153, 130)
            } else if has_image {
                Color32::from_rgba_unmultiplied(249, 115, 22, 160)
            } else {
                BORDER_HAIRLINE
            };
            surface_card(border, BG_CARD).show(ui, |ui| {
                ui.set_min_height(card_h - 32.0);
                ui.horizontal(|ui| {
                    if has_arm64 {
                        status_pill(ui, "✓ Ready", STATUS_ONLINE);
                    } else if has_image {
                        status_pill(ui, "Step 2", ACCENT_AMBER_LIGHT);
                    } else {
                        status_pill(ui, "Step 2", TEXT_SECONDARY);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("~70 MB").color(TEXT_MUTED).small());
                    });
                });
                ui.add_space(8.0);
                ui.label(
                    RichText::new("ARM64 Game Bridge")
                        .font(FontId::proportional(15.5))
                        .color(TEXT_PRIMARY)
                        .strong(),
                );
                ui.label(
                    RichText::new(
                        "Optional for x86 apps. Choose one bridge for games that require ARM translation.",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_SECONDARY),
                );
                ui.add_space(10.0);
                if has_arm64 {
                    ui.label(
                        RichText::new("ARM64 translation overlay installed")
                            .font(FontId::proportional(11.5))
                            .color(STATUS_ONLINE),
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let houdini_btn = if has_image && !has_arm64 {
                        primary_cta("Install Houdini")
                    } else {
                        secondary_action("Install Houdini")
                    };
                    if ui.add_enabled(!is_busy, houdini_btn).clicked() {
                        app.dismissed_banner = None;
                        app.bridge.send(UiAction::InstallArm64("houdini".into()));
                    }
                    if ui
                        .add_enabled(!is_busy, secondary_action("libndk"))
                        .clicked()
                    {
                        app.dismissed_banner = None;
                        app.bridge.send(UiAction::InstallArm64("ndk".into()));
                    }
                });
            });
        };

        let render_step_3 = |ui: &mut egui::Ui, app: &mut Self| {
            let border = if has_image && has_arm64 {
                Color32::from_rgba_unmultiplied(249, 115, 22, 160)
            } else {
                BORDER_HAIRLINE
            };
            surface_card(border, BG_CARD).show(ui, |ui| {
                ui.set_min_height(card_h - 32.0);
                ui.horizontal(|ui| {
                    if has_image && has_arm64 {
                        status_pill(ui, "Step 3 · Ready", ACCENT_AMBER_LIGHT);
                    } else {
                        status_pill(ui, "Step 3", TEXT_SECONDARY);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("Instant").color(TEXT_MUTED).small());
                    });
                });
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Create First Instance")
                        .font(FontId::proportional(15.5))
                        .color(TEXT_PRIMARY)
                        .strong(),
                );
                ui.label(
                    RichText::new(
                        "Install and patch a game in a master instance. Capture it before sign-in to share the files across guests.",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_SECONDARY),
                );
                ui.add_space(16.0);
                let btn = if has_image && has_arm64 {
                    primary_cta("+ Create Instance")
                } else {
                    secondary_action("+ Create Instance")
                };
                if ui
                    .add_enabled(has_image, btn)
                    .on_disabled_hover_text("Complete Step 1 (download Android 13 image) first.")
                    .clicked()
                {
                    app.create_form.base_name = "main".into();
                    app.create_form.count = 1;
                    app.create_form.template = None;
                    if let Some(img) = snap.images.first() {
                        app.create_form.image_name = img.name.clone();
                    }
                    app.create_form.open = true;
                }
            });
        };

        if cols == 3 {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(
                    Vec2::new(card_w, card_h),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| render_step_1(ui, self),
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(card_w, card_h),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| render_step_2(ui, self),
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(card_w, card_h),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| render_step_3(ui, self),
                );
            });
        } else {
            render_step_1(ui, self);
            ui.add_space(12.0);
            render_step_2(ui, self);
            ui.add_space(12.0);
            render_step_3(ui, self);
        }
    }

    fn render_settings_view(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(34, 14))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Display & Frame Pacing")
                        .font(bold(21.))
                        .color(TEXT_PRIMARY)
                        .strong(),
                );
                ui.label(
                    RichText::new(
                        "Applies to the next display opened during this launcher session.",
                    )
                    .color(TEXT_SECONDARY),
                );
                ui.add_space(10.0);
                surface_card(BORDER_HAIRLINE, BG_CARD).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    egui::Grid::new("launcher_settings_grid")
                        .num_columns(2)
                        .spacing([28.0, 12.0])
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("Default Window Mode (F9 switches live):")
                                    .color(TEXT_SECONDARY),
                            );
                            ui.horizontal(|ui| {
                                ui.selectable_value(
                                    &mut self.compositor.mode,
                                    LayoutMode::MultiGrid,
                                    "Multi-Grid",
                                );
                                ui.selectable_value(
                                    &mut self.compositor.mode,
                                    LayoutMode::SingleWindows,
                                    "Single Window",
                                );
                            });
                            ui.end_row();

                            ui.label(RichText::new("Focused Window FPS:").color(TEXT_SECONDARY));
                            ui.horizontal(|ui| {
                                for fps in [60u32, 90, 120] {
                                    ui.selectable_value(
                                        &mut self.compositor.focused_fps,
                                        fps,
                                        format!("{fps} FPS"),
                                    );
                                }
                            });
                            ui.end_row();

                            ui.label(
                                RichText::new("Eco Background FPS (F10):").color(TEXT_SECONDARY),
                            );
                            ui.horizontal(|ui| {
                                for fps in [5u32, 10, 15, 30] {
                                    ui.selectable_value(
                                        &mut self.compositor.eco_fps,
                                        fps,
                                        format!("{fps} FPS"),
                                    );
                                }
                            });
                            ui.end_row();
                        });
                });

                ui.add_space(20.0);
                ui.label(
                    RichText::new("Android Images & ARM64 Bridge")
                        .font(bold(21.))
                        .color(TEXT_PRIMARY)
                        .strong(),
                );
                ui.add_space(10.0);

                let is_busy = snap.busy_message.is_some();
                surface_card(BORDER_HAIRLINE, BG_CARD).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            let img_summary = if snap.images.is_empty() {
                                "No base image installed".to_string()
                            } else {
                                snap.images
                                    .iter()
                                    .map(|i| i.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            };
                            ui.label(RichText::new("Base Images").strong());
                            ui.label(RichText::new(img_summary).color(TEXT_SECONDARY).small());
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(!is_busy, secondary_action("Download Vanilla"))
                                .clicked()
                            {
                                self.dismissed_banner = None;
                                self.bridge
                                    .send(UiAction::DownloadBaseImage(ImageChannel::Vanilla));
                            }
                            if ui
                                .add_enabled(!is_busy, secondary_action("Download GAPPS"))
                                .clicked()
                            {
                                self.dismissed_banner = None;
                                self.bridge
                                    .send(UiAction::DownloadBaseImage(ImageChannel::Gapps));
                            }
                        });
                    });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);

                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new("ARM64 Translation Layer").strong());
                            let arm_txt = if snap.has_arm64_overlay {
                                "Installed (ready for ARM64 mobile games)"
                            } else {
                                "Not installed yet"
                            };
                            ui.label(
                                RichText::new(arm_txt)
                                    .color(if snap.has_arm64_overlay {
                                        STATUS_ONLINE
                                    } else {
                                        TEXT_MUTED
                                    })
                                    .small(),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(!is_busy, secondary_action("Install libndk"))
                                .clicked()
                            {
                                self.dismissed_banner = None;
                                self.bridge.send(UiAction::InstallArm64("ndk".into()));
                            }
                            if ui
                                .add_enabled(!is_busy, secondary_action("Install Houdini"))
                                .clicked()
                            {
                                self.dismissed_banner = None;
                                self.bridge.send(UiAction::InstallArm64("houdini".into()));
                            }
                        });
                    });
                });

                ui.add_space(20.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("System Diagnostics")
                            .font(bold(21.))
                            .color(TEXT_PRIMARY)
                            .strong(),
                    );
                    if ui.add(secondary_action("Re-check")).clicked() {
                        self.dismissed_banner = None;
                        self.bridge.send(UiAction::RunDoctor);
                    }
                });
                ui.add_space(10.0);

                surface_card(BORDER_HAIRLINE, BG_CARD).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    if let Some(ref doc) = snap.doctor {
                        ui.label(
                            RichText::new(format!(
                                "Linux {}  ·  {} CPU Threads  ·  {} GB free / {} GB RAM",
                                doc.kernel_release,
                                doc.cpu_threads,
                                doc.available_ram_mb / 1024,
                                doc.total_ram_mb / 1024,
                            ))
                            .color(TEXT_SECONDARY)
                            .small(),
                        );
                        ui.add_space(10.0);
                        for chk in &doc.checks {
                            ui.horizontal(|ui| {
                                match chk.status {
                                    CheckStatus::Pass => status_pill(ui, "PASS", STATUS_ONLINE),
                                    CheckStatus::Warn => status_pill(ui, "WARN", STATUS_ECO),
                                    CheckStatus::Fail => status_pill(ui, "FAIL", STATUS_DANGER),
                                }
                                ui.label(RichText::new(&chk.name).strong());
                                ui.label(RichText::new(&chk.detail).color(TEXT_MUTED).small());
                            });
                        }
                    } else {
                        ui.label("Running system checks...");
                    }
                });
            });
    }

    fn render_create_modal(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        if !self.create_form.open {
            return;
        }
        let mut open = self.create_form.open;
        let mut submit = false;
        let mut cancel = false;

        egui::Window::new("Create Android Instance(s)")
            .open(&mut open)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .fixed_size(Vec2::new(470.0, 390.0))
            .show(ctx, |ui| {
                egui::Grid::new("create_inst_grid")
                    .num_columns(2)
                    .spacing([16.0, 12.0])
                    .show(ui, |ui| {
                        ui.label("Name / Prefix:");
                        ui.text_edit_singleline(&mut self.create_form.base_name);
                        ui.end_row();

                        ui.label("Count:");
                        ui.horizontal(|ui| {
                            ui.add(egui::Slider::new(&mut self.create_form.count, 1..=8));
                            if self.create_form.count > 1 {
                                ui.label(
                                    RichText::new(format!(
                                        "{}-1 .. {}-{}",
                                        self.create_form.base_name,
                                        self.create_form.base_name,
                                        self.create_form.count
                                    ))
                                    .color(TEXT_MUTED)
                                    .small(),
                                );
                            }
                        });
                        ui.end_row();

                        ui.label("Game Template:");
                        let current_tpl = self
                            .create_form
                            .template
                            .clone()
                            .unwrap_or_else(|| "None (Standalone)".into());
                        egui::ComboBox::from_id_salt("create_tpl_combo")
                            .selected_text(current_tpl)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.create_form.template,
                                    None,
                                    "None (Standalone)",
                                );
                                for t in &snap.templates {
                                    ui.selectable_value(
                                        &mut self.create_form.template,
                                        Some(t.name.clone()),
                                        if t.sanitized_identity {
                                            t.name.clone()
                                        } else {
                                            format!("{} (may include logins)", t.name)
                                        },
                                    );
                                }
                            });
                        ui.end_row();

                        ui.label("Device Profile:");
                        egui::ComboBox::from_id_salt("create_preset_combo")
                            .selected_text(preset_label(self.create_form.preset))
                            .show_ui(ui, |ui| {
                                for p in [
                                    DevicePreset::RogPhone8,
                                    DevicePreset::GalaxyS24Ultra,
                                    DevicePreset::Pixel8Pro,
                                    DevicePreset::OnePlus12,
                                ] {
                                    ui.selectable_value(
                                        &mut self.create_form.preset,
                                        p,
                                        preset_label(p),
                                    );
                                }
                            });
                        ui.end_row();

                        ui.label("Resolution:");
                        egui::ComboBox::from_id_salt("create_res_combo")
                            .selected_text(RESOLUTIONS[self.create_form.res_idx].2)
                            .show_ui(ui, |ui| {
                                for (i, &(_, _, label)) in RESOLUTIONS.iter().enumerate() {
                                    ui.selectable_value(&mut self.create_form.res_idx, i, label);
                                }
                            });
                        ui.end_row();

                        ui.label("Max RAM:");
                        ui.add(
                            egui::Slider::new(&mut self.create_form.ram_max_mb, 2048..=8192)
                                .step_by(512.0)
                                .suffix(" MB"),
                        );
                        ui.end_row();

                        ui.label("ARM64 Engine:");
                        ui.horizontal(|ui| {
                            ui.selectable_value(
                                &mut self.create_form.arm_bridge,
                                "libhoudini.so".to_string(),
                                "Houdini (Recommended)",
                            );
                            ui.selectable_value(
                                &mut self.create_form.arm_bridge,
                                "libndk_translation.so".to_string(),
                                "NDK",
                            );
                        });
                        ui.end_row();
                    });

                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    if ui.add(primary_cta("Create")).clicked() {
                        submit = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        self.create_form.open = open && !cancel;
        if submit && !self.create_form.base_name.trim().is_empty() {
            let (w, h, _) = RESOLUTIONS[self.create_form.res_idx];
            if let Some(tpl) = snap
                .templates
                .iter()
                .find(|t| Some(&t.name) == self.create_form.template.as_ref())
            {
                self.create_form.image_name.clone_from(&tpl.base_image);
            }
            self.dismissed_banner = None;
            self.bridge.send(UiAction::CreateBatch(CreateBatchParams {
                base_name: self.create_form.base_name.clone(),
                count: self.create_form.count,
                image_name: self.create_form.image_name.clone(),
                template: self.create_form.template.clone(),
                preset: self.create_form.preset,
                width: w,
                height: h,
                dpi: self.create_form.dpi,
                ram_max_mb: self.create_form.ram_max_mb,
                cpu_quota_percent: self.create_form.cpu_quota,
                eco_fps: self.create_form.eco_fps,
                arm_bridge: self.create_form.arm_bridge.clone(),
            }));
            self.create_form.open = false;
            self.tab = NavTab::Instances;
        }
    }

    fn render_edit_modal(&mut self, ctx: &egui::Context) {
        let Some(mut cfg) = self.editing_instance.clone() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let mut cancel = false;

        egui::Window::new(format!("Settings — {}", cfg.id))
            .open(&mut open)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .fixed_size(Vec2::new(470.0, 360.0))
            .show(ctx, |ui| {
                egui::Grid::new("edit_inst_grid")
                    .num_columns(2)
                    .spacing([16.0, 12.0])
                    .show(ui, |ui| {
                        ui.label("Resolution:");
                        ui.horizontal(|ui| {
                            for &(w, h, _) in RESOLUTIONS {
                                let selected = cfg.display.width == w && cfg.display.height == h;
                                if ui.selectable_label(selected, format!("{w}×{h}")).clicked() {
                                    cfg.display.width = w;
                                    cfg.display.height = h;
                                }
                            }
                        });
                        ui.end_row();

                        ui.label("Display DPI:");
                        ui.horizontal(|ui| {
                            for dpi in [160u32, 200, 240] {
                                ui.selectable_value(&mut cfg.display.dpi, dpi, format!("{dpi}"));
                            }
                        });
                        ui.end_row();

                        ui.label("Max RAM:");
                        ui.add(
                            egui::Slider::new(&mut cfg.resources.memory_max_mb, 1536..=8192)
                                .step_by(512.0)
                                .suffix(" MB"),
                        );
                        ui.end_row();

                        ui.label("CPU Quota:");
                        ui.add(
                            egui::Slider::new(&mut cfg.resources.cpu_quota_percent, 0..=800)
                                .step_by(50.0)
                                .suffix("% (0=unlimited)"),
                        );
                        ui.end_row();

                        ui.label("Eco Background FPS:");
                        ui.horizontal(|ui| {
                            for fps in [5u32, 10, 15, 30] {
                                ui.selectable_value(
                                    &mut cfg.eco_mode.background_fps,
                                    fps,
                                    format!("{fps}"),
                                );
                            }
                        });
                        ui.end_row();

                        ui.label("ARM64 Engine:");
                        let mut bridge = cfg
                            .extra_props
                            .get("ro.dalvik.vm.native.bridge")
                            .cloned()
                            .unwrap_or_else(|| "libhoudini.so".into());
                        ui.horizontal(|ui| {
                            ui.selectable_value(
                                &mut bridge,
                                "libhoudini.so".into(),
                                "Houdini (Recommended)",
                            );
                            ui.selectable_value(&mut bridge, "libndk_translation.so".into(), "NDK");
                        });
                        cfg.extra_props
                            .insert("ro.dalvik.vm.native.bridge".into(), bridge);
                        ui.end_row();

                        ui.label(RichText::new("Network / ADB:").color(TEXT_MUTED));
                        ui.label(
                            RichText::new(format!(
                                "IP {}  ·  ADB :{}",
                                cfg.network.ip_address(),
                                cfg.network.adb_port()
                            ))
                            .color(TEXT_MUTED)
                            .small(),
                        );
                        ui.end_row();
                    });

                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    if ui.add(primary_cta("Save Changes")).clicked() {
                        save = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        if save {
            cfg.resources.memory_high_mb = (cfg.resources.memory_max_mb * 3 / 4).max(1024);
            self.dismissed_banner = None;
            self.bridge.send(UiAction::SaveInstanceConfig(cfg));
            self.editing_instance = None;
        } else if open && !cancel {
            self.editing_instance = Some(cfg);
        } else {
            self.editing_instance = None;
        }
    }

    fn render_capture_modal(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        if !self.capture_form.open {
            return;
        }
        let mut open = self.capture_form.open;
        let mut submit = false;
        let mut cancel = false;

        egui::Window::new("Capture Shared Game Template")
            .open(&mut open)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .fixed_size(Vec2::new(450.0, 250.0))
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Stop the source before capture. Use a pre-login installation. Cleanup only covers known account files.")
                        .color(STATUS_ECO)
                        .small(),
                );
                ui.add_space(8.0);

                egui::Grid::new("capture_tpl_grid")
                    .num_columns(2)
                    .spacing([14.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("Source Instance:");
                        egui::ComboBox::from_id_salt("capture_src_combo")
                            .selected_text(&self.capture_form.source_instance)
                            .show_ui(ui, |ui| {
                                for inst in &snap.instances {
                                    if inst.data_template.is_none() {
                                        ui.selectable_value(
                                            &mut self.capture_form.source_instance,
                                            inst.id.clone(),
                                            &inst.id,
                                        );
                                    }
                                }
                            });
                        ui.end_row();

                        ui.label("Template Name:");
                        ui.text_edit_singleline(&mut self.capture_form.name);
                        ui.end_row();

                        ui.label("Description:");
                        ui.text_edit_singleline(&mut self.capture_form.description);
                        ui.end_row();

                        ui.label("Overwrite:");
                        ui.checkbox(
                            &mut self.capture_form.overwrite,
                            "Replace existing template",
                        );
                        ui.end_row();
                    });

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui.add(primary_cta("Capture Template")).clicked() {
                        submit = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        self.capture_form.open = open && !cancel;
        if submit && !self.capture_form.name.trim().is_empty() {
            self.dismissed_banner = None;
            self.bridge.send(UiAction::CaptureTemplate {
                name: self.capture_form.name.trim().to_string(),
                source_instance: self.capture_form.source_instance.clone(),
                description: self.capture_form.description.clone(),
                overwrite: self.capture_form.overwrite,
            });
            self.capture_form.open = false;
        }
    }

    fn render_delete_confirm(&mut self, ctx: &egui::Context) {
        let Some(target) = self.confirm_delete_instance.clone() else {
            return;
        };
        let mut keep_open = true;

        egui::Window::new("Delete instance?")
            .open(&mut keep_open)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(format!(
                    "Permanently delete `{target}` and its local diff data?"
                ));
                ui.label(
                    RichText::new("Shared game templates will not be affected.")
                        .color(TEXT_MUTED)
                        .small(),
                );
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui.add(danger_action("Delete Permanently")).clicked() {
                        self.dismissed_banner = None;
                        self.bridge.send(UiAction::DeleteInstance(target.clone()));
                        self.confirm_delete_instance = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_delete_instance = None;
                    }
                });
            });

        if !keep_open {
            self.confirm_delete_instance = None;
        }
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
        .with_title("FerroDroid — Android Gaming Hub")
        .with_inner_size([1240.0, 776.0])
        .with_min_inner_size([880.0, 580.0]);
    if let Some(icon) = UiAssets::window_icon() {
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
