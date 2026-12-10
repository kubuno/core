//! The Wayland backend, on smithay-client-toolkit 0.19 (no calloop: the platform's own loop polls
//! the display fd).
//!
//! * Toplevels: xdg-shell, client-side decorations requested (the page draws its title bar),
//!   `xdg_toplevel.move/resize/show_window_menu` with the serial of the press that started them,
//!   `set_parent` for owned dialogs and `xdg_dialog_v1.set_modal` where the compositor has it.
//! * **Popups: `xdg_popup` against an `xdg_positioner`** (anchor rectangle in the parent's
//!   coordinates, flip/slide constraint adjustment): the compositor places them - Wayland gives no
//!   global coordinates - and tells the final position in `configure` (`PopupPlaced`). They grab
//!   input when a fresh press serial exists (menus opened by a click) and are dismissed by
//!   `popup_done`; popups opened without a click (scripted) are not grabbed and are dismissed by
//!   this backend on a press elsewhere.
//! * Presenter: `wl_shm` slot pool (ARGB8888 premultiplied = tiny-skia's RGBA swapped), fractional
//!   scale (`wp_fractional_scale_v1` + `wp_viewporter`) when available, else integer buffer scale.
//! * Input: pointer (cursor-shape-v1 or the cursor theme through sctk), keyboard through xkbcommon
//!   with compose (sctk), IME through `zwp_text_input_v3`.
//! * Wake: a pipe polled together with the display fd.

mod clipboard;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay_client_toolkit::activation::{ActivationHandler, ActivationState, RequestData};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region, Surface};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::client::backend::ObjectId;
use smithay_client_toolkit::reexports::client::globals::{registry_queue_init, GlobalList};
use smithay_client_toolkit::reexports::client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface};
use smithay_client_toolkit::reexports::client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use smithay_client_toolkit::reexports::protocols::xdg::shell::client::{xdg_positioner, xdg_toplevel};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers as KbModifiers};
use smithay_client_toolkit::seat::pointer::{CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::xdg::popup::{Popup, PopupConfigure, PopupHandler};
use smithay_client_toolkit::shell::xdg::window::{Window, WindowConfigure, WindowDecorations, WindowHandler};
use smithay_client_toolkit::shell::xdg::{XdgPositioner, XdgShell, XdgSurface as _};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_activation, delegate_compositor, delegate_keyboard, delegate_output, delegate_pointer, delegate_registry, delegate_seat, delegate_shm,
    delegate_xdg_popup, delegate_xdg_shell, delegate_xdg_window, registry_handlers,
};
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::{self, WpFractionalScaleV1};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3;
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{self, ZwpTextInputV3};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols::xdg::dialog::v1::client::xdg_dialog_v1::XdgDialogV1;
use wayland_protocols::xdg::dialog::v1::client::xdg_wm_dialog_v1::XdgWmDialogV1;

use crate::keys::vk_for_key;
use crate::{Backend, Capabilities, Cursor, Edge, Event, FrameBuffer, Modifiers, MouseButton, PixelRect, Placement, PopupSpec, RectD, ScreenGeometry, WindowId, WindowSpec};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

enum Kind {
    Top(Window),
    Popup(Popup),
}

struct WlWin {
    kind: Kind,
    /// Logical (DIP) size of the surface.
    logical: (u32, u32),
    /// Integer scale from the outputs, and the fractional preferred scale when known.
    int_scale: i32,
    frac_scale: Option<f64>,
    configured: bool,
    maximized: bool,
    /// Up to two `wl_shm` buffers; the compositor releases one when it no longer reads it.
    buffers: Vec<Buffer>,
    /// The buffer index that holds the last presented frame (reused for damage tracking).
    front: Option<usize>,
    viewport: Option<WpViewport>,
    _frac: Option<WpFractionalScaleV1>,
    _dialog: Option<XdgDialogV1>,
    ime_area: Option<RectD>,
    cursor: Cursor,
    /// A popup that holds an input grab (dismissed by the compositor).
    grabbed: bool,
    /// The page asked the window be shown (a buffer is attached only then).
    want_visible: bool,
    /// A frame callback is outstanding: no new buffer is attached until it fires (pacing).
    frame_pending: bool,
    /// A redraw was asked while a frame callback was pending; done when it fires.
    pending_redraw: bool,
    min_size: (u32, u32),
    resizable: bool,
    fullscreen: bool,
    /// How many frames used a second buffer because the first was still held (diagnostics).
    second_buffer_frames: u64,
}

impl WlWin {
    fn surface(&self) -> &wl_surface::WlSurface {
        match &self.kind {
            Kind::Top(w) => w.wl_surface(),
            Kind::Popup(p) => p.wl_surface(),
        }
    }

    fn scale(&self) -> f64 {
        self.frac_scale.unwrap_or(self.int_scale as f64)
    }

    fn physical(&self) -> (u32, u32) {
        let s = self.scale();
        ((self.logical.0 as f64 * s).round() as u32, (self.logical.1 as f64 * s).round() as u32)
    }
}

struct WlState {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    compositor: CompositorState,
    xdg_shell: XdgShell,
    shm: Shm,
    pool: Option<SlotPool>,

    wins: HashMap<WindowId, WlWin>,
    by_surface: HashMap<ObjectId, WindowId>,
    events: VecDeque<Event>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<ThemedPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer_focus: Option<WindowId>,
    pointer_pos: (f64, f64),
    kb_focus: Option<WindowId>,
    /// Serial and time of the last button press (move/resize/window menu/popup grabs).
    last_press: Option<(u32, Instant)>,
    mods: Modifiers,
    frac_mgr: Option<WpFractionalScaleManagerV1>,
    viewporter: Option<WpViewporter>,
    activation: Option<ActivationState>,
    dialog_mgr: Option<XdgWmDialogV1>,
    ti_mgr: Option<ZwpTextInputManagerV3>,
    text_input: Option<ZwpTextInputV3>,
    ti_focus: Option<WindowId>,
    ti_enabled: bool,
    pending_preedit: Option<(String, i32)>,
    pending_commit: Option<String>,
    clip: clipboard::ClipState,
}

