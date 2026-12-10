//! The platform layer of the portable Kubuno desktop (spike S2, docs/PORTABLE-DESKTOP.md 2.6 and 4.8).
//!
//! Two levels:
//!
//! * [`Backend`]: what each operating system must provide, and nothing more - create/destroy
//!   top-level windows and popups, present a premultiplied RGBA frame, interactive move/resize
//!   requests, maximise/minimise, cursors, the IME area, and a **blocking wait** that turns OS
//!   events into [`Event`]s appended to a queue. Backends never call application code from an OS
//!   callback (with one documented exception: the live pump during an OS-owned modal loop, see
//!   [`Backend::set_live_pump`]).
//! * [`Platform`]: written once on top of any backend - window registry, per-window handlers,
//!   the **re-entrant [`Platform::run_until`]** used by the main loop and by every nested modal
//!   loop (`ShowDialog` returns synchronously), modality (input to windows under a modal dialog is
//!   dropped, their last frame stays on screen), popup dismissal, client-side title-bar hit-testing
//!   (drag band, resize borders, double-click maximise, window menu), click counting, timers,
//!   cross-thread wakers and redraw coalescing.
//!
//! Coordinates are DIP (device-independent pixels) relative to the window's client area, except
//! frame sizes which are physical pixels (with the scale that maps one to the other).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub mod backends;
pub mod clipboard;
pub mod keys;
pub mod url_events;

pub use clipboard::ClipboardItem;

// ---------------------------------------------------------------------------------------------
// Vocabulary
// ---------------------------------------------------------------------------------------------

/// A window (top-level or popup), allocated by [`Platform`]; backends key their state by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId(pub u64);

/// A rectangle in DIP.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct RectD {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectD {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }
    pub fn offset(&self, dx: f32, dy: f32) -> Self {
        Self::new(self.x + dx, self.y + dy, self.w, self.h)
    }
}

/// A top-level window to create.
#[derive(Clone, Debug)]
pub struct WindowSpec {
    pub title: String,
    /// Client size in DIP.
    pub width: f32,
    pub height: f32,
    pub min_width: f32,
    pub min_height: f32,
    pub resizable: bool,
    /// The window this one belongs to (stays above it, minimised with it, centred on it).
    pub owner: Option<WindowId>,
    /// Modal for its owner chain: input to the other windows is dropped until it closes.
    pub modal: bool,
    /// Shown at once (`false`: created hidden, shown later with [`Platform::set_visible`]).
    pub visible: bool,
}

impl WindowSpec {
    pub fn new(title: impl Into<String>, width: f32, height: f32) -> Self {
        Self { title: title.into(), width, height, min_width: 200.0, min_height: 120.0, resizable: true, owner: None, modal: false, visible: true }
    }
}

/// Which side of the anchor a popup opens on; it flips to the opposite side and slides along the
/// other axis when the preferred side does not fit the work area (xdg_positioner semantics).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Below,
    Above,
    Right,
    /// Exactly at the anchor's top-left corner: the caller already placed the popup against the
    /// work area ([`Platform::screen_geometry`]). Where the window system knows better (Wayland,
    /// which tells no global position), it may still slide it to stay on screen.
    At,
}

/// A popup (menu, tooltip, combo list): a separate surface placed against `anchor`, free to
/// overflow its parent window.
#[derive(Clone, Debug)]
pub struct PopupSpec {
    pub parent: WindowId,
    /// The anchor rectangle in the parent's client DIP (the button that opened the menu).
    pub anchor: RectD,
    pub width: f32,
    pub height: f32,
    pub placement: Placement,
    /// A menu (`true`): takes the pointer, and a press outside it dismisses it
    /// ([`Event::PopupDismissed`]). A tooltip (`false`): the pointer goes through it to what is
    /// underneath, and it never dismisses on its own.
    pub grab: bool,
}

/// A rectangle of physical pixels: `x0 <= x < x1`, `y0 <= y < y1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct PixelRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl PixelRect {
    pub const fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub fn is_empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    /// Cut to `0..width` x `0..height`.
    pub fn clamped(&self, width: u32, height: u32) -> Self {
        Self::new(self.x0.max(0), self.y0.max(0), self.x1.min(width as i32), self.y1.min(height as i32))
    }

    /// The smallest rectangle holding both.
    pub fn union(&self, other: &PixelRect) -> Self {
        Self::new(self.x0.min(other.x0), self.y0.min(other.y0), self.x1.max(other.x1), self.y1.max(other.y1))
    }
}

/// The pixels of a window as its backend lends them for one frame: premultiplied alpha, top-down
/// rows of `stride` bytes. The paint callback of [`Backend::draw`] writes into it and returns the
/// rectangles it changed, which the backend then shows.
pub struct FrameBuffer<'a> {
    pub data: &'a mut [u8],
    pub width: u32,
    pub height: u32,
    /// Bytes per row (at least `width * 4`).
    pub stride: usize,
    /// The bytes of a pixel are B, G, R, A (`true`: Win32, X11, Wayland `argb8888`, macOS BGRA
    /// surfaces) or R, G, B, A (`false`).
    pub bgra: bool,
    /// The buffer does not hold the window's previous frame (the first frame, a new size, a buffer
    /// the window system handed back with other content): every pixel must be drawn.
    pub fresh: bool,
}

/// Where a window is on screen, when the window system tells (Wayland tells no global position).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct ScreenGeometry {
    /// The client area's top-left corner in screen DIP; `None` where unknown (Wayland).
    pub client_origin: Option<(f32, f32)>,
    /// The work area (screen less panels and docks) of the monitor the window is on, in screen DIP;
    /// on Wayland the output's logical size at the origin.
    pub work_area: RectD,
}

