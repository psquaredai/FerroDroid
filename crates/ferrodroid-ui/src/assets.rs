use egui::{ColorImage, TextureHandle, TextureOptions};

const LOGO_BYTES: &[u8] = include_bytes!("../assets/logo.jpg");
pub struct UiAssets {
    pub hero: TextureHandle,
    covers: TextureHandle,
}

impl UiAssets {
    pub fn load(ctx: &egui::Context) -> Self {
        Self {
            hero: load_texture(
                ctx,
                "horizon",
                include_bytes!("../assets/volcanic-horizon.jpg"),
            ),
            covers: load_texture(ctx, "covers", include_bytes!("../assets/landscapes.jpg")),
        }
    }

    pub fn paint_cover(
        &self,
        ui: &egui::Ui,
        id: &str,
        rect: egui::Rect,
        radius: egui::CornerRadius,
    ) {
        // Consecutively numbered guests cycle through the atlas, independent of list order.
        let index = id
            .rsplit('-')
            .next()
            .and_then(|n| n.parse::<usize>().ok())
            .map(|n| n.saturating_sub(1))
            .unwrap_or_else(|| {
                id.bytes()
                    .fold(0usize, |v, b| v.wrapping_mul(31).wrapping_add(b.into()))
            })
            % 4;
        let origin = egui::pos2((index % 2) as f32 * 0.5, (index / 2) as f32 * 0.5);
        let tile = egui::Rect::from_min_size(origin, egui::Vec2::splat(0.5)).shrink(0.002);
        let crop = crate::theme::cover_uv(self.covers.size_vec2(), rect.size());
        let uv = egui::Rect::from_min_max(
            tile.lerp_inside(crop.min.to_vec2()),
            tile.lerp_inside(crop.max.to_vec2()),
        );
        egui::Image::new(&self.covers)
            .uv(uv)
            .corner_radius(radius)
            .paint_at(ui, rect);
    }

    pub fn window_icon() -> Option<egui::IconData> {
        let img = image::load_from_memory(LOGO_BYTES).ok()?.resize_exact(
            128,
            128,
            image::imageops::FilterType::Lanczos3,
        );
        let rgba = img.to_rgba8();
        let (width, height) = rgba.dimensions();
        Some(egui::IconData {
            rgba: rgba.into_raw(),
            width,
            height,
        })
    }
}

fn load_texture(ctx: &egui::Context, name: &str, bytes: &[u8]) -> TextureHandle {
    let decoded = image::load_from_memory(bytes)
        .expect("embedded UI asset should be valid image")
        .to_rgba8();
    let size = [decoded.width() as usize, decoded.height() as usize];
    let color_image = ColorImage::from_rgba_unmultiplied(size, decoded.as_raw());
    ctx.load_texture(name, color_image, TextureOptions::LINEAR)
}
