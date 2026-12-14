use super::*;
use egui::Ui;
use ferrodroid_core::{config::sanitize_id, validation::validate_instance_id};

fn field(ui: &mut Ui, label: &str, body: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(egui::vec2(145., 30.), Sense::hover());
        ui.painter().text(
            r.left_center(),
            egui::Align2::LEFT_CENTER,
            label,
            FontId::proportional(14.),
            TEXT_SECONDARY,
        );
        body(ui);
    });
}

fn input(ui: &mut Ui, value: &mut String, hint: &str) {
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .desired_width(276.)
            .margin(egui::Margin::symmetric(8, 6)),
    );
}

fn choice(ui: &mut Ui, id: &str, selected: &str, items: impl FnOnce(&mut Ui)) {
    egui::ComboBox::from_id_salt(id)
        .width(292.)
        .truncate()
        .selected_text(selected)
        .show_ui(ui, |ui| {
            ui.set_max_width(315.);
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            items(ui)
        });
}

fn bridge_picker(ui: &mut Ui, value: &mut String) {
    for (id, name) in [
        ("libhoudini.so", "Houdini"),
        ("libndk_translation.so", "libndk"),
    ] {
        ui.selectable_value(value, id.into(), name);
    }
}

fn actions(ui: &mut Ui, name: &str, enabled: bool, cancel: &mut bool) -> bool {
    ui.separator();
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let submit = ui.add_enabled(enabled, primary_cta(name)).clicked();
        *cancel = ui.add(secondary_action("Cancel")).clicked();
        submit
    })
    .inner
}