/// A border or corner of a window, for interactive resizing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Cursor {
    #[default]
    Arrow,
    IBeam,
    Hand,
    SizeNS,
    SizeWE,
    SizeNWSE,
    SizeNESW,
    Move,
    Wait,
    NotAllowed,
    Crosshair,
}

impl Edge {
    pub fn cursor(self) -> Cursor {
        match self {
            Edge::Top | Edge::Bottom => Cursor::SizeNS,
            Edge::Left | Edge::Right => Cursor::SizeWE,
            Edge::TopLeft | Edge::BottomRight => Cursor::SizeNWSE,
            Edge::TopRight | Edge::BottomLeft => Cursor::SizeNESW,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    /// Super / Windows / Command.
    pub meta: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// The client-side title bar a page declares (`Chrome::Custom`): the drag band, the holes in it
/// (caption buttons, tabs, search box) and the resize border.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Chrome {
    /// Height of the drag band at the top of the client area, in DIP.
    pub caption_height: f32,
    /// Parts of the band that are controls, not drag area.
    pub holes: Vec<RectD>,
    /// Width of the resize border inside the client area, in DIP (0: none).
    pub border: f32,
}

/// What the backend reports. Positions are DIP in the window's client area.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The window has a (new) size in physical pixels and/or a new scale. Always the first event
    /// of a window.
    Configured { window: WindowId, width: u32, height: u32, scale: f32 },
    /// Paint now (exposed, or requested through [`Platform::request_redraw`]).
    Redraw { window: WindowId },
    CloseRequested { window: WindowId },
    /// Final position of a popup, relative to its parent's client area (DIP), as the window
    /// system placed it (after flipping/sliding).
    PopupPlaced { window: WindowId, x: f32, y: f32 },
    /// The popup lost its grab (click outside, Escape on some systems, focus to another app).
    PopupDismissed { window: WindowId },
    PointerMove { window: WindowId, x: f32, y: f32 },
    PointerLeave { window: WindowId },
    /// `clicks` is counted by [`Platform`] (1, 2, 3) with the system double-click time.
    PointerButton { window: WindowId, x: f32, y: f32, button: MouseButton, pressed: bool, clicks: u8 },
    /// Wheel travel in DIP (100 DIP = one notch, the host's `WHEEL_NOTCH_DIP`), web sign convention
    /// (`WheelEvent.deltaX`/`deltaY`): `dy > 0` scrolls DOWN (the wheel rolled toward the user, the
    /// content moves up), `dx > 0` scrolls RIGHT. Every backend reports this sign, whatever the
    /// window system's own convention.
    Wheel { window: WindowId, dx: f32, dy: f32 },
    /// A key, as a Windows virtual-key code (`keys::vk`).
    Key { window: WindowId, vk: u16, pressed: bool, repeat: bool, mods: Modifiers },
    /// Committed text (typed characters, dead keys and compose sequences resolved, IME commits).
    Text { window: WindowId, text: String },
    /// The IME's composition string (pre-edit), with the caret as a byte offset; empty = ended.
    Preedit { window: WindowId, text: String, cursor: Option<usize> },
    Focus { window: WindowId, focused: bool },
    Maximized { window: WindowId, maximized: bool },
    Timer { window: WindowId, token: u64 },
    Woken { window: WindowId, token: u64 },
}

impl Event {
    pub fn window(&self) -> WindowId {
        match self {
            Event::Configured { window, .. }
            | Event::Redraw { window }
            | Event::CloseRequested { window }
            | Event::PopupPlaced { window, .. }
            | Event::PopupDismissed { window }
            | Event::PointerMove { window, .. }
            | Event::PointerLeave { window }
            | Event::PointerButton { window, .. }
            | Event::Wheel { window, .. }
            | Event::Key { window, .. }
            | Event::Text { window, .. }
            | Event::Preedit { window, .. }
            | Event::Focus { window, .. }
            | Event::Maximized { window, .. }
            | Event::Timer { window, .. }
            | Event::Woken { window, .. } => *window,
        }
    }

    /// User input, dropped for windows blocked by a modal dialog.
    pub fn is_input(&self) -> bool {
        matches!(
            self,
            Event::PointerMove { .. }
                | Event::PointerButton { .. }
                | Event::Wheel { .. }
                | Event::Key { .. }
                | Event::Text { .. }
                | Event::Preedit { .. }
                | Event::CloseRequested { .. }
        )
    }
}

/// What a backend really does, for the S2 report and for the host's fallbacks.
#[derive(Clone, Copy, Debug, Default)]
pub struct Capabilities {
    /// The backend answers the OS hit-test itself from [`Chrome`] (Win32 `WM_NCHITTEST`):
    /// [`Platform`] then does not translate presses into move/resize requests.
    pub native_hit_test: bool,
    /// The window system grabs input for popups and reports their dismissal itself
    /// (Wayland `xdg_popup.grab` / `popup_done`).
    pub native_popup_grab: bool,
    /// Popups can be placed against an anchor even without global coordinates (xdg_positioner),
    /// or with global coordinates; false when the backend cannot place them at all.
    pub popup_positioning: bool,
    /// Owned windows really belong to their owner in the window system.
    pub owned_windows: bool,
    /// The owner window is disabled by the window system while a modal is up.
    pub os_modal: bool,
    /// The window system draws and handles its own caption buttons at a fixed place, which the host
    /// must leave free and must not duplicate (macOS: the native traffic lights at the top left,
    /// decision D3's 2026-10-19 exception). The host then draws its title bar WITHOUT its own
    /// minimise/maximise/close buttons. `false` on Windows and Linux, where the host draws them.
    pub native_caption_buttons: bool,
    /// Per-pixel alpha in a window's frame buffer is shown through (rounded corners and client-side
    /// shadows work). `false` on X11 without a compositing manager: the alpha byte is ignored and
    /// the page should draw square, opaque windows.
    pub transparent_windows: bool,
}

/// The hook a backend calls with its pending events while the OS runs a modal loop of its own
/// (see [`Backend::set_live_pump`]).
pub type LivePump = Rc<dyn Fn(&mut VecDeque<Event>)>;

/// One operating system (or winit). Every method takes `&self`: a backend may be re-entered from
/// a nested modal loop or from its live pump; it keeps its state in `Cell`/`RefCell` and never
/// holds a borrow across an OS dispatch.
pub trait Backend {
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;

