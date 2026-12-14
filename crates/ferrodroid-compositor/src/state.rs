use crate::eco::EcoThrottler;
use crate::layout::LayoutEngine;
use ferrodroid_core::{EcoModeConfig, LayoutMode};
use ferrodroid_input::{KeymapProfile, MultiInstanceSync, VirtualInputEngine};
use smithay::{
    backend::allocator::{Buffer, dmabuf::Dmabuf},
    backend::renderer::utils::on_commit_buffer_handler,
    delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_output, delegate_seat,
    delegate_shm, delegate_viewporter, delegate_xdg_shell,
    input::{Seat, SeatHandler, SeatState},
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{
            Client, DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::{wl_buffer::WlBuffer, wl_seat, wl_surface::WlSurface},
        },
    },
    utils::{Serial, Transform},
    wayland::{
        buffer::BufferHandler,
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        output::{OutputHandler, OutputManagerState},
        selection::{
            SelectionHandler, SelectionTarget,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                set_data_device_focus,
            },
        },
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
        },
        shm::{ShmHandler, ShmState},
        viewporter::ViewporterState,
    },
};
use std::os::unix::io::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{debug, info};

#[derive(Default)]
pub struct FerroClientData {
    pub compositor_state: CompositorClientState,
    disconnected: AtomicBool,
}

impl FerroClientData {
    /// `false` once the Wayland backend reported the client as disconnected.
    pub fn is_connected(&self) -> bool {
        !self.disconnected.load(Ordering::Acquire)
    }
}

impl ClientData for FerroClientData {
    fn initialized(&self, client_id: ClientId) {
        info!(
            ?client_id,
            "Android/Wayland client connected to FerroDroid compositor"
        );
    }

    fn disconnected(&self, client_id: ClientId, reason: DisconnectReason) {
        self.disconnected.store(true, Ordering::Release);
        info!(?client_id, ?reason, "Wayland client disconnected");
    }
}

/// Returns `true` while `client` is still connected to the compositor.
pub fn client_is_connected(client: &Client) -> bool {
    client
        .get_data::<FerroClientData>()
        .is_some_and(FerroClientData::is_connected)
}

pub struct FerroCompositorState {
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub shm_state: ShmState,
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: Option<DmabufGlobal>,
    pub output_manager_state: OutputManagerState,
    pub output: Output,
    pub viewporter_state: ViewporterState,
    pub seat_state: SeatState<Self>,
    pub data_device_state: DataDeviceState,
    pub seat: Seat<Self>,
    pub display_handle: DisplayHandle,
    pub host_clipboard_text: String,

    // Gaming & Multi-Instance State
    pub layout: LayoutEngine,
    pub eco: EcoThrottler,
    pub input_engine: VirtualInputEngine,
    pub sync: MultiInstanceSync,
    pub surface_committed: bool,
    pub dmabuf_count: u64,
    pub commit_count: u64,
}

