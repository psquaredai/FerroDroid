use super::*;
use egui::Ui;

fn row(ui: &mut Ui, title: &str, detail: &str, controls: impl FnOnce(&mut Ui)) {
    let compact = ui.available_width() < 680.;
    let copy = |ui: &mut Ui| {
        ui.spacing_mut().item_spacing.y = 4.;
        ui.label(RichText::new(title).font(bold(16.)));
        ui.colored_label(TEXT_SECONDARY, detail);
    };
    if compact {
        ui.scope(copy);
        ui.horizontal_wrapped(controls);
    } else {
        ui.horizontal(|ui| {
            let width = ui.available_width() - 337.;
            ui.vertical(|ui| {
                ui.set_width(width);
                copy(ui);
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), controls);
        });
    }
}

fn section(ui: &mut Ui, title: &str) {
    ui.add_space(8.);
    ui.label(RichText::new(title).font(bold(20.)));
}

impl FerroDroidApp {
    fn downloads(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        let ready = snap.busy_message.is_none();
        let image = if snap.images.is_empty() {
            "Choose GApps for Google Play or Vanilla for Android without Google apps.".into()
        } else {
            snap.images
                .iter()
                .map(|img| img.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let bridge = if snap.has_arm64_overlay {
            "ARM translation is installed."
        } else {
            "Install one bridge for ARM games. Optional for x86 apps."
        };
        surface_card(BORDER_HAIRLINE, BG_CARD).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            row(ui, "Android 13 image", &image, |ui| {
                for (name, channel) in [
                    ("Download Vanilla", ImageChannel::Vanilla),
                    ("Download GApps", ImageChannel::Gapps),
                ] {
                    if ui.add_enabled(ready, secondary_action(name)).clicked() {
                        self.dispatch(UiAction::DownloadBaseImage(channel));
                    }
                }
            });
            ui.separator();
            row(ui, "ARM translation", bridge, |ui| {
                for (name, kind) in [("Install libndk", "ndk"), ("Install Houdini", "houdini")] {
                    if ui.add_enabled(ready, secondary_action(name)).clicked() {
                        self.dispatch(UiAction::InstallArm64(kind.into()));
                    }
                }
            });
        });
    }

    pub(super) fn render_onboarding_wizard(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        self.downloads(ui, snap);
        section(ui, "Your first instance");
        ui.colored_label(TEXT_SECONDARY,"Create a standalone instance. To share a game later, install it and capture a template before signing in.");
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !snap.images.is_empty() && snap.busy_message.is_none(),
                    primary_cta("+ Create instance"),
                )
                .clicked()
            {
                self.create_form = CreateFormState {
                    open: true,
                    base_name: "main".into(),
                    image_name: snap.images[0].name.clone(),
                    ..Default::default()
                };
            }
            if snap.images.is_empty() {
                ui.colored_label(TEXT_MUTED, "Download an Android image first.");
            }
        });
    }

    pub(super) fn render_settings_view(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(30, 24))
            .show(ui, |ui| {
                ui.label(RichText::new("Settings").font(bold(26.)));
                ui.colored_label(
                    TEXT_SECONDARY,
                    "Display preferences apply to the next window opened during this session.",
                );
                surface_card(BORDER_HAIRLINE, BG_CARD).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    egui::Grid::new("display_preferences")
                        .spacing([18., 9.])
                        .show(ui, |ui| {
                            ui.label("Display mode");
                            ui.horizontal(|ui| {
                                ui.selectable_value(
                                    &mut self.compositor.mode,
                                    LayoutMode::MultiGrid,
                                    "Grid",
                                );
                                ui.selectable_value(
                                    &mut self.compositor.mode,
                                    LayoutMode::SingleWindows,
                                    "Single view",
                                );
                                ui.colored_label(TEXT_MUTED, "F9");
                            });
                            ui.end_row();
                            ui.label("Focused FPS");
                            ui.horizontal(|ui| {
                                for fps in [60, 90, 120] {
                                    ui.selectable_value(
                                        &mut self.compositor.focused_fps,
                                        fps,
                                        format!("{fps} FPS"),
                                    );
                                }
                            });
                            ui.end_row();
                            ui.label("Eco background FPS");
                            ui.horizontal(|ui| {
                                for fps in [5, 10, 15, 30] {
                                    ui.selectable_value(
                                        &mut self.compositor.eco_fps,
                                        fps,
                                        format!("{fps} FPS"),
                                    );
                                }
                                ui.colored_label(TEXT_MUTED, "F10");
                            });
                            ui.end_row();
                        });
                });
                section(ui, "Android components");
                self.downloads(ui, snap);
                ui.add_space(10.);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("System diagnostics").font(bold(20.)));
                    if ui
                        .add_enabled(snap.busy_message.is_none(), secondary_action("Check again"))
                        .clicked()
                    {
                        self.dispatch(UiAction::RunDoctor);
                    }
                });
                let Some(report) = &snap.doctor else {
                    ui.spinner();
                    return;
                };
                ui.colored_label(
                    TEXT_SECONDARY,
                    format!(
                        "Linux {}  ·  {} CPU threads  ·  {} available of {}",
                        report.kernel_release,
                        report.cpu_threads,
                        format_ram_compact(report.available_ram_mb),
                        format_ram_compact(report.total_ram_mb)
                    ),
                );
                for check in &report.checks {
                    ui.separator();
                    ui.horizontal(|ui| {
                        match check.status {
                            CheckStatus::Pass => status_pill(ui, "Pass", STATUS_ONLINE),
                            CheckStatus::Warn => status_pill(ui, "Check", STATUS_ECO),
                            CheckStatus::Fail => status_pill(ui, "Failed", STATUS_DANGER),
                        }
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 4.;
                            ui.label(RichText::new(&check.name).font(bold(15.)));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&check.detail).color(TEXT_SECONDARY),
                                )
                                .wrap(),
                            );
                        });
                    });
                }
            });
    }
}
