use super::*;
use egui::{Align2, Painter, Ui, pos2, vec2};
use ferrodroid_core::{
    InstanceStatus,
    backend::{ProtectionState, ProtectionStatus},
};

impl FerroDroidApp {
    pub(super) fn navigation(&mut self, ctx: &egui::Context, snap: &UiSnapshot, s: f32) {
        egui::SidePanel::left("sidebar")
            .exact_width(244. * s)
            .resizable(false)
            .frame(egui::Frame::NONE.fill(BG_BAR))
            .show(ctx, |ui| {
                let r = ui.max_rect();
                let p = ui.painter().clone();
                let at = |x, y| r.min + vec2(x, y) * s;
                let rule = Stroke::new(1.0_f32, BORDER_HAIRLINE);
                p.vline(r.right() - 0.5, r.y_range(), rule);
                paint_ferro_emblem(&p, at(36., 41.), 17. * s);
                p.text(
                    at(66., 41.),
                    Align2::LEFT_CENTER,
                    "FerroDroid",
                    bold(23. * s),
                    TEXT_PRIMARY,
                );
                for (tab, label, y) in [
                    (NavTab::Home, "Quick launch", 108.),
                    (NavTab::Games, "Game library", 154.),
                    (NavTab::Instances, "All instances", 200.),
                    (NavTab::Templates, "Templates", 246.),
                    (NavTab::Settings, "Settings", r.height() / s - 95.),
                ] {
                    let active =
                        self.tab == tab && (tab != NavTab::Home || self.groups.active.is_none());
                    let count = (tab == NavTab::Instances).then_some(snap.instances.len());
                    let row = Rect::from_min_size(at(13., y - 21.), vec2(218., 42.) * s);
                    if nav_row(ui, row, label, count, active, Some(tab), s) {
                        if tab == NavTab::Home {
                            self.groups.active = None;
                            self.groups.quick.clone_from(&self.groups.selected);
                            self.persist();
                        }
                        self.tab = tab;
                    }
                }
                p.hline(at(23., 0.).x..=at(222., 0.).x, at(0., 291.).y, rule);
                p.text(
                    at(29., 324.),
                    Align2::LEFT_CENTER,
                    "Groups",
                    bold(15. * s),
                    TEXT_MUTED,
                );
                let add = ui
                    .interact(
                        Rect::from_center_size(at(205., 324.), Vec2::splat(35. * s)),
                        ui.id().with("new-group"),
                        Sense::click(),
                    )
                    .on_hover_text("New group")
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                p.text(
                    add.rect.center(),
                    Align2::CENTER_CENTER,
                    "+",
                    FontId::proportional(26. * s),
                    if add.hovered() {
                        ACCENT_AMBER
                    } else {
                        TEXT_PRIMARY
                    },
                );
                if add.clicked() {
                    self.edit_group(false)
                }
                let groups =
                    Rect::from_min_max(at(13., 352.), pos2(at(231., 0.).x, r.bottom() - 132. * s));
                let mut choice = None;
                ui.scope_builder(egui::UiBuilder::new().max_rect(groups), |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("saved-groups")
                        .show(ui, |ui| {
                            for (name, members) in &self.groups.saved {
                                let (row, _) = ui.allocate_exact_size(
                                    vec2(ui.available_width(), 42. * s),
                                    Sense::hover(),
                                );
                                if nav_row(
                                    ui,
                                    row,
                                    name,
                                    Some(members.len()),
                                    self.tab == NavTab::Home
                                        && self.groups.active.as_ref() == Some(name),
                                    None,
                                    s,
                                ) {
                                    choice = Some(name.clone());
                                }
                            }
                            if self.groups.saved.is_empty() {
                                ui.add_space(3.);
                                ui.horizontal(|ui| {
                                    ui.add_space(12. * s);
                                    if ui.link("Create group").clicked() {
                                        self.edit_group(false);
                                    }
                                });
                            }
                        });
                });
                if let Some(name) = choice {
                    self.groups.choose(&name);
                    self.tab = NavTab::Home;
                    self.persist();
                }
                p.hline(at(23., 0.).x..=at(222., 0.).x, r.bottom() - 63. * s, rule);
                let (label, color) = if snap.daemon_online {
                    ("Engine online", STATUS_ONLINE)
                } else if snap.last_refresh.is_some() {
                    ("Start engine", ACCENT_AMBER)
                } else {
                    ("Checking…", TEXT_MUTED)
                };
                let y = r.bottom() - 32. * s;
                p.circle_filled(pos2(at(36., 0.).x, y), 4.5 * s, color);
                let engine = p.text(
                    pos2(at(54., 0.).x, y),
                    Align2::LEFT_CENTER,
                    label,
                    FontId::proportional(15. * s),
                    if snap.daemon_online {
                        TEXT_SECONDARY
                    } else {
                        color
                    },
                );
                if !snap.daemon_online
                    && snap.last_refresh.is_some()
                    && snap.busy_message.is_none()
                    && ui
                        .interact(engine.expand(6.), ui.id().with("engine"), Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                {
                    self.dispatch(UiAction::StartDaemon);
                }
            });
    }
    pub(super) fn footer(&self, ctx: &egui::Context, snap: &UiSnapshot, s: f32) {
        egui::TopBottomPanel::bottom("footer")
            .exact_height(61. * s)
            .frame(egui::Frame::NONE.fill(BG_BAR))
            .show(ctx, |ui| {
                let r = ui.max_rect();
                let p = ui.painter();
                let y = r.center().y;
                p.hline(
                    r.x_range(),
                    r.top() + 0.5,
                    Stroke::new(1.0_f32, BORDER_HAIRLINE),
                );
                p.circle_filled(
                    pos2(r.left() + 34. * s, y),
                    6. * s,
                    if snap.any_display_online() {
                        STATUS_ONLINE
                    } else {
                        TEXT_MUTED
                    },
                );
                let mut label = if snap.any_display_online() {
                    "Display open"
                } else {
                    "Display closed"
                }
                .to_owned();
                if snap.has_active_instances() {
                    label.push_str(&format!(
                        "    ·    {} active    ·    {}",
                        snap.live_status
                            .values()
                            .filter(|a| a.state != InstanceState::Stopped)
                            .count(),
                        if snap.live_status.values().any(|a| a
                            .metrics
                            .coverage
                            .as_ref()
                            .is_some_and(|c| !c.memory_complete))
                        {
                            format!("{} (partial)", format_ram_compact(snap.total_memory_mb()))
                        } else {
                            format_ram_compact(snap.total_memory_mb())
                        }
                    ));
                }
                let mut x = r.right() - 39. * s;
                for (key, name) in [
                    ("F10", "Eco"),
                    ("F9", "Grid"),
                    ("F8", "Sync"),
                    ("F7", "Audio"),
                    ("F6", "Template"),
                ] {
                    x = p
                        .text(
                            pos2(x, y),
                            Align2::RIGHT_CENTER,
                            name,
                            FontId::proportional(15. * s),
                            TEXT_SECONDARY,
                        )
                        .left()
                        - 10. * s;
                    let w = if key == "F10" { 48. } else { 35. } * s;
                    let chip = Rect::from_center_size(pos2(x - w / 2., y), vec2(w, 29. * s));
                    p.rect(
                        chip,
                        6.,
                        BG_CARD,
                        Stroke::new(1.0_f32, TEXT_MUTED),
                        egui::StrokeKind::Inside,
                    );
                    p.text(
                        chip.center(),
                        Align2::CENTER_CENTER,
                        key,
                        bold(15. * s),
                        TEXT_PRIMARY,
                    );
                    x -= w + 28. * s;
                }
                text(
                    p,
                    pos2(r.left() + 50. * s, y),
                    &label,
                    FontId::proportional(15. * s),
                    TEXT_SECONDARY,
                    x - r.left() - 55. * s,
                );
            });
    }