impl FerroCompositorState {
    pub fn new(
        dh: &DisplayHandle,
        initial_mode: LayoutMode,
        focused_fps: u32,
        eco_fps: u32,
    ) -> Self {
        let compositor_state = CompositorState::new::<Self>(dh);
        let xdg_shell_state = XdgShellState::new::<Self>(dh);
        let shm_state = ShmState::new::<Self>(dh, vec![]);
        let dmabuf_state = DmabufState::new();
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(dh);
        let viewporter_state = ViewporterState::new::<Self>(dh);
        let data_device_state = DataDeviceState::new::<Self>(dh);

        // Advertise a virtual gaming `wl_output` (1280x720 @ focused_fps) required by `hwcomposer.waydroid.so`.
        let output = Output::new(
            "FerroDroid-1".to_string(),
            PhysicalProperties {
                size: (280, 160).into(),
                subpixel: Subpixel::Unknown,
                make: "FerroDroid".into(),
                model: "VirtualGamingDisplay".into(),
            },
        );
        let mode = Mode {
            size: (1280, 720).into(),
            refresh: (focused_fps.max(30) * 1000) as i32,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        let _output_global = output.create_global::<Self>(dh);

        let mut seat_state = SeatState::new();
        let seat = seat_state.new_wl_seat(dh, "ferrodroid-seat");

        let layout = LayoutEngine {
            mode: initial_mode,
            ..Default::default()
        };

        let mut input_engine = VirtualInputEngine::new(KeymapProfile::default_action_rpg());
        // Start with keymapper OFF so Play Store login & normal typing work immediately; press F11 in-game.
        input_engine.enabled = false;

        Self {
            compositor_state,
            xdg_shell_state,
            shm_state,
            dmabuf_state,
            dmabuf_global: None,
            output_manager_state,
            output,
            viewporter_state,
            seat_state,
            data_device_state,
            seat,
            display_handle: dh.clone(),
            host_clipboard_text: String::new(),
            layout,
            eco: EcoThrottler::new(EcoModeConfig::default().enabled, focused_fps, eco_fps),
            input_engine,
            sync: MultiInstanceSync::default(),
            surface_committed: false,
            dmabuf_count: 0,
            commit_count: 0,
        }
    }
}

impl OutputHandler for FerroCompositorState {}

impl BufferHandler for FerroCompositorState {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl DmabufHandler for FerroCompositorState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        self.dmabuf_count += 1;
        if self.dmabuf_count <= 8 {
            info!(
                count = self.dmabuf_count,
                format = ?dmabuf.format(),
                size = ?dmabuf.size(),
                planes = dmabuf.num_planes(),
                "accepted zero-copy DMA-BUF from guest surface"
            );
        } else {
            debug!(
                format = ?dmabuf.format(),
                planes = dmabuf.num_planes(),
                "accepted zero-copy DMA-BUF from guest surface"
            );
        }
        let _ = notifier.successful::<Self>();
    }
}

impl XdgShellHandler for FerroCompositorState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        self.output.enter(surface.wl_surface());
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Activated);
            state.size = Some((1280, 720).into());
        });
        surface.send_configure();
        info!("registered new Wayland toplevel surface (configured 1280x720)");
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        use smithay::reexports::wayland_server::Resource;
        self.eco.remove(&surface.wl_surface().id());
        self.surface_committed = true;
        debug!("Wayland toplevel destroyed; evicted frame pacing state");
    }

    fn new_popup(&mut self, _surface: PopupSurface, _positioner: PositionerState) {}

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}

    fn reposition_request(
        &mut self,
        _surface: PopupSurface,
        _positioner: PositionerState,
        _token: u32,
    ) {
    }
}

impl SelectionHandler for FerroCompositorState {
    type SelectionUserData = ();

    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        _mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        _user_data: &Self::SelectionUserData,
    ) {
        if ty != SelectionTarget::Clipboard {
            return;
        }
        let payload = self.host_clipboard_text.clone().into_bytes();
        std::thread::spawn(move || {
            use std::io::Write;
            let mut file = std::fs::File::from(fd);
            let _ = file.write_all(&payload);
        });
    }
}

impl DataDeviceHandler for FerroCompositorState {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl ClientDndGrabHandler for FerroCompositorState {}
impl ServerDndGrabHandler for FerroCompositorState {
    fn send(&mut self, _mime_type: String, _fd: OwnedFd, _seat: Seat<Self>) {}
}

impl CompositorHandler for FerroCompositorState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<FerroClientData>()
            .expect("client missing FerroClientData")
            .compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.surface_committed = true;
        self.commit_count += 1;
        if self.commit_count <= 10 || self.commit_count.is_multiple_of(120) {
            info!(
                commits = self.commit_count,
                "received Wayland surface commit"
            );
        }
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        use smithay::reexports::wayland_server::Resource;
        // Surfaces are destroyed explicitly or implicitly on client disconnect; never keep
        // pacing state that a recycled protocol id of another client could stumble into.
        self.eco.remove(&surface.id());
    }
}

impl ShmHandler for FerroCompositorState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl SeatHandler for FerroCompositorState {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        use smithay::reexports::wayland_server::Resource;
        let client = focused.and_then(|s| s.client());
        set_data_device_focus(&self.display_handle, seat, client);
    }
    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        _image: smithay::input::pointer::CursorImageStatus,
    ) {
    }
}

delegate_compositor!(FerroCompositorState);
delegate_xdg_shell!(FerroCompositorState);
delegate_shm!(FerroCompositorState);
delegate_dmabuf!(FerroCompositorState);
delegate_output!(FerroCompositorState);
delegate_viewporter!(FerroCompositorState);
delegate_seat!(FerroCompositorState);
delegate_data_device!(FerroCompositorState);
