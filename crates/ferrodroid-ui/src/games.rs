//! Package-centric view. Keep player selection independent of Quick launch groups.
use super::*;
use bridge::setup::{STORE, Setup};
use egui::Ui;
use ferrodroid_images::TemplateManifest;

#[derive(Default)]
pub(super) struct Library {
    pub package: String,
    pub source: String,
    selected: groups::Members,
}

fn running(snap: &UiSnapshot, id: &str) -> bool {
    snap.status_available
        && snap
            .live_status
            .get(id)
            .is_some_and(|s| s.state == InstanceState::Running && s.recovery.is_none())
}

impl FerroDroidApp {
    pub(super) fn game_library(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        let catalog = game_profile::game_profiles();
        let Some(first) = catalog.first() else {
            ui.label("No game profiles installed.");
            return;
        };
        let ready = snap.busy_message.is_none() && snap.daemon_online && snap.status_available;
        let frame = egui::Frame::NONE.inner_margin(egui::Margin::symmetric(30, 24));
        frame.show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Game library").font(bold(26.)));
                self.window_choice(ui);
                if running(snap, STORE) {
                    status_pill(ui, "Play Store running", STATUS_ONLINE);
                    if ui.add_enabled(ready, secondary_action("Stop store")).clicked() {
                        self.dispatch(UiAction::StopInstance {
                            id: STORE.into(),
                            force: false,
                        });
                    }
                }
            });
            ui.colored_label(
                TEXT_SECONDARY,
                concat!(
                    "Install in Google Play with input sync off. Import the APKs, then create a profile. ",
                    "Each profile downloads its own game data."
                ),
            );
            if !snap.daemon_online {
                ui.colored_label(STATUS_ECO, "Start the engine to install or launch games.");
            }
            ui.add_space(10.);
            let active = game_profile::by_package(&self.games.package).unwrap_or(first);
            ui.horizontal_wrapped(|ui| {
                for game in catalog {
                    let text = RichText::new(&game.name).font(bold(16.));
                    if ui.selectable_label(active.id == game.id, text).clicked() {
                        self.games.package = game.package.clone();
                        self.games.selected.clear();
                        self.games.source.clear();
                    }
                }
            });
            let game = game_profile::by_package(&self.games.package).unwrap_or(first);
            let clean = snap
                .templates
                .iter()
                .find(|t| t.installer_sha256.is_some() && t.game_packages.contains(&game.package));
            self.installation(ui, snap, game, clean, ready);
            for tpl in snap
                .templates
                .iter()
                .filter(|t| t.installer_sha256.is_none() && t.game_packages.contains(&game.package))
            {
                ui.add_space(6.);
                surface_card(BORDER_HAIRLINE, BG_CARD).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&tpl.name).font(bold(17.)));
                        status_pill(ui, "Full capture", STATUS_ECO);
                        if ui.link("Manage template").clicked() {
                            self.template_target = Some(tpl.name.clone());
                            self.tab = NavTab::Templates;
                        }
                    });
                    if tpl.sanitized_identity {
                        self.players(ui, snap, game, tpl, ready);
                    } else {
                        ui.colored_label(STATUS_ECO, "This capture may contain logins. Review it in Templates.");
                    }
                });
            }
        });
    }

    fn installation(
        &mut self,
        ui: &mut Ui,
        snap: &UiSnapshot,
        game: &'static GameProfile,
        clean: Option<&TemplateManifest>,
        ready: bool,
    ) {
        let can_update = clean.is_none_or(|t| {
            snap.instances
                .iter()
                .filter(|i| i.data_template.as_ref() == Some(&t.name))
                .all(|i| snap.can_start(&i.id) && snap.recovery(&i.id).is_none())
        });
        let compatible = |i: &&InstanceConfig| {
            i.data_template.is_none()
                && snap
                    .source_games
                    .get(&i.id)
                    .is_some_and(|pkgs| pkgs.contains(&game.package))
                && clean.is_none_or(|t| t.base_image == i.image_name)
        };
        let standalone = snap.instances.iter().filter(compatible);
        let mut sources: Vec<_> = standalone
            .clone()
            .filter(|i| running(snap, &i.id))
            .map(|i| i.id.as_str())
            .collect();
        sources.sort_by_key(|s| *s != STORE);
        if !sources.contains(&self.games.source.as_str()) {
            self.games.source = sources.first().copied().unwrap_or_default().into();
        }
        ui.add_space(6.);
        surface_card(BORDER_HAIRLINE, BG_CARD).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(&game.name).font(bold(21.)));
                if let Some(tpl) = clean {
                    status_pill(ui, "Installer ready", STATUS_ONLINE);
                    ui.colored_label(TEXT_SECONDARY, snap.disk.template(&tpl.name));
                } else if !sources.is_empty() {
                    status_pill(ui, "Ready to import", ACCENT_AMBER);
                }
            });
            ui.colored_label(
                TEXT_SECONDARY,
                format!(
                    "{}  ·  {} per profile  ·  {}% CPU",
                    game.package,
                    format_ram_compact(game.ram_mb),
                    game.cpu_percent
                ),
            );
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(ready, secondary_action("Google Play"))
                    .clicked()
                {
                    self.games.source = STORE.into();
                    self.dispatch(UiAction::SetupGame {
                        profile: game,
                        action: Setup::Store,
                        compositor: self.compositor.clone(),
                    });
                }
                if sources.is_empty() {
                    for i in standalone.filter(|i| {
                        i.id != STORE && snap.can_start(&i.id) && snap.recovery(&i.id).is_none()
                    }) {
                        if ui
                            .add_enabled(ready, secondary_action(&format!("Start {}", i.id)))
                            .on_hover_text("Start the source, then import the game.")
                            .clicked()
                        {
                            self.launch(vec![i.id.clone()]);
                        }
                    }
                } else {
                    ui.label("From");
                    egui::ComboBox::from_id_salt("library-source")
                        .selected_text(&self.games.source)
                        .show_ui(ui, |ui| {
                            for id in &sources {
                                ui.selectable_value(&mut self.games.source, id.to_string(), *id);
                            }
                        });
                }
                let action = if clean.is_some() {
                    secondary_action("Update game")
                } else {
                    primary_cta("Import game")
                };
                if ui
                    .add_enabled(ready && can_update && !sources.is_empty(), action)
                    .on_disabled_hover_text(if !can_update {
                        "Stop the profiles using this installer first."
                    } else {
                        "Install or update in Google Play. Leave the source running."
                    })
                    .on_hover_text("Import APKs only. Players update on next launch.")
                    .clicked()
                {
                    self.dispatch(UiAction::SetupGame {
                        profile: game,
                        compositor: self.compositor.clone(),
                        action: Setup::Import {
                            source: self.games.source.clone(),
                            revision: clean.and_then(|t| t.installer_sha256.clone()),
                        },
                    });
                }
            });
            if let Some(tpl) = clean {
                if !can_update && !sources.is_empty() {
                    ui.colored_label(
                        TEXT_MUTED,
                        "Stop all players on this installation to apply an update.",
                    );
                }
                ui.separator();
                self.players(ui, snap, game, tpl, ready);
            }
        });
    }

    fn players(
        &mut self,
        ui: &mut Ui,
        snap: &UiSnapshot,
        game: &'static GameProfile,
        tpl: &TemplateManifest,
        ready: bool,
    ) {
        let players: Vec<_> = snap
            .instances
            .iter()
            .filter(|i| i.data_template.as_ref() == Some(&tpl.name))
            .collect();
        let startable = |id: &str| snap.can_start(id) && snap.recovery(id).is_none();
        let launch = |ids| UiAction::StartInstances {
            ids,
            game: Some((tpl.name.clone(), game)),
            compositor: self.compositor.clone(),
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("Players ({})", players.len())).font(bold(16.)));
            if tpl.installer_sha256.is_some()
                && ui
                    .add_enabled(
                        snap.busy_message.is_none(),
                        primary_cta("+ Create profiles"),
                    )
                    .clicked()
            {
                let base_name = (1..)
                    .map(|n| format!("{}-{n}", game.id))
                    .find(|name| {
                        !snap
                            .instances
                            .iter()
                            .any(|i| &i.id == name || i.id.starts_with(&format!("{name}-")))
                    })
                    .unwrap();
                self.create_form = CreateFormState {
                    open: true,
                    base_name,
                    template: Some(tpl.name.clone()),
                    ..Default::default()
                };
                self.create_form.apply_game(game);
            }
            if players.len() > 1 {
                let ids: Vec<_> = players
                    .iter()
                    .filter(|i| startable(&i.id))
                    .map(|i| i.id.clone())
                    .collect();
                let mut all =
                    !ids.is_empty() && ids.iter().all(|i| self.games.selected.contains(i));
                if ui
                    .add_enabled(
                        !ids.is_empty(),
                        egui::Checkbox::new(&mut all, "All stopped"),
                    )
                    .changed()
                {
                    for id in ids {
                        self.games.selected.remove(&id);
                        if all {
                            self.games.selected.insert(id);
                        }
                    }
                }
            }
        });
        let mut selected = Vec::new();
        let mut action = None;
        for player in &players {
            let id = &player.id;
            let (label, color) = home::status(snap, id);
            let can_start = startable(id);
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                let mut checked = can_start && self.games.selected.contains(id);
                if ui
                    .add_enabled(can_start, egui::Checkbox::new(&mut checked, id))
                    .changed()
                {
                    if checked {
                        self.games.selected.insert(id.clone());
                    } else {
                        self.games.selected.remove(id);
                    }
                }
                if checked {
                    selected.push(id.clone());
                }
                status_pill(ui, label, color);
                if running(snap, id)
                    || snap
                        .live_status
                        .get(id)
                        .is_some_and(|s| s.state == InstanceState::Frozen && s.recovery.is_none())
                {
                    if running(snap, id)
                        && ui.add_enabled(ready, secondary_action("Open")).clicked()
                    {
                        action = Some(UiAction::OpenGame {
                            id: id.clone(),
                            template: tpl.name.clone(),
                            profile: game,
                        });
                    }
                    if ui.add_enabled(ready, secondary_action("Stop")).clicked() {
                        action = Some(UiAction::StopInstance {
                            id: id.clone(),
                            force: false,
                        });
                    }
                } else if ui
                    .add_enabled(ready && can_start, secondary_action("Launch"))
                    .clicked()
                {
                    action = Some(launch(vec![id.clone()]));
                }
            });
        }
        if !players.is_empty()
            && ui
                .add_enabled(
                    ready && !selected.is_empty(),
                    primary_cta(&format!("Launch selected ({})", selected.len())),
                )
                .clicked()
        {
            action = Some(launch(selected));
        }
        if let Some(action) = action {
            self.dispatch(action);
        }
    }
}