pub struct WaylandBackend {
    queue: RefCell<EventQueue<WlState>>,
    state: RefCell<WlState>,
    qh: QueueHandle<WlState>,
    conn: Connection,

    wake_read: OwnedFd,
    wake_write: Arc<OwnedFd>,
    next_popup_token: Cell<u32>,
    /// Frames presented, and how many had to use a second buffer (diagnostics).
    frames: Cell<u64>,
    second_buffers: Cell<u64>,
}

impl Drop for WaylandBackend {
    fn drop(&mut self) {
        if std::env::var_os("KUBUNO_PRESENT_STATS").is_some() {
            eprintln!(
                "wayland present stats: {} frames, {} used a second buffer ({:.1}%) - one buffer per window otherwise",
                self.frames.get(),
                self.second_buffers.get(),
                100.0 * self.second_buffers.get() as f64 / self.frames.get().max(1) as f64,
            );
        }
    }
}

fn bind_opt<I: Proxy + 'static>(globals: &GlobalList, qh: &QueueHandle<WlState>, max: u32) -> Option<I>
where
    WlState: Dispatch<I, ()>,
{
    globals.bind::<I, WlState, ()>(qh, 1..=max, ()).ok()
}

impl WaylandBackend {
    pub fn new() -> Result<Self, String> {
        let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
        let (globals, mut queue) = registry_queue_init::<WlState>(&conn).map_err(|e| e.to_string())?;
        let qh = queue.handle();
        let compositor = CompositorState::bind(&globals, &qh).map_err(|e| format!("wl_compositor: {e}"))?;
        let xdg_shell = XdgShell::bind(&globals, &qh).map_err(|e| format!("xdg_wm_base: {e}"))?;
        let shm = Shm::bind(&globals, &qh).map_err(|e| format!("wl_shm: {e}"))?;
        let mut state = WlState {
            registry_state: RegistryState::new(&globals),
            output_state: OutputState::new(&globals, &qh),
            seat_state: SeatState::new(&globals, &qh),
            compositor,
            xdg_shell,
            shm,
            pool: None,
            wins: HashMap::new(),
            by_surface: HashMap::new(),
            events: VecDeque::new(),
            seat: None,
            pointer: None,
            keyboard: None,
            pointer_focus: None,
            pointer_pos: (0.0, 0.0),
            kb_focus: None,
            last_press: None,
            mods: Modifiers::default(),
            frac_mgr: bind_opt(&globals, &qh, 1),
            viewporter: bind_opt(&globals, &qh, 1),
            activation: ActivationState::bind(&globals, &qh).ok(),
            dialog_mgr: bind_opt(&globals, &qh, 1),
            ti_mgr: bind_opt(&globals, &qh, 1),
            text_input: None,
            ti_focus: None,
            ti_enabled: false,
            pending_preedit: None,
            pending_commit: None,
            clip: clipboard::ClipState::default(),
        };
        // Seats and outputs arrive in the first roundtrips.
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        // The clipboard: the data device manager and the seat's data device (the first roundtrip delivers the
        // current selection).
        state.clip.manager = bind_opt(&globals, &qh, 3);
        state.init_clipboard(&qh);
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        tracing::info!(
            "wayland: fractional-scale {}, viewporter {}, xdg-activation {}, xdg-dialog {}, text-input-v3 {}",
            state.frac_mgr.is_some(),
            state.viewporter.is_some(),
            state.activation.is_some(),
            state.dialog_mgr.is_some(),
            state.ti_mgr.is_some()
        );
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err("pipe2 failed".into());
        }
        let (wake_read, wake_write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        if std::env::var_os("KUBUNO_PLATFORM_DEBUG").is_some() {
            // cursor-shape-v1 is used by sctk's ThemedPointer when the compositor offers it, with
            // the cursor theme as the fallback.
            eprintln!(
                "wayland: fractional-scale {}, viewporter {}, xdg-activation {}, xdg-dialog {}, text-input-v3 {}",
                state.frac_mgr.is_some(),
                state.viewporter.is_some(),
                state.activation.is_some(),
                state.dialog_mgr.is_some(),
                state.ti_mgr.is_some()
            );
        }
        Ok(Self {
            queue: RefCell::new(queue),
            state: RefCell::new(state),
            qh,
            conn,
            wake_read,
            wake_write: Arc::new(wake_write),
            next_popup_token: Cell::new(1),
            frames: Cell::new(0),
            second_buffers: Cell::new(0),
        })
    }

    /// Registers a new surface's scale helpers.
    fn scale_helpers(&self, st: &WlState, surface: &wl_surface::WlSurface, id: WindowId) -> (Option<WpViewport>, Option<WpFractionalScaleV1>) {
        match (&st.frac_mgr, &st.viewporter) {
            (Some(fm), Some(vp)) => (Some(vp.get_viewport(surface, &self.qh, ())), Some(fm.get_fractional_scale(surface, &self.qh, id))),
            _ => (None, None),
        }
    }

    fn flush(&self) {
        let _ = self.conn.flush();
    }

    fn with_win<R>(&self, id: WindowId, f: impl FnOnce(&mut WlState, &mut WlWin) -> R) -> Option<R> {
        let mut st = self.state.borrow_mut();
        let mut win = st.wins.remove(&id)?;
        let r = f(&mut st, &mut win);
        st.wins.insert(id, win);
        Some(r)
    }
}

impl WlState {
    fn id_of(&self, surface: &wl_surface::WlSurface) -> Option<WindowId> {
        self.by_surface.get(&surface.id()).copied()
    }

    fn push(&mut self, e: Event) {
        self.events.push_back(e);
    }

