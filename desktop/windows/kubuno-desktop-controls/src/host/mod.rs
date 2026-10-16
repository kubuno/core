// Off Windows only the portable half of the host is built (no window yet, milestone M4): the state
// the Win32 window reads is then unused.
#![cfg_attr(not(windows), allow(dead_code))]
//! A minimal, reusable Win32 + Direct2D host for the control library.
//!
//! Every control in this crate paints through [`kubuno_drive_desktop_app_controls::Canvas`],
//! and this module is the smallest thing that can put such a surface on screen:
//! a plain window, a Direct2D swap chain (built by
//! [`kubuno_drive_desktop_app_controls::Renderer`]) and a message loop that, on every paint,
//! hands a `&dyn Canvas` to a caller-supplied closure. That is the whole point -
//! the demo binaries mount the control families over this host and compare
//! them side by side with the reference sheets.
//!
//! It is a HOST, not an application framework. It carries no pages, no
//! navigation: it opens a window, tracks the pointer so hover and pressed
//! states can be exercised, and repaints. Anything richer belongs in the
//! caller's closure, which owns the controls and their state.
//!
//! An application window (the desktop shell) configures it through
//! [`HostOptions`] / [`run_with_options`] - its own title bar
//! ([`Chrome::Custom`] + [`set_title_bar`]), a DWM backdrop, a font override -
//! and plugs into it with [`on_message`] (tray callbacks, worker-thread
//! messages), [`set_close_handler`] (hide to the tray), [`quit`],
//! [`set_theme`] and [`set_font_override`].
//!
//! The idioms follow the shell's own Win32 hosting (`shell/src/window.rs`):
//! the window's `self` pointer lives in `GWLP_USERDATA`, per-monitor-v2 DPI is
//! set for the process, and `WM_DPICHANGED` resizes both the window and the
//! swap chain so the controls always paint at the display's real scale.

/// Where a GUI application's logs, `println!`s and panics go without a console.
pub mod diagnostics;
/// The window's accessibility tree, exposed to UI Automation through AccessKit.
pub mod access;
/// The window as a WinForms `Form`: title, icon, start position, borders, caption buttons…
pub mod form;
use kubuno_desktop_gfx::Color;
pub use form::{set_form, CornerPreference, FloatingPanel, FormBorderStyle, FormOptions, SizeGripStyle, StartPosition, WindowState};
#[cfg(windows)]
mod backdrop;
/// The corners of a top-level window: DWM's presets, or the frame the host draws itself.
pub mod frame;
/// The page's side of the Kubuno chrome: the band's regions, drag areas, window events.
pub mod chrome;
pub use chrome::{take_window_events, title_bar_height, title_bar_layout, WindowEvent};
#[cfg(windows)]
mod crash;
/// Off Windows there is no crash window yet: a panic is reported on standard error.
#[cfg(not(windows))]
mod crash {
    pub struct CrashReport {
        pub app: String,
        pub message: String,
        pub location: String,
        pub details: String,
        pub log: Option<std::path::PathBuf>,
    }

    pub fn show(report: CrashReport) -> bool {
        eprintln!("{} - {} ({})\n{}{}", report.app, report.message, report.location, report.details, report.log.map(|l| format!("\n{}", l.display())).unwrap_or_default());
        true
    }
}
/// Drag and drop over OLE: the window as a drop target, `do_drag_drop` as a source (EVT-8).
pub mod dnd;
pub mod input;
/// The paint debug overlay (invalidated regions, layout bounds, frame time) (EVT-8).
pub mod paint_debug;
#[cfg(windows)]
pub mod painter;
/// Offscreen renders of a page, by the portable raster backend or by Direct2D (milestone M2).
pub mod offscreen;
/// A window painted by the portable renderer (the default): GDI, composition and layered presenters.
#[cfg(windows)]
mod raster_present;
/// Several host windows on one UI thread: each window's thread-local state, swapped in and out.
#[cfg(windows)]
mod window_tls;

pub use input::{
    clipboard_text, composition, consume, events, has_events, key_pressed, now_ms, repaint_requested, request_repaint_after, set_zoom, zoom,
    band_ink, claim_wheel, close_window, set_caption_colors, set_clipboard_text, set_cursor, take_key, take_key_any, take_text, vk, wheel_claimed,
    Cursor, InputEvent, Modifiers, WHEEL_NOTCH_DIP,
};
// Lifecycle and cross-thread services (`vskubuno/docs/EVENTS.md` EVT-6).
pub use input::{cancel_close, defer_close, request_close, request_wake_after, set_clock_override, ui_waker, CloseReason, UiWaker, WM_KUBUNO_WAKE};
#[cfg(windows)]
pub use painter::Painter;

use crate::control::ControlCanvas;
use kubuno_drive_desktop_app_controls::{Rect, Theme};
#[cfg(windows)]
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
#[cfg(windows)]
use windows::Win32::Graphics::Gdi::InvalidateRect;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::*;

pub mod caption;