    fn create_window(&self, id: WindowId, spec: &WindowSpec) -> Result<(), String>;
    fn create_popup(&self, id: WindowId, spec: &PopupSpec) -> Result<(), String>;
    fn destroy(&self, id: WindowId);

    /// Shows a premultiplied RGBA8 frame of `width` x `height` physical pixels.
    fn present(&self, id: WindowId, width: u32, height: u32, rgba: &[u8]);

    /// Lends the window's frame buffer at `width` x `height` physical pixels to `paint`, which
    /// draws into it and returns the rectangles it changed; the backend then shows those. ONE
    /// buffer per window where the window system allows it (a DIB section, a MIT-SHM segment, an
    /// IOSurface): what was not repainted keeps the previous frame, unless the buffer says it is
    /// `fresh`. `paint` must not call back into the platform (it only rasterises).
    ///
    /// The provided version serves a backend that can only present whole RGBA frames: a buffer
    /// of the frame's size is allocated, painted in full and presented.
    fn draw(&self, id: WindowId, width: u32, height: u32, paint: &mut dyn FnMut(FrameBuffer<'_>) -> Vec<PixelRect>) {
        let mut rgba = vec![0u8; width as usize * height as usize * 4];
        let _ = paint(FrameBuffer { data: &mut rgba, width, height, stride: width as usize * 4, bgra: false, fresh: true });
        self.present(id, width, height, &rgba);
    }

    /// Shows or hides a top-level window (a window created with `visible: false` appears).
    fn set_visible(&self, _id: WindowId, _visible: bool) {
        tracing::debug!("{}: set_visible is not supported", self.name());
    }

    /// Brings a window to the front and gives it the keyboard focus, where the window system lets
    /// an application do it.
    fn activate(&self, _id: WindowId) {
        tracing::debug!("{}: activate is not supported", self.name());
    }

    /// Resizes a top-level window's client area to `width` x `height` DIP.
    fn set_size(&self, _id: WindowId, _width: f32, _height: f32) {
        tracing::debug!("{}: set_size is not supported", self.name());
    }

    /// The smallest client size the user may resize the window to, in DIP.
    fn set_min_size(&self, _id: WindowId, _width: f32, _height: f32) {
        tracing::debug!("{}: set_min_size is not supported", self.name());
    }

    /// The name the application shows the user (the macOS application menu); the executable's name until set.
    fn set_app_name(&self, _name: &str) {}

    /// The height (DIP) of the title band the app draws under a window system that provides its own caption
    /// buttons (`Capabilities::native_caption_buttons`): the backend centres those buttons vertically in it.
    fn set_native_caption_band(&self, _id: WindowId, _height: f32) {}

    /// Full screen on (`true`) or off.
    fn set_fullscreen(&self, _id: WindowId, _on: bool) {
        tracing::debug!("{}: set_fullscreen is not supported", self.name());
    }

    /// Where the window is on screen; `None` when the backend cannot tell at all.
    fn screen_geometry(&self, _id: WindowId) -> Option<ScreenGeometry> {
        None
    }

    fn set_title(&self, id: WindowId, title: &str);
    fn begin_move(&self, id: WindowId);
    fn begin_resize(&self, id: WindowId, edge: Edge);
    fn set_maximized(&self, id: WindowId, maximized: bool);
    fn is_maximized(&self, id: WindowId) -> bool;
    fn minimize(&self, id: WindowId);
    /// The window system's window menu at (x, y) DIP, where there is one.
    fn show_window_menu(&self, _id: WindowId, _x: f32, _y: f32) {}
    /// Enables/disables a window for input in the window system (modal owner).
    fn set_enabled(&self, _id: WindowId, _enabled: bool) {}
    fn set_cursor(&self, id: WindowId, cursor: Cursor);
    /// Where the text caret is (DIP, client area): the IME places its candidate window there.
    /// `None` disables the IME for the window.
    fn set_ime_area(&self, id: WindowId, area: Option<RectD>);
    /// The client-side title bar, for backends that answer the OS hit-test themselves.
    fn set_chrome(&self, _id: WindowId, _chrome: &Chrome) {}
    fn double_click_time(&self) -> Duration {
        Duration::from_millis(500)
    }

    /// Blocks until at least one event is appended to `out`, `deadline` passes, or the wake
    /// handle is called. Must not call back into [`Platform`].
    fn wait(&self, deadline: Option<Instant>, out: &mut VecDeque<Event>);
    /// A thread-safe function that interrupts [`Backend::wait`].
    fn wake_handle(&self) -> Arc<dyn Fn() + Send + Sync>;
    /// Called by [`Platform`] once: a hook the backend calls with its pending events while the
    /// OS runs a modal loop of its own (Win32 move/size loop, AppKit live resize), so windows keep
    /// painting while `wait` cannot return.
    fn set_live_pump(&self, _pump: LivePump) {}

    /// Replaces the system clipboard's content with `items` (one payload per format). `false` when this backend
    /// has no clipboard or the system refused (Wayland: no input serial yet). The default has no clipboard.
    fn clipboard_write(&self, _items: &[ClipboardItem]) -> bool {
        false
    }
    /// The clipboard's payload in format `mime` (compared canonically, see [`clipboard::canonical_mime`]), or `None`
    /// when the clipboard has no such format. May run the connection's events for a moment (X11, Wayland): call it
    /// from the UI thread.
    fn clipboard_read(&self, _mime: &str) -> Option<Vec<u8>> {
        None
    }
    /// The formats the clipboard currently offers (canonical MIME types).
    fn clipboard_formats(&self) -> Vec<String> {
        Vec::new()
    }
}

// ---------------------------------------------------------------------------------------------
// The portable loop
// ---------------------------------------------------------------------------------------------

/// An event handler of one window. It receives the platform (to paint, open dialogs, run nested
/// loops, close windows) and the event.
pub type Handler = Box<dyn FnMut(&Platform, &Event)>;

struct WindowState {
    handler: Rc<RefCell<Handler>>,
    popup_parent: Option<WindowId>,
    /// A popup that takes the pointer and is dismissed by a press outside it (a menu).
    grab: bool,
    owner: Option<WindowId>,
    chrome: Option<Chrome>,
    resizable: bool,
    size: (u32, u32, f32),
    last_press: Option<(Instant, f32, f32, MouseButton, u8)>,
    /// The pointer is over a resize border handled by the platform (the app's cursor is ignored).
    in_border: bool,
    app_cursor: Cursor,
}

struct Inner {
    backend: Box<dyn Backend>,
    windows: RefCell<HashMap<WindowId, WindowState>>,
    queue: RefCell<VecDeque<Event>>,
    /// Events for windows whose handler is busy (it runs a nested loop): replayed when it returns.
    deferred: RefCell<Vec<Event>>,
    dirty: RefCell<Vec<WindowId>>,
    timers: RefCell<Vec<(Instant, WindowId, u64)>>,
    modal: RefCell<Vec<WindowId>>,
    next_id: Cell<u64>,
    depth: Cell<u32>,
    max_depth: Cell<u32>,
    wakes: Arc<Mutex<Vec<(WindowId, u64)>>>,
    wake_fn: Arc<dyn Fn() + Send + Sync>,
}

/// The portable windowing API the host is written against. Cheap to clone (one `Rc`).
#[derive(Clone)]
pub struct Platform(Rc<Inner>);

/// Wakes the UI thread from any thread with [`Event::Woken`].
#[derive(Clone)]
pub struct Waker {
    window: WindowId,
    token: u64,
    wakes: Arc<Mutex<Vec<(WindowId, u64)>>>,
    wake_fn: Arc<dyn Fn() + Send + Sync>,
}

impl Waker {
    pub fn wake(&self) {
        if let Ok(mut w) = self.wakes.lock() {
            w.push((self.window, self.token));
        }
        (self.wake_fn)();
    }
}

/// How far the resize border reaches outside the visible frame, as a hit-test result.
fn border_edge(w: f32, h: f32, x: f32, y: f32, border: f32) -> Option<Edge> {
    if border <= 0.0 {
        return None;
    }
    let corner = border * 2.0;
    let (left, right, top, bottom) = (x < border, x >= w - border, y < border, y >= h - border);
    let (lc, rc, tc, bc) = (x < corner, x >= w - corner, y < corner, y >= h - corner);
    Some(match () {
        _ if (top && lc) || (left && tc) => Edge::TopLeft,
        _ if (top && rc) || (right && tc) => Edge::TopRight,
        _ if (bottom && lc) || (left && bc) => Edge::BottomLeft,
        _ if (bottom && rc) || (right && bc) => Edge::BottomRight,
        _ if top => Edge::Top,
        _ if bottom => Edge::Bottom,
        _ if left => Edge::Left,
        _ if right => Edge::Right,
        _ => return None,
    })
}

/// The chrome hit-test shared by every backend (and by Win32's `WM_NCHITTEST`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeHit {
    Client,
    Caption,
    Border(Edge),
}

pub fn chrome_hit(chrome: &Chrome, w: f32, h: f32, x: f32, y: f32, resizable: bool, maximized: bool) -> ChromeHit {
    if resizable && !maximized {
        if let Some(edge) = border_edge(w, h, x, y, chrome.border) {
            return ChromeHit::Border(edge);
        }
    }
    if y < chrome.caption_height && !chrome.holes.iter().any(|r| r.contains(x, y)) {
        return ChromeHit::Caption;
    }
    ChromeHit::Client
}

/// Places a popup of `w` x `h` against `anchor` (both in screen DIP) inside `work`: the preferred
/// side, else the opposite side, else whichever has more room; then slid along the other axis to
/// stay inside. The positioner logic of the backends that know global coordinates.
pub fn place_popup(anchor: RectD, w: f32, h: f32, placement: Placement, work: RectD) -> (f32, f32) {
    let slide = |v: f32, size: f32, lo: f32, hi: f32| v.min(hi - size).max(lo);
    match placement {
        Placement::Below | Placement::Above => {
            let below = anchor.bottom();
            let above = anchor.y - h;
            let fits_below = below + h <= work.bottom();
            let fits_above = above >= work.y;
            let y = match placement {
                Placement::Below if fits_below => below,
                Placement::Below if fits_above => above,
                Placement::Above if fits_above => above,
                Placement::Above if fits_below => below,
                _ if work.bottom() - anchor.bottom() >= anchor.y - work.y => below,
                _ => above,
            };
            (slide(anchor.x, w, work.x, work.right()), y)
        }
        Placement::At => (anchor.x, anchor.y),
        Placement::Right => {
            let right = anchor.right();
            let left = anchor.x - w;
            let x = if right + w <= work.right() || left < work.x { right } else { left };
            (x, slide(anchor.y, h, work.y, work.bottom()))
        }
    }
}

impl Platform {
    /// The backend named by `KUBUNO_PLATFORM` (`win32`, `x11`, `wayland`, `appkit`, `winit`), or
    /// the OS's own backend (on Linux: Wayland when `WAYLAND_DISPLAY` is set, else X11).
    pub fn new() -> Result<Self, String> {
        let wanted = std::env::var("KUBUNO_PLATFORM").unwrap_or_default();
        let backend = backends::create(&wanted)?;
        Ok(Self::with_backend(backend))
    }

