use crate::layout::{
    DEFAULT_SURFACE_SIZE, LayoutEngine, SurfaceSize, normalized_to_surface, sanitize_size,
};
use crate::state::{FerroClientData, FerroCompositorState, client_is_connected};
use anyhow::{Context, Result};
use ferrodroid_core::{FerroPaths, LayoutMode};
use ferrodroid_input::{NormalizedPoint, TouchEvent};
use smithay::{
    backend::{
        allocator::Fourcc,
        input::{
            AbsolutePositionEvent, Axis, ButtonState, InputEvent, KeyState, KeyboardKeyEvent,
            PointerAxisEvent, PointerButtonEvent, TouchSlot,
        },
        renderer::{
            Color32F, Frame, ImportDma, Renderer,
            element::{
                Kind,
                surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
            },
            gles::GlesRenderer,
            utils::{RendererSurfaceStateUserData, draw_render_elements},
        },
        winit::{self, WinitEvent},
    },
    input::{
        keyboard::{FilterResult, Keycode, Keysym, keysyms, xkb},
        pointer::{
            AxisFrame, ButtonEvent as PointerButtonEv, MotionEvent as PointerMotionEv,
            PointerHandle,
        },
        touch::{DownEvent, MotionEvent, TouchTarget, UpEvent},
    },
    reexports::{
        wayland_server::{
            Display, DisplayHandle, ListeningSocket, Resource, backend::ObjectId,
            protocol::wl_surface::WlSurface,
        },
        winit::platform::pump_events::PumpStatus,
    },
    utils::{Logical, Point, Rectangle, Serial, Transform},
    wayland::{
        compositor::{SurfaceAttributes, TraversalAction, with_states, with_surface_tree_downward},
        selection::data_device::set_data_device_selection,
    },
};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioMode {
    /// Only the currently focused tile plays audio; background tiles are auto-muted.
    FocusedOnly,
    /// All running instances play audio simultaneously.
    All,
    /// All running instances are muted.
    Muted,
}

