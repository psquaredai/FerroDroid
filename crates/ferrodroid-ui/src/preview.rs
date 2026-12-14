//! Pull small, ephemeral thumbnails on a worker. No subprocesses, polling of
//! Android or screenshots on disk. A stopped/restarted guest loses its texture.
use crate::UiSnapshot;
use egui::{ColorImage, TextureHandle, TextureOptions};
use ferrodroid_core::{
    InstanceState,
    wayland::{
        self,
        preview::{self, BYTES, HEIGHT, MAX, WIDTH},
    },
};
use std::{
    collections::HashMap,
    io::{self, Read},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_millis(300);
type Images = HashMap<u32, ColorImage>;

fn read_frames(input: impl Read) -> io::Result<Images> {
    let mut images = Images::new();
    let mut data = Vec::new();
    input
        .take(((BYTES + 4) * MAX) as u64)
        .read_to_end(&mut data)?;
    let (records, remainder) = data.as_chunks::<{ BYTES + 4 }>();
    if !remainder.is_empty() {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    for record in records {
        let pid = u32::from_le_bytes(record[..4].try_into().unwrap());
        images
            .entry(pid)
            .or_insert_with(|| ColorImage::from_rgba_unmultiplied([WIDTH, HEIGHT], &record[4..]));
    }
    Ok(images)
}

fn fetch(display: &Path) -> io::Result<Images> {
    let stream = UnixStream::connect(preview::path(display))?;
    stream.set_read_timeout(Some(Duration::from_millis(600)))?;
    read_frames(stream)
}

pub struct Previews {
    pub enabled: bool,
    textures: HashMap<u32, TextureHandle>,
    request: mpsc::SyncSender<Vec<PathBuf>>,
    result: mpsc::Receiver<Images>,
    next: Instant,
    last: Option<Instant>,
}

fn running_pid(snap: &UiSnapshot, id: &str) -> Option<u32> {
    if !snap.daemon_online || !snap.display_online_for(id) || !snap.status_available {
        return None;
    }
    let live = snap.live_status.get(id)?;
    (live.state == InstanceState::Running).then_some(live.metrics.pid)?
}

impl Previews {
    pub fn new(ctx: &egui::Context) -> Self {
        let (request, rx) = mpsc::sync_channel::<Vec<PathBuf>>(1);
        let (tx, result) = mpsc::sync_channel(1);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            for displays in rx {
                let mut batch = Images::new();
                for display in displays {
                    if let Ok(images) = fetch(&display) {
                        batch.extend(images);
                    }
                }
                if tx.send(batch).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self {
            enabled: true,
            textures: HashMap::new(),
            request,
            result,
            next: Instant::now(),
            last: None,
        }
    }

    pub fn update(&mut self, ctx: &egui::Context, snap: &UiSnapshot, socket: &str, visible: bool) {
        let now = Instant::now();
        let batch = self.result.try_recv().ok();
        if !self.enabled
            || !visible
            || ctx.input(|i| i.viewport().minimized == Some(true))
            || !snap
                .live_status
                .keys()
                .any(|id| running_pid(snap, id).is_some())
        {
            self.textures.clear();
            return;
        }
        let current = |pid: &u32| {
            snap.live_status
                .keys()
                .any(|id| running_pid(snap, id) == Some(*pid))
        };
        self.textures.retain(|pid, _| current(pid));
        if let Some(batch) = batch {
            self.last = Some(now);
            self.textures.retain(|pid, _| batch.contains_key(pid));
            for (pid, image) in batch {
                if !current(&pid) {
                    continue;
                }
                if let Some(texture) = self.textures.get_mut(&pid) {
                    texture.set(image, TextureOptions::LINEAR);
                } else {
                    self.textures.insert(
                        pid,
                        ctx.load_texture(format!("guest-{pid}"), image, TextureOptions::LINEAR),
                    );
                }
            }
        }
        if self
            .last
            .is_some_and(|t| t.elapsed() > Duration::from_secs(1))
        {
            self.textures.clear();
        }
        if now >= self.next {
            let shared =
                wayland::socket_path(wayland::runtime_dir_from_env().as_deref(), socket).ok();
            let mut displays: Vec<_> = snap
                .live_status
                .values()
                .filter(|g| g.state == InstanceState::Running && snap.display_online_for(&g.id))
                .filter_map(|g| {
                    snap.profile_displays
                        .get(&g.id)
                        .cloned()
                        .or_else(|| shared.clone())
                })
                .collect();
            displays.sort();
            displays.dedup();
            let _ = self.request.try_send(displays);
            self.next = now + INTERVAL;
        }
        ctx.request_repaint_after(self.next.saturating_duration_since(now));
    }

    pub fn paint(&self, ui: &egui::Ui, snap: &UiSnapshot, id: &str, r: egui::Rect) {
        if let Some(t) = running_pid(snap, id).and_then(|pid| self.textures.get(&pid)) {
            egui::Image::new(t).corner_radius(4.).paint_at(ui, r);
            ui.interact(r, ui.id().with(("preview", id)), egui::Sense::hover())
                .on_hover_ui(|ui| {
                    ui.image((t.id(), egui::vec2(320., 180.)));
                });
        } else {
            let p = ui.painter();
            p.rect_filled(r, 4., egui::Color32::from_gray(25));
            let screen = egui::Rect::from_center_size(r.center(), egui::vec2(22., 14.));
            p.rect_stroke(
                screen,
                2.,
                egui::Stroke::new(1.3_f32, crate::TEXT_MUTED),
                egui::StrokeKind::Inside,
            );
            p.hline(
                screen.center().x - 4.0..=screen.center().x + 4.,
                screen.bottom() + 3.,
                egui::Stroke::new(1.3_f32, crate::TEXT_MUTED),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frames_follow_their_pid_and_reject_truncation() {
        let mut bytes = Vec::new();
        for pid in [99_u32, 23] {
            bytes.extend(pid.to_le_bytes());
            for _ in 0..WIDTH * HEIGHT {
                bytes.extend([pid as u8, 2, 3, 255]);
            }
        }
        let images = read_frames(bytes.as_slice()).unwrap();
        assert_eq!(images[&23].pixels[0].r(), 23);
        assert_eq!(images[&99].pixels[0].r(), 99);
        bytes.pop();
        assert!(read_frames(bytes.as_slice()).is_err());
    }
}