    fn configured(&mut self, id: WindowId) {
        if let Some(w) = self.wins.get(&id) {
            if w.configured {
                let (pw, ph) = w.physical();
                let s = w.scale() as f32;
                self.events.push_back(Event::Configured { window: id, width: pw, height: ph, scale: s });
            }
        }
    }

    /// Text input: follow the keyboard focus and the window's IME area.
    fn update_text_input(&mut self) {
        let Some(ti) = self.text_input.clone() else { return };
        let area = self.ti_focus.and_then(|id| self.wins.get(&id)).and_then(|w| w.ime_area);
        match area {
            Some(a) => {
                if !self.ti_enabled {
                    ti.enable();
                    ti.set_content_type(zwp_text_input_v3::ContentHint::None, zwp_text_input_v3::ContentPurpose::Normal);
                    self.ti_enabled = true;
                }
                ti.set_cursor_rectangle(a.x as i32, a.y as i32, a.w.max(1.0) as i32, a.h as i32);
                ti.commit();
            }
            None if self.ti_enabled => {
                ti.disable();
                ti.commit();
                self.ti_enabled = false;
            }
            None => {}
        }
    }

    /// A press on one of our non-popup surfaces while popups are open: with a working grab the
    /// compositor would have kept it from us, so these popups are ungrabbed (opened without a fresh
    /// click, or a grab the compositor refused - mutter refuses a second grab from the same press
    /// serial) and are dismissed here.
    fn dismiss_ungrabbed(&mut self, pressed: WindowId) {
        if self.wins.get(&pressed).is_some_and(|w| matches!(w.kind, Kind::Popup(_))) {
            return;
        }
        let ids: Vec<WindowId> = self.wins.iter().filter(|(_, w)| matches!(w.kind, Kind::Popup(_))).map(|(k, _)| *k).collect();
        if ids.iter().any(|id| self.wins.get(id).is_some_and(|w| w.grabbed)) {
            tracing::warn!("wayland: a press reached the app while a grabbed popup was open: the compositor refused the grab");
        }
        for id in ids {
            self.events.push_back(Event::PopupDismissed { window: id });
        }
    }
}

impl CompositorHandler for WlState {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, new_factor: i32) {
        let Some(id) = self.id_of(surface) else { return };
        if let Some(w) = self.wins.get_mut(&id) {
            if w.int_scale != new_factor {
                w.int_scale = new_factor;
                if w.frac_scale.is_none() {
                    self.configured(id);
                }
            }
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        // The compositor is ready for the next frame: a redraw requested meanwhile is done now.
        let Some(id) = self.id_of(surface) else { return };
        let redraw = match self.wins.get_mut(&id) {
            Some(w) => {
                w.frame_pending = false;
                std::mem::take(&mut w.pending_redraw)
            }
            None => false,
        };
        if redraw {
            self.push(Event::Redraw { window: id });
        }
    }
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for WlState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for WlState {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        if let Some(id) = self.id_of(window.wl_surface()) {
            self.push(Event::CloseRequested { window: id });
        }
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window, configure: WindowConfigure, _serial: u32) {
        let Some(id) = self.id_of(window.wl_surface()) else { return };
        let maximized = configure.is_maximized();
        let mut max_changed = false;
        if let Some(w) = self.wins.get_mut(&id) {
            if let (Some(nw), Some(nh)) = configure.new_size {
                w.logical = (nw.get(), nh.get());
            }
            w.configured = true;
            w.fullscreen = configure.is_fullscreen();
            if w.maximized != maximized {
                w.maximized = maximized;
                max_changed = true;
            }
        }
        if max_changed {
            self.push(Event::Maximized { window: id, maximized });
        }
        self.configured(id);
    }
}

impl PopupHandler for WlState {
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, popup: &Popup, config: PopupConfigure) {
        let Some(id) = self.id_of(popup.wl_surface()) else { return };
        if let Some(w) = self.wins.get_mut(&id) {
            w.logical = (config.width.max(1) as u32, config.height.max(1) as u32);
            w.configured = true;
        }
        self.push(Event::PopupPlaced { window: id, x: config.position.0 as f32, y: config.position.1 as f32 });
        self.configured(id);
    }

    fn done(&mut self, _: &Connection, _: &QueueHandle<Self>, popup: &Popup) {
        if let Some(id) = self.id_of(popup.wl_surface()) {
            self.push(Event::PopupDismissed { window: id });
        }
    }
}