/// The Win32 non-client hit-test codes (`WM_NCHITTEST` answers) the chrome computes - plain values,
/// so the title-bar logic is the same on every OS (the Win32 host hands them to Windows).
#[allow(dead_code)]
pub mod ht {
    pub const HTCLIENT: u32 = 1;
    pub const HTCAPTION: u32 = 2;
    pub const HTSYSMENU: u32 = 3;
    pub const HTMINBUTTON: u32 = 8;
    pub const HTMAXBUTTON: u32 = 9;
    pub const HTLEFT: u32 = 10;
    pub const HTRIGHT: u32 = 11;
    pub const HTTOP: u32 = 12;
    pub const HTTOPLEFT: u32 = 13;
    pub const HTTOPRIGHT: u32 = 14;
    pub const HTBOTTOM: u32 = 15;
    pub const HTBOTTOMLEFT: u32 = 16;
    pub const HTBOTTOMRIGHT: u32 = 17;
    pub const HTOBJECT: u32 = 19;
    pub const HTCLOSE: u32 = 20;
    pub const HTHELP: u32 = 21;
}
use caption::Hot as CaptionHot;
pub use caption::{Hot as CaptionButton, TitleBar};

/// Which chrome the host paints around the client area.
///
/// * `Chrome::System` - Windows draws its own title bar and buttons. The
///   default; unchanged behaviour for every existing caller.
/// * `Chrome::Kubuno` - the host strips the system caption (WM_NCCALCSIZE),
///   paints the Kubuno title band itself (see [`caption`]), and turns clicks on
///   the min/max/close slots into the matching `SC_*` system command. On
///   Windows 10 the same window opens with the system chrome, because
///   `WM_NCCALCSIZE` still fires but the DWM tint injected by [`run`] is a
///   no-op - the fallback is honest, not silent.
/// * `Chrome::Custom` - the system caption is stripped exactly as for
///   `Kubuno`, but the host paints NOTHING and reserves nothing
///   (`Frame::chrome_top == 0`): the page draws its own title bar and declares
///   its geometry every frame with [`set_title_bar`], which drives
///   `WM_NCHITTEST` (resize borders, `HTMINBUTTON`/`HTMAXBUTTON`/`HTCLOSE`,
///   drag band). The hovered caption button is read back with
///   [`caption_hot`]. The DWM caption/border tint is not applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Chrome {
    #[default]
    System,
    Kubuno,
    Custom,
}

/// The system backdrop material DWM puts behind the window (Windows 11 22H2+,
/// a no-op elsewhere). The client area still paints opaquely: the material
/// shows in the frame, and wherever a page chooses to leave pixels
/// transparent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backdrop {
    /// Leave the attribute alone - the window's default look.
    #[default]
    None,
    /// `DWMSBT_MAINWINDOW`, the Mica material.
    Mica,
    /// `DWMSBT_TABBEDWINDOW`, "Mica Alt" - the one Windows 11 gives to shells
    /// with a content pane.
    MicaAlt,
    /// `DWMSBT_TRANSIENTWINDOW`, the Acrylic material (flyouts, popovers).
    Acrylic,
}

impl Backdrop {
    /// The `DWM_SYSTEMBACKDROP_TYPE` value, or `None` for "do not set".
    const fn dwm_value(self) -> Option<i32> {
        match self {
            Self::None => None,
            Self::Mica => Some(2),
            Self::Acrylic => Some(3),
            Self::MicaAlt => Some(4),
        }
    }
}

/// Everything [`run_with_options`] needs to open the host window. Build it
/// with [`HostOptions::new`] and adjust the public fields.
pub struct HostOptions {
    /// Window title (task bar, Alt+Tab, and the Kubuno caption's text).
    pub title:         String,
    /// Logical client-ish size in DIP, applied once the real DPI is known.
    pub width:         u32,
    pub height:        u32,
    pub theme:         Theme,
    pub chrome:        Chrome,
    /// A font family that replaces the design system's embedded face in the
    /// renderer's text formats (see `Renderer::new`). `None` = the default.
    pub font_override: Option<String>,
    pub backdrop:      Backdrop,
    /// Create the window without showing it (a tray application started with
    /// Windows). [`show_window`] / [`restore_and_focus`] bring it up later.
    pub start_hidden:  bool,
    /// Clamp the initial size to the work area of the monitor the window opens
    /// on, so a large logical size still fits a small or highly scaled screen.
    pub fit_work_area: bool,
    /// `width`×`height` is the PAGE area (the client area below the host's own
    /// caption, from `y = Frame::chrome_top`), not the outer window: the window
    /// is grown by its frame and caption so the page gets exactly that size - a
    /// WinForms `Form` opening at its designed `ClientSize`. `false` (the
    /// default) keeps the historical outer-window size.
    pub client_size:   bool,
    /// Embed the host as a CHILD of this window (a raw `HWND` value, possibly
    /// owned by another process) instead of opening a top-level window.
    ///
    /// The window is then created `WS_CHILD | WS_CLIPSIBLINGS |
    /// WS_CLIPCHILDREN | WS_VISIBLE` at the parent's client origin and size,
    /// with no caption, no DWM attributes and no size-to-DPI pass: the PARENT
    /// drives the geometry (it moves/resizes the child, which reacts to its
    /// own `WM_SIZE`). `chrome`, `backdrop`, `start_hidden`, `fit_work_area`
    /// and the logical size are ignored. A click gives the child the keyboard
    /// focus, losing it is the "blur" that dismisses open menus (a child
    /// never sees `WM_ACTIVATE`), and the DPI follows the parent through
    /// `WM_DPICHANGED_AFTERPARENT`. The message loop ends when the child is
    /// destroyed with its parent, or when the parent window disappears
    /// (polled: a parent process that crashes may send nothing).
    ///
    /// Used by the Visual Studio designer surface (`vskubuno`, DSG-7), whose
    /// WPF `HwndHost` hands its own child window over the command line.
    pub parent:        Option<isize>,
    /// Install the process's diagnostics sink ([`diagnostics::install`]) when the window opens:
    /// `tracing`/`log` output, `println!`s without a console and panics go to the debugger's
    /// Output window, or to `%LOCALAPPDATA%\Kubuno\logs\<exe>.log`; a panic shows an error dialog
    /// (not for an embedded [`HostOptions::parent`] window). `true` by default; `false` for an
    /// application that routes its output itself.
    pub diagnostics:   bool,
    /// The window's `Form` properties (title, icon, start position, borders, caption buttons, task
    /// bar, top-most, opacity, state, size limits); a normal window by default. Changed later with
    /// [`set_form`]. Ignored for an embedded [`HostOptions::parent`] window.
    pub form:          FormOptions,
    /// The window that OWNS this one (a raw `HWND` value): an owned top-level window stays above
    /// its owner, is minimised with it and has no task bar button of its own - a WinForms
    /// `Form.Owner`, what a dialog opened with `ShowDialog(owner)` gets. `StartPosition =
    /// CenterParent` centres the window on it. Ignored for an embedded [`HostOptions::parent`] window.
    pub owner:         Option<isize>,
    /// While this window is open, every other host window of the thread is disabled (a WinForms
    /// modal dialog, `ShowDialog`): they get no input, and are enabled again before this window
    /// goes away, so the activation returns to the owner.
    pub modal:         bool,
}