fn valid_name(name: &str) -> Option<String> {
    if !name.bytes().any(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let id = sanitize_id(name.trim());
    validate_instance_id(&id).ok().map(|_| id)
}

fn create_error(form: &CreateFormState, snap: &UiSnapshot) -> Option<String> {
    if let Some(name) = &form.template
        && !snap.templates.iter().any(|t| t.name == *name)
    {
        return Some("Choose an available template.".into());
    }
    let Some(base) = valid_name(&form.base_name) else {
        return Some("Enter a name with at least one letter or number.".into());
    };
    for i in 1..=form.count {
        let id = if form.count == 1 {
            base.clone()
        } else {
            format!("{base}-{i}")
        };
        if validate_instance_id(&id).is_err() {
            return Some("Shorten the name to leave room for the instance number.".into());
        }
        if snap.instances.iter().any(|inst| inst.id == id) {
            return Some(format!("{id} already exists. Choose another name."));
        }
    }
    None
}

pub(super) fn stopped(snap: &UiSnapshot, id: &str) -> bool {
    (!snap.daemon_online || snap.status_available)
        && snap
            .live_status
            .get(id)
            .is_none_or(|g| g.state == InstanceState::Stopped)
}

fn running_source(snap: &UiSnapshot, id: &str) -> Option<u32> {
    let guest = snap.live_status.get(id)?;
    (snap.daemon_online
        && snap.status_available
        && guest.state == InstanceState::Running
        && guest.recovery.is_none())
    .then_some(guest.metrics.pid)?
}

pub(super) fn can_capture(snap: &UiSnapshot, cfg: &InstanceConfig) -> bool {
    cfg.id != bridge::setup::STORE
        && cfg.data_template.is_none()
        && (stopped(snap, &cfg.id) || running_source(snap, &cfg.id).is_some())
}

fn capture_name(snap: &UiSnapshot, source: &str) -> String {
    if source.is_empty() {
        String::new()
    } else if let Some([pkg]) = snap.source_games.get(source).map(Vec::as_slice)
        && let Some(game) = game_profile::by_package(pkg)
    {
        format!("{}-base", game.id)
    } else {
        format!("{source}-base")
    }
}

impl FerroDroidApp {
    pub(super) fn capture_from(&mut self, snap: &UiSnapshot, source: Option<&str>) {
        let source = source
            .or_else(|| {
                snap.instances
                    .iter()
                    .filter(|i| can_capture(snap, i))
                    .min_by_key(|i| !stopped(snap, &i.id))
                    .map(|i| i.id.as_str())
            })
            .unwrap_or("");
        self.capture_form = CaptureFormState {
            open: true,
            source_instance: source.into(),
            name: capture_name(snap, source),
            description: String::new(),
            overwrite: false,
        };
    }

    pub(super) fn render_create_modal(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let form = &mut self.create_form;
        if !form.open {
            return;
        }
        let mut submit = false;
        let mut cancel = false;
        let close = dialog(ctx, "new_instance", "New instance", 460., |ui| {
            field(ui, "Name", |ui| {
                input(ui, &mut form.base_name, "Instance name")
            });
            field(ui, "Count", |ui| {
                ui.add(egui::Slider::new(&mut form.count, 1..=8));
            });
            let previous = form.template.clone();
            field(ui, "Game template", |ui| {
                let current = form.template.as_deref().unwrap_or("Standalone").to_owned();
                choice(ui, "template", &current, |ui| {
                    ui.selectable_value(&mut form.template, None, "Standalone");
                    for tpl in &snap.templates {
                        ui.selectable_value(&mut form.template, Some(tpl.name.clone()), &tpl.name);
                    }
                });
            });
            let template = snap
                .templates
                .iter()
                .find(|t| Some(&t.name) == form.template.as_ref());
            if let Some(tpl) = template {
                if previous != form.template
                    && let Some(game) = tpl.single_game()
                {
                    form.apply_game(game);
                }
                if tpl.installer_sha256.is_some() {
                    ui.colored_label(
                        TEXT_SECONDARY,
                        "Fresh Android data. The game installs on first launch.",
                    );
                } else if tpl.sanitized_identity {
                    ui.colored_label(
                        TEXT_SECONDARY,
                        "Profiles share the template. Each keeps its own changes.",
                    );
                } else {
                    ui.colored_label(
                        STATUS_ECO,
                        "This template may copy saved logins into each new profile.",
                    );
                }
            } else {
                field(ui, "Android image", |ui| {
                    let current = if snap.images.is_empty() {
                        "No image installed".into()
                    } else {
                        form.image_name.clone()
                    };
                    choice(ui, "image", &current, |ui| {
                        for image in &snap.images {
                            ui.selectable_value(
                                &mut form.image_name,
                                image.name.clone(),
                                &image.name,
                            );
                        }
                        if snap.images.is_empty() {
                            ui.label("Download an image in Settings.");
                        }
                    });
                });
            }
            field(ui, "Device", |ui| {
                choice(ui, "device", preset_label(form.preset), |ui| {
                    for p in [
                        DevicePreset::RogPhone8,
                        DevicePreset::GalaxyS24Ultra,
                        DevicePreset::Pixel8Pro,
                        DevicePreset::OnePlus12,
                    ] {
                        ui.selectable_value(&mut form.preset, p, preset_label(p));
                    }
                });
            });
            field(ui, "Resolution", |ui| {
                choice(ui, "resolution", RESOLUTIONS[form.res_idx].2, |ui| {
                    for (i, &(_, _, label)) in RESOLUTIONS.iter().enumerate() {
                        ui.selectable_value(&mut form.res_idx, i, label);
                    }
                });
            });
            field(ui, "RAM per instance", |ui| {
                ui.add(
                    egui::Slider::new(&mut form.ram_max_mb, 2048..=8192)
                        .step_by(512.)
                        .suffix(" MiB"),
                );
            });
            field(ui, "ARM translation", |ui| {
                bridge_picker(ui, &mut form.arm_bridge)
            });
            let error = create_error(form, snap);
            if let Some(message) = &error {
                ui.colored_label(STATUS_ECO, message);
            } else if snap.images.is_empty() {
                ui.colored_label(
                    STATUS_ECO,
                    "Download an Android image in Settings before launching.",
                );
            } else if let Some(id) = valid_name(&form.base_name) {
                let hint = if form.count == 1 {
                    format!("Instance ID   {id}")
                } else {
                    format!("Instance IDs   {id}-1   …   {id}-{}", form.count)
                };
                ui.add(egui::Label::new(RichText::new(hint).color(TEXT_MUTED)).truncate());
            }
            let label = if form.count == 1 {
                "Create".into()
            } else {
                format!("Create {} instances", form.count)
            };
            submit = actions(
                ui,
                &label,
                error.is_none() && snap.busy_message.is_none(),
                &mut cancel,
            );
        });
        form.open = !close && !cancel && !submit;
        if submit {
            let (width, height, _) = RESOLUTIONS[form.res_idx];
            let template = snap
                .templates
                .iter()
                .find(|t| Some(&t.name) == form.template.as_ref());
            let image = template.map_or(&form.image_name, |t| &t.base_image);
            let params = CreateBatchParams {
                base_name: form.base_name.clone(),
                count: form.count,
                image_name: image.clone(),
                template: form.template.clone(),
                preset: form.preset,
                width,
                height,
                dpi: form.dpi,
                ram_max_mb: form.ram_max_mb,
                cpu_quota_percent: form.cpu_quota,
                eco_fps: form.eco_fps,
                arm_bridge: form.arm_bridge.clone(),
            };
            self.dispatch(UiAction::CreateBatch(params));
            if let Some(tpl) =
                template.filter(|t| t.games().next().is_some() && t.sanitized_identity)
            {
                if self.tab != NavTab::Games {
                    self.template_target = Some(tpl.name.clone());
                    self.tab = NavTab::Templates;
                }
            } else {
                self.tab = NavTab::Instances;
            }
        }
    }
    pub(super) fn render_edit_modal(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let Some(mut cfg) = self.editing_instance.take() else {
            return;
        };
        let mut save = false;
        let mut cancel = false;
        let close = dialog(ctx, "instance_settings", "Instance settings", 460., |ui| {
            ui.add(egui::Label::new(RichText::new(&cfg.id).font(bold(17.))).truncate());
            field(ui, "Resolution", |ui| {
                let current = format!("{} × {}", cfg.display.width, cfg.display.height);
                choice(ui, "edit_res", &current, |ui| {
                    for &(w, h, label) in RESOLUTIONS {
                        if ui
                            .selectable_label(
                                cfg.display.width == w && cfg.display.height == h,
                                label,
                            )
                            .clicked()
                        {
                            cfg.display.width = w;
                            cfg.display.height = h;
                        }
                    }
                });
            });
            field(ui, "Display density", |ui| {
                for dpi in [160, 200, 240] {
                    ui.selectable_value(&mut cfg.display.dpi, dpi, format!("{dpi} dpi"));
                }
            });
            field(ui, "RAM limit", |ui| {
                if ui
                    .add(
                        egui::Slider::new(&mut cfg.resources.memory_max_mb, 1536..=8192)
                            .clamping(egui::SliderClamping::Never)
                            .step_by(512.)
                            .suffix(" MiB"),
                    )
                    .changed()
                {
                    let max = cfg.resources.memory_max_mb;
                    cfg.resources.memory_high_mb = max.saturating_mul(3) / 4;
                }
            });
            field(ui, "CPU quota", |ui| {
                ui.add(
                    egui::Slider::new(&mut cfg.resources.cpu_quota_percent, 0..=800)
                        .clamping(egui::SliderClamping::Never)
                        .step_by(50.)
                        .suffix("%"),
                );
            });
            field(ui, "Eco mode", |ui| {
                for fps in [5, 10, 15, 30] {
                    ui.selectable_value(&mut cfg.eco_mode.background_fps, fps, format!("{fps}"));
                }
                ui.colored_label(TEXT_MUTED, "FPS");
            });
            field(ui, "ARM translation", |ui| {
                let key = "ro.dalvik.vm.native.bridge";
                let original = cfg
                    .extra_props
                    .get(key)
                    .map_or("libhoudini.so", String::as_str);
                let mut value = original.to_owned();
                ui.add_enabled_ui(cfg.enable_arm_translation, |ui| {
                    bridge_picker(ui, &mut value)
                });
                if value != original {
                    cfg.extra_props.insert(key.into(), value);
                }
            });
            ui.colored_label(
                TEXT_MUTED,
                format!(
                    "IP  {}     ·     ADB port  {}",
                    cfg.network.ip_address(),
                    cfg.network.adb_port()
                ),
            );
            let can_save = snap.busy_message.is_none()
                && stopped(snap, &cfg.id)
                && snap.instances.iter().any(|i| i.id == cfg.id);
            if can_save {
                ui.colored_label(
                    TEXT_SECONDARY,
                    "A CPU quota of 100% is one core. Set it to 0 for no limit.",
                );
            } else {
                ui.colored_label(STATUS_ECO, "Check the instance is stopped before saving.");
            }
            save = actions(ui, "Save changes", can_save, &mut cancel);
        });
        if save {
            self.dispatch(UiAction::SaveInstanceConfig(cfg));
        } else if !close && !cancel {
            self.editing_instance = Some(cfg);
        }
    }

    pub(super) fn render_capture_modal(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let form = &mut self.capture_form;
        if !form.open {
            return;
        }
        let mut submit = false;
        let mut cancel = false;
        let mut library_game = None;
        let close = dialog(ctx, "capture_template", "Capture template", 460., |ui| {
            ui.colored_label(TEXT_SECONDARY, "This copies the standalone instance’s Android data. Finish all downloads and save your progress first.");
            let sources: Vec<_> = snap
                .instances
                .iter()
                .filter(|i| can_capture(snap, i))
                .collect();
            field(ui, "Source instance", |ui| {
                let current = if form.source_instance.is_empty() {
                    "Choose source".to_owned()
                } else {
                    form.source_instance.clone()
                };
                choice(ui, "source", &current, |ui| {
                    for source in &sources {
                        if ui
                            .selectable_value(
                                &mut form.source_instance,
                                source.id.clone(),
                                &source.id,
                            )
                            .changed()
                        {
                            form.overwrite = false;
                            if form.name.is_empty() || form.name == capture_name(snap, &current) {
                                form.name = capture_name(snap, &source.id);
                            }
                        }
                    }
                    if sources.is_empty() {
                        ui.label("No available standalone instances");
                    }
                });
            });
            if let Some(packages) = snap.source_games.get(&form.source_instance) {
                for game in packages.iter().filter_map(|p| game_profile::by_package(p)) {
                    if ui
                        .link(format!("Import {} APKs only in Game library", game.name))
                        .clicked()
                    {
                        library_game = Some(game.package.clone());
                    }
                    let detail = if game.shared.is_empty() {
                        "Keep APKs and OBBs. Game downloads may be required again."
                    } else {
                        "Keep recognized downloads and remove local profile data from the copy."
                    };
                    ui.colored_label(
                        TEXT_SECONDARY,
                        format!("{} · {} · {detail}", game.name, game.status.label()),
                    );
                }
            }
            ui.colored_label(
                STATUS_ECO,
                "Other apps may retain logins. Check a fresh profile before using it.",
            );
            let running = running_source(snap, &form.source_instance).is_some();
            if running {
                ui.colored_label(
                    STATUS_ECO,
                    format!(
                        "{} will stop before capture and stay stopped.",
                        form.source_instance
                    ),
                );
            }
            field(ui, "Template name", |ui| {
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut form.name)
                            .hint_text("game-base")
                            .desired_width(276.)
                            .margin(egui::Margin::symmetric(8, 6)),
                    )
                    .changed()
                {
                    form.overwrite = false;
                }
            });
            field(ui, "Description", |ui| {
                input(ui, &mut form.description, "Optional")
            });
            let id = valid_name(&form.name);
            let existing = snap.templates.iter().find(|t| Some(&t.name) == id.as_ref());
            let mut ready = sources.iter().any(|s| s.id == form.source_instance) && id.is_some();
            if !ready {
                ui.colored_label(
                    STATUS_ECO,
                    if sources.is_empty() {
                        "Stop a standalone instance to use it as the source."
                    } else {
                        "Choose a standalone source and enter a valid template name."
                    },
                );
            } else if existing.is_some_and(|t| t.installer_sha256.is_some()) {
                ready = false;
                ui.colored_label(
                    STATUS_ECO,
                    "This installation belongs to Game library. Choose another name.",
                );
            } else if let Some(tpl) = existing {
                let in_use = snap
                    .instances
                    .iter()
                    .any(|i| i.data_template.as_ref() == Some(&tpl.name) && !stopped(snap, &i.id));
                ui.colored_label(
                    STATUS_ECO,
                    if in_use {
                        "Stop all profiles using this template before replacing it."
                    } else {
                        "Back up the template and its profiles before replacing it."
                    },
                );
                ui.checkbox(&mut form.overwrite, format!("Replace {}", tpl.name));
                ready = !in_use && form.overwrite;
            } else if let Some(id) = &id {
                ui.colored_label(TEXT_MUTED, format!("Template ID   {id}"));
            }
            submit = actions(
                ui,
                if running && existing.is_some() {
                    "Stop & replace template"
                } else if running {
                    "Stop & capture template"
                } else if existing.is_some() {
                    "Replace template"
                } else {
                    "Capture template"
                },
                ready && snap.busy_message.is_none(),
                &mut cancel,
            );
        });
        if let Some(package) = library_game {
            form.open = false;
            self.tab = NavTab::Games;
            self.games.package = package;
            self.games.source = form.source_instance.clone();
            return;
        }
        form.open = !close && !cancel && !submit;
        if submit {
            let action = UiAction::CaptureTemplate {
                name: form.name.trim().to_owned(),
                source_instance: form.source_instance.clone(),
                description: form.description.clone(),
                overwrite: form.overwrite,
                stop_pid: running_source(snap, &form.source_instance),
            };
            self.template_target = valid_name(&form.name);
            self.dispatch(action);
            self.tab = NavTab::Templates;
        }
    }

    pub(super) fn render_delete_confirm(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let Some(target) = self.confirm_delete_instance.take() else {
            return;
        };
        let mut cancel = false;
        let mut delete = false;
        let close = dialog(ctx, "delete_instance", "Delete instance?", 420., |ui| {
            ui.label(format!("This permanently removes {target} and its local data, including saves. Shared templates are kept."));
            ui.separator();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                delete = ui
                    .add_enabled(
                        snap.busy_message.is_none() && stopped(snap, &target),
                        danger_action("Delete permanently"),
                    )
                    .clicked();
                cancel = ui.add(secondary_action("Cancel")).clicked();
            });
        });
        if delete {
            self.dispatch(UiAction::DeleteInstance(target));
        } else if !close && !cancel {
            self.confirm_delete_instance = Some(target);
        }
    }
}