impl SeatHandler for WlState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.seat.is_none() {
            if let Some(mgr) = &self.ti_mgr {
                self.text_input = Some(mgr.get_text_input(&seat, qh, ()));
            }
            self.seat = Some(seat);
        }
    }

    fn new_capability(&mut self, conn: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, capability: Capability) {
        // Seats present at startup are bound by `SeatState::new` without a `new_seat` call: the
        // first capability is where they are seen (move/resize/menus/grabs need the seat).
        if self.seat.is_none() {
            self.new_seat(conn, qh, seat.clone());
        }
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = self.seat_state.get_keyboard(qh, &seat, None).ok();
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            let surface = self.compositor.create_surface(qh);
            self.pointer = self.seat_state.get_pointer_with_theme(qh, &seat, self.shm.wl_shm(), surface, ThemeSpec::default()).ok();
        }
    }

    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Keyboard {
            if let Some(k) = self.keyboard.take() {
                k.release();
            }
        }
        if capability == Capability::Pointer {
            self.pointer = None;
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

fn cursor_icon(c: Cursor) -> CursorIcon {
    match c {
        Cursor::Arrow => CursorIcon::Default,
        Cursor::IBeam => CursorIcon::Text,
        Cursor::Hand => CursorIcon::Pointer,
        Cursor::SizeNS => CursorIcon::NsResize,
        Cursor::SizeWE => CursorIcon::EwResize,
        Cursor::SizeNWSE => CursorIcon::NwseResize,
        Cursor::SizeNESW => CursorIcon::NeswResize,
        Cursor::Move => CursorIcon::Move,
        Cursor::Wait => CursorIcon::Wait,
        Cursor::NotAllowed => CursorIcon::NotAllowed,
        Cursor::Crosshair => CursorIcon::Crosshair,
    }
}

impl PointerHandler for WlState {
    fn pointer_frame(&mut self, conn: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for ev in events {
            let Some(id) = self.id_of(&ev.surface) else { continue };
            let (x, y) = (ev.position.0 as f32, ev.position.1 as f32);
            match ev.kind {
                PointerEventKind::Enter { .. } => {
                    self.pointer_focus = Some(id);
                    self.pointer_pos = ev.position;
                    let c = self.wins.get(&id).map(|w| w.cursor).unwrap_or_default();
                    if let Some(p) = &self.pointer {
                        let _ = p.set_cursor(conn, cursor_icon(c));
                    }
                    self.push(Event::PointerMove { window: id, x, y });
                }
                PointerEventKind::Leave { .. } => {
                    if self.pointer_focus == Some(id) {
                        self.pointer_focus = None;
                    }
                    self.push(Event::PointerLeave { window: id });
                }
                PointerEventKind::Motion { .. } => {
                    self.pointer_pos = ev.position;
                    self.push(Event::PointerMove { window: id, x, y });
                }
                PointerEventKind::Press { button, serial, .. } | PointerEventKind::Release { button, serial, .. } => {
                    let pressed = matches!(ev.kind, PointerEventKind::Press { .. });
                    let button = match button {
                        BTN_LEFT => MouseButton::Left,
                        BTN_RIGHT => MouseButton::Right,
                        BTN_MIDDLE => MouseButton::Middle,
                        _ => continue,
                    };
                    if pressed {
                        self.last_press = Some((serial, Instant::now()));
                        self.dismiss_ungrabbed(id);
                    }
                    self.push(Event::PointerButton { window: id, x, y, button, pressed, clicks: 1 });
                }
                PointerEventKind::Axis { horizontal, vertical, .. } => {
                    // Wayland's axis value is positive for scroll down / scroll right, which is the
                    // web sign (`Event::Wheel`: `dy > 0` = down, `dx > 0` = right): kept as is.
                    let notch = |a: &smithay_client_toolkit::seat::pointer::AxisScroll| {
                        if a.discrete != 0 {
                            a.discrete as f32 * 100.0
                        } else {
                            a.absolute as f32
                        }
                    };
                    self.push(Event::Wheel { window: id, dx: notch(&horizontal), dy: notch(&vertical) });
                }
            }
        }
    }
}

impl KeyboardHandler for WlState {
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, surface: &wl_surface::WlSurface, _: u32, _: &[u32], _: &[Keysym]) {
        if let Some(id) = self.id_of(surface) {
            self.kb_focus = Some(id);
            self.push(Event::Focus { window: id, focused: true });
        }
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, surface: &wl_surface::WlSurface, _: u32) {
        if let Some(id) = self.id_of(surface) {
            if self.kb_focus == Some(id) {
                self.kb_focus = None;
            }
            self.push(Event::Focus { window: id, focused: false });
        }
    }

    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, serial: u32, event: KeyEvent) {
        let Some(id) = self.kb_focus else { return };
        self.last_press = Some((serial, Instant::now()));
        // The compositor sends `raw_code` as the evdev code; the layout letter/digit or the key's
        // position gives the Windows virtual key (sctk does not expose the key's other levels).
        let vk = vk_for_key(event.keysym.raw(), 0, 0, event.raw_code);
        if vk != 0 {
            self.push(Event::Key { window: id, vk, pressed: true, repeat: false, mods: self.mods });
        }
        // text-input-v3 commits typed text while the IME is active; the plain path (no IME, dead
        // keys and compose through xkbcommon in sctk) delivers it here.
        if self.ti_enabled {
            return;
        }
        if let Some(t) = event.utf8.filter(|t| !t.is_empty() && !t.chars().all(char::is_control)) {
            if !self.mods.ctrl || self.mods.alt {
                self.push(Event::Text { window: id, text: t });
            }
        }
    }

    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, event: KeyEvent) {
        let Some(id) = self.kb_focus else { return };
        let vk = vk_for_key(event.keysym.raw(), 0, 0, event.raw_code);
        if vk != 0 {
            self.push(Event::Key { window: id, vk, pressed: false, repeat: false, mods: self.mods });
        }
    }

    fn update_modifiers(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, m: KbModifiers, _layout: u32) {
        self.mods = Modifiers { shift: m.shift, ctrl: m.ctrl, alt: m.alt, meta: m.logo };
    }
}

impl ShmHandler for WlState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ActivationHandler for WlState {
    type RequestData = RequestData;
    fn new_token(&mut self, token: String, data: &Self::RequestData) {
        // The token the compositor issued for our request: raise the window it was asked for.
        if let (Some(activation), Some(surface)) = (&self.activation, &data.surface) {
            activation.activate::<WlState>(surface, token);
        }
    }
}

impl ProvidesRegistryState for WlState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(WlState);
delegate_output!(WlState);
delegate_shm!(WlState);
delegate_seat!(WlState);
delegate_keyboard!(WlState);
delegate_pointer!(WlState);
delegate_xdg_shell!(WlState);
delegate_xdg_window!(WlState);
delegate_xdg_popup!(WlState);
delegate_registry!(WlState);
delegate_activation!(WlState);
delegate_noop!(WlState: WpFractionalScaleManagerV1);
delegate_noop!(WlState: WpViewporter);
delegate_noop!(WlState: WpViewport);
delegate_noop!(WlState: XdgWmDialogV1);
delegate_noop!(WlState: ignore XdgDialogV1);
delegate_noop!(WlState: ZwpTextInputManagerV3);

