use super::*;
use egui::{Align2, Ui, pos2, vec2};

impl FerroDroidApp {
    pub(super) fn dispatch(&mut self, action: UiAction) {
        self.dismissed_banner = None;
        self.bridge.send(action);
    }

    pub(super) fn launch(&mut self, ids: Vec<String>) {
        self.dispatch(UiAction::StartInstances {
            ids,
            game: None,
            compositor: self.compositor.clone(),
        });
    }

    pub(super) fn window_choice(&mut self, ui: &mut egui::Ui) {
        if ui.checkbox(&mut self.compositor.separate, "Separate windows")
            .on_hover_text("Next launch: one window per profile. KDE Plasma remembers the monitor, position and size. Uncheck for one shared display.")
            .changed()
        {
            self.groups.separate_windows = self.compositor.separate;
            self.persist();
        }
    }

    pub(super) fn persist(&mut self) {
        if self.groups_read_only {
            self.message = Some(
                "Groups are read-only. Check launcher-groups.toml and restart FerroDroid.".into(),
            );
        } else if let Err(e) = self.groups.store(&self.bridge.paths.data_root) {
            self.message = Some(format!("Selection saved in memory only. {e:#}"));
        }
    }

    pub(super) fn toggle(&mut self, id: &str) {
        // A guest outside the active group starts a custom selection.
        // Never silently add it to the saved group's next launch.
        if self
            .groups
            .active
            .as_ref()
            .and_then(|name| self.groups.saved.get(name))
            .is_some_and(|members| !members.contains(id))
        {
            self.groups.active = None;
            self.groups.quick.clone_from(&self.groups.selected);
        }
        if self.groups.active.is_none() {
            self.groups.quick.insert(id.into());
        }
        if !self.groups.selected.remove(id) {
            self.groups.selected.insert(id.into());
        }
        self.persist();
    }

    pub(super) fn edit_group(&mut self, existing: bool) {
        let original = if existing {
            self.groups.active.clone()
        } else {
            None
        };
        self.editor = Some(GroupEditor {
            name: original.clone().unwrap_or_default(),
            original,
            members: if existing {
                self.groups.visible()
            } else {
                self.groups.selected.clone()
            },
            error: None,
            confirm_remove: false,
        });
    }

    pub(super) fn group_picker(&mut self, ui: &mut Ui, resp: &egui::Response, snap: &UiSnapshot) {
        menu(ui, resp, |ui| {
            if !self.groups.saved.is_empty() {
                ui.label(RichText::new("Saved groups").color(TEXT_MUTED));
                egui::ScrollArea::vertical()
                    .max_height(165.)
                    .show(ui, |ui| {
                        for name in self.groups.saved.keys().cloned().collect::<Vec<_>>() {
                            if ui
                                .selectable_label(self.groups.active.as_ref() == Some(&name), &name)
                                .clicked()
                            {
                                self.groups.choose(&name);
                                self.persist();
                            }
                        }
                    });
                ui.separator();
            }
            ui.label(RichText::new("Quick selection").color(TEXT_MUTED));
            for count in [1, 2, 4, 8] {
                if count <= snap.instances.len()
                    && ui.button(format!("Select first {count}")).clicked()
                {
                    self.groups.quick_select(&snap.instances, count);
                    self.persist();
                }
            }
            if ui.button("+ New group").clicked() {
                self.edit_group(false);
            }
        });
    }

