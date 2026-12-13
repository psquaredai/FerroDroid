const LOGO_BYTES: &[u8] = include_bytes!("../assets/logo.jpg");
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