impl Dispatch<WpFractionalScaleV1, WindowId> for WlState {
    fn event(state: &mut Self, _: &WpFractionalScaleV1, event: wp_fractional_scale_v1::Event, id: &WindowId, _: &Connection, _: &QueueHandle<Self>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            let s = scale as f64 / 120.0;
            if let Some(w) = state.wins.get_mut(id) {
                if w.frac_scale != Some(s) {
                    w.frac_scale = Some(s);
                    state.configured(*id);
                }
            }
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for WlState {
    fn event(state: &mut Self, _: &ZwpTextInputV3, event: zwp_text_input_v3::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            zwp_text_input_v3::Event::Enter { surface } => {
                state.ti_focus = state.id_of(&surface);
                state.ti_enabled = false;
                state.update_text_input();
            }
            zwp_text_input_v3::Event::Leave { .. } => {
                if let (Some(ti), true) = (&state.text_input, state.ti_enabled) {
                    ti.disable();
                    ti.commit();
                }
                state.ti_enabled = false;
                state.ti_focus = None;
            }
            zwp_text_input_v3::Event::PreeditString { text, cursor_begin, .. } => {
                state.pending_preedit = Some((text.unwrap_or_default(), cursor_begin));
            }
            zwp_text_input_v3::Event::CommitString { text } => {
                state.pending_commit = text;
            }
            zwp_text_input_v3::Event::Done { .. } => {
                let Some(id) = state.ti_focus else { return };
                if let Some(t) = state.pending_commit.take() {
                    state.push(Event::Preedit { window: id, text: String::new(), cursor: None });
                    state.push(Event::Text { window: id, text: t });
                }
                let (text, cursor) = state.pending_preedit.take().unwrap_or_default();
                let cursor = (cursor >= 0).then_some(cursor as usize);
                state.push(Event::Preedit { window: id, text, cursor });
            }
            _ => {}
        }
    }
}

impl Backend for WaylandBackend {
    fn name(&self) -> &'static str {
        "wayland"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { native_hit_test: false, native_popup_grab: true, popup_positioning: true, owned_windows: true, os_modal: false, native_caption_buttons: false, transparent_windows: true }
    }

    fn create_window(&self, id: WindowId, spec: &WindowSpec) -> Result<(), String> {
        let mut st = self.state.borrow_mut();
        let surface = st.compositor.create_surface(&self.qh);
        let window = st.xdg_shell.create_window(surface.clone(), WindowDecorations::RequestClient, &self.qh);
        window.set_title(spec.title.clone());
        window.set_app_id("com.kubuno.s2demo");
        let min = (spec.min_width as u32, spec.min_height as u32);
        let min = if spec.resizable { min } else { (spec.width as u32, spec.height as u32) };
        window.set_min_size(Some(min));
        if !spec.resizable {
            window.set_max_size(Some((spec.width as u32, spec.height as u32)));
        }
        let mut dialog = None;
        if let Some(owner) = spec.owner {
            if let Some(Kind::Top(ow)) = st.wins.get(&owner).map(|w| &w.kind) {
                window.set_parent(Some(ow));
            }
            if spec.modal {
                if let Some(mgr) = &st.dialog_mgr {
                    let d = mgr.get_xdg_dialog(window.xdg_toplevel(), &self.qh, ());
                    d.set_modal();
                    dialog = Some(d);
                }
            }
        }
        let (viewport, frac) = self.scale_helpers(&st, &surface, id);
        window.commit();
        st.by_surface.insert(surface.id(), id);
        st.wins.insert(
            id,
            WlWin {
                kind: Kind::Top(window),
                logical: (spec.width as u32, spec.height as u32),
                int_scale: 1,
                frac_scale: None,
                configured: false,
                maximized: false,
                buffers: Vec::new(),
                front: None,
                viewport,
                _frac: frac,
                _dialog: dialog,
                ime_area: None,
                cursor: Cursor::Arrow,
                grabbed: false,
                want_visible: spec.visible,
                frame_pending: false,
                pending_redraw: false,
                min_size: min,
                resizable: spec.resizable,
                fullscreen: false,
                second_buffer_frames: 0,
            },
        );
        drop(st);
        self.flush();
        Ok(())
    }