    pub fn with_backend(backend: Box<dyn Backend>) -> Self {
        let wake_fn = backend.wake_handle();
        let inner = Rc::new(Inner {
            backend,
            windows: RefCell::new(HashMap::new()),
            queue: RefCell::new(VecDeque::new()),
            deferred: RefCell::new(Vec::new()),
            dirty: RefCell::new(Vec::new()),
            timers: RefCell::new(Vec::new()),
            modal: RefCell::new(Vec::new()),
            next_id: Cell::new(1),
            depth: Cell::new(0),
            max_depth: Cell::new(0),
            wakes: Arc::new(Mutex::new(Vec::new())),
            wake_fn,
        });
        let weak: Weak<Inner> = Rc::downgrade(&inner);
        inner.backend.set_live_pump(Rc::new(move |events: &mut VecDeque<Event>| {
            if let Some(inner) = weak.upgrade() {
                Platform(inner).live_pump(events);
            }
        }));
        Platform(inner)
    }

    pub fn backend_name(&self) -> &'static str {
        self.0.backend.name()
    }

    pub fn capabilities(&self) -> Capabilities {
        self.0.backend.capabilities()
    }

    /// The backend, for what this layer does not wrap yet.
    pub fn backend(&self) -> &dyn Backend {
        &*self.0.backend
    }