impl HostOptions {
    /// Options with the defaults the historical [`run`] used: system chrome,
    /// no font override, no backdrop, shown at once, size not clamped.
    pub fn new(title: &str, width: u32, height: u32, theme: Theme) -> Self {
        Self {
            title: title.to_string(),
            width,
            height,
            theme,
            chrome: Chrome::System,
            font_override: None,
            backdrop: Backdrop::None,
            start_hidden: false,
            fit_work_area: false,
            client_size: false,
            parent: None,
            diagnostics: true,
            form: FormOptions::default(),
            owner: None,
            modal: false,
        }
    }
}

/// How a host window's life relates to the message loop of its thread.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Opened by [`run_with_options`] with no other window running: its loop is the thread's main
    /// loop, and its destruction ends it (and closes the thread's other windows).
    Main,
    /// Opened by [`run_with_options`] / [`run_scoped`] from inside another window (a dialog opened
    /// from a frame): a nested loop that ends when this window is destroyed.
    Nested,
    /// Opened by [`open_window`]: no loop of its own (the running one dispatches its messages); its
    /// `Host` is freed when the window is destroyed.
    Modeless,
}

/// A window message as handed to a handler registered with [`on_message`].
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
pub struct MessageArgs {
    pub hwnd:   HWND,
    pub msg:    u32,
    pub wparam: WPARAM,
    pub lparam: LPARAM,
}

/// A per-message handler (see [`on_message`]).
#[cfg(windows)]
type MsgHandler = Box<dyn FnMut(&MessageArgs) -> Option<LRESULT>>;
/// The close handler (see [`set_close_handler`]).
type CloseFn = Box<dyn FnMut() -> bool>;
/// The set-up hook (see [`on_ready`]).
#[cfg(windows)]
type ReadyFn = Box<dyn FnOnce(HWND)>;

/// Where [`Frame::mouse`] is parked once the pointer has left the window: far
/// outside any plausible layout, but finite so arithmetic on it stays finite.
pub const POINTER_AWAY: f32 = -100_000.0;

/// `WM_MOUSELEAVE`, the answer to a `TME_LEAVE` request. Stated here because the
/// `windows` crate files it under `Win32_UI_Controls`, not next to
/// `TrackMouseEvent`, and a pattern on an unresolved name silently binds
/// everything.
#[cfg(windows)]
const WM_MOUSELEAVE: u32 = 0x02A3;

/// The `SetTimer` id of [`request_repaint_after`]'s one-shot repaint.
#[cfg(windows)]
const REPAINT_TIMER_ID: usize = 0x4B55;

/// The `SetTimer` id of [`request_wake_after`]'s one-shot wake-up.
#[cfg(windows)]
const WAKE_TIMER_ID: usize = 0x4B56;

/// The `SetTimer` id that gives back the portable renderer's caches once a window has painted
/// nothing for [`RASTER_IDLE_MS`].
#[cfg(windows)]
const RASTER_IDLE_TIMER_ID: usize = 0x4B57;

/// How long a window painted with the portable renderer stays idle before its caches go.
#[cfg(windows)]
const RASTER_IDLE_MS: u32 = 10_000;

/// Embedded mode only: how often the thread timer checks that the parent
/// window still exists ([`parent_watch`]), in milliseconds.
#[cfg(windows)]
const PARENT_WATCH_MS: u32 = 500;

/// Fully transparent - the ground of a floating surface's window.
const TRANSPARENT: Color =
    Color { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };

/// What the paint closure is told about the frame it is drawing.
///
/// Everything is in DIP (device-independent pixels), so a caller can lay out
/// controls and decide hover/pressed states without ever touching Win32 or the
/// DPI scale itself. `scale` is offered too, for the rare caller that sizes
/// something before it has the `Canvas` in hand.
#[derive(Debug, Clone, Copy)]
pub struct Frame {
    /// The client area, in DIP.
    pub size: (f32, f32),
    /// The pointer, in DIP, relative to the client area. Stays at its last
    /// position between moves; a control reads it to light its hover state.
    /// When the pointer leaves the window (and every interactive popup) it
    /// is parked at `(POINTER_AWAY, POINTER_AWAY)` - far off, finite - so no
    /// hover lingers; during a left-button drag it keeps following the pointer
    /// outside the window (the window captures the mouse).
    pub mouse: (f32, f32),
    /// Whether the left mouse button is currently held. A page detects a
    /// click by comparing this across frames (`down && !prev_down`), so a
    /// press is GUARANTEED to read as down for at least one rendered frame
    /// even when the matching release already arrived before that frame
    /// painted - a fast tap (touchpad, synthetic click) can complete its
    /// whole press+release between two frames, since `WM_PAINT` is only
    /// synthesized once the message queue is otherwise empty. See
    /// [`consume_button_edge`] for how the host latches this.
    pub mouse_down: bool,
    /// Whether the RIGHT mouse button is currently held - its rising edge is
    /// what opens a context menu. Latched exactly like [`Frame::mouse_down`].
    pub right_down: bool,
    /// Whether the MIDDLE mouse button is currently held. Latched exactly
    /// like [`Frame::mouse_down`].
    pub middle_down: bool,
    /// `true` for the one frame after the window lost activation - a click on
    /// the desktop or another application, Alt-Tab. Menus, popovers and help
    /// bubbles close on it, the way the web closes them on blur: a floating
    /// surface overflowing the window can be clicked around, and that click
    /// never reaches this window.
    pub dismiss: bool,
    /// `dpi / 96`, clamped to > 0 - the same factor `Canvas::scale` returns.
    pub scale: f32,
    /// The client area's top-left in screen DIP.
    pub client_origin: (f32, f32),
    /// The work area of the monitor the window sits on, in screen DIP
    /// `(left, top, right, bottom)`. See [`Frame::screen_area`] for the same
    /// rectangle in client coordinates, which is what a page places against.
    pub work_area: (f32, f32, f32, f32),
    /// How much of the client's top edge the host reserved for its own chrome,
    /// in DIP. `0.0` under `Chrome::System` and `Chrome::Custom` (the page
    /// paints its own title bar); the band's height under `Chrome::Kubuno` (44 DIP by default, `0` when the page extends under it). A page's own top strip (its tab strip, its ribbon…)
    /// starts at `y = chrome_top`; content below stays where it was.
    pub chrome_top: f32,
    /// The modifier keys held as the frame starts (Ctrl+click, Shift+click,
    /// Shift+wheel). Key events carry their own snapshot in
    /// [`InputEvent::Key`].
    pub mods: Modifiers,
    /// Wheel travel since the previous frame, in NOTCHES, web sign convention
    /// (`WheelEvent.deltaX/deltaY`): `.1 > 0` scrolls DOWN (wheel rolled
    /// toward the user), `.0 > 0` scrolls RIGHT. Fractional on precision
    /// touchpads. `(0, 0)` on a frame without wheel input. See
    /// [`Frame::wheel_dip`] for a distance. Shift+wheel is NOT turned into
    /// horizontal scrolling here - a page that wants it reads `mods.shift`.
    pub wheel: (f32, f32),
    /// How many quick successive left presses the current (or last) press
    /// completes: `1` single, `2` double, `3` triple (it saturates at 3), using
    /// the system double-click time and distance. Read it on the frame the
    /// button goes down. `0` before the first press.
    pub click_count: u8,
    /// Whether the host window holds the keyboard focus (the web's
    /// `document.hasFocus()`): a caret hides and stops blinking when not.
    pub window_focused: bool,
}

impl Frame {
    /// [`Frame::wheel`] as a distance in DIP ([`WHEEL_NOTCH_DIP`] per notch),
    /// same signs.
    pub fn wheel_dip(&self) -> (f32, f32) {
        (self.wheel.0 * WHEEL_NOTCH_DIP, self.wheel.1 * WHEEL_NOTCH_DIP)
    }

    /// Whether the pointer is on the host's "nowhere" position - it left the
    /// window (and every interactive popup) - so no hover should show.
    pub fn pointer_outside(&self) -> bool {
        self.mouse.0 <= POINTER_AWAY || self.mouse.1 <= POINTER_AWAY
    }

    /// The monitor's work area in **client** DIP - the viewport a floating
    /// surface places itself in. It reaches past the window on every side the
    /// monitor does, which is what lets a tooltip, a menu or a help bubble
    /// overflow its owner instead of being squeezed inside it.
    pub fn screen_area(&self) -> Rect {
        let (ox, oy) = self.client_origin;
        let (l, t, r, b) = self.work_area;
        Rect::new(l - ox, t - oy, r - ox, b - oy)
    }
}

/// A floating surface a page asked to paint this frame, in its own top-level
/// window that may extend beyond the host window (see [`overlay`] and
/// [`popup`]).
struct OverlayReq {
    /// Where the surface goes, in CLIENT DIP - it may lie partly or wholly
    /// outside the client area.
    bounds:      Rect,
    /// Whether the surface takes the pointer ([`popup`]) or lets it through
    /// ([`overlay`]).
    interactive: bool,
    /// Paints the surface into a canvas whose origin is `bounds`' top-left.
    paint:       OverlayPaintFn,
}

