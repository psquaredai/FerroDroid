use egui::{Color32, CornerRadius, FontId, Pos2, Rect, RichText, Stroke, Style, Vec2, Visuals};

pub const BG_CANVAS: Color32 = Color32::from_rgb(23, 25, 27);
pub const BG_BAR: Color32 = Color32::from_rgb(30, 32, 34);
pub const BG_CARD: Color32 = Color32::from_rgb(37, 39, 42);
const BG_SURFACE_BTN: Color32 = Color32::from_rgb(49, 52, 56);
const BG_SURFACE_BTN_HOVER: Color32 = Color32::from_rgb(51, 53, 60);
pub const BORDER_HAIRLINE: Color32 = Color32::from_rgb(53, 55, 57);
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(250, 248, 244);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(202, 202, 209);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(159, 161, 172);
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(255, 156, 64);
pub const ACCENT_AMBER_LIGHT: Color32 = Color32::from_rgb(255, 163, 66);
pub const STATUS_ONLINE: Color32 = Color32::from_rgb(115, 206, 152);
pub const STATUS_ECO: Color32 = Color32::from_rgb(248, 174, 58);
pub const STATUS_DANGER: Color32 = Color32::from_rgb(255, 113, 106);

pub fn bold(size: f32) -> FontId {
    FontId::new(size, egui::FontFamily::Name("heading".into()))
}

fn install_fonts(ctx: &egui::Context) {
    use egui::{FontData, FontDefinitions, FontFamily};
    let mut fonts = FontDefinitions::default();
    let mut headings = fonts.families[&FontFamily::Proportional].clone();
    // Prefer the desktop font. Keep egui's bundled fonts for other distros and missing glyphs.
    for (dir, regular, bold) in [
        (
            "/usr/share/fonts/noto",
            "NotoSans-Regular.ttf",
            "NotoSans-Bold.ttf",
        ),
        (
            "/usr/share/fonts/truetype/noto",
            "NotoSans-Regular.ttf",
            "NotoSans-Bold.ttf",
        ),
        (
            "/usr/share/fonts/TTF",
            "DejaVuSans.ttf",
            "DejaVuSans-Bold.ttf",
        ),
        (
            "/usr/share/fonts/truetype/dejavu",
            "DejaVuSans.ttf",
            "DejaVuSans-Bold.ttf",
        ),
    ] {
        let read = |name: &str| std::fs::read(std::path::Path::new(dir).join(name));
        if let (Ok(body), Ok(heavy)) = (read(regular), read(bold)) {
            fonts
                .font_data
                .insert("body".into(), FontData::from_owned(body).into());
            fonts
                .font_data
                .insert("bold".into(), FontData::from_owned(heavy).into());
            fonts
                .families
                .get_mut(&FontFamily::Proportional)
                .unwrap()
                .insert(0, "body".into());
            headings.insert(0, "bold".into());
            break;
        }
    }
    fonts
        .families
        .insert(FontFamily::Name("heading".into()), headings);
    ctx.set_fonts(fonts);
}

pub fn apply_launcher_theme(ctx: &egui::Context) {
    install_fonts(ctx);
    let mut style: Style = (*ctx.style()).clone();
    let mut visuals = Visuals::dark();

    visuals.window_fill = BG_CARD;
    visuals.panel_fill = BG_CANVAS;
    visuals.faint_bg_color = BG_CARD;
    visuals.extreme_bg_color = Color32::from_rgb(10, 9, 13);

    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_HAIRLINE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(12);

    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(74, 77, 82));
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);

    visuals.widgets.hovered.bg_fill = BG_SURFACE_BTN_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_AMBER_LIGHT);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);

    visuals.widgets.active.bg_fill = Color32::from_rgb(217, 94, 15);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_AMBER_LIGHT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);

    visuals.selection.bg_fill = Color32::from_rgb(81, 55, 33);
    visuals.widgets.inactive.weak_bg_fill = BG_SURFACE_BTN;
    visuals.widgets.hovered.weak_bg_fill = BG_SURFACE_BTN_HOVER;
    visuals.widgets.inactive.expansion = 0.;
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(63, 66, 70);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_AMBER);

    visuals.window_corner_radius = CornerRadius::same(12);
    visuals.window_stroke = Stroke::new(1.0_f32, BORDER_HAIRLINE);

    style.visuals = visuals;
    style.spacing.item_spacing = egui::vec2(10.0, 10.0);

    style.spacing.window_margin = egui::Margin::same(16);
    style.spacing.interact_size.y = 30.;
    style.spacing.icon_width = 16.;
    style.spacing.button_padding = egui::vec2(12., 6.);
    style.spacing.slider_width = 164.;
    style
        .text_styles
        .insert(egui::TextStyle::Small, FontId::proportional(12.5));
    style
        .text_styles
        .insert(egui::TextStyle::Body, FontId::proportional(14.));
    style
        .text_styles
        .insert(egui::TextStyle::Button, FontId::proportional(14.));
    ctx.set_style(style);
}