    pub(super) fn group_modal(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let Some(mut form) = self.editor.take() else {
            return;
        };
        let mut close = false;
        let closed = dialog(
            ctx,
            "group_editor",
            if form.original.is_some() {
                "Edit group"
            } else {
                "Save group"
            },
            450.,
            |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut form.name)
                        .hint_text("Group name")
                        .margin(egui::Margin::symmetric(8, 6))
                        .desired_width(f32::INFINITY)
                        .char_limit(48),
                );
                ui.colored_label(
                    TEXT_SECONDARY,
                    format!(
                        "{} selected   ·   Each profile keeps its own data.",
                        form.members.len()
                    ),
                );
                egui::ScrollArea::vertical()
                    .max_height((ctx.screen_rect().height() - 355.).clamp(100., 310.))
                    .show(ui, |ui| {
                        let mut options: Vec<_> = snap
                            .instances
                            .iter()
                            .map(|i| {
                                (
                                    i.id.clone(),
                                    i.data_template.as_deref().unwrap_or("Standalone"),
                                )
                            })
                            .collect();
                        for id in &form.members {
                            if !snap.instances.iter().any(|i| i.id == *id) {
                                options.push((id.clone(), "Missing"));
                            }
                        }
                        for (id, source) in options {
                            let mut member = form.members.contains(&id);
                            if ui
                                .checkbox(&mut member, format!("{id}    ·    {source}"))
                                .changed()
                            {
                                if member {
                                    form.members.insert(id);
                                } else {
                                    form.members.remove(&id);
                                }
                            }
                        }
                    });
                if let Some(error) = &form.error {
                    ui.add(egui::Label::new(RichText::new(error).color(STATUS_DANGER)).truncate())
                        .on_hover_text(error);
                }
                if form.confirm_remove {
                    ui.label("Remove this group? All instance data will be kept.");
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!form.confirm_remove, primary_cta("Save group"))
                        .clicked()
                    {
                        let mut next = self.groups.clone();
                        match next
                            .edit(form.original.as_deref(), &form.name, form.members.clone())
                            .and_then(|_| self.save_groups(next))
                        {
                            Ok(()) => {
                                close = true;
                                self.tab = NavTab::Home;
                            }
                            Err(err) => form.error = Some(format!("{err:#}")),
                        }
                    }
                    if ui.add(secondary_action("Cancel")).clicked() {
                        close = true;
                    }
                    if let Some(original) = &form.original
                        && ui
                            .add(danger_action(if form.confirm_remove {
                                "Confirm removal"
                            } else {
                                "Remove group"
                            }))
                            .clicked()
                    {
                        if form.confirm_remove {
                            let mut next = self.groups.clone();
                            next.saved.remove(original);
                            next.active = None;
                            next.selected
                                .retain(|id| snap.instances.iter().any(|i| &i.id == id));
                            match self.save_groups(next) {
                                Ok(()) => close = true,
                                Err(err) => form.error = Some(format!("{err:#}")),
                            }
                        } else {
                            form.confirm_remove = true;
                        }
                    }
                });
            },
        );
        if !close && !closed {
            self.editor = Some(form);
        }
    }

    fn save_groups(&mut self, next: Groups) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.groups_read_only,
            "Cannot overwrite unreadable launcher-groups.toml."
        );
        next.store(&self.bridge.paths.data_root)?;
        self.groups = next;
        self.did_auto_select = true;
        Ok(())
    }

    pub(super) fn instance_menu(
        &mut self,
        ui: &mut Ui,
        r: Rect,
        inst: &InstanceConfig,
        snap: &UiSnapshot,
    ) {
        let id = &inst.id;
        let resp = ui
            .interact(r, ui.id().with(("options", id)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("Actions for {id}"));
        for i in [-1., 0., 1.] {
            ui.painter().circle_filled(
                r.center() + vec2(i * r.width() * 0.18, 0.),
                2.,
                if resp.hovered() {
                    ACCENT_AMBER
                } else {
                    TEXT_PRIMARY
                },
            );
        }
        menu(ui, &resp, |ui| {
            ui.label(RichText::new(id).font(bold(14.)));
            ui.separator();
            let state = snap
                .live_status
                .get(id)
                .map(|a| a.state)
                .unwrap_or(InstanceState::Stopped);
            ui.add_enabled_ui(snap.busy_message.is_none(), |ui| {
                if !snap.daemon_online {
                    if ui.button("Start engine").clicked() {
                        self.dispatch(UiAction::StartDaemon);
                    }
                } else if !snap.status_available {
                    if ui.button("Retry status").clicked() {
                        self.dispatch(UiAction::Refresh);
                    }
                } else {
                    if let Some(label) = control_label(snap, id)
                        && ui.button(label).clicked()
                    {
                        self.control(snap, id);
                    }
                    if state == InstanceState::Running && ui.button("Freeze").clicked() {
                        self.dispatch(UiAction::FreezeInstance(id.clone()));
                    }
                    if state == InstanceState::Frozen && ui.button("Stop frozen guest").clicked() {
                        self.dispatch(UiAction::StopInstance {
                            id: id.clone(),
                            force: true,
                        });
                    }
                }
                if dialogs::can_capture(snap, inst) && ui.button("Capture template…").clicked() {
                    self.capture_from(snap, Some(id));
                }
                if state == InstanceState::Stopped && (!snap.daemon_online || snap.status_available)
                {
                    if ui.button("Settings").clicked() {
                        self.editing_instance = Some(inst.clone());
                    }
                    if ui.add(danger_action("Delete instance…")).clicked() {
                        self.confirm_delete_instance = Some(id.clone());
                    }
                }
            });
        });
    }

    pub(super) fn control(&mut self, snap: &UiSnapshot, id: &str) {
        if let Some(reason) = snap.recovery(id) {
            self.message = Some(reason.to_owned());
            return;
        }
        if snap.can_start(id) {
            self.launch(vec![id.into()]);
        } else if snap.daemon_online
            && snap.status_available
            && let Some(live) = snap.live_status.get(id)
        {
            match live.state {
                InstanceState::Running | InstanceState::Starting | InstanceState::Failed => self
                    .dispatch(UiAction::StopInstance {
                        id: id.into(),
                        force: false,
                    }),
                InstanceState::Frozen => self.dispatch(UiAction::ThawInstance(id.into())),
                _ => {}
            }
        }
    }

    pub(super) fn instances(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(30, 24))
            .show(ui, |ui| {
                let ready = snap.busy_message.is_none();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Instances  ·  {}", snap.instances.len()))
                            .font(bold(26.)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let picked = Selection::new(snap, &self.groups.selected);
                        if matches!(
                            picked.action,
                            NextAction::Launch(_) | NextAction::StartEngine | NextAction::Retry
                        ) {
                            let (r, _) = ui.allocate_exact_size(vec2(148., 38.), Sense::hover());
                            self.action_button(ui, r, 0.79, &picked.action, ready);
                        }
                        if ui.add(secondary_action("+ New instance")).clicked() {
                            self.create_form = CreateFormState {
                                open: true,
                                ..Default::default()
                            };
                        }
                        if !self.compositor.separate
                            && !snap.compositor_online
                            && ui
                                .add_enabled(ready, secondary_action("Open display"))
                                .clicked()
                        {
                            self.dispatch(UiAction::OpenCompositor(self.compositor.clone()));
                        }
                    });
                });
                self.window_choice(ui);
                ui.add_space(6.);
                // Recovery records can outlive the local instance configuration.
                for guest in snap.live_status.values() {
                    if let Some(reason) = &guest.recovery
                        && !snap.instances.iter().any(|i| i.id == guest.id)
                    {
                        ui.colored_label(ACCENT_AMBER_LIGHT, reason);
                    }
                }
                if snap.instances.is_empty() {
                    self.render_onboarding_wizard(ui, snap);
                    return;
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.add(secondary_action("Select all")).clicked() {
                        self.groups
                            .quick_select(&snap.instances, snap.instances.len());
                        self.persist();
                    }
                    if ui.add(secondary_action("Clear")).clicked() {
                        self.groups.active = None;
                        self.groups.selected.clear();
                        self.groups.quick.clear();
                        self.persist();
                    }
                    if ui.add(secondary_action("Review selection")).clicked() {
                        self.tab = NavTab::Home;
                    }
                    if ui
                        .add_enabled(
                            !self.groups.selected.is_empty(),
                            secondary_action("Save group"),
                        )
                        .clicked()
                    {
                        self.edit_group(false);
                    }
                    ui.label(
                        RichText::new(format!(
                            "{} selected",
                            snap.instances
                                .iter()
                                .filter(|i| self.groups.selected.contains(&i.id))
                                .count()
                        ))
                        .color(TEXT_SECONDARY),
                    );
                    if snap.has_managed_instances() {
                        let label = if snap.live_status.values().any(|s| s.recovery.is_some()) {
                            "Stop managed guests"
                        } else {
                            "Stop all"
                        };
                        if ui.add_enabled(ready, danger_action(label)).clicked() {
                            self.dispatch(UiAction::StopAllRunning);
                        }
                    }
                });
                let w = ui.available_width();
                let columns = w - 178.; // Reserve the action and menu at every window width.
                let (header, _) = ui.allocate_exact_size(vec2(w, 24.), Sense::hover());
                for (offset, label) in [
                    (0., "Instance"),
                    (0.31, "Template"),
                    (0.51, "State"),
                    (0.71, "RAM"),
                    (0.86, "Disk"),
                ] {
                    ui.painter().text(
                        header.left_center() + vec2(12. + offset * columns, 0.),
                        Align2::LEFT_CENTER,
                        label,
                        bold(13.),
                        TEXT_MUTED,
                    );
                }
                for inst in &snap.instances {
                    let id = &inst.id;
                    let (r, _) = ui.allocate_exact_size(vec2(w, 62.), Sense::hover());
                    if !ui.is_rect_visible(r) {
                        continue;
                    }
                    let resp = ui
                        .interact(
                            Rect::from_min_max(r.min, pos2(r.right() - 162., r.bottom())),
                            ui.id().with(("row", id)),
                            Sense::click(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    let p = ui.painter();
                    p.rect_filled(
                        r,
                        9.,
                        if resp.hovered() {
                            Color32::from_rgb(44, 46, 54)
                        } else {
                            BG_CARD
                        },
                    );
                    let at = |f: f32| r.left_center() + vec2(12. + f * columns, 0.);
                    check(
                        p,
                        at(0.) + vec2(10., 0.),
                        18.,
                        self.groups.selected.contains(id),
                    );
                    let thumb = self.previews.enabled && w >= 750.;
                    if thumb {
                        self.previews.paint(
                            ui,
                            snap,
                            id,
                            Rect::from_center_size(at(0.) + vec2(66., 0.), vec2(68., 38.)),
                        );
                    }
                    let name_x = if thumb { 113. } else { 30. };
                    text(
                        p,
                        at(0.) + vec2(name_x, 0.),
                        id,
                        bold(15.),
                        TEXT_PRIMARY,
                        columns * 0.31 - name_x - 9.,
                    );
                    text(
                        p,
                        at(0.31),
                        inst.data_template.as_deref().unwrap_or("Standalone"),
                        FontId::proportional(14.),
                        TEXT_SECONDARY,
                        columns * 0.20 - 12.,
                    );
                    let (state, color) = crate::home::status(snap, id);
                    p.circle_filled(at(0.51), 4., color);
                    text(
                        p,
                        at(0.51) + vec2(12., 0.),
                        state,
                        FontId::proportional(13.),
                        TEXT_SECONDARY,
                        columns * 0.20 - 16.,
                    );
                    let ram = crate::home::memory(snap, id);
                    text(
                        p,
                        at(0.71),
                        &ram,
                        FontId::proportional(13.),
                        TEXT_SECONDARY,
                        columns * 0.15 - 4.,
                    );
                    text(
                        p,
                        at(0.86),
                        &snap.disk.profile(id),
                        FontId::proportional(13.),
                        TEXT_SECONDARY,
                        columns * 0.14,
                    );
                    if resp.clicked() {
                        self.toggle(id);
                    }
                    resp.on_hover_text(format!(
                        "{id}  ·  {} × {}{}",
                        inst.display.width,
                        inst.display.height,
                        crate::home::resource_details(snap, id)
                    ));
                    if let Some(label) = control_label(snap, id) {
                        let button = Rect::from_center_size(
                            r.right_center() - vec2(106., 0.),
                            vec2(111., 34.),
                        );
                        let resp = ui.interact(
                            button,
                            ui.id().with(("control", id, label)),
                            Sense::click(),
                        );
                        ui.painter().rect_stroke(
                            button,
                            8.,
                            Stroke::new(
                                1.0_f32,
                                if resp.hovered() {
                                    ACCENT_AMBER
                                } else {
                                    TEXT_MUTED
                                },
                            ),
                            egui::StrokeKind::Inside,
                        );
                        ui.painter().text(
                            button.center(),
                            Align2::CENTER_CENTER,
                            label,
                            bold(13.),
                            if snap.busy_message.is_some() {
                                TEXT_MUTED
                            } else {
                                TEXT_PRIMARY
                            },
                        );
                        if resp.clicked() && snap.busy_message.is_none() {
                            self.control(snap, id);
                        }
                    }
                    self.instance_menu(
                        ui,
                        Rect::from_center_size(r.right_center() - vec2(25., 0.), Vec2::splat(42.)),
                        inst,
                        snap,
                    );
                }
            });
    }

    pub(super) fn templates(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        let frame = egui::Frame::NONE.inner_margin(egui::Margin::symmetric(30, 24));
        frame.show(ui, |ui| {
            let has_source = snap.instances.iter().any(|i| dialogs::can_capture(snap, i));
            ui.horizontal(|ui| {
                ui.label(RichText::new("Shared templates").font(bold(26.)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            has_source && snap.busy_message.is_none(),
                            primary_cta("+ Capture template"),
                        )
                        .on_disabled_hover_text("Choose a running or stopped standalone instance.")
                        .clicked()
                    {
                        self.capture_from(snap, None);
                    }
                });
            });
            ui.colored_label(
                TEXT_SECONDARY,
                "Install the game once. New profiles share the files and keep their own changes.",
            );
            ui.add_space(6.);
            for (step, copy) in [
                ("1", "Install and update the game in a standalone instance."),
                (
                    "2",
                    "Press F6 in the game window or choose Capture template.",
                ),
                (
                    "3",
                    "Choose Create profiles and sign in separately in each one.",
                ),
            ] {
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(24., 24.), Sense::hover());
                    ui.painter().circle_filled(r.center(), 12., BG_CARD);
                    ui.painter().text(
                        r.center(),
                        Align2::CENTER_CENTER,
                        step,
                        bold(14.),
                        ACCENT_AMBER,
                    );
                    ui.label(copy);
                });
            }
            ui.add_space(5.);
            ui.separator();
            ui.add_space(4.);
            if snap.templates.is_empty() {
                ui.label(RichText::new("No templates yet").font(bold(19.)));
                if snap.instances.iter().all(|i| i.data_template.is_some()) {
                    if ui
                        .add(secondary_action("+ New standalone instance"))
                        .clicked()
                    {
                        self.create_form = CreateFormState {
                            open: true,
                            base_name: "source".into(),
                            ..Default::default()
                        };
                    }
                } else if !has_source {
                    ui.colored_label(
                        TEXT_MUTED,
                        "Wait for a standalone instance to become available.",
                    );
                }
            }
            for tpl in &snap.templates {
                let deps: Vec<_> = snap
                    .instances
                    .iter()
                    .filter(|i| i.data_template.as_ref() == Some(&tpl.name))
                    .map(|i| i.id.as_str())
                    .collect();
                let target = self.template_target.as_ref() == Some(&tpl.name);
                let border = if target {
                    ACCENT_AMBER
                } else {
                    BORDER_HAIRLINE
                };
                let card = surface_card(border, BG_CARD).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&tpl.name).font(bold(18.)));
                        ui.colored_label(ACCENT_AMBER, snap.disk.template(&tpl.name));
                        if tpl.installer_sha256.is_some() {
                            status_pill(ui, "Installer only", STATUS_ONLINE);
                        } else if tpl.sanitized_identity {
                            status_pill(ui, "Identity cleanup applied", STATUS_ONLINE);
                        } else {
                            status_pill(ui, "May include logins", STATUS_ECO);
                        }
                    });
                    for game in tpl.games() {
                        ui.colored_label(
                            TEXT_SECONDARY,
                            format!("{}  ·  {}", game.name, game.status.label()),
                        )
                        .on_hover_text(
                            game.player_id
                                .as_deref()
                                .unwrap_or("Player ID location not verified"),
                        );
                    }
                    if !tpl.description.is_empty() {
                        ui.label(&tpl.description);
                    }
                    let source = &tpl.source_instance;
                    let image = &tpl.base_image;
                    ui.colored_label(
                        TEXT_SECONDARY,
                        format!("Source  ·  {source}      Image  ·  {image}"),
                    );
                    if !deps.is_empty() {
                        let dependents =
                            format!("Profiles ({})  ·  {}", deps.len(), deps.join(", "));
                        ui.add(
                            egui::Label::new(RichText::new(&dependents).color(TEXT_SECONDARY))
                                .truncate(),
                        )
                        .on_hover_text(&dependents);
                    }
                    ui.horizontal_wrapped(|ui| {
                        for game in tpl
                            .games()
                            .filter(|_| tpl.sanitized_identity && !deps.is_empty())
                        {
                            let ids: Vec<_> = deps
                                .iter()
                                .filter(|id| snap.can_start(id) && snap.recovery(id).is_none())
                                .map(|id| id.to_string())
                                .collect();
                            let label = format!("Launch {} ({})", game.name, ids.len());
                            if ui
                                .add_enabled(
                                    !ids.is_empty() && snap.busy_message.is_none(),
                                    primary_cta(&label),
                                )
                                .on_hover_text(format!(
                                    "Open {} in all stopped profiles on this template.",
                                    game.name
                                ))
                                .on_disabled_hover_text(
                                    "Start the engine and check for stopped profiles.",
                                )
                                .clicked()
                            {
                                self.dispatch(UiAction::StartInstances {
                                    ids,
                                    compositor: self.compositor.clone(),
                                    game: Some((tpl.name.clone(), game)),
                                });
                            }
                        }
                        if ui
                            .add_enabled(
                                snap.busy_message.is_none(),
                                primary_cta("Create profiles…"),
                            )
                            .clicked()
                        {
                            let prefix = tpl.name.strip_suffix("-base").unwrap_or(&tpl.name);
                            let mut base_name = prefix.to_string();
                            for index in 2.. {
                                if !(1..=4).any(|n| {
                                    snap.instances
                                        .iter()
                                        .any(|i| i.id == format!("{base_name}-{n}"))
                                }) {
                                    break;
                                }
                                base_name = format!("{prefix}-{index}");
                            }
                            self.create_form = CreateFormState {
                                template: Some(tpl.name.clone()),
                                base_name,
                                count: 4,
                                open: true,
                                ..Default::default()
                            };
                            if let Some(game) = tpl.single_game() {
                                self.create_form.apply_game(game);
                            }
                        }
                        if tpl.installer_sha256.is_some() {
                            if ui.add(secondary_action("Manage in library")).clicked() {
                                self.tab = NavTab::Games;
                                self.games.package = tpl.game_packages[0].clone();
                            }
                        } else if ui
                            .add_enabled(
                                !deps.is_empty()
                                    && tpl.sanitized_identity
                                    && snap.busy_message.is_none(),
                                secondary_action("Update game…"),
                            )
                            .on_disabled_hover_text(
                                "Requires profiles made from a template with identity cleanup.",
                            )
                            .clicked()
                        {
                            self.game_update = Some((
                                bridge::GameUpdate {
                                    name: tpl.name.clone(),
                                    source: source.clone(),
                                    profiles: deps.iter().map(|id| id.to_string()).collect(),
                                    package: tpl
                                        .single_game()
                                        .map(|g| g.package.clone())
                                        .unwrap_or_default(),
                                },
                                false,
                            ));
                        }
                        let can_delete = deps.is_empty() && snap.busy_message.is_none();
                        let button = secondary_action("Delete template…");
                        if ui
                            .add_enabled(can_delete, button)
                            .on_disabled_hover_text("Remove dependent guests first.")
                            .clicked()
                        {
                            self.confirm_delete_template = Some(tpl.name.clone());
                        }
                    });
                });
                if target {
                    card.response.scroll_to_me(Some(egui::Align::Center));
                    self.template_target = None;
                }
            }
        });
        if let Some(name) = self.confirm_delete_template.clone() {
            let closed = dialog(
                ui.ctx(),
                "remove_template",
                "Delete template?",
                420.,
                |ui| {
                    ui.label(format!("Remove the shared files for {name}? The original standalone instance is kept."));
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                snap.busy_message.is_none()
                                    && !snap
                                        .instances
                                        .iter()
                                        .any(|i| i.data_template.as_ref() == Some(&name)),
                                danger_action("Delete permanently"),
                            )
                            .clicked()
                        {
                            self.dispatch(UiAction::DeleteTemplate(name));
                            self.confirm_delete_template = None;
                        }
                        if ui.button("Cancel").clicked() {
                            self.confirm_delete_template = None;
                        }
                    });
                },
            );
            if closed {
                self.confirm_delete_template = None;
            }
        }
    }
}

pub(super) fn control_label(snap: &UiSnapshot, id: &str) -> Option<&'static str> {
    if snap.can_start(id) {
        return Some("Launch");
    }
    if !snap.daemon_online || !snap.status_available {
        return None;
    }
    if snap.recovery(id).is_some() {
        return Some("Recovery");
    }
    match snap.live_status.get(id)?.state {
        InstanceState::Running | InstanceState::Starting => Some("Stop"),
        InstanceState::Frozen => Some("Resume"),
        InstanceState::Failed => Some("Retry cleanup"),
        _ => None,
    }
}

fn menu(ui: &Ui, resp: &egui::Response, items: impl FnOnce(&mut Ui)) {
    let popup = resp.id.with("menu");
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup));
    }
    let side = if resp.rect.bottom() + 250. > ui.ctx().screen_rect().bottom() {
        egui::AboveOrBelow::Above
    } else {
        egui::AboveOrBelow::Below
    };
    egui::popup::popup_above_or_below_widget(
        ui,
        popup,
        resp,
        side,
        egui::popup::PopupCloseBehavior::CloseOnClick,
        |ui| {
            ui.set_width(202.);
            ui.spacing_mut().item_spacing.y = 5.;
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            items(ui);
        },
    );
}