    fn alloc(&self) -> WindowId {
        let id = WindowId(self.0.next_id.get());
        self.0.next_id.set(id.0 + 1);
        id
    }

    fn register(&self, id: WindowId, handler: Handler, popup_parent: Option<WindowId>, owner: Option<WindowId>, resizable: bool, grab: bool) {
        self.0.windows.borrow_mut().insert(
            id,
            WindowState {
                handler: Rc::new(RefCell::new(handler)),
                popup_parent,
                grab,
                owner,
                chrome: None,
                resizable,
                size: (0, 0, 1.0),
                last_press: None,
                in_border: false,
                app_cursor: Cursor::Arrow,
            },
        );
    }

    /// Creates a top-level window; `handler` receives its events (the first is `Configured`).
    pub fn create_window(&self, spec: &WindowSpec, handler: impl FnMut(&Platform, &Event) + 'static) -> Result<WindowId, String> {
        let id = self.alloc();
        self.register(id, Box::new(handler), None, spec.owner, spec.resizable, false);
        if let Err(e) = self.0.backend.create_window(id, spec) {
            self.0.windows.borrow_mut().remove(&id);
            return Err(e);
        }
        if spec.modal {
            if let Some(owner) = spec.owner {
                self.0.backend.set_enabled(owner, false);
            }
            self.0.modal.borrow_mut().push(id);
        }
        self.request_redraw(id);
        Ok(id)
    }

    /// Creates a popup against an anchor of its parent; `handler` receives `PopupPlaced` with the
    /// final position, then `Configured`, input, and `PopupDismissed` when it loses its grab.
    pub fn create_popup(&self, spec: &PopupSpec, handler: impl FnMut(&Platform, &Event) + 'static) -> Result<WindowId, String> {
        let id = self.alloc();
        self.register(id, Box::new(handler), Some(spec.parent), None, false, spec.grab);
        if let Err(e) = self.0.backend.create_popup(id, spec) {
            self.0.windows.borrow_mut().remove(&id);
            return Err(e);
        }
        self.request_redraw(id);
        Ok(id)
    }

    /// Destroys a window, its popups, and ends its modality.
    pub fn close(&self, id: WindowId) {
        let children: Vec<WindowId> =
            self.0.windows.borrow().iter().filter(|(_, s)| s.popup_parent == Some(id)).map(|(k, _)| *k).collect();
        for child in children {
            self.close(child);
        }
        let state = self.0.windows.borrow_mut().remove(&id);
        let Some(state) = state else { return };
        let was_modal = {
            let mut modal = self.0.modal.borrow_mut();
            let before = modal.len();
            modal.retain(|m| *m != id);
            modal.len() != before
        };
        if was_modal {
            if let Some(owner) = state.owner {
                self.0.backend.set_enabled(owner, true);
            }
        }
        self.0.backend.destroy(id);
        self.0.dirty.borrow_mut().retain(|w| *w != id);
        self.0.timers.borrow_mut().retain(|t| t.1 != id);
        // The handler may be running (a window closing itself): the Rc held by `deliver` keeps it
        // alive until it returns.
        drop(state);
    }

    pub fn is_open(&self, id: WindowId) -> bool {
        self.0.windows.borrow().contains_key(&id)
    }

    pub fn window_count(&self) -> usize {
        self.0.windows.borrow().len()
    }

    /// Physical size and scale as last configured.
    pub fn size(&self, id: WindowId) -> (u32, u32, f32) {
        self.0.windows.borrow().get(&id).map(|s| s.size).unwrap_or((0, 0, 1.0))
    }

    /// Nesting depth of `run_until` right now (1 = main loop), and the deepest reached.
    pub fn loop_depth(&self) -> (u32, u32) {
        (self.0.depth.get(), self.0.max_depth.get())
    }

    pub fn request_redraw(&self, id: WindowId) {
        let mut dirty = self.0.dirty.borrow_mut();
        if !dirty.contains(&id) {
            dirty.push(id);
        }
    }

    pub fn present(&self, id: WindowId, width: u32, height: u32, rgba: &[u8]) {
        self.0.backend.present(id, width, height, rgba);
    }

    pub fn set_title(&self, id: WindowId, title: &str) {
        self.0.backend.set_title(id, title);
    }