    fn create_popup(&self, id: WindowId, spec: &PopupSpec) -> Result<(), String> {
        let mut st = self.state.borrow_mut();
        let positioner = XdgPositioner::new(&st.xdg_shell).map_err(|e| e.to_string())?;
        positioner.set_size(spec.width.round().max(1.0) as i32, spec.height.round().max(1.0) as i32);
        let a = spec.anchor;
        positioner.set_anchor_rect(a.x.round() as i32, a.y.round() as i32, a.w.round().max(1.0) as i32, a.h.round().max(1.0) as i32);
        let (anchor, gravity, adjust) = match spec.placement {
            Placement::Below => (xdg_positioner::Anchor::BottomLeft, xdg_positioner::Gravity::BottomRight, xdg_positioner::ConstraintAdjustment::FlipY | xdg_positioner::ConstraintAdjustment::SlideX | xdg_positioner::ConstraintAdjustment::SlideY),
            Placement::Above => (xdg_positioner::Anchor::TopLeft, xdg_positioner::Gravity::TopRight, xdg_positioner::ConstraintAdjustment::FlipY | xdg_positioner::ConstraintAdjustment::SlideX | xdg_positioner::ConstraintAdjustment::SlideY),
            Placement::Right => (xdg_positioner::Anchor::TopRight, xdg_positioner::Gravity::BottomRight, xdg_positioner::ConstraintAdjustment::FlipX | xdg_positioner::ConstraintAdjustment::SlideY | xdg_positioner::ConstraintAdjustment::SlideX),
            // Exactly where the caller put it: a one-pixel anchor at the popup's top-left corner, slid
            // back on screen by the compositor if the caller's guess of the work area was wrong.
            Placement::At => {
                positioner.set_anchor_rect(a.x.round() as i32, a.y.round() as i32, 1, 1);
                (xdg_positioner::Anchor::TopLeft, xdg_positioner::Gravity::BottomRight, xdg_positioner::ConstraintAdjustment::SlideX | xdg_positioner::ConstraintAdjustment::SlideY)
            }
        };
        positioner.set_anchor(anchor);
        positioner.set_gravity(gravity);
        positioner.set_constraint_adjustment(adjust);
        let parent_xdg = match st.wins.get(&spec.parent).map(|w| &w.kind) {
            Some(Kind::Top(w)) => w.xdg_surface().clone(),
            Some(Kind::Popup(p)) => p.xdg_surface().clone(),
            None => return Err("no parent window".into()),
        };
        let surface = Surface::new(&st.compositor, &self.qh).map_err(|e| e.to_string())?;
        let wl = surface.wl_surface().clone();
        let popup = Popup::from_surface(Some(&parent_xdg), &positioner, &self.qh, surface, &st.xdg_shell).map_err(|e| e.to_string())?;
        // A menu (`grab: true`) takes the pointer with the serial of the click that opened it; a
        // tooltip (`grab: false`) never grabs and lets the pointer through (an empty input region).
        let fresh = st.last_press.filter(|(_, t)| t.elapsed() < Duration::from_millis(1000)).map(|(s, _)| s);
        let grabbed = match (spec.grab, fresh, &st.seat) {
            (true, Some(serial), Some(seat)) => {
                popup.xdg_popup().grab(seat, serial);
                true
            }
            _ => false,
        };
        if !spec.grab {
            if let Ok(region) = Region::new(&st.compositor) {
                // Empty region: input goes through the tooltip to what is underneath.
                popup.wl_surface().set_input_region(Some(region.wl_region()));
            }
        }
        let (viewport, frac) = self.scale_helpers(&st, &wl, id);
        let int_scale = st.wins.get(&spec.parent).map(|w| w.int_scale).unwrap_or(1);
        let frac_scale = st.wins.get(&spec.parent).and_then(|w| w.frac_scale);
        popup.wl_surface().commit();
        st.by_surface.insert(wl.id(), id);
        st.wins.insert(
            id,
            WlWin {
                kind: Kind::Popup(popup),
                logical: (spec.width as u32, spec.height as u32),
                int_scale,
                frac_scale,
                configured: false,
                maximized: false,
                buffers: Vec::new(),
                front: None,
                viewport,
                _frac: frac,
                _dialog: None,
                ime_area: None,
                cursor: Cursor::Arrow,
                grabbed,
                want_visible: true,
                frame_pending: false,
                pending_redraw: false,
                min_size: (0, 0),
                resizable: false,
                fullscreen: false,
                second_buffer_frames: 0,
            },
        );
        let token = self.next_popup_token.get();
        self.next_popup_token.set(token + 1);
        drop(st);
        self.flush();
        tracing::info!("wayland: popup {id:?} grabbed={grabbed}");
        Ok(())
    }

    fn destroy(&self, id: WindowId) {
        let mut st = self.state.borrow_mut();
        if let Some(w) = st.wins.remove(&id) {
            let sid = w.surface().id();
            st.by_surface.remove(&sid);
            if st.kb_focus == Some(id) {
                st.kb_focus = None;
            }
            if st.pointer_focus == Some(id) {
                st.pointer_focus = None;
            }
            if st.ti_focus == Some(id) {
                st.ti_focus = None;
            }
            drop(w);
        }
        drop(st);
        self.flush();
    }

