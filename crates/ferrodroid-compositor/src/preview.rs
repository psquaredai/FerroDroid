//! On demand only. One small offscreen pass covers the entire group, even in
//! single view. Socket writes and /proc lookups never run on the display loop.
use anyhow::Result;
use ferrodroid_core::wayland::preview::{self, BYTES, HEIGHT, MAX, WIDTH};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Color32F, ExportMem, Frame, Offscreen, Renderer,
            element::{
                Kind,
                surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
            },
            gles::{GlesRenderbuffer, GlesRenderer},
            utils::draw_render_elements,
        },
    },
    reexports::{
        rustix,
        wayland_server::{
            DisplayHandle, ListeningSocket, Resource, protocol::wl_surface::WlSurface,
        },
    },
    utils::{Rectangle, Transform},
};
use std::{
    io::Write,
    os::unix::net::UnixStream,
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

struct Batch {
    stream: UnixStream,
    peers: Vec<u32>,
    rgba: Vec<u8>,
}

impl Batch {
    fn send(mut self) -> std::io::Result<()> {
        self.stream.set_nonblocking(false)?;
        self.stream
            .set_write_timeout(Some(Duration::from_millis(150)))?;
        for (peer, pixels) in self.peers.into_iter().zip(self.rgba.as_chunks::<BYTES>().0) {
            if let Some(pid) = crate::guest_fps::init_pid(Path::new("/proc"), peer) {
                self.stream.write_all(&pid.to_le_bytes())?;
                self.stream.write_all(pixels)?;
            }
        }
        Ok(())
    }
}

pub(crate) struct Server {
    socket: ListeningSocket,
    writer: mpsc::SyncSender<Batch>,
    next: Instant,
}
impl Server {
    pub fn start(display: &Path) -> Option<Self> {
        let socket = ListeningSocket::bind_absolute(preview::path(display))
            .map_err(|e| tracing::warn!("Previews unavailable: {e}"))
            .ok()?;
        let (writer, rx) = mpsc::sync_channel::<Batch>(1);
        std::thread::Builder::new()
            .name("preview-writer".into())
            .spawn(move || {
                for batch in rx {
                    let _ = batch.send();
                }
            })
            .ok()?;
        Some(Self {
            socket,
            writer,
            next: Instant::now(),
        })
    }

    pub fn poll(
        &mut self,
        renderer: &mut GlesRenderer,
        dh: &DisplayHandle,
        surfaces: &[WlSurface],
    ) {
        if Instant::now() < self.next {
            return;
        }
        self.next = Instant::now() + Duration::from_millis(40);
        let Ok(Some(stream)) = self.socket.accept() else {
            return;
        };
        if !rustix::net::sockopt::socket_peercred(&stream)
            .is_ok_and(|c| c.uid == rustix::process::geteuid())
        {
            return;
        }
        self.next = Instant::now() + Duration::from_millis(200);
        let mut peers = Vec::new();
        let mut tiles = Vec::new();
        for surface in surfaces.iter().take(MAX) {
            let Some(pid) = surface
                .client()
                .and_then(|c| c.get_credentials(dh).ok())
                .and_then(|cred| u32::try_from(cred.pid).ok())
            else {
                continue;
            };
            let (w, h) = crate::winit_host::surface_size(surface);
            let scale = (WIDTH as f64 / w as f64).min(HEIGHT as f64 / h as f64);
            let x = (WIDTH as i32 - (w as f64 * scale).round() as i32) / 2;
            let y = (HEIGHT as i32 - (h as f64 * scale).round() as i32) / 2
                + (peers.len() * HEIGHT) as i32;
            let elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                render_elements_from_surface_tree(
                    renderer,
                    surface,
                    (x, y),
                    scale,
                    1.,
                    Kind::Unspecified,
                );
            if !elements.is_empty() {
                peers.push(pid);
                tiles.push((scale, elements));
            }
        }
        if tiles.is_empty() {
            return;
        }
        match capture(renderer, &tiles) {
            Ok(rgba) => {
                let _ = self.writer.try_send(Batch {
                    stream,
                    peers,
                    rgba,
                });
            }
            Err(err) => tracing::debug!(?err, "Skipping previews"),
        }
    }
}

type Tile = (f64, Vec<WaylandSurfaceRenderElement<GlesRenderer>>);
fn capture(renderer: &mut GlesRenderer, tiles: &[Tile]) -> Result<Vec<u8>> {
    let size = (WIDTH as i32, (tiles.len() * HEIGHT) as i32);
    let mut buffer: GlesRenderbuffer = renderer.create_buffer(Fourcc::Abgr8888, size.into())?;
    let mut target = renderer.bind(&mut buffer)?;
    let mut frame = renderer.render(&mut target, size.into(), Transform::Normal)?;
    frame.clear(
        Color32F::new(0.06, 0.07, 0.08, 1.),
        &[Rectangle::from_size(size.into())],
    )?;
    for (i, (scale, elements)) in tiles.iter().enumerate() {
        let clip = Rectangle::new(
            (0, (i * HEIGHT) as i32).into(),
            (WIDTH as i32, HEIGHT as i32).into(),
        );
        draw_render_elements(&mut frame, *scale, elements, &[clip])?;
    }
    let _ = frame.finish()?;
    let mapping =
        renderer.copy_framebuffer(&target, Rectangle::from_size(size.into()), Fourcc::Abgr8888)?;
    Ok(renderer.map_texture(&mapping)?.to_vec())
}