    pub fn set_chrome(&self, id: WindowId, chrome: Chrome) {
        let changed = {
            let mut windows = self.0.windows.borrow_mut();
            match windows.get_mut(&id) {
                Some(s) if s.chrome.as_ref() != Some(&chrome) => {
                    s.chrome = Some(chrome.clone());
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.0.backend.set_chrome(id, &chrome);
        }
    }

    pub fn set_cursor(&self, id: WindowId, cursor: Cursor) {
        let apply = {
            let mut windows = self.0.windows.borrow_mut();
            match windows.get_mut(&id) {
                Some(s) => {
                    let changed = s.app_cursor != cursor;
                    s.app_cursor = cursor;
                    changed && !s.in_border
                }
                None => false,
            }
        };
        if apply {
            self.0.backend.set_cursor(id, cursor);
        }
    }

    pub fn set_ime_area(&self, id: WindowId, area: Option<RectD>) {
        self.0.backend.set_ime_area(id, area);
    }

    pub fn set_maximized(&self, id: WindowId, maximized: bool) {
        self.0.backend.set_maximized(id, maximized);
    }

    pub fn is_maximized(&self, id: WindowId) -> bool {
        self.0.backend.is_maximized(id)
    }

    pub fn minimize(&self, id: WindowId) {
        self.0.backend.minimize(id);
    }

    pub fn begin_move(&self, id: WindowId) {
        self.0.backend.begin_move(id);
    }

    pub fn begin_resize(&self, id: WindowId, edge: Edge) {
        self.0.backend.begin_resize(id, edge);
    }

    /// Paints the window through its backend's frame buffer (see [`Backend::draw`]).
    pub fn draw(&self, id: WindowId, width: u32, height: u32, paint: &mut dyn FnMut(FrameBuffer<'_>) -> Vec<PixelRect>) {
        if self.is_open(id) {
            self.0.backend.draw(id, width, height, paint);
        }
    }

    pub fn set_visible(&self, id: WindowId, visible: bool) {
        self.0.backend.set_visible(id, visible);
    }

    pub fn activate(&self, id: WindowId) {
        self.0.backend.activate(id);
    }

    /// Resizes a window's client area (DIP).
    pub fn set_size(&self, id: WindowId, width: f32, height: f32) {
        self.0.backend.set_size(id, width, height);
    }

    pub fn set_min_size(&self, id: WindowId, width: f32, height: f32) {
        self.0.backend.set_min_size(id, width, height);
    }

    pub fn set_app_name(&self, name: &str) {
        self.0.backend.set_app_name(name);
    }

    pub fn set_native_caption_band(&self, id: WindowId, height: f32) {
        self.0.backend.set_native_caption_band(id, height);
    }

    /// Replaces the system clipboard's content; `false` when the backend has no clipboard.
    pub fn clipboard_write(&self, items: &[ClipboardItem]) -> bool {
        self.0.backend.clipboard_write(items)
    }

    /// The clipboard's payload in format `mime`.
    pub fn clipboard_read(&self, mime: &str) -> Option<Vec<u8>> {
        self.0.backend.clipboard_read(mime)
    }

    /// The formats the clipboard offers.
    pub fn clipboard_formats(&self) -> Vec<String> {
        self.0.backend.clipboard_formats()
    }

    pub fn set_fullscreen(&self, id: WindowId, on: bool) {
        self.0.backend.set_fullscreen(id, on);
    }

    pub fn show_window_menu(&self, id: WindowId, x: f32, y: f32) {
        self.0.backend.show_window_menu(id, x, y);
    }

    /// Where the window is on screen (see [`ScreenGeometry`]).
    pub fn screen_geometry(&self, id: WindowId) -> Option<ScreenGeometry> {
        self.0.backend.screen_geometry(id)
    }

    /// The window a popup belongs to (`None` for a top-level window).
    pub fn popup_parent(&self, id: WindowId) -> Option<WindowId> {
        self.0.windows.borrow().get(&id).and_then(|s| s.popup_parent)
    }

    /// The system's double-click interval.
    pub fn double_click_time(&self) -> Duration {
        self.0.backend.double_click_time()
    }

    /// Delivers `Event::Timer { window, token }` after `after`.
    pub fn set_timer(&self, window: WindowId, after: Duration, token: u64) {
        self.0.timers.borrow_mut().push((Instant::now() + after, window, token));
    }

    pub fn waker(&self, window: WindowId, token: u64) -> Waker {
        Waker { window, token, wakes: self.0.wakes.clone(), wake_fn: self.0.wake_fn.clone() }
    }

    /// Queues a synthetic event as if the backend had produced it (scripted demos, tests,
    /// input replay at host level, PORTABLE-DESKTOP.md 4.11).
    pub fn inject(&self, event: Event) {
        self.0.queue.borrow_mut().push_back(event);
    }

    /// Runs the event loop until `done()` is true or no window is left. Re-entrant: a handler may
    /// call it again (a modal dialog) and the call returns when that dialog is done, with the
    /// dialog's result available synchronously to the code that opened it.
    pub fn run_until(&self, done: impl Fn() -> bool) {
        let depth = self.0.depth.get() + 1;
        self.0.depth.set(depth);
        self.0.max_depth.set(self.0.max_depth.get().max(depth));
        let mut incoming = VecDeque::new();
        loop {
            if done() || self.0.windows.borrow().is_empty() {
                break;
            }
            self.collect_timers_and_wakes();
            let next = self.0.queue.borrow_mut().pop_front();
            if let Some(event) = next {
                self.deliver(event);
                self.requeue_free_deferred();
                continue;
            }
            if self.redraw_one() {
                continue;
            }
            let deadline = self.0.timers.borrow().iter().map(|t| t.0).min();
            self.0.backend.wait(deadline, &mut incoming);
            self.0.queue.borrow_mut().extend(incoming.drain(..));
        }
        self.0.depth.set(depth - 1);
        // What was held back for handlers that were busy in this loop is replayed now.
        let deferred: Vec<Event> = self.0.deferred.borrow_mut().drain(..).collect();
        let mut queue = self.0.queue.borrow_mut();
        for e in deferred.into_iter().rev() {
            queue.push_front(e);
        }
    }

    /// Events deferred because their handler was running - not only in a nested loop, but also
    /// when the backend's live pump delivered them from inside that handler (AppKit's animated
    /// `zoom:` reports the new size while the handler that asked for it is still running) - go
    /// back to the queue as soon as the handler is free again, instead of waiting for a nested
    /// loop to end (the main loop's own deferrals would otherwise wait until the app exits).
    fn requeue_free_deferred(&self) {
        if self.0.deferred.borrow().is_empty() {
            return;
        }
        let free: Vec<Event> = {
            let windows = self.0.windows.borrow();
            let mut deferred = self.0.deferred.borrow_mut();
            let (free, busy): (Vec<Event>, Vec<Event>) = deferred
                .drain(..)
                .partition(|e| windows.get(&e.window()).is_none_or(|s| s.handler.try_borrow_mut().is_ok()));
            *deferred = busy;
            free
        };
        let mut queue = self.0.queue.borrow_mut();
        for e in free.into_iter().rev() {
            queue.push_front(e);
        }
    }

    fn collect_timers_and_wakes(&self) {
        let now = Instant::now();
        let due: Vec<(Instant, WindowId, u64)> = {
            let mut timers = self.0.timers.borrow_mut();
            let (due, keep): (Vec<_>, Vec<_>) = timers.drain(..).partition(|t| t.0 <= now);
            *timers = keep;
            due
        };
        let mut queue = self.0.queue.borrow_mut();
        for (_, window, token) in due {
            queue.push_back(Event::Timer { window, token });
        }
        if let Ok(mut wakes) = self.0.wakes.lock() {
            for (window, token) in wakes.drain(..) {
                queue.push_back(Event::Woken { window, token });
            }
        }
    }

    /// Paints one dirty window whose handler is free; false when there is none.
    fn redraw_one(&self) -> bool {
        let candidate = {
            let dirty = self.0.dirty.borrow();
            let windows = self.0.windows.borrow();
            dirty.iter().position(|id| windows.get(id).is_some_and(|s| s.handler.try_borrow_mut().is_ok() && s.size.0 > 0))
        };
        let Some(i) = candidate else { return false };
        let id = self.0.dirty.borrow_mut().remove(i);
        self.deliver(Event::Redraw { window: id });
        true
    }

    /// The live pump: events produced while the OS runs its own modal loop are delivered and the
    /// dirty windows repainted at once (no waiting).
    fn live_pump(&self, events: &mut VecDeque<Event>) {
        // Only what the backend hands over (geometry, exposes) and the repaints: input already
        // queued waits for the OS loop to end, so no handler opens a dialog from inside it.
        for e in events.drain(..) {
            if e.is_input() {
                self.0.queue.borrow_mut().push_back(e);
            } else {
                self.deliver(e);
            }
        }
        while self.redraw_one() {}
    }

    /// The top-level window a window belongs to (itself, or the root of a popup chain).
    fn root_of(&self, mut id: WindowId) -> WindowId {
        let windows = self.0.windows.borrow();
        while let Some(parent) = windows.get(&id).and_then(|s| s.popup_parent) {
            id = parent;
        }
        id
    }

    /// The open popups that grab (menus): what a press elsewhere dismisses. Tooltips stay.
    fn open_popups(&self) -> Vec<WindowId> {
        self.0.windows.borrow().iter().filter(|(_, s)| s.popup_parent.is_some() && s.grab).map(|(k, _)| *k).collect()
    }

    fn deliver(&self, mut event: Event) {
        let id = event.window();
        if !self.is_open(id) {
            return;
        }
        let caps = self.0.backend.capabilities();
        if let Event::Configured { width, height, scale, .. } = event {
            if let Some(s) = self.0.windows.borrow_mut().get_mut(&id) {
                s.size = (width, height, scale);
            }
            self.request_redraw(id);
        }
        let is_popup = self.0.windows.borrow().get(&id).is_some_and(|s| s.popup_parent.is_some());

        // Modality: input for a window outside the top modal dialog's chain is dropped.
        if event.is_input() {
            let top = self.0.modal.borrow().last().copied();
            if let Some(top) = top {
                if self.root_of(id) != top {
                    return;
                }
            }
        }

        // Popup dismissal where the window system does not grab for us: a press in another window
        // of the app, or the app losing focus, closes the open popups (the press is swallowed).
        if !caps.native_popup_grab && !is_popup {
            let dismiss = matches!(&event, Event::PointerButton { pressed: true, .. } | Event::Focus { focused: false, .. });
            let popups = if dismiss { self.open_popups() } else { Vec::new() };
            if !popups.is_empty() {
                for p in popups {
                    self.deliver(Event::PopupDismissed { window: p });
                }
                if matches!(event, Event::PointerButton { .. }) {
                    return;
                }
            }
        }

        // Click counting.
        if let Event::PointerButton { x, y, button, pressed: true, ref mut clicks, .. } = event {
            let dbl = self.0.backend.double_click_time();
            let mut windows = self.0.windows.borrow_mut();
            if let Some(s) = windows.get_mut(&id) {
                let n = match s.last_press {
                    Some((t, px, py, b, n)) if b == button && t.elapsed() <= dbl && (px - x).abs() <= 4.0 && (py - y).abs() <= 4.0 => {
                        if n >= 3 {
                            1
                        } else {
                            n + 1
                        }
                    }
                    _ => 1,
                };
                s.last_press = Some((Instant::now(), x, y, button, n));
                *clicks = n;
            }
        }

        // Client-side title bar: presses on the drag band / borders become move/resize requests.
        if !caps.native_hit_test && !is_popup && self.chrome_event(id, &event) {
            return;
        }

        let handler = self.0.windows.borrow().get(&id).map(|s| s.handler.clone());
        let Some(handler) = handler else { return };
        let busy = match handler.try_borrow_mut() {
            Ok(mut h) => {
                (h)(self, &event);
                false
            }
            Err(_) => true,
        };
        if busy {
            // The window's handler is running a nested loop (it opened a modal dialog): it keeps
            // its last frame; geometry and lifecycle events wait for it to return.
            match event {
                Event::Redraw { .. } => self.request_redraw(id),
                Event::Configured { .. } | Event::Maximized { .. } | Event::Focus { .. } | Event::PopupPlaced { .. } | Event::PopupDismissed { .. } | Event::Timer { .. } | Event::Woken { .. } => {
                    self.0.deferred.borrow_mut().push(event)
                }
                _ => {}
            }
        }
    }

    /// Handles the client-side chrome; true when the event was consumed.
    fn chrome_event(&self, id: WindowId, event: &Event) -> bool {
        let (chrome, size, resizable) = {
            let windows = self.0.windows.borrow();
            let Some(s) = windows.get(&id) else { return false };
            let Some(c) = s.chrome.clone() else { return false };
            (c, s.size, s.resizable)
        };
        let (w, h) = (size.0 as f32 / size.2, size.1 as f32 / size.2);
        let maximized = || self.0.backend.is_maximized(id);
        match *event {
            Event::PointerMove { x, y, .. } => {
                let hit = chrome_hit(&chrome, w, h, x, y, resizable, maximized());
                let (was, app_cursor) = {
                    let mut windows = self.0.windows.borrow_mut();
                    let Some(s) = windows.get_mut(&id) else { return false };
                    let was = s.in_border;
                    s.in_border = matches!(hit, ChromeHit::Border(_));
                    (was, s.app_cursor)
                };
                match hit {
                    ChromeHit::Border(edge) => {
                        self.0.backend.set_cursor(id, edge.cursor());
                        if !was {
                            // Leaving the client content for the border: clear its hover.
                            self.deliver_to_handler(id, &Event::PointerLeave { window: id });
                        }
                        true
                    }
                    _ => {
                        if was {
                            self.0.backend.set_cursor(id, app_cursor);
                        }
                        false
                    }
                }
            }
            Event::PointerButton { x, y, button, pressed: true, clicks, .. } => {
                match (chrome_hit(&chrome, w, h, x, y, resizable, maximized()), button) {
                    (ChromeHit::Border(edge), MouseButton::Left) => {
                        self.0.backend.begin_resize(id, edge);
                        true
                    }
                    (ChromeHit::Caption, MouseButton::Left) => {
                        if clicks == 2 {
                            if resizable {
                                let m = maximized();
                                self.0.backend.set_maximized(id, !m);
                            }
                        } else {
                            self.0.backend.begin_move(id);
                        }
                        true
                    }
                    (ChromeHit::Caption, MouseButton::Right) => {
                        self.0.backend.show_window_menu(id, x, y);
                        true
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn deliver_to_handler(&self, id: WindowId, event: &Event) {
        let handler = self.0.windows.borrow().get(&id).map(|s| s.handler.clone());
        if let Some(handler) = handler {
            if let Ok(mut h) = handler.try_borrow_mut() {
                (h)(self, event);
            }
        }
    }

    /// Opens a modal dialog and returns when `done()` holds, running a nested loop. The owner keeps
    /// its last frame and receives no input meanwhile. `done` usually reads a result cell the
    /// dialog's handler fills before closing itself.
    pub fn show_dialog(&self, spec: &WindowSpec, handler: impl FnMut(&Platform, &Event) + 'static, done: impl Fn() -> bool) -> Result<(), String> {
        let mut spec = spec.clone();
        spec.modal = true;
        let id = self.create_window(&spec, handler)?;
        let this = self.clone();
        self.run_until(move || done() || !this.is_open(id));
        if self.is_open(id) {
            self.close(id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popups_flip_and_slide() {
        let work = RectD::new(0.0, 0.0, 1000.0, 800.0);
        // Fits below.
        assert_eq!(place_popup(RectD::new(100.0, 100.0, 80.0, 30.0), 200.0, 300.0, Placement::Below, work), (100.0, 130.0));
        // Flips above near the bottom.
        assert_eq!(place_popup(RectD::new(100.0, 700.0, 80.0, 30.0), 200.0, 300.0, Placement::Below, work), (100.0, 400.0));
        // Slides left at the right edge.
        assert_eq!(place_popup(RectD::new(950.0, 100.0, 40.0, 30.0), 200.0, 300.0, Placement::Below, work).0, 800.0);
    }

    #[test]
    fn chrome_regions() {
        let chrome = Chrome { caption_height: 40.0, holes: vec![RectD::new(600.0, 0.0, 138.0, 40.0)], border: 6.0 };
        assert_eq!(chrome_hit(&chrome, 800.0, 600.0, 300.0, 20.0, true, false), ChromeHit::Caption);
        assert_eq!(chrome_hit(&chrome, 800.0, 600.0, 650.0, 20.0, true, false), ChromeHit::Client);
        assert_eq!(chrome_hit(&chrome, 800.0, 600.0, 2.0, 300.0, true, false), ChromeHit::Border(Edge::Left));
        assert_eq!(chrome_hit(&chrome, 800.0, 600.0, 798.0, 598.0, true, false), ChromeHit::Border(Edge::BottomRight));
        assert_eq!(chrome_hit(&chrome, 800.0, 600.0, 2.0, 300.0, true, true), ChromeHit::Client);
    }
}