    fn present(&self, id: WindowId, width: u32, height: u32, rgba: &[u8]) {
        if rgba.len() < (width * height * 4) as usize {
            return;
        }
        self.draw(id, width, height, &mut |fb| {
            // `present` hands RGBA; the Wayland buffer is argb8888 (BGRA bytes little-endian).
            for (row, src) in fb.data.chunks_mut(fb.stride).zip(rgba.chunks(width as usize * 4)) {
                for (d, s) in row.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                    *d = [s[2], s[1], s[0], s[3]];
                }
            }
            vec![PixelRect::new(0, 0, width as i32, height as i32)]
        });
    }

    fn draw(&self, id: WindowId, width: u32, height: u32, paint: &mut dyn FnMut(FrameBuffer<'_>) -> Vec<PixelRect>) {
        let qh = self.qh.clone();
        let (frames, second_buffers) = (&self.frames, &self.second_buffers);
        self.with_win(id, |st, w| {
            if !w.configured || !w.want_visible {
                return;
            }
            // Pacing: one buffer is attached per frame callback. A redraw asked while the previous
            // frame has not been shown yet is coalesced and done when the frame callback fires.
            if w.frame_pending {
                w.pending_redraw = true;
                return;
            }
            let (width, height) = (width.max(1), height.max(1));
            let stride = width as i32 * 4;
            let pool = match &mut st.pool {
                Some(p) => p,
                None => match SlotPool::new(stride as usize * height as usize * 2, &st.shm) {
                    Ok(p) => st.pool.insert(p),
                    Err(e) => {
                        tracing::error!("wayland: shm pool: {e}");
                        return;
                    }
                },
            };
            // Buffers of the wrong size are dropped (freed back to the pool once released); a new
            // size means a fresh frame. The buffers are never destroyed while the compositor may
            // still read them: dropping an in-use `Buffer` only marks it, the pool frees it on the
            // release event.
            if w.buffers.iter().any(|b| b.height() != height as i32 || b.stride() != stride) {
                w.buffers.clear();
                w.front = None;
            }
            // One buffer per window in the common case: reuse the front buffer when the compositor
            // has released it (its memory still holds the previous frame, so only the damage is
            // redrawn). Only when it is still held use a second buffer, and then the whole frame is
            // redrawn (`fresh`), since that buffer does not hold the previous frame.
            let free: Vec<bool> = w.buffers.iter().map(|b| b.canvas(pool).is_some()).collect();
            let front_free = w.front.filter(|&i| free.get(i).copied().unwrap_or(false));
            let (index, fresh) = match front_free {
                Some(i) => (i, false),
                None => match (0..w.buffers.len()).find(|&i| free[i]) {
                    Some(i) => {
                        w.second_buffer_frames += 1;
                        second_buffers.set(second_buffers.get() + 1);
                        (i, true)
                    }
                    None if w.buffers.len() < 2 => match pool.create_buffer(width as i32, height as i32, stride, wl_shm::Format::Argb8888) {
                        Ok((buffer, _)) => {
                            w.buffers.push(buffer);
                            if w.front.is_some() {
                                w.second_buffer_frames += 1;
                                second_buffers.set(second_buffers.get() + 1);
                            }
                            (w.buffers.len() - 1, true)
                        }
                        Err(e) => {
                            tracing::error!("wayland: create_buffer: {e}");
                            return;
                        }
                    },
                    // Both buffers are still held: wait for one to be released (the frame callback
                    // or the next request_redraw retries).
                    None => {
                        w.pending_redraw = true;
                        return;
                    }
                },
            };
            let Some(canvas) = w.buffers[index].canvas(pool) else { return };
            let dirty = paint(FrameBuffer { data: canvas, width, height, stride: stride as usize, bgra: true, fresh });
            let surface = w.surface().clone();
            if w.buffers[index].attach_to(&surface).is_err() {
                return;
            }
            match &w.viewport {
                Some(vp) => {
                    surface.set_buffer_scale(1);
                    vp.set_destination(w.logical.0 as i32, w.logical.1 as i32);
                }
                None => surface.set_buffer_scale(w.int_scale),
            }
            if fresh {
                surface.damage_buffer(0, 0, width as i32, height as i32);
            } else {
                for r in &dirty {
                    let r = r.clamped(width, height);
                    if !r.is_empty() {
                        surface.damage_buffer(r.x0, r.y0, r.x1 - r.x0, r.y1 - r.y0);
                    }
                }
            }
            // Pace the next frame: do not attach again before this one is shown.
            surface.frame(&qh, surface.clone());
            surface.commit();
            w.front = Some(index);
            w.frame_pending = true;
            w.pending_redraw = false;
            frames.set(frames.get() + 1);
        });
        self.flush();
    }

    fn set_title(&self, id: WindowId, title: &str) {
        self.with_win(id, |_, w| {
            if let Kind::Top(win) = &w.kind {
                win.set_title(title.to_string());
            }
        });
        self.flush();
    }

    fn set_visible(&self, id: WindowId, visible: bool) {
        let show = self.with_win(id, |_, w| {
            if w.want_visible == visible {
                return false;
            }
            w.want_visible = visible;
            if !visible {
                // Attaching a null buffer unmaps the surface; the next show redraws it.
                let surface = w.surface().clone();
                surface.attach(None, 0, 0);
                surface.commit();
                w.front = None;
                w.frame_pending = false;
                w.pending_redraw = false;
            }
            visible
        });
        if show == Some(true) {
            // Draw and map it with its first frame.
            self.state.borrow_mut().push(Event::Redraw { window: id });
        }
        self.flush();
    }

    fn activate(&self, id: WindowId) {
        let st = self.state.borrow();
        let Some(w) = st.wins.get(&id) else { return };
        let surface = w.surface().clone();
        match (&st.activation, &st.seat, st.last_press) {
            (Some(activation), Some(seat), Some((serial, _))) => {
                let data = RequestData { app_id: Some("com.kubuno.s2demo".into()), seat_and_serial: Some((seat.clone(), serial)), surface: Some(surface) };
                activation.request_token::<WlState>(&self.qh, data);
            }
            // No activation protocol or no recent input: the compositor decides (a documented
            // no-op; it may flag the window for attention instead).
            _ => tracing::debug!("wayland: activate {id:?} is a no-op (no xdg-activation token)"),
        }
        drop(st);
        self.flush();
    }

    fn set_size(&self, id: WindowId, width: f32, height: f32) {
        let redraw = self.with_win(id, |_, w| {
            let logical = (width.round().max(1.0) as u32, height.round().max(1.0) as u32);
            if w.logical == logical {
                return false;
            }
            w.logical = logical;
            if let Kind::Top(win) = &w.kind {
                if !w.resizable {
                    win.set_min_size(Some(logical));
                    win.set_max_size(Some(logical));
                }
            }
            w.configured
        });
        if redraw == Some(true) {
            self.state.borrow_mut().push(Event::Redraw { window: id });
        }
        self.flush();
    }

    fn set_min_size(&self, id: WindowId, width: f32, height: f32) {
        self.with_win(id, |_, w| {
            w.min_size = (width.round().max(0.0) as u32, height.round().max(0.0) as u32);
            if let Kind::Top(win) = &w.kind {
                if w.resizable {
                    win.set_min_size(Some(w.min_size));
                }
            }
        });
        self.flush();
    }

    fn set_fullscreen(&self, id: WindowId, on: bool) {
        self.with_win(id, |_, w| {
            if let Kind::Top(win) = &w.kind {
                if on {
                    win.set_fullscreen(None);
                } else {
                    win.unset_fullscreen();
                }
            }
        });
        self.flush();
    }

    fn screen_geometry(&self, id: WindowId) -> Option<ScreenGeometry> {
        let st = self.state.borrow();
        st.wins.get(&id)?;
        // Wayland tells no global position; the work area is the output's logical size.
        let (mut w, mut h) = (1920.0, 1080.0);
        if let Some(info) = st.output_state.outputs().next().and_then(|o| st.output_state.info(&o)) {
            if let Some((lw, lh)) = info.logical_size {
                (w, h) = (lw as f32, lh as f32);
            } else if let Some(mode) = info.modes.iter().find(|m| m.current) {
                let s = info.scale_factor.max(1) as f32;
                (w, h) = (mode.dimensions.0 as f32 / s, mode.dimensions.1 as f32 / s);
            }
        }
        Some(ScreenGeometry { client_origin: None, work_area: RectD::new(0.0, 0.0, w, h) })
    }

    fn begin_move(&self, id: WindowId) {
        self.with_win(id, |st, w| {
            if let (Kind::Top(win), Some(seat), Some((serial, _))) = (&w.kind, &st.seat, st.last_press) {
                win.move_(seat, serial);
            }
        });
        self.flush();
    }

    fn begin_resize(&self, id: WindowId, edge: Edge) {
        let e = match edge {
            Edge::Top => xdg_toplevel::ResizeEdge::Top,
            Edge::Bottom => xdg_toplevel::ResizeEdge::Bottom,
            Edge::Left => xdg_toplevel::ResizeEdge::Left,
            Edge::Right => xdg_toplevel::ResizeEdge::Right,
            Edge::TopLeft => xdg_toplevel::ResizeEdge::TopLeft,
            Edge::TopRight => xdg_toplevel::ResizeEdge::TopRight,
            Edge::BottomLeft => xdg_toplevel::ResizeEdge::BottomLeft,
            Edge::BottomRight => xdg_toplevel::ResizeEdge::BottomRight,
        };
        self.with_win(id, |st, w| {
            if let (Kind::Top(win), Some(seat), Some((serial, _))) = (&w.kind, &st.seat, st.last_press) {
                win.resize(seat, serial, e);
            }
        });
        self.flush();
    }

    fn set_maximized(&self, id: WindowId, maximized: bool) {
        self.with_win(id, |_, w| {
            if let Kind::Top(win) = &w.kind {
                if maximized {
                    win.set_maximized();
                } else {
                    win.unset_maximized();
                }
            }
        });
        self.flush();
    }

    fn is_maximized(&self, id: WindowId) -> bool {
        self.state.borrow().wins.get(&id).is_some_and(|w| w.maximized)
    }

    fn minimize(&self, id: WindowId) {
        self.with_win(id, |_, w| {
            if let Kind::Top(win) = &w.kind {
                win.set_minimized();
            }
        });
        self.flush();
    }

    fn show_window_menu(&self, id: WindowId, x: f32, y: f32) {
        self.with_win(id, |st, w| {
            if let (Kind::Top(win), Some(seat), Some((serial, _))) = (&w.kind, &st.seat, st.last_press) {
                win.show_window_menu(seat, serial, (x as i32, y as i32));
            }
        });
        self.flush();
    }

    fn set_cursor(&self, id: WindowId, cursor: Cursor) {
        let conn = self.conn.clone();
        self.with_win(id, |st, w| {
            if w.cursor == cursor {
                return;
            }
            w.cursor = cursor;
            if st.pointer_focus == Some(id) {
                if let Some(p) = &st.pointer {
                    let _ = p.set_cursor(&conn, cursor_icon(cursor));
                }
            }
        });
        self.flush();
    }

    fn set_ime_area(&self, id: WindowId, area: Option<RectD>) {
        let mut st = self.state.borrow_mut();
        let changed = match st.wins.get_mut(&id) {
            Some(w) if w.ime_area != area => {
                w.ime_area = area;
                true
            }
            _ => false,
        };
        if changed && st.ti_focus == Some(id) {
            st.update_text_input();
        }
        drop(st);
        self.flush();
    }

    fn wait(&self, deadline: Option<Instant>, out: &mut VecDeque<Event>) {
        loop {
            {
                let mut q = self.queue.borrow_mut();
                let mut st = self.state.borrow_mut();
                if let Err(e) = q.dispatch_pending(&mut *st) {
                    tracing::error!("wayland: dispatch: {e}");
                    let ids: Vec<WindowId> = st.wins.keys().copied().collect();
                    out.extend(ids.into_iter().map(|window| Event::CloseRequested { window }));
                    return;
                }
                out.extend(st.events.drain(..));
            }
            if !out.is_empty() {
                return;
            }
            self.flush();
            let timeout_ms = match deadline {
                Some(d) => {
                    let now = Instant::now();
                    if d <= now {
                        return;
                    }
                    (d - now).as_millis().min(i32::MAX as u128) as i32
                }
                None => -1,
            };
            let guard = {
                let q = self.queue.borrow();
                q.prepare_read()
            };
            let Some(guard) = guard else { continue };
            let mut fds = [
                libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: self.wake_read.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
            if r > 0 && fds[0].revents & libc::POLLIN != 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }
            if r == 0 {
                return;
            }
            if fds[1].revents & libc::POLLIN != 0 {
                let mut buf = [0u8; 64];
                while unsafe { libc::read(self.wake_read.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len()) } > 0 {}
                // Dispatch what came with the wake before returning.
                let mut q = self.queue.borrow_mut();
                let mut st = self.state.borrow_mut();
                let _ = q.dispatch_pending(&mut *st);
                out.extend(st.events.drain(..));
                return;
            }
        }
    }

    fn clipboard_write(&self, items: &[crate::ClipboardItem]) -> bool {
        self.clip_write(items)
    }

    fn clipboard_read(&self, mime: &str) -> Option<Vec<u8>> {
        self.clip_read(mime)
    }

    fn clipboard_formats(&self) -> Vec<String> {
        self.clip_formats()
    }

    fn wake_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        let fd = self.wake_write.clone();
        Arc::new(move || unsafe {
            libc::write(fd.as_raw_fd(), [1u8].as_ptr() as *const _, 1);
        })
    }

    fn double_click_time(&self) -> Duration {
        Duration::from_millis(400)
    }
}