impl AudioMode {
    fn next(self) -> Self {
        match self {
            Self::FocusedOnly => Self::All,
            Self::All => Self::Muted,
            Self::Muted => Self::FocusedOnly,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::FocusedOnly => "Focused",
            Self::All => "All",
            Self::Muted => "Mute",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompositorConfig {
    /// Socket name inside `$XDG_RUNTIME_DIR` (e.g. `ferrodroid-0`).
    pub socket_name: String,
    pub initial_mode: LayoutMode,
    pub focused_fps: u32,
    pub eco_background_fps: u32,
}

impl Default for CompositorConfig {
    fn default() -> Self {
        Self {
            socket_name: "ferrodroid-0".into(),
            initial_mode: LayoutMode::MultiGrid,
            focused_fps: 60,
            eco_background_fps: 10,
        }
    }
}

/// Runs the unprivileged nested Smithay Wayland compositor on top of the host Wayland/X11 desktop.
///
/// Features active out of the box:
/// - Zero-copy `zwp_linux_dmabuf_v1` buffer import on host GPU (AMD RX 9070 / Mesa)
/// - Live switchable `MultiGrid` <-> `SingleWindows` layout (`F9`)
/// - Eco-Mode per-instance frame-callback throttling (`F10`)
/// - Gaming Keymapper (`F11`) & Multi-Instance Input Sync (`F8`)
pub fn run_compositor(config: CompositorConfig) -> Result<()> {
    run_compositor_with_daemon(
        config,
        ferrodroid_core::FerroPaths::discover().daemon_socket(),
    )
}

pub fn run_compositor_with_daemon(
    config: CompositorConfig,
    daemon: std::path::PathBuf,
) -> Result<()> {
    run_compositor_with_paths(config, daemon, FerroPaths::discover())
}

/// Also cover guests still booting or between surfaces. A daemon probe of the
/// listening socket is not a guest and must not prevent an idle window closing.
fn display_in_use(daemon: &std::path::Path, display: &std::path::Path) -> bool {
    display_has_guests(
        ferrodroid_core::guard::query_daemon(daemon, Duration::from_millis(500)),
        display,
    )
}

fn display_has_guests(view: ferrodroid_core::guard::DaemonView, display: &std::path::Path) -> bool {
    use ferrodroid_core::guard::{self, DaemonView};
    match view {
        DaemonView::Online(guests) => guests.iter().any(|g| {
            guard::is_active(g.state)
                && g.wayland_socket.as_deref().map(std::path::Path::new) == Some(display)
        }),
        DaemonView::Unknown(_) => true,
        DaemonView::Offline(_) => false,
    }
}

pub fn run_compositor_with_paths(
    config: CompositorConfig,
    daemon: std::path::PathBuf,
    paths: FerroPaths,
) -> Result<()> {
    let capture_available = daemon == paths.daemon_socket();
    let profile = ferrodroid_core::wayland::window_profile(&config.socket_name);
    let mut display: Display<FerroCompositorState> =
        Display::new().context("failed to create Wayland display")?;
    let mut dh = display.handle();

    let mut state = FerroCompositorState::new(
        &dh,
        config.initial_mode,
        config.focused_fps,
        config.eco_background_fps,
    );

    let (mut backend, mut winit_loop) = winit::init::<GlesRenderer>()
        .map_err(|e| anyhow::anyhow!("failed to initialize winit GLES backend: {e:?}"))?;
    update_window_title(
        backend.window(),
        &state,
        0,
        false,
        AudioMode::FocusedOnly,
        profile,
    );
    let _ = backend
        .window()
        .request_inner_size(smithay::reexports::winit::dpi::LogicalSize::new(
            if profile.is_some() { 832u32 } else { 1296 },
            if profile.is_some() { 468u32 } else { 736 },
        ));

    // Advertise `zwp_linux_dmabuf_v1` filtered to Android SurfaceFlinger/gralloc formats.
    // Advertising all 500+ exotic Mesa YUV/planar formats triggers a known unsynchronized
    // `std::map` race in `hwcomposer.waydroid.so`'s `dmabuf_modifiers` callback between
    // `create_wayland_display` and `hwc_wayland_thread`, causing SIGSEGV or RB-tree loops.
    let dmabuf_formats: Vec<_> = backend
        .renderer()
        .dmabuf_formats()
        .into_iter()
        .filter(|fmt| {
            matches!(
                fmt.code,
                Fourcc::Abgr8888
                    | Fourcc::Xbgr8888
                    | Fourcc::Argb8888
                    | Fourcc::Xrgb8888
                    | Fourcc::Rgb565
            )
        })
        .collect();
    info!(
        formats = dmabuf_formats.len(),
        "advertising Android-compatible zwp_linux_dmabuf_v1 GPU formats"
    );
    let dmabuf_global = state
        .dmabuf_state
        .create_global::<FerroCompositorState>(&dh, dmabuf_formats);
    state.dmabuf_global = Some(dmabuf_global);

    // Declare before the socket so a closing display releases the launch lock
    // only after the listener and preview socket have both been removed.
    let _retiring;
    let listener = ListeningSocket::bind(&config.socket_name)
        .with_context(|| format!("failed to bind Wayland socket `{}`", config.socket_name))?;
    let display_path = ferrodroid_core::wayland::socket_path(
        ferrodroid_core::wayland::runtime_dir_from_env().as_deref(),
        &config.socket_name,
    )?
    .canonicalize()?;
    let _placement = profile.map(|id| crate::placement::Tracker::start(&paths.data_root, id));
    let mut previews = crate::preview::Server::start(&display_path);
    let mut guest_fps = crate::guest_fps::GuestFps::new(
        daemon.clone(),
        display_path.clone(),
        config
            .eco_background_fps
            .clamp(1, config.focused_fps.max(1)),
    );
    let mut last_guest_focus = None;

    let keyboard = state
        .seat
        .add_keyboard(Default::default(), 200, 25)
        .context("failed to add virtual keyboard")?;
    let pointer = state.seat.add_pointer();
    let touch = state.seat.add_touch();

    let mut clients = Vec::new();
    let start_time = Instant::now();
    let mut serial_counter: u32 = 1;
    let mut pointer_pos = (0.0f64, 0.0f64);
    // Left-button touch gesture, tracked by surface identity (never by tile index).
    let mut active_touch: Option<ActiveTouch> = None;
    // Identity of the focused surface so focus survives surfaces being added or removed.
    let mut focused_surface: Option<WlSurface> = None;
    let mut last_surface_ids: Vec<ObjectId> = Vec::new();
    let mut click_log_count: u32 = 0;
    let mut last_surface_count: usize = 0;
    // The launcher holds the profile lock until Android has registered.
    let mut idle_check = Instant::now() + Duration::from_secs(5);
    let mut last_elem_count: usize = usize::MAX;
    let mut last_boot_anim = Instant::now();
    let mut configure_swap_interval = profile.is_some();
    let mut host_wants_redraw = true;
    let mut content_dirty = true;
    let mut title_dirty = false;
    let mut audio_mode = AudioMode::FocusedOnly;
    let mut audio_dirty = false;
    let mut close_requested = false;
    let mut close = crate::close::Close::default();
    let mut ctrl_left_down = false;
    let mut ctrl_right_down = false;
    let mut capture_down = false;
    let mut swallow_v_release = false;
    let mut pending_paste_trigger = false;
    let mut pending_clipboard_sync = true;
    let mut pending_release_all_keys = false;
    let mut pressed_xkb_keys: HashSet<u32> = HashSet::new();
    let mut pointer_router = PointerRouter::default();

    info!(
        socket = %config.socket_name,
        mode = ?state.layout.mode,
        focused_fps = config.focused_fps,
        eco_fps = config.eco_background_fps,
        "FerroDroid nested Wayland compositor running (F9=Grid/Single, F10=Eco, F11=Keymap, F8=Sync)"
    );

    loop {
        let host_size = backend.window_size();
        let host_w = host_size.w;
        let host_h = host_size.h;

        let status = winit_loop.dispatch_new_events(|event| match event {
            WinitEvent::CloseRequested => {
                close_requested = true;
            }
            WinitEvent::Focus(focused) => {
                if focused {
                    pending_clipboard_sync = true;
                } else {
                    capture_down = false;
                    ctrl_left_down = false;
                    ctrl_right_down = false;
                    // Release any active touch drag & held keys so Alt+Tab never leaves stuck inputs.
                    if let Some(gesture) = active_touch.take() {
                        let time_ms = start_time.elapsed().as_millis() as u32;
                        send_mouse_touch(
                            &mut state,
                            &gesture.live_targets(),
                            TouchPhase::Up,
                            time_ms,
                            &mut serial_counter,
                        );
                    }
                    pointer_router.release_all(
                        &pointer,
                        &mut state,
                        start_time.elapsed().as_millis() as u32,
                        &mut serial_counter,
                    );
                    pending_release_all_keys = true;
                }
            }
            WinitEvent::Redraw => {
                host_wants_redraw = true;
            }
            WinitEvent::Resized { size, .. } => {
                reconfigure_surfaces(&state, size.w, size.h);
                host_wants_redraw = true;
                content_dirty = true;
            }
            WinitEvent::Input(input_ev) => {
                let time_ms = start_time.elapsed().as_millis() as u32;
                let surfaces = collect_surfaces(&state);
                let sizes = surface_sizes(&surfaces);
                let layout = state.layout.clone();
                let scene = PointerScene {
                    layout: &layout,
                    surfaces: &surfaces,
                    sizes: &sizes,
                    host_w,
                    host_h,
                };

                match input_ev {
                    InputEvent::PointerMotionAbsolute { event } => {
                        let x = event.x_transformed(host_w);
                        let y = event.y_transformed(host_h);
                        pointer_pos = (x, y);

                        if let Some(gesture) = active_touch.as_ref() {
                            // Active left-button touch drag/swipe (BlueStacks-style native `wl_touch`),
                            // normalized against the geometry of the surface the drag started on.
                            match surfaces.iter().position(|s| *s == gesture.source) {
                                Some(src_idx) => {
                                    if let Some(norm) = state.layout.tile_normalized_sized(
                                        &sizes, host_w, host_h, src_idx, x, y,
                                    ) {
                                        send_mouse_touch(
                                            &mut state,
                                            &gesture.live_targets(),
                                            TouchPhase::Motion(norm),
                                            time_ms,
                                            &mut serial_counter,
                                        );
                                    }
                                }
                                None => {
                                    // Source surface vanished mid-drag: finish the gesture cleanly.
                                    let targets = gesture.live_targets();
                                    active_touch = None;
                                    send_mouse_touch(
                                        &mut state,
                                        &targets,
                                        TouchPhase::Up,
                                        time_ms,
                                        &mut serial_counter,
                                    );
                                }
                            }
                        } else {
                            // Hover keeps `wl_pointer` positioned for wheel scrolling & right-click,
                            // and sends `leave` once the cursor reaches a letterbox bar or a gap.
                            pointer_router.hover(
                                &pointer,
                                &mut state,
                                &scene,
                                (x, y),
                                time_ms,
                                &mut serial_counter,
                            );
                        }
                    }
                    InputEvent::PointerButton { event } => {
                        let (x, y) = pointer_pos;
                        let is_pressed = event.state() == ButtonState::Pressed;
                        let button = event.button_code();

                        // Left mouse button (BTN_LEFT = 272) maps to native `wl_touch` (slot 0)
                        // so click-and-drag works identically to finger swiping/scrolling in every
                        // Android app, WebView, and mobile game (BlueStacks-style).
                        if button == 272 {
                            if is_pressed {
                                if let Some((idx, norm)) =
                                    state.layout.hit_test_sized(&sizes, host_w, host_h, x, y)
                                {
                                    // A missed release (e.g. grab lost) must not leave a finger down.
                                    if let Some(prev) = active_touch.take() {
                                        send_mouse_touch(
                                            &mut state,
                                            &prev.live_targets(),
                                            TouchPhase::Up,
                                            time_ms,
                                            &mut serial_counter,
                                        );
                                    }
                                    focused_surface = surfaces.get(idx).cloned();
                                    if state.layout.focused_index != idx {
                                        state.layout.focused_index = idx;
                                        content_dirty = true;
                                        audio_dirty = true;
                                        info!(focused_tile = idx, "switched focused instance");
                                    }
                                    if let Some(root_surf) = surfaces.get(idx) {
                                        let target_surf = find_input_surface(root_surf);
                                        keyboard.set_focus(
                                            &mut state,
                                            Some(target_surf),
                                            next_serial(&mut serial_counter),
                                        );
                                        let loc = to_surface_point(sizes[idx], norm);
                                        click_log_count += 1;
                                        if click_log_count <= 12 {
                                            info!(
                                                x = loc.x as i32,
                                                y = loc.y as i32,
                                                sync = state.sync.enabled,
                                                targets = if state.sync.enabled { surfaces.len() } else { 1 },
                                                "forwarding touch tap/drag down to Android surface(s)"
                                            );
                                        }
                                    }

                                    if let Some(source) = surfaces.get(idx).cloned() {
                                        let targets = if state.sync.enabled {
                                            surfaces.clone()
                                        } else {
                                            vec![source.clone()]
                                        };
                                        send_mouse_touch(
                                            &mut state,
                                            &targets,
                                            TouchPhase::Down(norm),
                                            time_ms,
                                            &mut serial_counter,
                                        );
                                        active_touch = Some(ActiveTouch { source, targets });
                                    }
                                }
                            } else if let Some(gesture) = active_touch.take() {
                                send_mouse_touch(
                                    &mut state,
                                    &gesture.live_targets(),
                                    TouchPhase::Up,
                                    time_ms,
                                    &mut serial_counter,
                                );
                            }
                        } else {
                            // Right/middle buttons continue via `wl_pointer` (Android Back / context menu).
                            pointer_router.button(
                                &pointer,
                                &mut state,
                                &scene,
                                (x, y),
                                button,
                                is_pressed,
                                time_ms,
                                &mut serial_counter,
                            );
                        }
                    }
                    InputEvent::PointerAxis { event } => {
                        let (x, y) = pointer_pos;
                        let mut frame = AxisFrame::new(time_ms).source(event.source());
                        let h_v120 = event.amount_v120(Axis::Horizontal);
                        let v_v120 = event.amount_v120(Axis::Vertical);
                        let h_amt = event.amount(Axis::Horizontal).or_else(|| {
                            h_v120.map(|v| v * 15.0 / 120.0)
                        });
                        let v_amt = event.amount(Axis::Vertical).or_else(|| {
                            v_v120.map(|v| v * 15.0 / 120.0)
                        });
                        if let Some(h) = h_amt {
                            frame = frame.value(Axis::Horizontal, h);
                        }
                        if let Some(v) = v_amt {
                            frame = frame.value(Axis::Vertical, v);
                        }
                        if let Some(h) = h_v120 {
                            frame = frame.v120(Axis::Horizontal, h as i32);
                        }
                        if let Some(v) = v_v120 {
                            frame = frame.v120(Axis::Vertical, v as i32);
                        }
                        // Only scroll content under the cursor (or the owner of an active implicit
                        // grab); letterbox bars and gaps between tiles swallow the wheel.
                        pointer_router.axis(
                            &pointer,
                            &mut state,
                            &scene,
                            (x, y),
                            frame,
                            time_ms,
                            &mut serial_counter,
                        );
                    }
                    InputEvent::Keyboard { event } => {
                        let pressed = event.state() == KeyState::Pressed;
                        let code = event.key_code();

                        // Track modifier keys for host-to-Android Ctrl+V / Ctrl+Shift+V clipboard paste.
                        // XKB keycodes = Linux evdev + 8: LCtrl=37, RCtrl=105, V=55.
                        match code.raw() {
                            37 => ctrl_left_down = pressed,
                            105 => ctrl_right_down = pressed,
                            55 => {
                                if pressed && (ctrl_left_down || ctrl_right_down) {
                                    pending_paste_trigger = true;
                                    swallow_v_release = true;
                                    return;
                                }
                                if !pressed && swallow_v_release {
                                    swallow_v_release = false;
                                    return;
                                }
                            }
                            _ => {}
                        }

                        // Compositor hotkeys (Linux evdev keycodes + 8 = XKB keycode).
                        // Consume both edges and ignore key repeat. F6 opens a form only.
                        if code.raw() == 72 {
                            let trigger = pressed && !capture_down;
                            capture_down = pressed;
                            if trigger && capture_available {
                                let peer = surfaces.get(layout.focused_index)
                                    .and_then(|s| s.client())
                                    .and_then(|c| c.get_credentials(&dh).ok())
                                    .and_then(|cred| u32::try_from(cred.pid).ok());
                                open_capture(paths.clone(), peer);
                            } else if trigger {
                                warn!("F6 requires the launcher's daemon socket");
                            }
                            return;
                        }
                        // F7 = 73 (Audio), F8 = 74 (Sync), F9 = 75 (Grid/Single), F10 = 76 (Eco), F11 = 95 (Keymap)
                        if profile.is_some() && (73..=76).contains(&code.raw()) {
                            return;
                        }
                        if pressed {
                            match code.raw() {
                                73 => {
                                    audio_mode = audio_mode.next();
                                    audio_dirty = true;
                                    title_dirty = true;
                                    info!(audio = ?audio_mode, "cycled audio routing mode (F7)");
                                    return;
                                }
                                75 => {
                                    let new_mode = state.layout.toggle_mode();
                                    reconfigure_surfaces(&state, host_w, host_h);
                                    content_dirty = true;
                                    title_dirty = true;
                                    info!(mode = ?new_mode, "toggled layout mode (F9)");
                                    return;
                                }
                                76 => {
                                    state.eco.eco_enabled = !state.eco.eco_enabled;
                                    title_dirty = true;
                                    info!(eco = state.eco.eco_enabled, "toggled Eco-Mode (F10)");
                                    return;
                                }
                                95 => {
                                    state.input_engine.enabled = !state.input_engine.enabled;
                                    title_dirty = true;
                                    info!(
                                        keymapper = state.input_engine.enabled,
                                        "toggled gaming keymapper (F11)"
                                    );
                                    return;
                                }
                                74 => {
                                    state.sync.enabled = !state.sync.enabled;
                                    content_dirty = true;
                                    title_dirty = true;
                                    info!(sync = state.sync.enabled, "toggled Multi-Instance Sync (F8)");
                                    return;
                                }
                                _ => {}
                            }
                        }

                        // Try gaming keymapper first; if not mapped, forward raw key to focused Android surface.
                        if let Some(key_name) = evdev_to_keymap_name(code.raw())
                            && let Some(touch_events) =
                                state.input_engine.handle_key(key_name, pressed)
                        {
                            let focused = state.layout.focused_index;
                            dispatch_touch_events(
                                &touch,
                                &mut state,
                                &surfaces,
                                focused,
                                host_w,
                                host_h,
                                &touch_events,
                                time_ms,
                                &mut serial_counter,
                            );
                            return;
                        }

                        if pressed {
                            pressed_xkb_keys.insert(code.raw());
                        } else {
                            pressed_xkb_keys.remove(&code.raw());
                        }

                        keyboard.input::<(), _>(
                            &mut state,
                            code,
                            event.state(),
                            next_serial(&mut serial_counter),
                            time_ms,
                            |_, _, _| FilterResult::Forward,
                        );
                    }
                    _ => {}
                }
            }
        });

        if title_dirty && !close.pending() {
            title_dirty = false;
            update_window_title(
                backend.window(),
                &state,
                last_surface_count,
                last_elem_count > 0 && last_elem_count != usize::MAX,
                audio_mode,
                profile,
            );
        }

        if audio_dirty {
            audio_dirty = false;
            // The legacy mixer enumerates all Android streams on this desktop.
            // A one-profile window must never mute a different window's audio.
            if profile.is_none() {
                apply_pipewire_audio_focus(audio_mode, state.layout.focused_index);
            }
        }

        if pending_release_all_keys {
            pending_release_all_keys = false;
            let time_ms = start_time.elapsed().as_millis() as u32;
            release_held_keys(
                &keyboard,
                &mut state,
                &mut display,
                &mut pressed_xkb_keys,
                time_ms,
                &mut serial_counter,
            );
        }

        if pending_clipboard_sync {
            pending_clipboard_sync = false;
            sync_host_clipboard(&dh, &mut state);
        }

        if pending_paste_trigger {
            pending_paste_trigger = false;
            if let Some(text) = sync_host_clipboard(&dh, &mut state) {
                let surfaces = collect_surfaces(&state);
                let focused_idx = state
                    .layout
                    .focused_index
                    .min(surfaces.len().saturating_sub(1));
                if let Some(root_surf) = surfaces.get(focused_idx) {
                    let target_surf = find_input_surface(root_surf);
                    keyboard.set_focus(
                        &mut state,
                        Some(target_surf),
                        next_serial(&mut serial_counter),
                    );
                }
                let time_ms = start_time.elapsed().as_millis() as u32;
                release_held_keys(
                    &keyboard,
                    &mut state,
                    &mut display,
                    &mut pressed_xkb_keys,
                    time_ms,
                    &mut serial_counter,
                );
                type_text_into_android(
                    &keyboard,
                    &mut state,
                    &mut display,
                    &text,
                    time_ms,
                    &mut serial_counter,
                );
            }
        }

        match status {
            PumpStatus::Continue => {}
            PumpStatus::Exit(_) => return Ok(()),
        }

        // ALWAYS accept & dispatch Wayland clients even when the host window is occluded/minimized!
        while let Some(stream) = listener.accept()? {
            match dh.insert_client(stream, Arc::new(FerroClientData::default())) {
                Ok(client) => {
                    clients.push(client);
                    title_dirty = true;
                }
                Err(err) => warn!(%err, "failed to insert Wayland client"),
            }
        }
        // Drop handles of disconnected clients so their client data is released.
        clients.retain(client_is_connected);

        let size = backend.window_size();
        let damage = Rectangle::from_size(size);
        let surfaces = collect_surfaces(&state);
        let surface_ids: Vec<ObjectId> = surfaces.iter().map(Resource::id).collect();
        let surfaces_changed = surface_ids != last_surface_ids;
        if std::mem::take(&mut close_requested) && !close.pending() {
            close.request(&daemon, &display_path, !surfaces.is_empty());
            let name = profile.unwrap_or("Shared display");
            backend
                .window()
                .set_title(&format!("FerroDroid · {name} | Closing…"));
        }
        if close.pending() {
            match close.poll(!surfaces.is_empty()) {
                Ok(Some(lock)) => {
                    _retiring = lock;
                    return Ok(());
                }
                Ok(None) => title_dirty |= !close.pending(),
                Err(error) => {
                    warn!(%error, "keeping display open after shutdown failed");
                    let name = profile.unwrap_or("Shared display");
                    backend.window().set_title(&format!(
                        "FerroDroid · {name} | Close failed — check launcher"
                    ));
                    title_dirty = false;
                    std::thread::spawn(move || {
                        let _ = std::process::Command::new("notify-send")
                            .args(["FerroDroid — Window kept open", &format!("{error:#}")])
                            .status();
                    });
                }
            }
        } else if profile.is_some() && surfaces.is_empty() {
            if surfaces_changed {
                idle_check = Instant::now() + Duration::from_secs(2);
            } else if Instant::now() >= idle_check {
                if let Ok(lock) = ferrodroid_core::wayland::try_display_lock(&display_path)
                    && !display_in_use(&daemon, &display_path)
                {
                    _retiring = lock;
                    return Ok(());
                }
                idle_check = Instant::now() + Duration::from_secs(3);
            }
        }
        if surfaces_changed {
            last_surface_count = surfaces.len();
            if last_surface_count > 1 {
                reconfigure_surfaces(&state, size.w, size.h);
            }
            content_dirty = true;
            title_dirty = true;
            audio_dirty = true;
            info!(active_surfaces = last_surface_count, mode = ?state.layout.mode, "updated multi-instance layout");

            // Evict pacing state of surfaces that were destroyed or whose client disconnected.
            let live: HashSet<&ObjectId> = surface_ids.iter().collect();
            state.eco.retain_live(|key| live.contains(key));

            // Finish a drag whose source surface is gone.
            if active_touch
                .as_ref()
                .is_some_and(|gesture| !surface_ids.contains(&gesture.source.id()))
                && let Some(gesture) = active_touch.take()
            {
                send_mouse_touch(
                    &mut state,
                    &gesture.live_targets(),
                    TouchPhase::Up,
                    start_time.elapsed().as_millis() as u32,
                    &mut serial_counter,
                );
            }
            last_surface_ids = surface_ids;
        }

        // Keep focus on the same surface identity even if its tile index shifted.
        let (focused_idx, focused_key) = resolve_focus(
            &surfaces,
            focused_surface.as_ref(),
            state.layout.focused_index,
        );
        if focused_idx != state.layout.focused_index {
            state.layout.focused_index = focused_idx;
            content_dirty = true;
            audio_dirty = true;
        }
        focused_surface = focused_key;
        let guest_focus = state.eco.eco_enabled.then_some(focused_idx);
        if surfaces_changed || last_guest_focus != guest_focus {
            guest_fps.update(&dh, &surfaces, focused_idx, state.eco.eco_enabled);
            last_guest_focus = guest_focus;
        }

        // While no Android frame is visible yet, animate the boot progress indicator at ~30 FPS
        // so the user always sees immediate visual feedback during container boot.
        let is_booting = last_elem_count == 0 || last_elem_count == usize::MAX;
        if is_booting && last_boot_anim.elapsed() >= Duration::from_millis(33) {
            last_boot_anim = Instant::now();
            content_dirty = true;
        }

        // Eco-Mode throttled Wayland frame callbacks (always pumped so Android never stalls in background!).
        let now = Instant::now();
        let time_ms = start_time.elapsed().as_millis() as u32;
        for (idx, surf) in surfaces.iter().enumerate() {
            let is_focused = idx == state.layout.focused_index;
            // Full object identity: protocol ids collide across clients.
            let key = surf.id();
            if state.eco.should_send_frame(&key, is_focused, now) {
                send_frames_surface_tree(surf, time_ms);
            }
        }

        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;

        if state.surface_committed {
            state.surface_committed = false;
            content_dirty = true;
        }

        if content_dirty {
            backend.window().request_redraw();
        }

        // Only bind & swap EGL buffers when the host Wayland compositor actually sends `Redraw`,
        // preventing `eglSwapBuffers` from EVER blocking the Wayland client loop when occluded!
        if host_wants_redraw && content_dirty {
            host_wants_redraw = false;
            content_dirty = false;
            // Re-read surfaces after dispatch so commits that changed geometry render immediately,
            // using the exact rectangles input hit-testing uses.
            let surfaces = collect_surfaces(&state);
            let sizes = surface_sizes(&surfaces);
            let tiles = state.layout.fitted_tiles(&sizes, size.w, size.h);
            let mut total_elems = 0usize;
            {
                let (renderer, mut framebuffer) = backend
                    .bind()
                    .map_err(|e| anyhow::anyhow!("winit backend bind failed: {e:?}"))?;

                let mut per_tile: Vec<(f64, Vec<WaylandSurfaceRenderElement<GlesRenderer>>)> =
                    Vec::with_capacity(tiles.len());
                for &(fitted, fit_scale) in &tiles {
                    if let Some(surf) = surfaces.get(fitted.index) {
                        let tile_elems = render_elements_from_surface_tree(
                            renderer,
                            surf,
                            (fitted.x, fitted.y),
                            fit_scale,
                            1.0,
                            Kind::Unspecified,
                        );
                        total_elems += tile_elems.len();
                        per_tile.push((fit_scale, tile_elems));
                    }
                }
                if total_elems != last_elem_count {
                    last_elem_count = total_elems;
                    title_dirty = true;
                    info!(
                        render_elements = last_elem_count,
                        host_w = size.w,
                        host_h = size.h,
                        "compositor render elements updated"
                    );
                }

                let mut frame = renderer
                    .render(&mut framebuffer, size, Transform::Flipped180)
                    .map_err(|e| anyhow::anyhow!("GLES render start failed: {e:?}"))?;

                // Winit already requests a frame callback. Mesa's additional FIFO
                // callback can deadlock the first resize when KWin waits for the
                // newly configured buffer before presenting the old one.
                if std::mem::take(&mut configure_swap_interval) {
                    let egl = khronos_egl::Instance::new(khronos_egl::Static);
                    if let Some(display) = egl.get_current_display()
                        && let Err(error) = egl.swap_interval(display, 0)
                    {
                        warn!(?error, "could not disable EGL swap pacing");
                    }
                }
                // Deep slate background for clean gaming command-center look.
                frame
                    .clear(Color32F::new(0.05, 0.06, 0.09, 1.0), &[damage])
                    .map_err(|e| anyhow::anyhow!("frame clear failed: {e:?}"))?;

                if total_elems == 0 {
                    // Animated boot progress bar so the window never looks frozen while Android starts.
                    let bar_w = (size.w / 3).clamp(240, 480);
                    let bar_h = 10;
                    let bar_x = (size.w - bar_w) / 2;
                    let bar_y = size.h / 2 - bar_h / 2;
                    let track = Rectangle::new((bar_x, bar_y).into(), (bar_w, bar_h).into());
                    let _ = frame.clear(Color32F::new(0.14, 0.17, 0.24, 1.0), &[track]);

                    let phase = (start_time.elapsed().as_secs_f64() * 0.95) % 2.0;
                    let t = if phase <= 1.0 { phase } else { 2.0 - phase };
                    let ind_w = (bar_w / 3).max(60);
                    let ind_x = bar_x + ((bar_w - ind_w) as f64 * t) as i32;
                    let indicator = Rectangle::new((ind_x, bar_y).into(), (ind_w, bar_h).into());
                    let _ = frame.clear(Color32F::new(0.22, 0.74, 0.97, 1.0), &[indicator]);

                    // Subtle top accent line indicating active FerroDroid compositor.
                    let top_line = Rectangle::new((0, 0).into(), (size.w, 3).into());
                    let _ = frame.clear(Color32F::new(0.22, 0.74, 0.97, 0.85), &[top_line]);
                } else {
                    // Draw a crisp focus/sync highlight frame behind tiles (Cyan = focused, Orange = F8 Sync ON).
                    let border = 3;
                    for (fitted, _) in &tiles {
                        let highlight =
                            state.sync.enabled || (tiles.len() > 1 && fitted.is_focused);
                        if highlight {
                            let border_rect = Rectangle::new(
                                ((fitted.x - border).max(0), (fitted.y - border).max(0)).into(),
                                (fitted.width + border * 2, fitted.height + border * 2).into(),
                            );
                            let color = if state.sync.enabled {
                                Color32F::new(0.98, 0.45, 0.09, 1.0) // Vivid orange when F8 Multi-Sync is ON
                            } else {
                                Color32F::new(0.22, 0.74, 0.97, 1.0) // Cyan highlight on active focused tile
                            };
                            let _ = frame.clear(color, &[border_rect]);
                        }
                    }

                    // Draw each tile using its exact `fit_scale` so rendered pixels match `hit_test` 1:1!
                    for (fit_scale, tile_elems) in &per_tile {
                        draw_render_elements(&mut frame, *fit_scale, tile_elems, &[damage])
                            .map_err(|e| anyhow::anyhow!("draw_render_elements failed: {e:?}"))?;
                    }
                }

                let _ = frame
                    .finish()
                    .map_err(|e| anyhow::anyhow!("frame finish failed: {e:?}"))?;
            }

            if let Err(err) = backend.submit(Some(&[damage])) {
                warn!(?err, "backend submit returned error");
            }
        }

        if let Some(server) = previews.as_mut() {
            server.poll(backend.renderer(), &dh, &surfaces);
        }

        // Keep CPU usage tiny when idle or waiting for next frame slice.
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn collect_surfaces(state: &FerroCompositorState) -> Vec<WlSurface> {
    state
        .xdg_shell_state
        .toplevel_surfaces()
        .iter()
        .map(|t| t.wl_surface().clone())
        .filter(|s| s.is_alive())
        .collect()
}

/// Logical size of the content a surface currently shows (buffer size adjusted for
/// `buffer_scale`, buffer transform and `wp_viewport`). Falls back to
/// [`DEFAULT_SURFACE_SIZE`] until the first buffer is committed.
pub(crate) fn surface_size(surface: &WlSurface) -> SurfaceSize {
    if !surface.is_alive() {
        return DEFAULT_SURFACE_SIZE;
    }
    with_states(surface, |states| {
        states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .and_then(|data| data.lock().ok().and_then(|s| s.surface_size()))
            .map(|size| sanitize_size((size.w, size.h)))
    })
    .unwrap_or(DEFAULT_SURFACE_SIZE)
}

fn surface_sizes(surfaces: &[WlSurface]) -> Vec<SurfaceSize> {
    surfaces.iter().map(surface_size).collect()
}

/// Snapshot of what is on screen, used to route `wl_pointer` events.
struct PointerScene<'a> {
    layout: &'a LayoutEngine,
    surfaces: &'a [WlSurface],
    sizes: &'a [SurfaceSize],
    host_w: i32,
    host_h: i32,
}

impl PointerScene<'_> {
    /// Surface under `(x, y)` and the surface-local location, if the point hits content.
    fn hit(&self, x: f64, y: f64) -> Option<(WlSurface, Point<f64, Logical>)> {
        let (idx, norm) = self
            .layout
            .hit_test_sized(self.sizes, self.host_w, self.host_h, x, y)?;
        let surface = self.surfaces.get(idx)?;
        Some((
            find_input_surface(surface),
            to_surface_point(self.sizes[idx], norm),
        ))
    }

    /// Location of `(x, y)` relative to `surface`, clamped onto its visible content.
    fn clamped_on(&self, surface: &WlSurface, x: f64, y: f64) -> Option<Point<f64, Logical>> {
        let idx = self.surfaces.iter().position(|s| s == surface)?;
        let norm =
            self.layout
                .tile_normalized_sized(self.sizes, self.host_w, self.host_h, idx, x, y)?;
        Some(to_surface_point(self.sizes[idx], norm))
    }
}

/// Routes hover, wheel and right/middle button events onto `wl_pointer`.
///
/// - Without an implicit grab, events only reach the surface under the cursor. Over letterbox
///   bars or gaps between tiles the stale focus receives `leave`, and wheel and press events
///   are dropped.
/// - While a button forwarded to a client is held (smithay `ClickGrab`), the grabbing surface
///   keeps receiving motion, wheel and the release, with coordinates clamped onto its content,
///   as Wayland implicit grabs require.
/// - A release is forwarded only if its press was forwarded, so clients never see stray releases.
#[derive(Debug, Default)]
struct PointerRouter {
    /// Buttons whose press reached a client and whose release is still outstanding.
    pressed: Vec<u32>,
}

impl PointerRouter {
    fn target(
        &self,
        pointer: &PointerHandle<FerroCompositorState>,
        scene: &PointerScene<'_>,
        (x, y): (f64, f64),
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        if pointer.is_grabbed() {
            let (surface, _) = pointer.grab_start_data()?.focus?;
            if !surface.is_alive() {
                return None;
            }
            let location = scene.clamped_on(&surface, x, y)?;
            return Some((surface, location));
        }
        scene.hit(x, y)
    }

    /// Moves the pointer to `pos`; returns the focused surface afterwards.
    fn hover(
        &mut self,
        pointer: &PointerHandle<FerroCompositorState>,
        state: &mut FerroCompositorState,
        scene: &PointerScene<'_>,
        pos: (f64, f64),
        time_ms: u32,
        serial_counter: &mut u32,
    ) -> Option<WlSurface> {
        let target = self.target(pointer, scene, pos);
        if target.is_none() && pointer.current_focus().is_none() {
            return None;
        }
        let location = target
            .as_ref()
            .map_or_else(|| pointer.current_location(), |(_, loc)| *loc);
        let surface = target.map(|(surface, _)| surface);
        pointer.motion(
            state,
            surface.clone().map(|s| (s, Point::from((0.0, 0.0)))),
            &PointerMotionEv {
                location,
                serial: next_serial(serial_counter),
                time: time_ms,
            },
        );
        pointer.frame(state);
        surface
    }

    /// Forwards a wheel frame; returns `false` if it was dropped because nothing was hit.
    #[allow(clippy::too_many_arguments)]
    fn axis(
        &mut self,
        pointer: &PointerHandle<FerroCompositorState>,
        state: &mut FerroCompositorState,
        scene: &PointerScene<'_>,
        pos: (f64, f64),
        frame: AxisFrame,
        time_ms: u32,
        serial_counter: &mut u32,
    ) -> bool {
        if self
            .hover(pointer, state, scene, pos, time_ms, serial_counter)
            .is_none()
        {
            return false;
        }
        pointer.axis(state, frame);
        pointer.frame(state);
        true
    }

    /// Forwards a right/middle button change; returns `false` if it was dropped.
    #[allow(clippy::too_many_arguments)]
    fn button(
        &mut self,
        pointer: &PointerHandle<FerroCompositorState>,
        state: &mut FerroCompositorState,
        scene: &PointerScene<'_>,
        pos: (f64, f64),
        button: u32,
        pressed: bool,
        time_ms: u32,
        serial_counter: &mut u32,
    ) -> bool {
        if pressed {
            if self.pressed.contains(&button)
                || self
                    .hover(pointer, state, scene, pos, time_ms, serial_counter)
                    .is_none()
            {
                return false;
            }
            self.pressed.push(button);
            send_pointer_button(
                pointer,
                state,
                button,
                ButtonState::Pressed,
                time_ms,
                serial_counter,
            );
            return true;
        }

        let Some(slot) = self.pressed.iter().position(|b| *b == button) else {
            // The press never reached a client (e.g. it happened over a letterbox bar).
            return false;
        };
        self.pressed.remove(slot);
        self.hover(pointer, state, scene, pos, time_ms, serial_counter);
        send_pointer_button(
            pointer,
            state,
            button,
            ButtonState::Released,
            time_ms,
            serial_counter,
        );
        if self.pressed.is_empty() {
            // The implicit grab ended without restoring focus; drop it if the cursor is outside.
            self.hover(pointer, state, scene, pos, time_ms, serial_counter);
        }
        true
    }

    /// Releases held buttons and clears pointer focus (host window lost focus).
    fn release_all(
        &mut self,
        pointer: &PointerHandle<FerroCompositorState>,
        state: &mut FerroCompositorState,
        time_ms: u32,
        serial_counter: &mut u32,
    ) {
        for button in std::mem::take(&mut self.pressed) {
            send_pointer_button(
                pointer,
                state,
                button,
                ButtonState::Released,
                time_ms,
                serial_counter,
            );
        }
        if pointer.current_focus().is_some() {
            let location = pointer.current_location();
            pointer.motion(
                state,
                None,
                &PointerMotionEv {
                    location,
                    serial: next_serial(serial_counter),
                    time: time_ms,
                },
            );
            pointer.frame(state);
        }
    }
}

fn send_pointer_button(
    pointer: &PointerHandle<FerroCompositorState>,
    state: &mut FerroCompositorState,
    button: u32,
    button_state: ButtonState,
    time_ms: u32,
    serial_counter: &mut u32,
) {
    pointer.button(
        state,
        &PointerButtonEv {
            button,
            state: button_state,
            serial: next_serial(serial_counter),
            time: time_ms,
        },
    );
    pointer.frame(state);
}

/// Touch gesture started by the left mouse button.
///
/// Targets are fixed when the gesture starts and identified by Wayland object identity, so
/// surfaces that appear, vanish or get re-ordered mid-gesture never receive a stray
/// `motion`/`up` without the matching `down`.
#[derive(Debug, Clone)]
struct ActiveTouch {
    /// Surface whose tile the pointer started on; its geometry drives normalization.
    source: WlSurface,
    /// Every surface that received `down` (one, or all of them with F8 sync).
    targets: Vec<WlSurface>,
}

impl ActiveTouch {
    fn live_targets(&self) -> Vec<WlSurface> {
        self.targets
            .iter()
            .filter(|s| s.is_alive())
            .cloned()
            .collect()
    }
}

#[derive(Debug, Clone, Copy)]
enum TouchPhase {
    Down(NormalizedPoint),
    Motion(NormalizedPoint),
    Up,
}

/// Keeps the focused tile attached to the same surface identity when surfaces are added or
/// removed, instead of silently moving focus to whichever surface inherits the old index.
///
/// Returns the new focused index and the surface identity it belongs to.
fn resolve_focus<K: PartialEq + Clone>(
    live: &[K],
    remembered: Option<&K>,
    current_index: usize,
) -> (usize, Option<K>) {
    if let Some(key) = remembered
        && let Some(pos) = live.iter().position(|k| k == key)
    {
        return (pos, Some(key.clone()));
    }
    let idx = current_index.min(live.len().saturating_sub(1));
    (idx, live.get(idx).cloned())
}

/// Maps one normalized point onto each target surface using that surface's own geometry, so a
/// synchronized gesture lands on the same relative position in portrait and landscape instances.
fn map_to_targets(sizes: &[SurfaceSize], norm: NormalizedPoint) -> Vec<Point<f64, Logical>> {
    sizes
        .iter()
        .map(|&size| normalized_to_surface(size, norm).into())
        .collect()
}

fn reconfigure_surfaces(state: &FerroCompositorState, host_w: i32, host_h: i32) {
    let toplevels = state.xdg_shell_state.toplevel_surfaces();
    let tiles = state.layout.compute_tiles(toplevels.len(), host_w, host_h);
    for tile in tiles {
        if let Some(toplevel) = toplevels.get(tile.index) {
            toplevel.with_pending_state(|s| {
                s.size = Some((tile.width, tile.height).into());
            });
            toplevel.send_configure();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_touch_events(
    touch: &smithay::input::touch::TouchHandle<FerroCompositorState>,
    state: &mut FerroCompositorState,
    surfaces: &[WlSurface],
    source_idx: usize,
    host_w: i32,
    host_h: i32,
    events: &[TouchEvent],
    time_ms: u32,
    serial_counter: &mut u32,
) {
    if events.is_empty() || surfaces.is_empty() {
        return;
    }

    let tiles = state.layout.compute_tiles(surfaces.len(), host_w, host_h);
    let target_indices: Vec<usize> = if state.sync.enabled {
        (0..surfaces.len()).collect()
    } else {
        vec![source_idx]
    };

    for &idx in &target_indices {
        let Some(root_surf) = surfaces.get(idx) else {
            continue;
        };
        let surf = find_input_surface(root_surf);
        if !tiles.iter().any(|t| t.index == idx) {
            continue;
        }

        // Map normalized [0..1] touch coordinates onto this surface's actual geometry.
        let size = surface_size(&surf);
        let origin: Point<f64, _> = (0.0, 0.0).into();
        for ev in events {
            match *ev {
                TouchEvent::Down { slot, pos } => {
                    let loc = to_surface_point(size, pos);
                    touch.down(
                        state,
                        Some((surf.clone(), origin)),
                        &DownEvent {
                            slot: TouchSlot::from(Some(slot as u32)),
                            location: loc,
                            serial: next_serial(serial_counter),
                            time: time_ms,
                        },
                    );
                }
                TouchEvent::Motion { slot, pos } => {
                    let loc = to_surface_point(size, pos);
                    touch.motion(
                        state,
                        Some((surf.clone(), origin)),
                        &MotionEvent {
                            slot: TouchSlot::from(Some(slot as u32)),
                            location: loc,
                            time: time_ms,
                        },
                    );
                }
                TouchEvent::Up { slot } => {
                    touch.up(
                        state,
                        &UpEvent {
                            slot: TouchSlot::from(Some(slot as u32)),
                            serial: next_serial(serial_counter),
                            time: time_ms,
                        },
                    );
                }
            }
        }
        touch.frame(state);
    }
}

/// Resolve Android init off the render thread. A missing match must never
/// select another tile, even if the layout changed while opening the launcher.
fn open_capture(paths: FerroPaths, peer: Option<u32>) {
    std::thread::spawn(move || {
        let pid =
            peer.and_then(|pid| crate::guest_fps::init_pid(std::path::Path::new("/proc"), pid));
        let launch = || -> Result<()> {
            let ui = std::env::current_exe()?.with_file_name("ferrodroid-ui");
            std::process::Command::new(ui)
                .env("FERRODROID_DATA", paths.data_root)
                .env("FERRODROID_RUNTIME", paths.runtime_dir)
                .arg("--capture-pid")
                .arg(pid.unwrap_or_default().to_string())
                .spawn()?
                .wait()?;
            Ok(())
        };
        if let Err(err) = launch() {
            warn!(%err, "could not open template capture");
        }
    });
}

fn update_window_title(
    window: &smithay::reexports::winit::window::Window,
    state: &FerroCompositorState,
    active_surfaces: usize,
    has_frames: bool,
    audio_mode: AudioMode,
    profile: Option<&str>,
) {
    if let Some(id) = profile {
        let status = if has_frames {
            "Template (F6) | Keymap (F11)"
        } else {
            "Starting Android…"
        };
        window.set_title(&format!("FerroDroid · {id} | {status}"));
        return;
    }
    if !has_frames {
        let status = if active_surfaces == 0 {
            "Waiting for Android instance..."
        } else {
            "Booting Android (initializing GPU & services)..."
        };
        window.set_title(&format!("FerroDroid | {status}"));
        return;
    }

    let mode = match state.layout.mode {
        LayoutMode::MultiGrid => "Grid",
        LayoutMode::SingleWindows => "Single",
    };
    let sync = if state.sync.enabled { "ON" } else { "OFF" };
    let eco = if state.eco.eco_enabled { "ON" } else { "OFF" };
    let km = if state.input_engine.enabled {
        "ON"
    } else {
        "OFF"
    };
    let audio = audio_mode.label();
    window.set_title(&format!(
        "FerroDroid ({active_surfaces}x) | Template (F6) | Audio: {audio} (F7) | Sync: {sync} (F8) | {mode} (F9) | Eco: {eco} (F10) | Keymap: {km} (F11)"
    ));
}

/// Applies per-instance PipeWire/PulseAudio mute routing in a background thread so audio
/// switches instantaneously without ever blocking the Wayland compositor frame loop.
fn apply_pipewire_audio_focus(mode: AudioMode, focused_tile: usize) {
    std::thread::spawn(move || {
        let Ok(out) = std::process::Command::new("pactl")
            .args(["list", "sink-inputs"])
            .output()
        else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut ferro_inputs: Vec<u32> = Vec::new();
        let mut current_id: Option<u32> = None;

        for line in stdout.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("Sink Input #") {
                current_id = rest.trim().parse::<u32>().ok();
            } else if trimmed.starts_with("application.name = ")
                && let Some(id) = current_id
                && (trimmed.contains("Waydroid") || trimmed.contains("FerroDroid"))
            {
                ferro_inputs.push(id);
            }
        }

        ferro_inputs.sort_unstable();
        for (idx, sink_id) in ferro_inputs.iter().enumerate() {
            let mute = match mode {
                AudioMode::All => "0",
                AudioMode::Muted => "1",
                AudioMode::FocusedOnly => {
                    if idx == focused_tile {
                        "0"
                    } else {
                        "1"
                    }
                }
            };
            let _ = std::process::Command::new("pactl")
                .args(["set-sink-input-mute", &sink_id.to_string(), mute])
                .status();
        }
    });
}

/// Dispatches a mouse press/drag/release directly via `TouchTarget` onto every surface in
/// `targets` (the focused tile only, or every tile while F8 sync is on).
///
/// Bypassing `TouchHandle`'s single-surface grab guarantees every Android container receives
/// an independent `slot = 0` touch gesture at the same *relative* position, mapped onto each
/// target's own surface geometry, with monotonically increasing sequence numbers.
fn send_mouse_touch(
    state: &mut FerroCompositorState,
    targets: &[WlSurface],
    phase: TouchPhase,
    time_ms: u32,
    serial_counter: &mut u32,
) {
    let slot = TouchSlot::from(Some(0));
    let seat = state.seat.clone();
    let live: Vec<WlSurface> = targets.iter().filter(|s| s.is_alive()).cloned().collect();
    let locations = match phase {
        TouchPhase::Down(norm) | TouchPhase::Motion(norm) => {
            map_to_targets(&surface_sizes(&live), norm)
        }
        TouchPhase::Up => Vec::new(),
    };

    for (i, root_surf) in live.iter().enumerate() {
        let surf = find_input_surface(root_surf);
        let seq = next_serial(serial_counter);
        match phase {
            TouchPhase::Down(_) => {
                let ev = DownEvent {
                    slot,
                    location: locations[i],
                    serial: next_serial(serial_counter),
                    time: time_ms,
                };
                TouchTarget::down(&surf, &seat, state, &ev, seq);
            }
            TouchPhase::Up => {
                let ev = UpEvent {
                    slot,
                    serial: next_serial(serial_counter),
                    time: time_ms,
                };
                TouchTarget::up(&surf, &seat, state, &ev, seq);
            }
            TouchPhase::Motion(_) => {
                let ev = MotionEvent {
                    slot,
                    location: locations[i],
                    time: time_ms,
                };
                TouchTarget::motion(&surf, &seat, state, &ev, seq);
            }
        }
        let frame_seq = next_serial(serial_counter);
        TouchTarget::frame(&surf, &seat, state, frame_seq);
    }
}

/// Target the `xdg_toplevel` parent `WlSurface` (`window->surface`), which is where
/// `hwcomposer.waydroid.so` binds its window pointer/touch user_data lookup.
fn find_input_surface(root: &WlSurface) -> WlSurface {
    root.clone()
}

fn to_surface_point(size: SurfaceSize, norm: NormalizedPoint) -> Point<f64, Logical> {
    normalized_to_surface(size, norm).into()
}

fn next_serial(counter: &mut u32) -> Serial {
    let s = Serial::from(*counter);
    *counter = counter.wrapping_add(1);
    s
}

/// Basic XKB keycode (evdev + 8) mapping for gaming keymapper bindings.
fn evdev_to_keymap_name(xkb_code: u32) -> Option<&'static str> {
    match xkb_code {
        25 => Some("w"),
        38 => Some("a"),
        39 => Some("s"),
        40 => Some("d"),
        24 => Some("q"),
        26 => Some("e"),
        27 => Some("r"),
        65 => Some("space"),
        50 | 62 => Some("shift"),
        10 => Some("1"),
        11 => Some("2"),
        12 => Some("3"),
        13 => Some("4"),
        _ => None,
    }
}

fn send_frames_surface_tree(surface: &WlSurface, time: u32) {
    with_surface_tree_downward(
        surface,
        (),
        |_, _, &()| TraversalAction::DoChildren(()),
        |_surf, states, &()| {
            for callback in states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .frame_callbacks
                .drain(..)
            {
                callback.done(time);
            }
        },
        |_, _, &()| true,
    );
}

/// Reads plain UTF-8 text from the Linux host Wayland/X11 clipboard (`wl-paste` or `xclip`).
fn read_host_clipboard() -> Option<String> {
    let try_cmd = |bin: &str, args: &[&str]| -> Option<String> {
        let out = std::process::Command::new(bin).args(args).output().ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8(out.stdout).ok()
    };

    try_cmd(
        "wl-paste",
        &["--no-newline", "--type", "text/plain;charset=utf-8"],
    )
    .or_else(|| try_cmd("wl-paste", &["--no-newline"]))
    .or_else(|| try_cmd("xclip", &["-o", "-selection", "clipboard"]))
}

/// Pulls the latest Linux host clipboard text and publishes it over Wayland `wl_data_device`.
fn sync_host_clipboard(dh: &DisplayHandle, state: &mut FerroCompositorState) -> Option<String> {
    let text = read_host_clipboard()?;
    if text.is_empty() {
        return None;
    }
    if state.host_clipboard_text != text {
        state.host_clipboard_text = text.clone();
        set_data_device_selection(
            dh,
            &state.seat,
            vec![
                "text/plain;charset=utf-8".into(),
                "text/plain".into(),
                "UTF8_STRING".into(),
            ],
            (),
        );
    }
    Some(text)
}

/// Releases every key currently tracked as pressed on the virtual Android keyboard.
/// Prevents stuck `Alt` / `Meta` / `Ctrl` / `Shift` states after `Alt+Tab`, `Super`, or `Ctrl+V`.
fn release_held_keys(
    keyboard: &smithay::input::keyboard::KeyboardHandle<FerroCompositorState>,
    state: &mut FerroCompositorState,
    display: &mut Display<FerroCompositorState>,
    pressed_xkb_keys: &mut HashSet<u32>,
    time_ms: u32,
    serial_counter: &mut u32,
) {
    if pressed_xkb_keys.is_empty() {
        return;
    }
    let keys: Vec<u32> = pressed_xkb_keys.drain().collect();
    for xkb_code in keys {
        keyboard.input::<(), _>(
            state,
            Keycode::new(xkb_code),
            KeyState::Released,
            next_serial(serial_counter),
            time_ms,
            |_, _, _| FilterResult::Forward,
        );
    }
    let _ = display.flush_clients();
    std::thread::sleep(Duration::from_millis(8));
}

/// Injects Linux host clipboard text directly into the focused Android input field over
/// `wl_keyboard` by reverse-looking up each character in the active host XKB keymap
/// (the exact same keymap advertised to Android's `hwcomposer`), so `@`, `y`/`z`, `ä`/`ö`/`ü`,
/// `-`, `_`, `!`, etc. match German/Austrian/US/any host keyboard layout 1:1.
fn type_text_into_android(
    keyboard: &smithay::input::keyboard::KeyboardHandle<FerroCompositorState>,
    state: &mut FerroCompositorState,
    display: &mut Display<FerroCompositorState>,
    text: &str,
    base_time_ms: u32,
    serial_counter: &mut u32,
) {
    let (keystrokes, skipped) = keyboard.with_xkb_state(state, |ctx| {
        let xkb_guard = ctx.xkb().lock().unwrap();
        // SAFETY: we only read the immutable `xkb::Keymap` while holding the lock.
        let keymap = unsafe { xkb_guard.keymap() };
        resolve_text_with_keymap(keymap, 0, text)
    });

    let send_key = |state: &mut FerroCompositorState,
                    xkb_code: u32,
                    key_state: KeyState,
                    t: u32,
                    serial: &mut u32| {
        keyboard.input::<(), _>(
            state,
            Keycode::new(xkb_code),
            key_state,
            next_serial(serial),
            t,
            |_, _, _| FilterResult::Forward,
        );
    };

    let mut t = base_time_ms.wrapping_add(1);
    for &(xkb_code, shift, altgr) in &keystrokes {
        // XKB keycodes (evdev + 8): KEY_LEFTSHIFT = 50, KEY_RIGHTALT (AltGr) = 108.
        if shift {
            send_key(state, 50, KeyState::Pressed, t, serial_counter);
            t = t.wrapping_add(1);
        }
        if altgr {
            send_key(state, 108, KeyState::Pressed, t, serial_counter);
            t = t.wrapping_add(1);
        }
        send_key(state, xkb_code, KeyState::Pressed, t, serial_counter);
        t = t.wrapping_add(1);
        send_key(state, xkb_code, KeyState::Released, t, serial_counter);
        t = t.wrapping_add(1);
        if altgr {
            send_key(state, 108, KeyState::Released, t, serial_counter);
            t = t.wrapping_add(1);
        }
        if shift {
            send_key(state, 50, KeyState::Released, t, serial_counter);
            t = t.wrapping_add(1);
        }
        let _ = display.flush_clients();
        std::thread::sleep(Duration::from_millis(3));
    }

    info!(
        typed_chars = keystrokes.len(),
        skipped_unmapped = skipped,
        "pasted Linux host clipboard into Android via Ctrl+V (XKB layout-aware)"
    );
}

/// Reverse-resolves UTF-8 text into `(xkb_keycode, needs_shift, needs_altgr)` tuples using
/// the active host `xkb::Keymap`, preferring main alphanumeric keys and lowest modifier level.
fn resolve_text_with_keymap(
    keymap: &xkb::Keymap,
    layout: xkb::LayoutIndex,
    text: &str,
) -> (Vec<(u32, bool, bool)>, usize) {
    let min_kc = keymap.min_keycode().raw();
    let max_kc = keymap.max_keycode().raw();

    let lookup_sym = |target: Keysym| -> Option<(u32, bool, bool)> {
        // Search levels 0..=3 in priority order so bare keys win over Shift/AltGr,
        // and standard main-block keys (9..=66, 94) win over numpad duplicates.
        for level in 0u32..=3 {
            let (shift, altgr) = match level {
                0 => (false, false),
                1 => (true, false),
                2 => (false, true),
                _ => (true, true),
            };
            // Pass 1: standard main keyboard block (excluding numpad 79..=91, 104, 106).
            for raw in min_kc..=max_kc {
                if !((9..=66).contains(&raw) || raw == 94) {
                    continue;
                }
                let kc = Keycode::new(raw);
                if level < keymap.num_levels_for_key(kc, layout) {
                    let syms = keymap.key_get_syms_by_level(kc, layout, level);
                    if syms.contains(&target) {
                        return Some((raw, shift, altgr));
                    }
                }
            }
            // Pass 2: fallback to full keycode range.
            for raw in min_kc..=max_kc {
                let kc = Keycode::new(raw);
                if level < keymap.num_levels_for_key(kc, layout) {
                    let syms = keymap.key_get_syms_by_level(kc, layout, level);
                    if syms.contains(&target) {
                        return Some((raw, shift, altgr));
                    }
                }
            }
        }
        None
    };

    let mut out = Vec::with_capacity(text.len());
    let mut skipped = 0usize;

    for ch in text.chars() {
        if ch == '\r' {
            continue;
        }
        let target: Keysym = match ch {
            '\n' => Keysym::new(keysyms::KEY_Return),
            '\t' => Keysym::new(keysyms::KEY_Tab),
            other => xkb::utf32_to_keysym(other as u32),
        };
        if let Some(stroke) = lookup_sym(target) {
            out.push(stroke);
        } else {
            skipped += 1;
        }
    }

    (out, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_retirement_respects_booting_running_and_frozen_guests() {
        use ferrodroid_core::{BackendKind, InstanceState, InstanceStatus, guard::DaemonView};
        let path = std::path::Path::new("/run/user/1000/ferrodroid-0");
        let guest = |state, socket: Option<&str>| InstanceStatus {
            id: "raid-1".into(),
            name: "raid-1".into(),
            backend: BackendKind::LinuxContainer,
            state,
            ip_address: String::new(),
            adb_port: 0,
            recovery: None,
            wayland_socket: socket.map(String::from),
            metrics: Default::default(),
        };
        for state in [
            InstanceState::Starting,
            InstanceState::Running,
            InstanceState::Frozen,
        ] {
            assert!(display_has_guests(
                DaemonView::Online(vec![guest(state, path.to_str())]),
                path
            ));
        }
        assert!(!display_has_guests(
            DaemonView::Online(vec![
                guest(InstanceState::Stopped, path.to_str()),
                guest(InstanceState::Running, Some("/other")),
                guest(InstanceState::Running, None),
            ]),
            path
        ));
        assert!(display_has_guests(
            DaemonView::Unknown("timeout".into()),
            path
        ));
        assert!(!display_has_guests(
            DaemonView::Offline("offline".into()),
            path
        ));
    }

    #[test]
    fn xkb_reverse_lookup_handles_german_and_us_layouts() {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let de =
            xkb::Keymap::new_from_names(&ctx, "", "", "de", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
                .expect("German XKB keymap should compile");

        let (strokes, skipped) = resolve_text_with_keymap(&de, 0, "y@z");
        assert_eq!(skipped, 0);
        assert_eq!(strokes.len(), 3);
        // On German QWERTZ: 'y' is evdev 44 (XKB 52), '@' is AltGr+Q (XKB 24, altgr=true), 'z' is evdev 21 (XKB 29).
        assert_eq!(strokes[0], (52, false, false));
        assert_eq!(strokes[1], (24, false, true));
        assert_eq!(strokes[2], (29, false, false));

        let us =
            xkb::Keymap::new_from_names(&ctx, "", "", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
                .expect("US XKB keymap should compile");
        let (us_strokes, us_skipped) = resolve_text_with_keymap(&us, 0, "y@z");
        assert_eq!(us_skipped, 0);
        assert_eq!(us_strokes[0], (29, false, false));
        assert_eq!(us_strokes[1], (11, true, false)); // Shift + 2 (evdev 3 -> XKB 11)
        assert_eq!(us_strokes[2], (52, false, false));
    }

    #[test]
    fn focus_follows_surface_identity_when_tiles_shift() {
        // Focus on "b" (index 1); "a" disconnects so "b" moves to index 0.
        let (idx, key) = resolve_focus(&["b", "c"], Some(&"b"), 1);
        assert_eq!((idx, key), (0, Some("b")));
        // Focused surface itself vanished: clamp the index and adopt the surface now there.
        let (idx, key) = resolve_focus(&["a", "c"], Some(&"b"), 2);
        assert_eq!((idx, key), (1, Some("c")));
        // No surfaces left.
        let (idx, key) = resolve_focus::<&str>(&[], Some(&"b"), 3);
        assert_eq!((idx, key), (0, None));
        // First surface appears without remembered focus.
        let (idx, key) = resolve_focus(&["a"], None, 0);
        assert_eq!((idx, key), (0, Some("a")));
    }

    #[test]
    fn synchronized_gesture_maps_onto_each_target_geometry() {
        let sizes = [(1280, 720), (720, 1280), (1920, 1080)];
        let points = map_to_targets(&sizes, NormalizedPoint::new(0.25, 0.75));
        assert_eq!(points.len(), 3);
        assert_eq!((points[0].x, points[0].y), (320.0, 540.0));
        assert_eq!((points[1].x, points[1].y), (180.0, 960.0));
        assert_eq!((points[2].x, points[2].y), (480.0, 810.0));
        // Edges stay inside every surface.
        let edge = map_to_targets(&sizes, NormalizedPoint::new(1.0, 1.0));
        for (p, (w, h)) in edge.iter().zip(sizes) {
            assert!(p.x < w as f64 && p.y < h as f64);
        }
    }

    /// Minimal hand-written Wayland client: enough wire protocol to create one `wl_surface`.
    mod raw_client {
        use std::io::{ErrorKind, Read, Write};
        use std::os::unix::net::UnixStream;

        pub struct RawClient {
            pub stream: UnixStream,
            inbox: Vec<u8>,
        }

        fn push_string(buf: &mut Vec<u8>, value: &str) {
            let bytes = value.as_bytes();
            buf.extend_from_slice(&((bytes.len() + 1) as u32).to_ne_bytes());
            buf.extend_from_slice(bytes);
            buf.push(0);
            while !buf.len().is_multiple_of(4) {
                buf.push(0);
            }
        }

        impl RawClient {
            pub fn new(stream: UnixStream) -> Self {
                stream
                    .set_nonblocking(true)
                    .expect("nonblocking client socket");
                Self {
                    stream,
                    inbox: Vec::new(),
                }
            }

            pub fn send(&mut self, object: u32, opcode: u16, args: &[u8]) {
                let size = (8 + args.len()) as u32;
                let mut msg = Vec::with_capacity(size as usize);
                msg.extend_from_slice(&object.to_ne_bytes());
                msg.extend_from_slice(&((size << 16) | opcode as u32).to_ne_bytes());
                msg.extend_from_slice(args);
                self.stream.write_all(&msg).expect("write wayland request");
            }

            /// wl_display.get_registry(new_id = 2)
            pub fn get_registry(&mut self) {
                self.send(1, 1, &2u32.to_ne_bytes());
            }

            /// wl_registry.bind(name, interface, version, new_id)
            pub fn bind(&mut self, name: u32, interface: &str, version: u32, id: u32) {
                let mut args = name.to_ne_bytes().to_vec();
                push_string(&mut args, interface);
                args.extend_from_slice(&version.to_ne_bytes());
                args.extend_from_slice(&id.to_ne_bytes());
                self.send(2, 0, &args);
            }

            fn fill_inbox(&mut self) {
                let mut chunk = [0u8; 4096];
                loop {
                    match self.stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => self.inbox.extend_from_slice(&chunk[..n]),
                        Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                        Err(err) => panic!("read wayland events: {err}"),
                    }
                }
            }

            /// Drains every received event as `(object, opcode, args)`.
            pub fn take_events(&mut self) -> Vec<(u32, u32, Vec<u8>)> {
                self.fill_inbox();
                let mut events = Vec::new();
                let mut off = 0;
                while off + 8 <= self.inbox.len() {
                    let word = |at: usize| {
                        u32::from_ne_bytes(self.inbox[at..at + 4].try_into().expect("4 bytes"))
                    };
                    let object = word(off);
                    let header = word(off + 4);
                    let size = (header >> 16) as usize;
                    if size < 8 || off + size > self.inbox.len() {
                        break;
                    }
                    events.push((
                        object,
                        header & 0xffff,
                        self.inbox[off + 8..off + size].to_vec(),
                    ));
                    off += size;
                }
                self.inbox.drain(..off);
                events
            }

            /// Finds the registry name of `interface` among received `wl_registry.global` events.
            pub fn global_name(&mut self, interface: &str) -> Option<(u32, u32)> {
                self.fill_inbox();
                let mut off = 0;
                let word = |buf: &[u8], at: usize| {
                    u32::from_ne_bytes(buf[at..at + 4].try_into().expect("4 bytes"))
                };
                while off + 8 <= self.inbox.len() {
                    let object = word(&self.inbox, off);
                    let header = word(&self.inbox, off + 4);
                    let size = (header >> 16) as usize;
                    let opcode = header & 0xffff;
                    if size < 8 || off + size > self.inbox.len() {
                        break;
                    }
                    if object == 2 && opcode == 0 {
                        let name = word(&self.inbox, off + 8);
                        let len = word(&self.inbox, off + 12) as usize;
                        let start = off + 16;
                        let iface = std::str::from_utf8(&self.inbox[start..start + len - 1])
                            .expect("utf8 interface");
                        let padded = len.div_ceil(4) * 4;
                        let version = word(&self.inbox, start + padded);
                        if iface == interface {
                            return Some((name, version));
                        }
                    }
                    off += size;
                }
                None
            }
        }
    }

    #[test]
    fn background_tiles_run_at_full_rate_until_eco_is_enabled() {
        let display = Display::<FerroCompositorState>::new().expect("wayland display");
        let mut state = FerroCompositorState::new(&display.handle(), LayoutMode::MultiGrid, 60, 10);
        assert!(!state.eco.eco_enabled);
        assert_eq!(
            state.eco.target_interval(false),
            state.eco.target_interval(true)
        );

        state.eco.eco_enabled = true;
        assert_eq!(state.eco.target_interval(false), Duration::from_millis(100));
        assert_eq!(
            state.eco.target_interval(true),
            Duration::from_secs_f64(1.0 / 60.0)
        );
    }

    #[test]
    fn two_clients_with_colliding_surface_ids_keep_separate_state_and_evict_on_disconnect() {
        use crate::state::FerroClientData;
        use raw_client::RawClient;
        use std::os::unix::net::UnixStream;

        let mut display: Display<FerroCompositorState> = Display::new().expect("wayland display");
        let mut dh = display.handle();
        let mut state = FerroCompositorState::new(&dh, LayoutMode::MultiGrid, 60, 10);

        let connect = |dh: &mut DisplayHandle| {
            let (server_end, client_end) = UnixStream::pair().expect("socket pair");
            let client = dh
                .insert_client(server_end, Arc::new(FerroClientData::default()))
                .expect("insert client");
            (client, RawClient::new(client_end))
        };
        let (client_a, mut raw_a) = connect(&mut dh);
        let (client_b, mut raw_b) = connect(&mut dh);

        for raw in [&mut raw_a, &mut raw_b] {
            raw.get_registry();
        }
        display
            .dispatch_clients(&mut state)
            .expect("dispatch registry");
        display.flush_clients().expect("flush globals");

        for raw in [&mut raw_a, &mut raw_b] {
            let (name, version) = raw
                .global_name("wl_compositor")
                .expect("wl_compositor global advertised");
            raw.bind(name, "wl_compositor", version.min(4), 3);
            // wl_compositor.create_surface(new_id = 4): identical protocol id in both clients.
            raw.send(3, 0, &4u32.to_ne_bytes());
        }
        display
            .dispatch_clients(&mut state)
            .expect("dispatch create_surface");

        let surf_a: WlSurface = client_a
            .object_from_protocol_id(&dh, 4)
            .expect("surface of client A");
        let surf_b: WlSurface = client_b
            .object_from_protocol_id(&dh, 4)
            .expect("surface of client B");
        assert_eq!(surf_a.id().protocol_id(), surf_b.id().protocol_id());
        assert_ne!(surf_a.id(), surf_b.id());

        // Without a committed buffer both fall back to the advertised output geometry.
        assert_eq!(surface_size(&surf_a), DEFAULT_SURFACE_SIZE);

        state.eco.eco_enabled = true;
        let t0 = Instant::now();
        assert!(state.eco.should_send_frame(&surf_a.id(), false, t0));
        assert!(
            state.eco.should_send_frame(&surf_b.id(), false, t0),
            "client B must not be throttled by client A's identical protocol id"
        );
        assert_eq!(state.eco.tracked_surfaces(), 2);

        // Client A disconnects: smithay destroys its surface and the compositor evicts its state.
        drop(raw_a);
        display
            .dispatch_clients(&mut state)
            .expect("dispatch disconnect");
        assert!(!client_is_connected(&client_a));
        assert!(client_is_connected(&client_b));
        assert!(!surf_a.is_alive());
        assert!(surf_b.is_alive());
        assert_eq!(state.eco.tracked_surfaces(), 1);
        assert!(
            !state
                .eco
                .should_send_frame(&surf_b.id(), false, t0 + Duration::from_millis(50))
        );

        // A gesture that targeted both surfaces only reaches the survivor afterwards.
        let gesture = ActiveTouch {
            source: surf_a.clone(),
            targets: vec![surf_a, surf_b.clone()],
        };
        assert_eq!(gesture.live_targets(), vec![surf_b]);
    }

    #[test]
    fn pointer_events_never_leak_over_letterbox_or_gaps() {
        use crate::state::FerroClientData;
        use raw_client::RawClient;
        use smithay::backend::input::AxisSource;
        use std::os::unix::net::UnixStream;

        // wl_pointer event opcodes.
        const ENTER: u32 = 0;
        const LEAVE: u32 = 1;
        const MOTION: u32 = 2;
        const BUTTON: u32 = 3;
        const AXIS: u32 = 4;
        const POINTER_ID: u32 = 6;
        const BTN_RIGHT: u32 = 273;
        const BTN_MIDDLE: u32 = 274;

        let mut display: Display<FerroCompositorState> = Display::new().expect("wayland display");
        let mut dh = display.handle();
        let mut state = FerroCompositorState::new(&dh, LayoutMode::MultiGrid, 60, 10);
        let pointer = state.seat.add_pointer();

        let connect = |dh: &mut DisplayHandle| {
            let (server_end, client_end) = UnixStream::pair().expect("socket pair");
            let client = dh
                .insert_client(server_end, Arc::new(FerroClientData::default()))
                .expect("insert client");
            (client, RawClient::new(client_end))
        };
        let (client_a, raw_a) = connect(&mut dh);
        let (client_b, raw_b) = connect(&mut dh);
        let mut raws = [raw_a, raw_b];
        for raw in raws.iter_mut() {
            raw.get_registry();
        }
        display
            .dispatch_clients(&mut state)
            .expect("dispatch registry");
        display.flush_clients().expect("flush globals");
        for raw in raws.iter_mut() {
            let (comp, comp_v) = raw.global_name("wl_compositor").expect("wl_compositor");
            let (seat, seat_v) = raw.global_name("wl_seat").expect("wl_seat");
            raw.bind(comp, "wl_compositor", comp_v.min(4), 3);
            raw.send(3, 0, &4u32.to_ne_bytes()); // wl_compositor.create_surface -> 4
            raw.bind(seat, "wl_seat", seat_v.min(5), 5);
            raw.send(5, 0, &POINTER_ID.to_ne_bytes()); // wl_seat.get_pointer -> 6
        }
        display
            .dispatch_clients(&mut state)
            .expect("dispatch setup");
        display.flush_clients().expect("flush setup");
        for raw in raws.iter_mut() {
            raw.take_events();
        }

        let surf_a: WlSurface = client_a.object_from_protocol_id(&dh, 4).expect("surface A");
        let surf_b: WlSurface = client_b.object_from_protocol_id(&dh, 4).expect("surface B");
        let surfaces = vec![surf_a, surf_b];
        let sizes = vec![DEFAULT_SURFACE_SIZE; 2];
        let layout = LayoutEngine::default();
        // 1600x900 grid: tile A content spans x 8..=796, y 228..=671; tile B starts at x 804.
        let scene = PointerScene {
            layout: &layout,
            surfaces: &surfaces,
            sizes: &sizes,
            host_w: 1600,
            host_h: 900,
        };
        let inside_a = (400.0, 450.0);
        let inside_b = (1200.0, 450.0);
        let letterbox_a = (400.0, 50.0);
        let gap = (800.0, 450.0);

        let mut router = PointerRouter::default();
        let mut serial = 1u32;
        let wheel = || {
            AxisFrame::new(0)
                .source(AxisSource::Wheel)
                .value(Axis::Vertical, 15.0)
        };
        // Returns the wl_pointer event opcodes (and args) each client received since the last call.
        let mut drain = |display: &mut Display<FerroCompositorState>| {
            display.flush_clients().expect("flush");
            let mut per_client = raws.iter_mut().map(|raw| {
                raw.take_events()
                    .into_iter()
                    .filter(|(object, _, _)| *object == POINTER_ID)
                    .map(|(_, opcode, args)| (opcode, args))
                    .collect::<Vec<_>>()
            });
            let a = per_client.next().unwrap();
            let b = per_client.next().unwrap();
            (a, b)
        };
        let ops = |events: &[(u32, Vec<u8>)]| events.iter().map(|(op, _)| *op).collect::<Vec<_>>();

        // Hover over A focuses A only.
        assert!(
            router
                .hover(&pointer, &mut state, &scene, inside_a, 1, &mut serial)
                .is_some()
        );
        let (a, b) = drain(&mut display);
        assert!(ops(&a).contains(&ENTER));
        assert!(b.is_empty());

        // Wheel over A's letterbox: A loses focus, nobody scrolls.
        assert!(!router.axis(
            &pointer,
            &mut state,
            &scene,
            letterbox_a,
            wheel(),
            2,
            &mut serial
        ));
        let (a, b) = drain(&mut display);
        assert!(ops(&a).contains(&LEAVE));
        assert!(!ops(&a).contains(&AXIS));
        assert!(b.is_empty());
        assert!(pointer.current_focus().is_none());

        // Wheel in the gap between tiles: still nothing for anyone.
        assert!(!router.axis(&pointer, &mut state, &scene, gap, wheel(), 3, &mut serial));
        let (a, b) = drain(&mut display);
        assert!(a.is_empty() && b.is_empty());

        // Wheel over B scrolls B only.
        assert!(router.axis(
            &pointer,
            &mut state,
            &scene,
            inside_b,
            wheel(),
            4,
            &mut serial
        ));
        let (a, b) = drain(&mut display);
        assert!(a.is_empty());
        assert!(ops(&b).contains(&ENTER) && ops(&b).contains(&AXIS));

        // Press over the letterbox is dropped, and so is its release; B gets `leave` only.
        assert!(!router.button(
            &pointer,
            &mut state,
            &scene,
            letterbox_a,
            BTN_MIDDLE,
            true,
            5,
            &mut serial
        ));
        assert!(!router.button(
            &pointer,
            &mut state,
            &scene,
            letterbox_a,
            BTN_MIDDLE,
            false,
            6,
            &mut serial
        ));
        let (a, b) = drain(&mut display);
        assert!(a.is_empty());
        assert_eq!(ops(&b).iter().filter(|op| **op == BUTTON).count(), 0);
        assert!(ops(&b).contains(&LEAVE));

        // Right-press on A starts an implicit grab.
        assert!(router.button(
            &pointer,
            &mut state,
            &scene,
            inside_a,
            BTN_RIGHT,
            true,
            7,
            &mut serial
        ));
        assert!(pointer.is_grabbed());
        let (a, b) = drain(&mut display);
        assert!(ops(&a).contains(&ENTER) && ops(&a).contains(&BUTTON));
        assert!(b.is_empty());

        // Dragging into the letterbox keeps the grab: A gets motion clamped to its top edge.
        router.hover(&pointer, &mut state, &scene, letterbox_a, 8, &mut serial);
        // Wheel during the grab belongs to the grabbing surface (Wayland implicit grab).
        assert!(router.axis(
            &pointer,
            &mut state,
            &scene,
            letterbox_a,
            wheel(),
            9,
            &mut serial
        ));
        let (a, b) = drain(&mut display);
        assert!(!ops(&a).contains(&LEAVE));
        let (_, motion) = a.iter().find(|(op, _)| *op == MOTION).expect("grab motion");
        let surface_y = i32::from_ne_bytes(motion[8..12].try_into().unwrap());
        assert_eq!(surface_y, 0, "motion clamped onto the grabbed surface");
        assert!(ops(&a).contains(&AXIS));
        assert!(b.is_empty());

        // Releasing outside ends the grab and drops the now stale focus.
        assert!(router.button(
            &pointer,
            &mut state,
            &scene,
            letterbox_a,
            BTN_RIGHT,
            false,
            10,
            &mut serial
        ));
        assert!(!pointer.is_grabbed());
        assert!(pointer.current_focus().is_none());
        let (a, b) = drain(&mut display);
        let a_ops = ops(&a);
        let release = a_ops.iter().position(|op| *op == BUTTON).expect("release");
        let leave = a_ops.iter().position(|op| *op == LEAVE).expect("leave");
        assert!(release < leave);
        assert!(b.is_empty());

        // A second release of the same button is a stray and is swallowed.
        assert!(!router.button(
            &pointer,
            &mut state,
            &scene,
            inside_a,
            BTN_RIGHT,
            false,
            11,
            &mut serial
        ));

        // Host focus loss while a button is held releases it and clears focus.
        assert!(router.button(
            &pointer,
            &mut state,
            &scene,
            inside_a,
            BTN_RIGHT,
            true,
            12,
            &mut serial
        ));
        drain(&mut display);
        router.release_all(&pointer, &mut state, 13, &mut serial);
        let (a, b) = drain(&mut display);
        assert!(ops(&a).contains(&BUTTON) && ops(&a).contains(&LEAVE));
        assert!(b.is_empty());
        assert!(router.pressed.is_empty());
        assert!(!pointer.is_grabbed());
        assert!(pointer.current_focus().is_none());
    }
}