    /// Overload notices stay above the page until a snapshot no longer reports them. The most
    /// urgent rows come first in a height-bounded list; the rest are counted and listed in
    /// Instances, so the page controls stay reachable in small windows.
    pub(super) fn protection_alerts(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        const ROWS: usize = 3;
        let alerts = snap.protection_alerts();
        let Some((_, worst)) = alerts.first() else {
            return;
        };
        let accent = alert_color(worst.state);
        let enabled = snap.busy_message.is_none();
        egui::TopBottomPanel::top("protection_alerts")
            .frame(
                egui::Frame::NONE
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0_f32, accent))
                    .inner_margin(egui::Margin::symmetric(20, 8)),
            )
            .show(ctx, |ui| {
                notice_scroll(ctx, "protection_alerts").show(ui, |ui| {
                    for &(guest, notice) in alerts.iter().take(ROWS) {
                        ui.add_enabled_ui(enabled, |ui| self.alert_row(ui, snap, guest, notice));
                    }
                });
                if let Some(more) = alerts.len().checked_sub(ROWS).filter(|&n| n > 0) {
                    ui.horizontal(|ui| {
                        let text = if more == 1 {
                            "1 more guest needs attention.".to_owned()
                        } else {
                            format!("{more} more guests need attention.")
                        };
                        ui.label(RichText::new(text).color(TEXT_SECONDARY));
                        if self.tab != NavTab::Instances
                            && ui.button("Review in Instances").clicked()
                        {
                            self.tab = NavTab::Instances;
                        }
                    });
                }
            });
    }

    fn alert_row(
        &mut self,
        ui: &mut Ui,
        snap: &UiSnapshot,
        guest: &InstanceStatus,
        notice: &ProtectionStatus,
    ) {
        let id = guest.id.as_str();
        let mut title = format!("{}  ·  {id}", alert_title(notice.state));
        if snap.recovery(id).is_some() {
            title.push_str("  ·  recovery needed");
        }
        let mut message = notice.message.clone();
        if guest
            .metrics
            .coverage
            .as_ref()
            .is_some_and(|c| c.partially_frozen)
        {
            message.push_str(" Some guest processes are outside the pause and may keep running.");
        }
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.alert_controls(ui, snap, id);
                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                    let color = alert_color(notice.state);
                    ui.label(RichText::new(title).font(bold(15.)).color(color));
                    ui.add(egui::Label::new(RichText::new(message).color(TEXT_SECONDARY)).wrap());
                });
            });
        });
    }

    /// The same recovery actions as the instance list: an automatic pause keeps Resume and a
    /// normal Stop, and recovery or cleanup states keep their safe action.
    fn alert_controls(&mut self, ui: &mut Ui, snap: &UiSnapshot, id: &str) {
        let frozen = snap
            .live_status
            .get(id)
            .is_some_and(|g| g.state == InstanceState::Frozen);
        if frozen
            && ui
                .add(danger_action("Stop"))
                .on_hover_text(
                    "Thaws the guest and asks Android to shut down; it is ended if it does not \
                     exit in time. Unsaved game progress may be lost, so resume and save in the \
                     game first if you can.",
                )
                .clicked()
        {
            self.dispatch(UiAction::StopInstance {
                id: id.into(),
                force: false,
            });
        }
        if let Some(label) = crate::library::control_label(snap, id)
            && ui.add(secondary_action(label)).clicked()
        {
            self.control(snap, id);
        }
    }

    pub(super) fn messages(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        if let Some(reason) = &snap.status_error {
            egui::TopBottomPanel::bottom("instance_status_error")
                .frame(
                    egui::Frame::NONE
                        .fill(BG_CARD)
                        .inner_margin(egui::Margin::symmetric(20, 8)),
                )
                .show(ctx, |ui| {
                    ui.colored_label(ACCENT_AMBER_LIGHT, "Guest status unavailable");
                    ui.add(egui::Label::new(reason).wrap());
                });
        }
        let banner = snap
            .status_banner
            .as_ref()
            .filter(|(_, msg)| self.dismissed_banner.as_ref() != Some(msg));
        if snap.busy_message.is_none() && self.message.is_none() && banner.is_none() {
            return;
        }
        egui::TopBottomPanel::bottom("notice")
            .frame(
                egui::Frame::NONE
                    .fill(BG_CARD)
                    .inner_margin(egui::Margin::symmetric(20, 6)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if let Some(busy) = &snap.busy_message {
                        ui.spinner();
                        ui.label(busy);
                    } else {
                        if ui.small_button("Dismiss").clicked() && self.message.take().is_none() {
                            self.dismissed_banner = banner.map(|(_, msg)| msg.clone());
                        }
                        if let Some(msg) = &self.message {
                            ui.add(
                                egui::Label::new(RichText::new(msg).color(ACCENT_AMBER_LIGHT))
                                    .wrap(),
                            );
                        } else if let Some((true, msg)) = banner {
                            // Refusal reasons such as low host memory stay readable, and long
                            // lists scroll instead of covering the page.
                            notice_scroll(ctx, "error_banner").show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(RichText::new(msg).color(STATUS_DANGER))
                                        .wrap(),
                                );
                            });
                        } else if let Some((_, msg)) = banner {
                            ui.add(
                                egui::Label::new(RichText::new(msg).color(TEXT_SECONDARY))
                                    .truncate(),
                            )
                            .on_hover_text(msg);
                        }
                    }
                });
            });
    }

    pub(super) fn home(&mut self, ui: &mut Ui, snap: &UiSnapshot, s: f32, height: f32) {
        let inset = 36. * s;
        let width = ui.available_width();
        let welcome = snap.instances.is_empty() && self.groups.saved.is_empty();
        let compact = height < 680. * s;
        let header_height = if welcome { 132. } else { 249. };
        let (head, _) = ui.allocate_exact_size(vec2(width, header_height * s), Sense::hover());
        let left = head.left() + inset;
        let right = head.right() - inset;
        let p = ui.painter().clone();
        let at = |x, y| pos2(left + x * s, head.top() + y * s);
        if snap.last_refresh.is_none() {
            p.text(
                at(0., 60.),
                Align2::LEFT_CENTER,
                "Loading library…",
                bold(24. * s),
                TEXT_PRIMARY,
            );
            return;
        }
        if welcome {
            p.text(
                at(0., 51.),
                Align2::LEFT_CENTER,
                "Welcome to FerroDroid",
                bold(34. * s),
                TEXT_PRIMARY,
            );
            p.text(
                at(0., 98.),
                Align2::LEFT_CENTER,
                "Set up Android 13 for your first session.",
                FontId::proportional(18. * s),
                TEXT_SECONDARY,
            );
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(inset as i8, 8))
                .show(ui, |ui| self.render_onboarding_wizard(ui, snap));
            return;
        }
        let selection = Selection::new(snap, &self.groups.selected);
        let name = self.groups.active.as_deref().unwrap_or("Quick launch");
        let button =
            Rect::from_center_size(pos2(right - 93. * s, at(0., 65.).y), vec2(186., 46.) * s);
        let edit = button
            .translate(vec2(-170. * s, 0.))
            .shrink2(vec2(29. * s, 0.));
        let title = text(
            &p,
            at(0., 55.),
            name,
            bold(34. * s),
            TEXT_PRIMARY,
            edit.left() - left - 57. * s,
        );
        let picker = ui
            .interact(
                Rect::from_min_max(title.min, title.max + vec2(40. * s, 3.)),
                ui.id().with("picker"),
                Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("{name} · Quick selection"));
        let a = title.right_center() + vec2(22. * s, 1.);
        p.add(egui::Shape::line(
            vec![
                a - vec2(6., 3.) * s,
                a + vec2(0., 3.) * s,
                a + vec2(6., -3.) * s,
            ],
            Stroke::new(
                1.7_f32,
                if picker.hovered() {
                    ACCENT_AMBER
                } else {
                    TEXT_MUTED
                },
            ),
        ));
        self.group_picker(ui, &picker, snap);
        text(
            &p,
            at(0., 104.),
            &selection.summary,
            FontId::proportional(16. * s),
            TEXT_SECONDARY,
            right - left - 175.,
        );
        let choice = Rect::from_center_size(pos2(right - 81., at(0., 106.).y), vec2(162., 22.));
        let mut choice_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(choice)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        self.window_choice(&mut choice_ui);
        self.action_button(
            ui,
            button,
            s,
            &selection.action,
            snap.busy_message.is_none(),
        );
        let saved = self.groups.active.is_some();
        let resp = ui
            .interact(edit, ui.id().with("edit_group"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        p.rect_filled(
            edit,
            7.,
            if resp.hovered() {
                BORDER_HAIRLINE
            } else {
                Color32::from_rgb(48, 50, 53)
            },
        );
        p.text(
            edit.center(),
            Align2::CENTER_CENTER,
            if saved { "Edit group" } else { "Save group" },
            bold(16. * s),
            TEXT_PRIMARY,
        );
        if resp.clicked() {
            self.edit_group(saved)
        }
        self.disk_meter(
            ui,
            snap,
            Rect::from_min_max(at(0., 130.), pos2(right, at(0., 189.).y)),
            s,
        );
        p.text(
            at(0., 227.),
            Align2::LEFT_CENTER,
            "Instances",
            bold(21. * s),
            TEXT_PRIMARY,
        );
        let ids = self.groups.visible();
        p.text(
            at(124., 227.),
            Align2::LEFT_CENTER,
            format!("{} selected", self.groups.selected.len()),
            FontId::proportional(15. * s),
            TEXT_MUTED,
        );
        let new =
            Rect::from_center_size(pos2(right - 68. * s, at(0., 227.).y), vec2(141., 36.) * s);
        let resp = ui
            .interact(new, ui.id().with("new"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        p.text(
            new.right_center(),
            Align2::RIGHT_CENTER,
            "+  New instance",
            bold(16. * s),
            if resp.hovered() {
                ACCENT_AMBER
            } else {
                TEXT_PRIMARY
            },
        );
        if resp.clicked() {
            self.create_form = CreateFormState::default();
            self.create_form.open = true;
        }
        let live = ui
            .interact(
                new.translate(vec2(-159. * s, 0.)),
                ui.id().with("live"),
                Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Show small live previews from the display");
        if live.clicked() {
            self.previews.enabled = !self.previews.enabled;
        }
        let previews = self.previews.enabled;
        check(
            &p,
            live.rect.left_center() + vec2(10. * s, 0.),
            16. * s,
            previews,
        );
        p.text(
            live.rect.left_center() + vec2(26. * s, 0.),
            Align2::LEFT_CENTER,
            "Live previews",
            FontId::proportional(15. * s),
            TEXT_SECONDARY,
        );
        let w = right - left;
        let name_x = left + if previews { 166. * s } else { 48. * s };
        let state_x = left + w * 0.355;
        let mem_x = left + w * 0.54;
        let disk_x = left + w * 0.667;
        let res_x = left + w * 0.805;
        let (header, _) = ui.allocate_exact_size(vec2(width, 40. * s), Sense::hover());
        let y = header.center().y;
        p.rect_filled(header.shrink2(vec2(inset, 0.)), 5., BG_CARD);
        for (x, label) in [
            (name_x, "Name"),
            (state_x, "Status"),
            (mem_x, "RAM"),
            (disk_x, "Profile disk"),
            (res_x, "Resolution"),
        ] {
            p.text(
                pos2(x, y),
                Align2::LEFT_CENTER,
                label,
                bold(14. * s),
                TEXT_SECONDARY,
            );
        }
        if previews {
            p.text(
                pos2(left + 48. * s, y),
                Align2::LEFT_CENTER,
                "Preview",
                bold(14. * s),
                TEXT_SECONDARY,
            );
        }
        let all = !ids.is_empty() && self.groups.selected == ids;
        let select = pos2(left + 21. * s, y);
        check(&p, select, 18. * s, all);
        if !ids.is_empty()
            && ui
                .interact(
                    Rect::from_center_size(select, Vec2::splat(34. * s)),
                    ui.id().with("all"),
                    Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Toggle all rows")
                .clicked()
        {
            self.groups.selected = if all { Default::default() } else { ids.clone() };
            self.persist();
        }
        if ids.is_empty() {
            ui.add_space(12.);
            ui.horizontal(|ui| {
                ui.add_space(inset);
                if ui.link("Choose profiles from All instances").clicked() {
                    self.tab = NavTab::Instances;
                }
            });
        }
        for id in &ids {
            let (row, _) = ui.allocate_exact_size(
                vec2(
                    width,
                    if previews && !compact {
                        72. * s
                    } else {
                        57. * s
                    },
                ),
                Sense::hover(),
            );
            if !ui.is_rect_visible(row) {
                continue;
            }
            let y = row.center().y;
            let inst = snap.instances.iter().find(|i| i.id == *id);
            let area =
                Rect::from_min_max(pos2(left, row.top()), pos2(right - 45. * s, row.bottom()));
            let response = ui
                .interact(area, ui.id().with(("select", id)), Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if response.hovered() {
                p.rect_filled(area, 4., BG_BAR);
            }
            p.hline(
                left..=right,
                row.bottom() - 0.5,
                Stroke::new(1.0_f32, BORDER_HAIRLINE),
            );
            check(
                &p,
                pos2(left + 21. * s, y),
                18. * s,
                self.groups.selected.contains(id),
            );
            if previews {
                self.previews.paint(
                    ui,
                    snap,
                    id,
                    Rect::from_center_size(pos2(left + 96. * s, y), vec2(96., 54.) * s),
                );
            }
            text(
                &p,
                pos2(name_x, y),
                id,
                bold(17. * s),
                TEXT_PRIMARY,
                state_x - name_x - 15. * s,
            );
            let (state, color) = if inst.is_some() {
                status(snap, id)
            } else {
                ("Missing", STATUS_DANGER)
            };
            p.circle_filled(pos2(state_x + 5. * s, y), 4. * s, color);
            text(
                &p,
                pos2(state_x + 18. * s, y),
                state,
                FontId::proportional(15. * s),
                TEXT_PRIMARY,
                mem_x - state_x - 24. * s,
            );
            text(
                &p,
                pos2(mem_x, y),
                &memory(snap, id),
                FontId::monospace(15. * s),
                TEXT_SECONDARY,
                disk_x - mem_x - 4. * s,
            );
            text(
                &p,
                pos2(disk_x, y),
                &snap.disk.profile(id),
                FontId::monospace(15. * s),
                TEXT_SECONDARY,
                res_x - disk_x - 4. * s,
            );
            if let Some(inst) = inst {
                text(
                    &p,
                    pos2(res_x, y),
                    &format!("{} × {}", inst.display.width, inst.display.height),
                    FontId::monospace(15. * s),
                    TEXT_SECONDARY,
                    right - res_x - 42. * s,
                );
                self.instance_menu(
                    ui,
                    Rect::from_center_size(pos2(right - 19. * s, y), Vec2::splat(38. * s)),
                    inst,
                    snap,
                );
            }
            if response.clicked() {
                self.toggle(id);
            }
            if !previews
                || !response.hovered()
                || ui.input(|i| i.pointer.hover_pos().is_some_and(|p| p.x >= name_x))
            {
                response.on_hover_text(format!("{id}{}", resource_details(snap, id)));
            }
        }
        let (base, _) = ui.allocate_exact_size(
            vec2(width, if compact { 42. } else { 66. } * s),
            Sense::hover(),
        );
        let y = base.center().y;
        p.text(
            pos2(left, y),
            Align2::LEFT_CENTER,
            if selection.template.is_some() {
                "Shared template"
            } else {
                "Templates"
            },
            FontId::proportional(16. * s),
            TEXT_MUTED,
        );
        text(
            &p,
            pos2(left + 155. * s, y),
            selection.template.as_deref().unwrap_or("Browse templates"),
            FontId::monospace(15. * s),
            TEXT_PRIMARY,
            w - 310. * s,
        );
        if link(ui, pos2(right - 8., y), "Manage", s * 0.82) {
            self.tab = NavTab::Templates;
            self.template_target = selection.template;
        }
    }
    fn disk_meter(&mut self, ui: &mut Ui, snap: &UiSnapshot, r: Rect, s: f32) {
        let ids = &self.groups.selected;
        let p = ui.painter();
        let y = r.top() + 16. * s;
        let x = |v: f32| pos2(r.left() + v * s, y);
        let private = Color32::from_rgb(128, 191, 226);
        let track = Rect::from_min_size(x(0.) + vec2(0., 25. * s), vec2(r.width(), 9. * s));
        p.rect_filled(track, 3., BORDER_HAIRLINE);
        let refresh = ui.interact(
            Rect::from_center_size(pos2(r.right() - 34. * s, y), vec2(72., 32.) * s),
            ui.id().with("refresh-storage"),
            Sense::click(),
        );
        p.text(
            pos2(r.right(), y),
            Align2::RIGHT_CENTER,
            if snap.disk.scanning {
                "Scanning…"
            } else {
                "Refresh"
            },
            FontId::proportional(14. * s),
            if refresh.hovered() {
                ACCENT_AMBER
            } else {
                TEXT_MUTED
            },
        );
        if !snap.disk.scanning
            && refresh
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
        {
            self.bridge.send(UiAction::Refresh);
        }
        p.text(
            x(0.),
            Align2::LEFT_CENTER,
            "Disk usage",
            bold(17. * s),
            TEXT_PRIMARY,
        );
        let totals = snap.disk.total(snap, ids);
        let hint = if ids.is_empty() {
            "Select profiles to see their disk usage"
        } else if totals.is_some() {
            ""
        } else if snap.disk.scanning {
            "Measuring selected profiles…"
        } else if !snap.daemon_online {
            "Start the engine to read protected files"
        } else {
            "Incomplete data · Check profiles and engine version"
        };
        if !hint.is_empty() {
            text(
                p,
                x(116.),
                hint,
                FontId::proportional(15. * s),
                TEXT_SECONDARY,
                r.width() - 210. * s,
            );
            return;
        }
        let Some(totals) = totals else { return };
        let total = totals.shared.saturating_add(totals.profiles);
        p.text(
            x(116.),
            Align2::LEFT_CENTER,
            storage::size(total),
            bold(18. * s),
            TEXT_PRIMARY,
        );
        let split =
            track.left() + track.width() * (totals.shared as f64 / total.max(1) as f64) as f32;
        let mut start = r.right() - 105. * s;
        for (label, bytes, color, a, b) in [
            ("profiles", totals.profiles, private, split, track.right()),
            ("shared", totals.shared, ACCENT_AMBER, track.left(), split),
        ] {
            let label = format!("{} {label}", storage::size(bytes));
            let rect = p.text(
                pos2(start, y),
                Align2::RIGHT_CENTER,
                label,
                FontId::proportional(16. * s),
                TEXT_SECONDARY,
            );
            p.circle_filled(rect.left_center() - vec2(12. * s, 0.), 4.5 * s, color);
            start = rect.left() - 44. * s;
            if bytes > 0 && b > a {
                p.rect_filled(
                    Rect::from_min_max(pos2(a, track.top()), pos2(b, track.bottom())),
                    3.,
                    color,
                );
            }
        }
        ui.interact(track.expand(5. * s), ui.id().with("disk-details"), Sense::hover())
            .on_hover_text("Selected profiles and their templates. Each template counts once.\nExcludes Android images and ARM translation. Reflinks may share physical blocks.\nProfile disk includes private data, caches and later updates.");
    }

    pub(super) fn action_button(
        &mut self,
        ui: &mut Ui,
        r: Rect,
        s: f32,
        action: &NextAction,
        enabled: bool,
    ) {
        let resp = ui.interact(
            r,
            ui.id().with(("launch", action)),
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        let p = ui.painter();
        let fill = if !enabled {
            TEXT_MUTED
        } else if resp.hovered() {
            ACCENT_AMBER_LIGHT
        } else {
            ACCENT_AMBER
        };
        p.rect_filled(r, 7., fill);
        let launch = matches!(action, NextAction::Launch(_));
        let offset = if launch {
            vec2(20. * s, 0.)
        } else {
            Vec2::ZERO
        };
        let label = p.text(
            r.center() + offset,
            Align2::CENTER_CENTER,
            action.label(),
            bold(16.5 * s),
            Color32::BLACK,
        );
        if launch {
            let at = label.left_center() - vec2(30. * s, 0.);
            p.add(egui::Shape::convex_polygon(
                vec![
                    at - vec2(9., 10.) * s,
                    at + vec2(10., 0.) * s,
                    at + vec2(-9., 10.) * s,
                ],
                Color32::BLACK,
                Stroke::NONE,
            ));
        }
        if !enabled {
            return;
        }
        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        let clicked = resp.clicked();
        if matches!(action, NextAction::Display) {
            resp.on_hover_text("Minimize the launcher to return to the display. Switch windows with Alt+Tab if needed.");
        }
        if clicked {
            match action {
                NextAction::Launch(ids) => self.launch(ids.clone()),
                NextAction::StartEngine => self.dispatch(UiAction::StartDaemon),
                NextAction::Retry => self.dispatch(UiAction::Refresh),
                NextAction::Display => ui
                    .ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Minimized(true)),
                NextAction::Recover => {
                    let hint = "Display closed. Stop the affected guests in Instances, then launch them again.";
                    self.message = Some(hint.into());
                }
                NextAction::Select | NextAction::Manage => self.tab = NavTab::Instances,
            }
        }
    }
}

/// Keep the same resource information on the group page and in the instance list.
pub(super) fn resource_details(snap: &UiSnapshot, id: &str) -> String {
    let mut details = snap
        .protection(id)
        .map(|p| format!("\n{}", p.message))
        .unwrap_or_default();
    if !snap.daemon_online || !snap.status_available {
        return details;
    }
    let Some(c) = snap
        .live_status
        .get(id)
        .and_then(|s| s.metrics.coverage.as_ref())
    else {
        return details;
    };
    details.push_str(&format!(
        "\nCgroup covers {} of {} guest processes",
        c.in_instance_cgroup, c.guest_processes
    ));
    if let Some(limits) = &c.limits {
        let mut parts = Vec::new();
        if let Some(cpu) = limits.cpu_quota_percent {
            parts.push(format!("CPU {cpu}%"));
        }
        if let Some(ram) = limits.memory_max_mb {
            parts.push(format!("RAM {ram} MiB"));
        }
        if let Some(tasks) = limits.pids_max {
            parts.push(match limits.pids_current {
                Some(used) => format!("{used}/{tasks} tasks"),
                None => format!("Task limit {tasks}"),
            });
        }
        if !parts.is_empty() {
            details.push('\n');
            details.push_str(&parts.join("  ·  "));
        }
    }
    for message in &c.warnings {
        details.push('\n');
        details.push_str(message);
    }
    details
}

pub(super) fn status(snap: &UiSnapshot, id: &str) -> (&'static str, Color32) {
    if !snap.daemon_online || !snap.status_available {
        return ("Unknown", TEXT_MUTED);
    }
    let guest = snap.live_status.get(id);
    let coverage = guest.and_then(|s| s.metrics.coverage.as_ref());
    let warning = coverage
        .is_some_and(|c| !c.cgroup_complete || !c.memory_complete || !c.warnings.is_empty());
    let protection = snap.protection(id).map(|p| p.state);
    let overloaded = matches!(
        protection,
        Some(ProtectionState::Paused | ProtectionState::PauseFailed)
    );
    match guest.map(|a| a.state).unwrap_or(InstanceState::Stopped) {
        InstanceState::Frozen if coverage.is_some_and(|c| c.partially_frozen) => {
            ("Partial freeze", STATUS_DANGER)
        }
        InstanceState::Frozen if protection == Some(ProtectionState::Paused) => {
            ("Auto-paused", STATUS_DANGER)
        }
        InstanceState::Running | InstanceState::Starting if overloaded => {
            ("Overloaded ⚠", STATUS_DANGER)
        }
        InstanceState::Running | InstanceState::Starting
            if protection == Some(ProtectionState::Warning) =>
        {
            ("High load ⚠", ACCENT_AMBER_LIGHT)
        }
        InstanceState::Running | InstanceState::Starting
            if protection == Some(ProtectionState::Unavailable) =>
        {
            ("Unmonitored ⚠", ACCENT_AMBER_LIGHT)
        }
        InstanceState::Frozen if warning => ("Frozen ⚠", ACCENT_AMBER_LIGHT),
        InstanceState::Running if warning => ("Running ⚠", ACCENT_AMBER_LIGHT),
        InstanceState::Running => ("Running", STATUS_ONLINE),
        InstanceState::Starting => ("Starting", STATUS_ECO),
        InstanceState::Stopping => ("Stopping", STATUS_ECO),
        InstanceState::Failed if snap.recovery(id).is_some() => ("Recovery needed", STATUS_DANGER),
        InstanceState::Failed => ("Cleanup needed", STATUS_DANGER),
        InstanceState::Frozen => ("Frozen", Color32::from_rgb(105, 185, 255)),
        InstanceState::Stopped => ("Stopped", Color32::from_gray(138)),
    }
}

/// A notice scrolls once it is taller than a fifth of the window. A panel only offers the
/// height it had in the previous frame, so the bound is also claimed as the minimum; the
/// area still shrinks to short content.
fn notice_scroll(ctx: &egui::Context, id: &str) -> egui::ScrollArea {
    let height = (ctx.screen_rect().height() * 0.2).clamp(44., 200.);
    egui::ScrollArea::vertical()
        .id_salt(id)
        .min_scrolled_height(height)
        .max_height(height)
}

fn alert_title(state: ProtectionState) -> &'static str {
    match state {
        ProtectionState::Paused => "Paused automatically",
        ProtectionState::PauseFailed => "Overload, automatic pause failed",
        ProtectionState::Warning => "High load",
        ProtectionState::Unavailable => "Overload protection unavailable",
    }
}

fn alert_color(state: ProtectionState) -> Color32 {
    match state {
        ProtectionState::Warning | ProtectionState::Unavailable => ACCENT_AMBER_LIGHT,
        _ => STATUS_DANGER,
    }
}

fn link(ui: &mut Ui, at: Pos2, label: &str, s: f32) -> bool {
    let r = Rect::from_center_size(at - vec2(60. * s, 0.), vec2(136., 42.) * s);
    let resp = ui
        .interact(r, ui.id().with(label), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let color = if resp.hovered() {
        ACCENT_AMBER_LIGHT
    } else {
        TEXT_PRIMARY
    };
    let p = ui.painter();
    p.text(
        at - vec2(28. * s, 0.),
        Align2::RIGHT_CENTER,
        label,
        FontId::proportional(20. * s),
        color,
    );
    let stroke = Stroke::new(2.0_f32, color);
    p.line_segment([at - vec2(18. * s, 0.), at], stroke);
    p.add(egui::Shape::line(
        vec![at - vec2(7., 7.) * s, at, at + vec2(-7., 7.) * s],
        stroke,
    ));
    resp.clicked()
}

fn layers(p: &Painter, c: Pos2, s: f32) {
    let edge = vec2(15., 0.) * s;
    let down = vec2(0., 6.) * s;
    let stroke = Stroke::new(1.7_f32, TEXT_PRIMARY);
    p.add(egui::Shape::closed_line(
        vec![c - edge - down, c - down * 2., c + edge - down, c],
        stroke,
    ));
    for v in [c, c + down] {
        p.add(egui::Shape::line(
            vec![v - edge, v + down, v + edge],
            stroke,
        ));
    }
}

fn nav_row(
    ui: &mut Ui,
    r: Rect,
    label: &str,
    count: Option<usize>,
    active: bool,
    tab: Option<NavTab>,
    s: f32,
) -> bool {
    let response = ui
        .interact(r, ui.id().with((tab, label)), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let p = ui.painter();
    if active || response.hovered() {
        p.rect_filled(r, 7., if active { BORDER_HAIRLINE } else { BG_CARD });
    }
    if active {
        p.rect_filled(
            Rect::from_center_size(r.left_center() + vec2(2., 0.), vec2(3., 29.) * s),
            2.,
            ACCENT_AMBER,
        );
    }
    let c = r.left_center() + vec2(24. * s, 0.);
    let stroke = Stroke::new(1.6 * s, if active { ACCENT_AMBER } else { TEXT_MUTED });
    match tab {
        Some(NavTab::Games) => {
            for x in [-8., -2., 5.] {
                let offset = if x == 5. { 3. } else { 0. };
                p.line_segment(
                    [c + vec2(x, -8.) * s, c + vec2(x + offset, 8.) * s],
                    Stroke::new(3. * s, stroke.color),
                );
            }
        }
        Some(NavTab::Templates) => layers(p, c, s * 0.68),
        Some(NavTab::Settings) => {
            for d in [-5., 5.] {
                p.line_segment([c + vec2(-9., d) * s, c + vec2(9., d) * s], stroke);
                p.circle_filled(c + vec2(d * 0.7, d) * s, 3. * s, stroke.color);
            }
        }
        Some(NavTab::Home) => {
            p.add(egui::Shape::closed_line(
                vec![
                    c + vec2(-5., -8.) * s,
                    c + vec2(8., 0.) * s,
                    c + vec2(-5., 8.) * s,
                ],
                stroke,
            ));
        }
        _ => {
            for x in [-5., 5.] {
                for y in [-5., 5.] {
                    p.rect_stroke(
                        Rect::from_center_size(c + vec2(x, y) * s, Vec2::splat(7. * s)),
                        1.,
                        stroke,
                        egui::StrokeKind::Inside,
                    );
                }
            }
        }
    }
    text(
        p,
        r.left_center() + vec2(48. * s, 0.),
        label,
        if active {
            bold(16. * s)
        } else {
            FontId::proportional(17. * s)
        },
        TEXT_PRIMARY,
        r.width() - if count.is_some() { 90. * s } else { 54. * s },
    );
    if let Some(n) = count {
        p.text(
            r.right_center() - vec2(16. * s, 0.),
            Align2::RIGHT_CENTER,
            n,
            FontId::proportional(15. * s),
            TEXT_SECONDARY,
        );
    }
    if label.chars().count() > 13 {
        response.clone().on_hover_text(label);
    }
    response.clicked()
}

pub(super) fn memory(snap: &UiSnapshot, id: &str) -> String {
    use ferrodroid_core::backend::MemorySource;
    let Some(guest) = snap.live_status.get(id).filter(|a| {
        snap.daemon_online && snap.status_available && a.state != InstanceState::Stopped
    }) else {
        return "—".into();
    };
    let ram = format!("{} MiB", guest.metrics.memory_current_bytes / (1024 * 1024));
    match guest.metrics.coverage.as_deref() {
        Some(c) if c.memory_source == MemorySource::Unavailable => "—".into(),
        Some(c) if !c.memory_complete => format!("{ram}*"),
        _ => ram,
    }
}