/// Draw crisp vector Rust-Amber hexagonal FerroDroid emblem directly on the painter.
pub fn paint_ferro_emblem(painter: &egui::Painter, center: Pos2, radius: f32) {
    let hex_points = |r: f32| -> Vec<Pos2> {
        (0..6)
            .map(|i| {
                let angle = (i as f32 * 60.0 - 90.0).to_radians();
                Pos2::new(center.x + r * angle.cos(), center.y + r * angle.sin())
            })
            .collect()
    };

    // Outer rust-amber hexagon
    painter.add(egui::Shape::convex_polygon(
        hex_points(radius),
        Color32::TRANSPARENT,
        Stroke::new(2.0_f32, ACCENT_AMBER),
    ));
    // Inner chevron / forge mark
    let inner = radius * 0.56;
    painter.add(egui::Shape::closed_line(
        vec![
            Pos2::new(center.x, center.y - inner),
            Pos2::new(center.x + inner * 0.85, center.y - inner * 0.3),
            Pos2::new(center.x, center.y + inner * 0.15),
            Pos2::new(center.x - inner * 0.85, center.y - inner * 0.3),
        ],
        Stroke::new(1.8_f32, ACCENT_AMBER),
    ));
    painter.line_segment(
        [
            Pos2::new(center.x - inner * 0.55, center.y + inner * 0.35),
            Pos2::new(center.x, center.y + inner * 0.8),
        ],
        Stroke::new(1.8_f32, ACCENT_AMBER_LIGHT),
    );
    painter.line_segment(
        [
            Pos2::new(center.x + inner * 0.55, center.y + inner * 0.35),
            Pos2::new(center.x, center.y + inner * 0.8),
        ],
        Stroke::new(1.8_f32, ACCENT_AMBER_LIGHT),
    );
}

/// Restrained status pill (smoked dark tint + colored dot/text).
pub fn status_pill(ui: &mut egui::Ui, label: &str, color: Color32) {
    let fill = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 24);
    let border = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 95);
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(99))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(
                RichText::new(label)
                    .color(color)
                    .font(FontId::proportional(11.5))
                    .strong(),
            );
        });
}

pub fn dialog(
    ctx: &egui::Context,
    id: &str,
    title: &str,
    width: f32,
    body: impl FnOnce(&mut egui::Ui),
) -> bool {
    let mut close = false;
    let modal = egui::Modal::new(egui::Id::new(id))
        .frame(egui::Frame::window(&ctx.style()).inner_margin(22))
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).font(bold(22.)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui
                        .add(egui::Button::new(RichText::new("×").size(21.)).frame(false))
                        .on_hover_text("Close  ·  Esc")
                        .clicked();
                });
            });
            ui.separator();
            body(ui);
        });
    close || modal.should_close()
}

pub fn surface_card(border: Color32, fill: Color32) -> egui::Frame {
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(16))
}

/// Signature fiery Rust-Amber primary CTA button.
pub fn primary_cta(label: &str) -> egui::Button<'_> {
    egui::Button::new(
        RichText::new(label)
            .color(Color32::BLACK)
            .font(bold(14.0))
            .strong(),
    )
    .fill(ACCENT_AMBER)
    .stroke(Stroke::new(1.0_f32, ACCENT_AMBER_LIGHT))
    .corner_radius(CornerRadius::same(7))
}

/// Smoked glass secondary button.
pub fn secondary_action(label: &str) -> egui::Button<'_> {
    egui::Button::new(
        RichText::new(label)
            .color(TEXT_PRIMARY)
            .font(FontId::proportional(14.))
            .strong(),
    )
    .fill(BG_SURFACE_BTN)
    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
    .corner_radius(CornerRadius::same(6))
}

/// Restrained crimson danger button.
pub fn danger_action(label: &str) -> egui::Button<'_> {
    egui::Button::new(
        RichText::new(label)
            .color(Color32::from_rgb(254, 226, 226))
            .font(FontId::proportional(12.5))
            .strong(),
    )
    .fill(Color32::from_rgb(83, 39, 39))
    .stroke(Stroke::new(
        1.0_f32,
        Color32::from_rgba_unmultiplied(239, 68, 68, 150),
    ))
    .corner_radius(CornerRadius::same(6))
}

/// Single-line text with ellipsis, placed at the left edge and vertical center.
pub fn text(
    p: &egui::Painter,
    at: Pos2,
    value: &str,
    font: FontId,
    color: Color32,
    width: f32,
) -> Rect {
    let mut job = egui::text::LayoutJob::simple_singleline(value.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(1.));
    let g = p.layout_job(job);
    let r = egui::Align2::LEFT_CENTER.anchor_size(at, g.size());
    p.galley(r.min, g, color);
    r
}

pub fn check(p: &egui::Painter, center: Pos2, size: f32, checked: bool) {
    let rect = Rect::from_center_size(center, Vec2::splat(size));
    if checked {
        p.rect_filled(rect, 4., ACCENT_AMBER);
        p.add(egui::Shape::line(
            vec![
                center + Vec2::new(-0.25, 0.) * size,
                center + Vec2::new(-0.08, 0.16) * size,
                center + Vec2::new(0.26, -0.18) * size,
            ],
            Stroke::new(2.0_f32, Color32::BLACK),
        ));
    } else {
        p.rect(
            rect,
            4.,
            Color32::from_black_alpha(155),
            Stroke::new(1.0_f32, TEXT_SECONDARY),
            egui::StrokeKind::Inside,
        );
    }
}