thread_local! {
    /// Floating surfaces requested during the current frame, drained by the host
    /// once the main window has finished painting. Thread-local because the host
    /// is single-threaded and the page has no handle to it - it just calls
    /// [`overlay`] or [`popup`] from inside its paint.
    static OVERLAYS: std::cell::RefCell<Vec<OverlayReq>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Where content coordinates sit in the client area: the sum of the
    /// scroll offsets a painter has in force (see [`content_offset`]).
    static CONTENT_OFFSET: std::cell::Cell<(f32, f32)> = const { std::cell::Cell::new((0.0, 0.0)) };
    /// The interactive surfaces of the last frame, in client DIP - what
    /// [`over_popup`] tests the pointer against.
    static LAST_POPUPS: std::cell::RefCell<Vec<Rect>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Requests a **pass-through** floating surface - a tooltip - painted after the
/// current frame in a top-level window of its own, so it sits above everything
/// and may extend beyond the host window's edges.
///
/// `bounds` is in client DIP (place it against [`Frame::screen_area`], the
/// monitor, not the window); the closure paints into a canvas whose origin is
/// `bounds`' top-left. The pointer goes through it to whatever is underneath.
/// Several surfaces may be requested in one frame; later ones stack above
/// earlier ones. A surface not requested again is hidden.
pub fn overlay<F>(bounds: Rect, paint: F)
where
    F: FnOnce(&dyn ControlCanvas) + 'static,
{
    push_surface(bounds, false, paint);
}

/// Requests an **interactive** floating surface - a menu, a help bubble, a
/// popover - exactly like [`overlay`], except that it takes the pointer: hover
/// and clicks over it are reported through [`Frame::mouse`] in the page's own
/// client coordinates (outside the client area when the surface overflows), so
/// the page hit-tests it with the same rectangles it placed it with. It never
/// takes the keyboard focus from the window that opened it.
pub fn popup<F>(bounds: Rect, paint: F)
where
    F: FnOnce(&dyn ControlCanvas) + 'static,
{
    push_surface(bounds, true, paint);
}

fn push_surface<F>(bounds: Rect, interactive: bool, paint: F)
where
    F: FnOnce(&dyn ControlCanvas) + 'static,
{
    // A page inside a scrolled area places its surfaces in its own content
    // coordinates; the host windows live in client coordinates.
    let (dx, dy) = content_offset();
    let bounds = Rect::new(bounds.left + dx, bounds.top + dy, bounds.right + dx, bounds.bottom + dy);
    OVERLAYS.with(|o| {
        o.borrow_mut().push(OverlayReq { bounds, interactive, paint: Box::new(paint) })
    });
}

/// Where the content being painted sits in the client area, in DIP: the sum of
/// the scroll offsets in force (`Canvas::push_offset`). A point in content
/// coordinates plus this offset is a point in client coordinates. `(0, 0)`
/// outside any scrolled area.
///
/// [`overlay`] and [`popup`] already apply it; a component that keeps
/// rectangles across frames for hit-testing against the RAW pointer (a focus
/// ring) converts with it.
pub fn content_offset() -> (f32, f32) {
    CONTENT_OFFSET.with(|c| c.get())
}

/// Moves the content origin - called by the painter as offsets are pushed
/// and popped, so it always matches the transform in force.
pub(crate) fn shift_content_offset(dx: f32, dy: f32) {
    CONTENT_OFFSET.with(|c| {
        let (x, y) = c.get();
        c.set((x + dx, y + dy));
    });
}

/// Whether the client point `(x, y)` lies on one of the interactive floating
/// surfaces ([`popup`]) shown by the previous frame. A scrolled area uses it
/// to keep delivering the pointer to its content while a menu the content
/// opened overflows the area.
pub fn over_popup(x: f32, y: f32) -> bool {
    LAST_POPUPS.with(|l| l.borrow().iter().any(|r| r.contains(x, y)))
}

thread_local! {
    /// The title bar the page declared this frame (`Chrome::Custom`).
    static TITLE_BAR: std::cell::RefCell<TitleBar> = std::cell::RefCell::new(TitleBar::default());
    /// Mirror of `Host::caption_hot`, readable from the page (see [`caption_hot`]).
    static CAPTION_HOT: std::cell::Cell<Option<CaptionHot>> = const { std::cell::Cell::new(None) };
    /// The handler consulted on `WM_CLOSE` (see [`set_close_handler`]).
    static CLOSE_HANDLER: std::cell::RefCell<Option<CloseFn>> =
        const { std::cell::RefCell::new(None) };
    /// Set by [`quit`]: the next `WM_CLOSE` bypasses the close handler.
    static QUIT_REQUESTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// A theme asked for by [`set_theme`], applied before the next frame.
    static PENDING_THEME: std::cell::RefCell<Option<Theme>> = const { std::cell::RefCell::new(None) };
    /// A font override asked for by [`set_font_override`] (outer `Some` = a
    /// change is pending), applied before the next frame.
    static PENDING_FONT: std::cell::RefCell<Option<Option<String>>> = const { std::cell::RefCell::new(None) };
    /// The font override in force (see [`current_font_override`]).
    static CURRENT_FONT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(windows)]
thread_local! {
    /// Per-message handlers registered with [`on_message`], in registration order.
    static HANDLERS: std::cell::RefCell<std::collections::HashMap<u32, Vec<MsgHandler>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// Run once the window exists, right before the message loop (see [`on_ready`]).
    static ON_READY: std::cell::RefCell<Option<ReadyFn>> = const { std::cell::RefCell::new(None) };
}

/// Set by [`prefer_direct2d`].
static PREFER_DIRECT2D: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Asks for Direct2D instead of the portable renderer for the windows this process opens from now
/// on (Windows only; the portable renderer is the default, PORTABLE-DESKTOP.md M7). For an
/// application whose own painters still draw with Direct2D through `Canvas::graphics_renderer` or
/// `ControlCanvas::renderer`, until they are ported: under the portable renderer those return
/// `None`. `KUBUNO_RENDERER=raster|d2d` in the environment wins over this call. Kept for one
/// release, like the Direct2D backend itself.
pub fn prefer_direct2d(prefer: bool) {
    PREFER_DIRECT2D.store(prefer, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the application asked for Direct2D ([`prefer_direct2d`]).
pub(crate) fn direct2d_preferred() -> bool {
    PREFER_DIRECT2D.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether the windows this process opens now paint with the portable renderer (always off
/// Windows; on Windows unless Direct2D was asked for, see [`prefer_direct2d`]).
pub fn portable_renderer() -> bool {
    #[cfg(windows)]
    return raster_present::raster_wanted();
    #[cfg(not(windows))]
    true
}

/// The application's font override in force ([`HostOptions::font_override`], [`set_font_override`]):
/// what a part of the window restyled with its own font (`crate::styled`) starts from.
pub fn current_font_override() -> Option<String> {
    CURRENT_FONT.with(|f| f.borrow().clone())
}

/// Declares the page's own title bar for `Chrome::Custom`, in client DIP. Call
/// it EVERY frame from the paint closure: each frame starts with an empty
/// declaration (no drag band, no buttons), and the last call of a frame is what
/// `WM_NCHITTEST` uses until the next one. Ignored under the other chromes.
pub fn set_title_bar(bar: TitleBar) {
    TITLE_BAR.with(|t| *t.borrow_mut() = bar);
}

/// Declares an interactive control placed in the title band (a search field, tabs, an avatar,
/// see [`title_bar_layout`]), in client DIP: it takes the pointer instead of dragging the window.
/// Declared every frame, like [`set_title_bar`].
pub fn add_title_bar_hole(rect: Rect) {
    TITLE_BAR.with(|t| t.borrow_mut().no_drag.push(rect));
}

/// Declares an area that drags the window (`TitleBar.Drag`): anywhere under the Kubuno chrome, and
/// the only way to move a borderless window. Declared every frame; wins over the holes.
pub fn add_title_bar_drag(rect: Rect) {
    chrome::push_drag(rect);
}

/// A message filter ([`add_message_filter`]): `true` when it handled the message, which is then
/// not dispatched.
#[cfg(windows)]
pub type MessageFilter = Box<dyn FnMut(&MessageArgs) -> bool>;

#[cfg(windows)]
thread_local! {
    /// The application's message filters (not per window: every loop of the thread runs them).
    static FILTERS: std::cell::RefCell<Vec<MessageFilter>> = const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    /// The theme every window of the thread follows ([`set_theme_all`]), and its generation.
    static THREAD_THEME: std::cell::RefCell<(u64, Option<Theme>)> = const { std::cell::RefCell::new((0, None)) };
}

/// Adds a filter every message of the thread's loops goes through before it is dispatched
/// (Windows Forms' `Application.AddMessageFilter`): returning `true` eats the message.
#[cfg(windows)]
pub fn add_message_filter(filter: impl FnMut(&MessageArgs) -> bool + 'static) {
    FILTERS.with(|f| f.borrow_mut().push(Box::new(filter)));
}

/// Removes every message filter.
#[cfg(windows)]
pub fn clear_message_filters() {
    FILTERS.with(|f| f.borrow_mut().clear());
}

/// Runs the filters on `msg`; `true` when one ate it. The filters are moved out while they run.
#[cfg(windows)]
fn run_filters(msg: &MSG) -> bool {
    let Some(mut taken) = FILTERS.with(|f| f.try_borrow_mut().ok().map(|mut v| std::mem::take(&mut *v))) else { return false };
    if taken.is_empty() {
        return false;
    }
    let args = MessageArgs { hwnd: msg.hwnd, msg: msg.message, wparam: msg.wParam, lparam: msg.lParam };
    let eaten = taken.iter_mut().any(|f| f(&args));
    FILTERS.with(|f| {
        if let Ok(mut v) = f.try_borrow_mut() {
            let added = std::mem::take(&mut *v);
            taken.extend(added);
            *v = taken;
        }
    });
    eaten
}

/// Switches EVERY host window of the thread to `theme` (live theme switching: the open forms, their
/// dialogs and tool windows repaint in it), and the windows opened afterwards that do not ask for
/// another one.
pub fn set_theme_all(theme: Theme) {
    THREAD_THEME.with(|t| {
        let mut t = t.borrow_mut();
        t.0 += 1;
        t.1 = Some(theme);
    });
    #[cfg(windows)]
    for hwnd in input::thread_windows() {
        // SAFETY: invalidating a window handle is sound even if it has since been destroyed.
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

fn thread_theme() -> (u64, Option<Theme>) {
    THREAD_THEME.with(|t| t.borrow().clone())
}

/// The caption button the pointer is over, under `Chrome::Kubuno` or
/// `Chrome::Custom`. The buttons are non-client (so the snap-layouts flyout
/// works), which means their hover never reaches [`Frame::mouse`]; a page that
/// paints its own buttons lights them from this instead.
pub fn caption_hot() -> Option<CaptionButton> {
    CAPTION_HOT.with(|c| c.get())
}

/// The host's main window, once it exists and until it is destroyed.
#[cfg(windows)]
pub fn main_window() -> Option<HWND> {
    input::main_hwnd()
}

/// Registers `handler` for window message `msg` on the host's main window
/// (thread-local: call it on the thread that calls [`run_with_options`],
/// before or during the run). The wndproc calls the handlers of a message, in
/// registration order, BEFORE its own handling; the first to return
/// `Some(result)` ends the message with that result, `None` lets the next
/// handler (then the host) process it. The window is invalidated after the
/// handlers ran, so state they changed shows on the next frame.
///
/// For private messages (`WM_APP + n` posted by a worker thread, a tray
/// icon's callback), `WM_SETTINGCHANGE`, or a registered message such as
/// `TaskbarCreated`. No borrow is held while a handler runs, so it may call
/// any host API (including [`on_message`]); a message sent re-entrantly to the
/// window from inside a handler of the SAME message skips the handlers that
/// are running (only ones registered meanwhile see it) and goes on to the
/// host. `WM_NCCREATE` is never dispatched.
#[cfg(windows)]
pub fn on_message(msg: u32, handler: impl FnMut(&MessageArgs) -> Option<LRESULT> + 'static) {
    HANDLERS.with(|h| h.borrow_mut().entry(msg).or_default().push(Box::new(handler)));
}

/// [`on_message`] with the result as a plain integer (for code that does not use the `windows`
/// crate).
#[cfg(windows)]
pub fn on_message_value(msg: u32, mut handler: impl FnMut(&MessageArgs) -> Option<isize> + 'static) {
    on_message(msg, move |args| handler(args).map(LRESULT));
}

/// Decides what `WM_CLOSE` does (the caption's close button, Alt+F4,
/// [`close_window`]): `true` proceeds - the window is destroyed and the
/// message loop ends - `false` cancels it (a tray application hides instead).
/// Replaces any previous handler. [`quit`] bypasses it.
pub fn set_close_handler(handler: impl FnMut() -> bool + 'static) {
    CLOSE_HANDLER.with(|c| *c.borrow_mut() = Some(Box::new(handler)));
}

/// Really closes the host window and ends [`run_with_options`], whatever the
/// close handler says. Asynchronous (posted): the loop ends once the message
/// is processed.
pub fn quit() {
    QUIT_REQUESTED.with(|q| q.set(true));
    close_window();
}

/// Shows (`true`) or hides (`false`) the host window, without activating it.
pub fn show_window(show: bool) {
    #[cfg(not(windows))]
    let _ = show;
    #[cfg(windows)]
    {
    let Some(hwnd) = main_window() else { return };
    // SAFETY: plain window-state calls on the host's own window, from its thread.
    unsafe {
        let _ = ShowWindow(hwnd, if show { SW_SHOW } else { SW_HIDE });
    }
    }
}

/// Posted by [`resize_page`]: `wParam`/`lParam` are the page's width and height in hundredths of DIP.
#[cfg(windows)]
const WM_KUBUNO_RESIZE_PAGE: u32 = WM_APP + 0x4B58;

/// Resizes the open window `hwnd` (one of this thread's host windows) so its page area is
/// `width × height` DIP - WinForms' `ClientSize` set on a shown form. A floating panel's window
/// keeps its shadow margin around the page; the window keeps its top-left corner.
///
/// Posted, not sent: asked from an event handler, it runs inside the window's frame, while the
/// renderer still holds its buffers (they cannot be resized then); the window is resized once the
/// frame is done.
pub fn resize_page(hwnd: isize, width: f32, height: f32) {
    #[cfg(not(windows))]
    let _ = (hwnd, width, height);
    #[cfg(windows)]
    {
    let hundredths = |v: f32| (v.max(1.0) * 100.0).round() as usize;
    // SAFETY: a message posted to a window handle; a stale one makes the call fail.
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd as *mut core::ffi::c_void)),
            WM_KUBUNO_RESIZE_PAGE,
            WPARAM(hundredths(width)),
            LPARAM(hundredths(height) as isize),
        );
    }
    }
}

/// Shows (`true`, activating it) or hides (`false`) the host window `hwnd` (a raw `HWND` value) -
/// a form's `Visible`, for any window of the thread rather than the running one.
pub fn set_window_visible(hwnd: isize, visible: bool) {
    #[cfg(not(windows))]
    let _ = (hwnd, visible);
    // SAFETY: `ShowWindow` accepts any handle value; a stale one makes the call fail.
    #[cfg(windows)]
    unsafe {
        let _ = ShowWindow(HWND(hwnd as *mut core::ffi::c_void), if visible { SW_SHOW } else { SW_HIDE });
    }
}

/// Whether the window whose frame is running (else the thread's main host window) is on screen:
/// `false` while it is hidden (`start_hidden`, `Hide()`), `true` when there is no window at all.
/// A minimised window counts as shown. What a view reads to raise `Shown` only once its window has
/// actually been shown (a form started hidden gets `Load` from a frame run off screen).
pub fn window_visible() -> bool {
    #[cfg(not(windows))]
    return true;
    #[cfg(windows)]
    match main_window() {
        // SAFETY: a plain window-state query; a stale handle answers `false`.
        Some(hwnd) => unsafe { IsWindowVisible(hwnd).as_bool() },
        None => true,
    }
}

/// Shows the host window, restores it if minimised, and brings it to the
/// foreground - what a tray icon's "Show" does.
pub fn restore_and_focus() {
    #[cfg(windows)]
    {
    let Some(hwnd) = main_window() else { return };
    // SAFETY: plain window-state calls on the host's own window, from its thread.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let _ = SetForegroundWindow(hwnd);
    }
    }
}

/// Switches the host to `theme` before the next frame: the page ground, the
/// painter's palette, the immersive dark mode of the frame and (except under
/// `Chrome::Custom`) the DWM caption/border tint.
pub fn set_theme(theme: Theme) {
    PENDING_THEME.with(|t| *t.borrow_mut() = Some(theme));
    invalidate_main();
}

/// Replaces the renderer's font override before the next frame. The renderer,
/// the system visuals and the floating-surface windows are rebuilt, exactly as
/// on a DPI change.
pub fn set_font_override(font: Option<String>) {
    PENDING_FONT.with(|f| *f.borrow_mut() = Some(font));
    invalidate_main();
}

/// Runs `f` once with the main window, after it is created and set up (and
/// shown, unless `start_hidden`) and right before the message loop starts -
/// where a tray icon is added or a worker thread is handed the window to post
/// to. Register it before [`run_with_options`].
#[cfg(windows)]
pub fn on_ready(f: impl FnOnce(HWND) + 'static) {
    ON_READY.with(|r| *r.borrow_mut() = Some(Box::new(f)));
}

fn invalidate_main() {
    #[cfg(windows)]
    if let Some(hwnd) = main_window() {
        // SAFETY: invalidating a window handle is sound even if it has since
        // been destroyed (the call then simply fails).
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

fn has_pending_changes() -> bool {
    PENDING_THEME.with(|t| t.borrow().is_some()) || PENDING_FONT.with(|f| f.borrow().is_some())
}

/// Runs the [`on_message`] handlers of `args.msg`. `None` when none is
/// registered; otherwise `Some(result)` with the first handler's answer.
///
/// The handlers are moved OUT of the map while they run, so a handler may
/// register more (they are appended after it) or call anything else without
/// meeting a live `RefCell` borrow.
#[cfg(windows)]
fn dispatch_handlers(args: &MessageArgs) -> Option<Option<LRESULT>> {
    let mut taken = HANDLERS.with(|h| h.borrow_mut().remove(&args.msg))?;
    let mut result = None;
    for handler in taken.iter_mut() {
        if let Some(r) = handler(args) {
            result = Some(r);
            break;
        }
    }
    HANDLERS.with(|h| {
        let mut map = h.borrow_mut();
        let added = map.remove(&args.msg).unwrap_or_default();
        taken.extend(added);
        map.insert(args.msg, taken);
    });
    Some(result)
}

/// Asks the close handler whether `WM_CLOSE` may proceed. `true` when there is
/// none, or after [`quit`].
fn close_allowed() -> bool {
    if QUIT_REQUESTED.with(|q| q.get()) {
        return true;
    }
    let Some(mut handler) = CLOSE_HANDLER.with(|c| c.borrow_mut().take()) else {
        return true;
    };
    let proceed = handler();
    // Put it back unless it installed a replacement while running.
    CLOSE_HANDLER.with(|c| {
        let mut slot = c.borrow_mut();
        if slot.is_none() {
            *slot = Some(handler);
        }
    });
    proceed
}

/// The caller's per-frame paint callback, boxed so the host is not generic
/// over it - the message loop and the `GWLP_USERDATA` pointer both want a
/// concrete `Host` type, free of a closure type parameter.
#[cfg(windows)]
type PaintFn = Box<dyn FnMut(&dyn ControlCanvas, &Frame)>;

/// A paint callback that borrows from the caller of [`run_scoped`].
#[cfg(windows)]
type ScopedPaintFn<'a> = Box<dyn FnMut(&dyn ControlCanvas, &Frame) + 'a>;

/// A floating surface's one-shot painter, boxed for the same reason (see
/// [`OverlayReq`]).
type OverlayPaintFn = Box<dyn FnOnce(&dyn ControlCanvas)>;


thread_local! {
    /// Whether the page accepts dropped files (see [`accept_files`]).
    static ACCEPT_FILES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// What the last frame said about dropped files (read by the OLE drop target).
    static ACCEPT_FILES_LAST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether files dragged from the Explorer may be dropped on the window this frame; each drop then
/// arrives as [`InputEvent::FilesDropped`]. Call it every frame (a frame that does not refuses them).
/// A page that routes drags itself uses [`dnd`] instead.
pub fn accept_files(accept: bool) {
    ACCEPT_FILES.with(|a| a.set(accept));
    dnd::accept_drops(accept);
}


#[cfg(windows)]
mod win32;
#[cfg(windows)]
pub use win32::{notify_tab_out, open_window, run, run_scoped, run_with_chrome, run_with_options, screen_geometry, ScreenGeometry, WM_KUBUNO_KEY_MODS, WM_KUBUNO_TAB_OUT};
