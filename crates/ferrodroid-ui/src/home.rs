use super::*;
use egui::{Align2, Painter, Ui, pos2, vec2};
use ferrodroid_core::{
    InstanceStatus,
    backend::{ProtectionState, ProtectionStatus},
};

impl FerroDroidApp {
    pub(super) fn navigation(&mut self, ctx: &egui::Context, snap: &UiSnapshot, s: f32) {
        let h = 61. * s;
        egui::TopBottomPanel::top("navigation")
            .exact_height(h)
            .frame(egui::Frame::NONE.fill(BG_BAR))
            .show(ctx, |ui| {
                let r = ui.max_rect();
                let p = ui.painter().clone();
                let y = r.center().y;
                let compact = r.width() < 1050.;
                let left = if compact { 18. } else { 38. * s };
                p.hline(
                    r.x_range(),
                    r.bottom() - 0.5,
                    Stroke::new(1.0_f32, BORDER_HAIRLINE),
                );
                paint_ferro_emblem(&p, pos2(left + 19. * s, y), 19. * s);
                let word = p.text(
                    pos2(left + 56. * s, y),
                    Align2::LEFT_CENTER,
                    "FerroDroid",
                    bold(27. * s),
                    TEXT_PRIMARY,
                );
                let gap = if compact { 14. } else { 32. * s };
                let mut x = word.right() + gap + if compact { 0. } else { 13. * s };
                p.vline(
                    x,
                    y - 12. * s..=y + 12. * s,
                    Stroke::new(1.0_f32, TEXT_MUTED),
                );
                x += gap;
                for (tab, label) in [
                    (NavTab::Home, "Home"),
                    (NavTab::Instances, "Instances"),
                    (NavTab::Templates, "Templates"),
                    (NavTab::Settings, "Settings"),
                ] {
                    let active = self.tab == tab;
                    let width = match tab {
                        NavTab::Home => 80.,
                        NavTab::Instances => 112.,
                        NavTab::Templates => 115.,
                        NavTab::Settings => 98.,
                    } * s;
                    let area = Rect::from_min_size(pos2(x, r.top()), vec2(width, h));
                    let resp = ui
                        .interact(area, ui.id().with(tab), Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if resp.clicked() {
                        self.tab = tab;
                    }
                    if active {
                        p.rect_filled(
                            Rect::from_min_size(pos2(x, r.bottom() - 4.), vec2(width, 4.)),
                            0.,
                            ACCENT_AMBER,
                        );
                    }
                    p.text(
                        area.center(),
                        Align2::CENTER_CENTER,
                        label,
                        if active {
                            bold(20. * s)
                        } else {
                            FontId::proportional(20. * s)
                        },
                        if resp.hovered() {
                            ACCENT_AMBER_LIGHT
                        } else {
                            TEXT_PRIMARY
                        },
                    );
                    x += width + gap;
                }
                let new = Rect::from_center_size(pos2(r.right() - 72. * s, y), vec2(94., 36.) * s);
                let resp = ui
                    .interact(new, ui.id().with("new"), Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                p.rect_stroke(
                    new,
                    14.,
                    Stroke::new(
                        1.0_f32,
                        if resp.hovered() {
                            ACCENT_AMBER
                        } else {
                            TEXT_SECONDARY
                        },
                    ),
                    egui::StrokeKind::Inside,
                );
                p.text(
                    new.center(),
                    Align2::CENTER_CENTER,
                    "+ New",
                    FontId::proportional(19. * s),
                    TEXT_PRIMARY,
                );
                if resp.clicked() {
                    self.create_form = CreateFormState::default();
                    self.create_form.open = true;
                }
                let edge = new.left() - 28. * s;
                p.vline(
                    edge,
                    y - 12. * s..=y + 12. * s,
                    Stroke::new(1.0_f32, TEXT_MUTED),
                );
                let (status, color) = if snap.daemon_online {
                    ("Engine online", STATUS_ONLINE)
                } else if snap.last_refresh.is_some() {
                    ("Start engine", ACCENT_AMBER)
                } else {
                    ("Checking…", TEXT_MUTED)
                };
                let status_rect = p.text(
                    pos2(edge - 26. * s, y),
                    Align2::RIGHT_CENTER,
                    status,
                    FontId::proportional(18. * s),
                    if snap.daemon_online {
                        TEXT_PRIMARY
                    } else {
                        color
                    },
                );
                p.circle_filled(pos2(status_rect.left() - 18. * s, y), 6. * s, color);
                if !snap.daemon_online
                    && snap.last_refresh.is_some()
                    && snap.busy_message.is_none()
                    && ui
                        .interact(
                            status_rect.expand(6.),
                            ui.id().with("engine"),
                            Sense::click(),
                        )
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
                    pos2(44. * s, y),
                    6. * s,
                    if snap.compositor_online {
                        STATUS_ONLINE
                    } else {
                        TEXT_MUTED
                    },
                );
                let mut label = if snap.compositor_online {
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
                ] {
                    x = p
                        .text(
                            pos2(x, y),
                            Align2::RIGHT_CENTER,
                            name,
                            FontId::proportional(17.5 * s),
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
                    pos2(67. * s, y),
                    &label,
                    FontId::proportional(18. * s),
                    TEXT_SECONDARY,
                    x - 67. * s,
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
        let w = ui.available_width();
        let setup = snap.instances.is_empty() && self.groups.saved.is_empty();
        let gap = 12. * s;
        let inset = 38. * s;
        let card_w = (w - 2. * inset - 3. * gap) / 4.;
        let card_h = card_w / 1.87 + 85. * s;
        let hero_h = (height - card_h - 225. * s).clamp(205. * s, 380. * s);
        let (hero, _) = ui.allocate_exact_size(vec2(w, hero_h), Sense::hover());
        let p = ui.painter().clone();
        let art = hero.expand2(vec2(0., 22. * s)).translate(vec2(0., 22. * s));
        let crop = cover_uv(self.assets.hero.size_vec2(), art.size());
        let crop = crop.translate(vec2(0., (1. - crop.height()) * 0.32));
        p.image(self.assets.hero.id(), art, crop, Color32::WHITE);
        let dark = Color32::from_rgb(10, 11, 14);
        let cut = hero.left() + w * 0.49;
        fade(
            &p,
            Rect::from_min_max(art.min, pos2(cut, art.bottom())),
            false,
            dark,
            Color32::TRANSPARENT,
        );
        fade(
            &p,
            Rect::from_min_max(art.min, pos2(cut, art.bottom())),
            false,
            Color32::from_black_alpha(180),
            Color32::TRANSPARENT,
        );
        fade(
            &p,
            Rect::from_min_max(
                pos2(art.left(), art.bottom() - art.height() * 0.36),
                art.max,
            ),
            true,
            Color32::TRANSPARENT,
            BG_CANVAS,
        );
        let x = hero.left() + 59. * s;
        let y = hero.center().y - 6. * s;
        if snap.last_refresh.is_none() {
            p.text(
                pos2(x, y),
                Align2::LEFT_CENTER,
                "Loading library…",
                bold(32. * s),
                TEXT_PRIMARY,
            );
            return;
        }
        if setup {
            p.text(
                pos2(x, y - 46. * s),
                Align2::LEFT_CENTER,
                "GET STARTED",
                bold(18. * s),
                ACCENT_AMBER,
            );
            p.text(
                pos2(x, y),
                Align2::LEFT_CENTER,
                "Welcome to FerroDroid",
                bold(39. * s),
                TEXT_PRIMARY,
            );
            p.text(
                pos2(x, y + 47. * s),
                Align2::LEFT_CENTER,
                "Set up Android 13 for your first session.",
                FontId::proportional(19. * s),
                TEXT_PRIMARY,
            );
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(inset as i8, 8))
                .show(ui, |ui| self.render_onboarding_wizard(ui, snap));
            return;
        }

        let selection = Selection::new(snap, &self.groups.selected);
        let compact = hero.height() < 300. * s;
        let unit = if compact { s * 0.82 } else { s };
        let saved = self.groups.active.is_some();
        let name = self.groups.active.as_deref().unwrap_or("Quick launch");
        let overline = if saved {
            "SAVED GROUP"
        } else {
            "CURRENT SELECTION"
        };
        let mut job =
            egui::text::LayoutJob::simple_singleline(overline.into(), bold(18. * s), ACCENT_AMBER);
        job.sections[0].format.extra_letter_spacing = 2.2 * s;
        let heading = p.layout_job(job);
        p.galley(
            pos2(x, y - 94. * unit - heading.size().y / 2.),
            heading,
            ACCENT_AMBER,
        );
        let title = text(
            &p,
            pos2(x, y - 49. * unit),
            name,
            bold(47. * unit),
            TEXT_PRIMARY,
            w * 0.46,
        );
        let arrow = title.right_center() + vec2(32. * s, 2.);
        let picker = ui
            .interact(
                Rect::from_min_max(title.min, pos2(arrow.x + 18., title.bottom())),
                ui.id().with("group_picker"),
                Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("{name} · Switch group or choose a quick selection"));
        p.add(egui::Shape::line(
            vec![
                arrow - vec2(10., 5.) * s,
                arrow + vec2(0., 5.) * s,
                arrow + vec2(10., -5.) * s,
            ],
            Stroke::new(
                2.0_f32,
                if picker.hovered() {
                    ACCENT_AMBER
                } else {
                    TEXT_PRIMARY
                },
            ),
        ));
        self.group_picker(ui, &picker, snap);

        text(
            &p,
            pos2(x, y + 4. * unit),
            &selection.summary,
            FontId::proportional(20. * s),
            TEXT_PRIMARY,
            w * 0.53,
        );
        let button = Rect::from_min_size(pos2(x, y + 60. * unit), vec2(216., 54.) * s);
        self.action_button(
            ui,
            button,
            s,
            &selection.action,
            snap.busy_message.is_none(),
        );
        let edit = Rect::from_min_size(button.right_top() + vec2(21. * s, 0.), vec2(150., 54.) * s);
        let resp = ui
            .interact(edit, ui.id().with("edit_group"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        p.rect(
            edit,
            10.,
            Color32::from_rgba_unmultiplied(39, 40, 44, 220),
            Stroke::new(
                1.0_f32,
                if resp.hovered() {
                    TEXT_PRIMARY
                } else {
                    TEXT_MUTED
                },
            ),
            egui::StrokeKind::Inside,
        );
        p.text(
            edit.center(),
            Align2::CENTER_CENTER,
            if saved { "Edit group" } else { "Save group" },
            FontId::proportional(19. * s),
            TEXT_PRIMARY,
        );
        if resp.clicked() {
            self.edit_group(saved);
        }

        let ids = self.groups.visible();
        let rows = ids.len().max(1).div_ceil(4);
        let grid_h = rows as f32 * (card_h + gap) - gap;
        let (body, _) = ui.allocate_exact_size(vec2(w, grid_h + 184. * s), Sense::hover());
        let left = body.left() + inset;
        let right = body.right() - inset;
        let y = body.top() + 20. * s;
        p.text(
            pos2(left, y),
            Align2::LEFT_CENTER,
            if ids == self.groups.selected {
                "Selected instances"
            } else if saved {
                "Group instances"
            } else {
                "Quick selection"
            },
            bold(31. * s),
            TEXT_PRIMARY,
        );
        if link(ui, pos2(right - 8., y), "View all", s) {
            self.tab = NavTab::Instances;
        }
        let grid_top = body.top() + 65. * s;
        if ids.is_empty() {
            p.text(
                pos2(left, grid_top + 32. * s),
                Align2::LEFT_CENTER,
                "Choose guests from Instances or use the group menu above.",
                FontId::proportional(18. * s),
                TEXT_SECONDARY,
            );
        }
        for (i, id) in ids.iter().enumerate() {
            let rect = Rect::from_min_size(
                pos2(
                    left + (i % 4) as f32 * (card_w + gap),
                    grid_top + (i / 4) as f32 * (card_h + gap),
                ),
                vec2(card_w, card_h),
            );
            if ui.is_rect_visible(rect) {
                self.card(ui, snap, id, rect, s);
            }
        }
        let strip = Rect::from_min_size(
            pos2(left, grid_top + grid_h + 38. * s),
            vec2(right - left, 64. * s),
        );
        p.rect(
            strip,
            12.,
            Color32::from_rgb(29, 31, 36),
            Stroke::new(1.0_f32, BORDER_HAIRLINE),
            egui::StrokeKind::Inside,
        );
        let center = pos2(left + 47. * s, strip.center().y);
        layers(&p, center, s);
        let label = if selection.template.is_some() {
            "Shared template"
        } else {
            "Templates"
        };
        let end = p
            .text(
                pos2(left + 83. * s, center.y),
                Align2::LEFT_CENTER,
                label,
                bold(21. * s),
                TEXT_PRIMARY,
            )
            .right()
            + 30. * s;
        p.vline(
            end,
            center.y - 12. * s..=center.y + 12. * s,
            Stroke::new(1.0_f32, TEXT_MUTED),
        );
        let base = selection.template.as_deref().unwrap_or("Browse templates");
        text(
            &p,
            pos2(end + 31. * s, center.y),
            base,
            FontId::proportional(20. * s),
            TEXT_PRIMARY,
            right - end - 230. * s,
        );
        if link(ui, pos2(right - 30. * s, center.y), "Manage", s) {
            self.tab = NavTab::Templates;
            self.template_target = selection.template;
        }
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
        p.rect_filled(r, 10., fill);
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
            bold(if launch { 22. * s } else { 19. * s }),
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

    fn card(&mut self, ui: &mut Ui, snap: &UiSnapshot, id: &str, r: Rect, s: f32) {
        let inst = snap.instances.iter().find(|i| i.id == id);
        let p = ui.painter().clone();
        let menu = Rect::from_center_size(
            pos2(r.right() - 34. * s, r.bottom() - 43. * s),
            Vec2::splat(52. * s),
        );
        let clicked = ui
            .interact(r, ui.id().with(("select", id)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let radius = CornerRadius::same((14. * s) as u8);
        p.rect_filled(r, radius, BG_CARD);
        let art = Rect::from_min_max(r.min, pos2(r.right(), r.bottom() - 85. * s));
        self.assets.paint_cover(
            ui,
            id,
            art,
            CornerRadius {
                sw: 0,
                se: 0,
                ..radius
            },
        );
        p.rect_filled(
            art,
            CornerRadius {
                sw: 0,
                se: 0,
                ..radius
            },
            Color32::from_black_alpha(if inst.is_none() {
                175
            } else if clicked.hovered() {
                0
            } else {
                32
            }),
        );
        p.rect_stroke(
            r,
            radius,
            Stroke::new(
                1.0_f32,
                if clicked.hovered() {
                    TEXT_MUTED
                } else {
                    Color32::from_rgb(72, 75, 84)
                },
            ),
            egui::StrokeKind::Inside,
        );
        check(
            &p,
            r.min + vec2(31., 29.) * s,
            28. * s,
            self.groups.selected.contains(id),
        );
        let x = r.left() + 22. * s;
        text(
            &p,
            pos2(x, r.bottom() - 62. * s),
            id,
            bold(23. * s),
            TEXT_PRIMARY,
            r.width() - 86. * s,
        );
        let (label, color) = if inst.is_none() {
            ("Missing", STATUS_DANGER)
        } else {
            status(snap, id)
        };
        let y = r.bottom() - 29. * s;
        p.circle_filled(pos2(x + 6. * s, y), 5.5 * s, color);
        text(
            &p,
            pos2(x + 23. * s, y),
            label,
            FontId::proportional(17.5 * s),
            TEXT_SECONDARY,
            r.width() - 98. * s,
        );
        if let Some(inst) = inst {
            self.instance_menu(ui, menu, inst, snap);
        }
        if clicked.clicked() && !ui.rect_contains_pointer(menu) {
            self.toggle(id);
        }
        clicked.on_hover_text(format!("{id}{}", resource_details(snap, id)));
    }
}

/// Keep the same resource information on home cards and in the instance list.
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