impl FerroDroidApp {
    pub(super) fn render_update_modal(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let Some((mut update, mut confirmed)) = self.game_update.take() else {
            return;
        };
        let mut submit = false;
        let mut cancel = false;
        let mut control_source = false;
        let source = &update.source;
        let profiles = &update.profiles;
        let idle = snap.busy_message.is_none();
        let source_stopped = stopped(snap, source);
        let source_running = snap
            .live_status
            .get(source)
            .is_some_and(|s| s.state == InstanceState::Running && s.recovery.is_none());
        let Some(tpl) = snap.templates.iter().find(|t| t.name == update.name) else {
            self.message =
                Some("Template unavailable. Reopen Templates to review the current list.".into());
            return;
        };
        let matching_source = tpl.source_instance == *source
            && tpl.sanitized_identity
            && snap.instances.iter().any(|i| {
                i.id == *source && i.data_template.is_none() && i.image_name == tpl.base_image
            });
        let current: Vec<_> = snap
            .instances
            .iter()
            .filter(|i| i.data_template.as_ref() == Some(&tpl.name))
            .map(|i| &i.id)
            .collect();
        let changed = !current.into_iter().eq(profiles.iter());
        let active = profiles.iter().filter(|id| !stopped(snap, id)).count();
        let close = dialog(ctx, "update_game", "Update shared game", 480., |ui| {
            let group = format!(
                "{}   ·   {} profiles   ·   {}",
                update.name,
                profiles.len(),
                profiles.join(", ")
            );
            ui.add(egui::Label::new(RichText::new(&group).color(TEXT_SECONDARY)).truncate())
                .on_hover_text(&group);
            ui.add_space(6.);
            ui.label(RichText::new("1    Download the patch once").font(bold(17.)));
            ui.label(
                "Use the original source without signing in. Stop it when the download finishes.",
            );
            ui.horizontal(|ui| {
                let button = if source_running {
                    "Stop source"
                } else {
                    "Launch source"
                };
                control_source = ui
                    .add_enabled(
                        idle && matching_source
                            && snap.status_available
                            && (source_running || (snap.can_start(source) && active == 0)),
                        secondary_action(button),
                    )
                    .clicked();
                ui.add(egui::Label::new(RichText::new(source).color(TEXT_SECONDARY)).truncate());
            });
            ui.add_space(6.);
            ui.label(RichText::new("2    Apply to all profiles").font(bold(17.)));
            ui.label("Back up your data first. This replaces the whole shared template. Some games may download extra files.");
            field(ui, "Game package", |ui| {
                input(ui, &mut update.package, "com.example.game");
            });
            let package = update.package.trim();
            let issue = if !matching_source || changed {
                Some(
                    "Source or profiles changed. Check the original source and reopen this dialog."
                        .to_owned(),
                )
            } else if snap.daemon_online && !snap.status_available {
                Some("Waiting for the engine to confirm the instance states.".to_owned())
            } else if active > 0 {
                Some(format!(
                    "Stop {active} active profile(s) in All instances first."
                ))
            } else if !source_stopped {
                Some("Stop the source after patching to continue.".to_owned())
            } else if ferrodroid_images::template_store::validate_package_name(package).is_err() {
                Some("Enter the Android package ID of the installed game.".to_owned())
            } else {
                None
            };
            if let Some(reason) = &issue {
                confirmed = false;
                ui.colored_label(STATUS_ECO, reason);
            } else if let Some(game) =
                game_profile::by_package(package).filter(|g| !g.shared.is_empty())
            {
                ui.colored_label(
                    TEXT_SECONDARY,
                    format!("{}   ·   APK, OBB and shared downloads", game.name),
                );
            } else {
                ui.colored_label(
                    TEXT_SECONDARY,
                    "APK and matching OBB files. Custom game data stays local.",
                );
            }
            ui.add_enabled(
                issue.is_none() && idle,
                egui::Checkbox::new(
                    &mut confirmed,
                    "The patch is complete and the source is signed out.",
                ),
            );
            submit = actions(
                ui,
                &format!("Update {} profiles", profiles.len()),
                issue.is_none() && confirmed && idle,
                &mut cancel,
            );
        });
        if submit {
            update.package = update.package.trim().to_owned();
            self.dispatch(UiAction::UpdateGame(update));
        } else if !close && !cancel {
            if control_source {
                confirmed = false;
                self.control(snap, source);
            }
            self.game_update = Some((update, confirmed));
        }
    }
}
