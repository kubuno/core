//! The portable host: the framework's windows on `kubuno-desktop-platform` (milestone M4 of
//! PORTABLE-DESKTOP.md) - the Win32, X11, Wayland and AppKit backends behind one `Platform`.
//!
//! It is the host on Linux and macOS, and on Windows when `KUBUNO_HOST=platform` asks for it (the
//! Win32 host of `win32.rs` stays the default there: it carries what this one does not do yet -
//! OLE drag and drop, UI Automation, embedding in Visual Studio, DWM materials, floating panels and
//! host-rounded frames).
//!
//! The page sees exactly what the Win32 host gives it: the same [`Frame`], the same input queue
//! (`input`), the same floating surfaces ([`super::popup`], [`super::overlay`], each in a popup window
//! of its own that may overflow the window), the same Kubuno title band (`Chrome::Kubuno`, drawn by
//! the host; `Chrome::Custom`, drawn by the page; `Chrome::System` is shown as the Kubuno band, since
//! the window system draws no title bar for a Kubuno window outside Windows: client-side decorations,
//! identical on every desktop). Everything is painted by the portable renderer: the page is recorded
//! first, then rasterised - only the tiles that changed - straight into the frame buffer the backend
//! lends for the window (one buffer per window), whose changed rectangles it shows.
//!
//! Modal dialogs (`run_with_options` from a frame, `run_scoped`) run a nested
//! [`Platform::run_until`]: the owner keeps its last frame and gets no input until the dialog
//! closes, as on Windows.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use kubuno_desktop_gfx::Color;
use kubuno_desktop_platform::{self as platform, Event, MouseButton, Placement, Platform, PopupSpec, RectD, WindowId, WindowSpec};
use kubuno_desktop_raster::{Damage, RasterContext, Surface};
use kubuno_drive_desktop_app_controls::{Rect, TextFormats, Theme};

use super::input::{self, InputEvent, HWND};
use super::{
    caption, chrome, diagnostics, ht, paint_debug, window_tls, Chrome, Frame, HostOptions, Modifiers, OverlayReq, ScreenGeometry,
    TitleBar, WindowState, CAPTION_HOT, CONTENT_OFFSET, LAST_POPUPS, OVERLAYS, POINTER_AWAY, QUIT_REQUESTED, TITLE_BAR,
};
use crate::control::ControlCanvas;
use crate::system::Visuals;

/// The page's per-frame paint callback (see `super::run_with_options`).
pub(super) type PaintFn = Box<dyn FnMut(&dyn ControlCanvas, &Frame)>;

/// An error of the portable host (the window system could not be reached, a window not created).
#[derive(Debug, Clone)]
pub struct PortableHostError(pub String);

impl std::fmt::Display for PortableHostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PortableHostError {}

/// How a window's life relates to the loop (as in the Win32 host).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Main,
    Nested,
    Modeless,
}

/// Timer tokens of a window (`Event::Timer`): the kind in the high bits, a generation below.
const TOKEN_REPAINT: u64 = 1 << 60;
const TOKEN_WAKE: u64 = 2 << 60;
const TOKEN_TRIM: u64 = 3 << 60;
const TOKEN_KIND: u64 = 0xF << 60;

/// How long a window stays idle before the renderer's caches go (as in the Win32 host).
const IDLE_TRIM: Duration = Duration::from_secs(10);

/// The resize band inside the window's edge, in DIP (client-side decorations: the band is client area).
const RESIZE_BORDER: f32 = 5.0;

thread_local! {
    /// This UI thread's platform (one per thread, created with its first window).
    static PLATFORM: RefCell<Option<Platform>> = const { RefCell::new(None) };
    /// The windows of this thread, by id.
    static HOSTS: RefCell<HashMap<u64, Rc<RefCell<PHost>>>> = RefCell::new(HashMap::new());
    /// The windows this thread's main loop owns (closed with the main window).
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
}

/// Whether the portable host drives this thread's windows: always off Windows; on Windows when
/// `KUBUNO_HOST=platform` (checked once per process).
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn selected() -> bool {
    #[cfg(not(windows))]
    return true;
    #[cfg(windows)]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KUBUNO_HOST").is_ok_and(|v| v.trim().eq_ignore_ascii_case("platform")))
    }
}

/// Whether a portable window exists on this thread (the host functions of `super` then act on it).
pub(super) fn active() -> bool {
    ACTIVE.with(Cell::get)
}

fn platform() -> Result<Platform, PortableHostError> {
    PLATFORM.with(|p| {
        if let Some(p) = p.borrow().as_ref() {
            return Ok(p.clone());
        }
        let created = Platform::new().map_err(|e| PortableHostError(format!("the window system could not be reached: {e}")))?;
        tracing::info!("portable host on the {} backend", created.backend_name());
        *p.borrow_mut() = Some(created.clone());
        Ok(created)
    })
}

pub(super) fn current_platform() -> Option<Platform> {
    PLATFORM.with(|p| p.borrow().clone())
}

/// The handle a page sees for a portable window (`main_window()`, `Form::handle`): its platform id.
pub(super) fn handle_of(id: WindowId) -> HWND {
    HWND(id.0 as usize as *mut core::ffi::c_void)
}

fn id_of(handle: isize) -> WindowId {
    WindowId(handle as u64)
}

fn host_of(id: WindowId) -> Option<Rc<RefCell<PHost>>> {
    HOSTS.with(|h| h.borrow().get(&id.0).cloned())
}

/// A popup window that shows one floating surface; reused frame after frame while the surface keeps
/// its bounds and kind.
struct PPopup {
    id: WindowId,
    interactive: bool,
    /// Its bounds in the parent's client, device pixels (`x`, `y`, `w`, `h`).
    bounds_px: (i32, i32, u32, u32),
    /// It received its size (`Configured`): it may be drawn.
    configured: Rc<Cell<bool>>,
    damage: Damage,
    /// Used by the frame being painted.
    used: bool,
}

/// One portable window and everything the page's frames read and write.
struct PHost {
    id: WindowId,
    platform: Platform,
    role: Role,
    on_paint: PaintFn,
    theme: Theme,
    theme_gen: u64,
    formats: TextFormats,
    font_override: Option<String>,
    visuals: Visuals,
    raster: RasterContext,
    damage: Damage,
    title: String,
    chrome: Chrome,
    form: super::FormOptions,
    /// Physical size and scale, as configured.
    size_px: (u32, u32),
    scale: f32,
    mouse: (f32, f32),
    mouse_down: bool,
    right_down: bool,
    middle_down: bool,
    left_latch: bool,
    right_latch: bool,
    middle_latch: bool,
    release_in_flight: bool,
    dismiss_pending: bool,
    wheel: (f32, f32),
    click_count: u8,
    mods: Modifiers,
    window_focused: bool,
    maximized: bool,
    /// The window system draws its own caption buttons (macOS traffic lights): the host draws none.
    native_caption_buttons: bool,
    /// The pointer is on a resize border (its cursor is the border's, not the page's).
    in_border: bool,
    chrome_hot: Option<crate::window_chrome::Part>,
    chrome_pressed: Option<crate::window_chrome::Part>,
    caption_override: Option<(Color, Color)>,
    cursor: Option<platform::Cursor>,
    popups: Vec<PPopup>,
    /// A frame is being painted (a modal loop opened from it must not repaint this window).
    rendering: bool,
    repaint_due: Option<(Instant, u64)>,
    wake_due: Option<(Instant, u64)>,
    token: u64,
    closed: Rc<Cell<bool>>,
    capture: Option<std::path::PathBuf>,
    last_capture: Option<Instant>,
    stats: Option<std::path::PathBuf>,
    last_frame: Instant,
}

impl PHost {
    fn has_band(&self) -> bool {
        // Outside Windows the window system draws no title bar: `System` shows the Kubuno band too.
        matches!(self.chrome, Chrome::Kubuno | Chrome::System) && self.form.border_style.has_caption() && !self.form.full_screen
    }

    fn chrome_top(&self) -> f32 {
        if !self.has_band() {
            return 0.0;
        }
        let style = self.form.effective_chrome();
        if style.extend_content {
            0.0
        } else {
            style.band_height()
        }
    }

    fn chrome_context(&self, size: (f32, f32)) -> chrome::ChromeContext {
        // On a window system that draws its own caption buttons (macOS: the native traffic lights,
        // decision D3's exception), the host draws none of its own and shows no leading icon, and the
        // band reserves the traffic lights' leading strip so the title and the page's leading controls
        // start after them, never under them. The band still fills the whole window.
        let (buttons, has_icon) = if self.native_caption_buttons {
            (crate::window_chrome::SystemButtons::NONE, false)
        } else {
            (self.form.system_buttons(), self.form.icon.is_some() && self.form.chrome.show_icon)
        };
        let mut style = self.form.effective_chrome();
        if self.native_caption_buttons {
            style.leading_inset = crate::window_chrome::NATIVE_CAPTION_LEADING;
        }
        chrome::ChromeContext { style, bounds: Rect::new(0.0, 0.0, size.0, size.1), has_icon, buttons }
    }

    fn kubuno_layout(&self, size: (f32, f32)) -> Option<crate::window_chrome::ChromeLayout> {
        if !self.has_band() {
            return None;
        }
        let c = self.chrome_context(size);
        Some(crate::window_chrome::layout(&c.style, c.bounds, c.has_icon, c.buttons, chrome::declared_slots()))
    }

    fn size_dip(&self) -> (f32, f32) {
        (self.size_px.0 as f32 / self.scale, self.size_px.1 as f32 / self.scale)
    }

    fn grip_rect(&self, size: (f32, f32)) -> Option<Rect> {
        (self.has_band() && self.form.shows_grip() && !self.maximized).then(|| crate::window_chrome::grip_rect(super::frame::grip_bounds(Rect::new(0.0, 0.0, size.0, size.1), 0.0)))
    }

    /// The window-system hit test of client point `(x, y)` (DIP), as a Win32 `HT*` value.
    fn hit(&self, x: f32, y: f32) -> u32 {
        let size = self.size_dip();
        let border = (self.form.resizable() && !self.maximized && !self.form.full_screen).then_some(RESIZE_BORDER);
        if self.has_band() {
            let layout = self.kubuno_layout(size);
            let drag = chrome::drag_areas();
            TITLE_BAR.with(|t| chrome::hit_test(layout.as_ref(), &t.borrow(), &drag, size, x, y, border, self.grip_rect(size)))
        } else if self.chrome == Chrome::Custom {
            TITLE_BAR.with(|t| caption::custom_hit_test(&t.borrow(), size, x, y, border))
        } else {
            ht::HTCLIENT
        }
    }

    fn request_redraw(&self) {
        self.platform.request_redraw(self.id);
    }

    /// Arms a one-shot timer of `kind` in `ms`, unless one of that kind is due sooner.
    fn arm(&mut self, kind: u64, ms: u32) {
        let due = Instant::now() + Duration::from_millis(u64::from(ms.max(1)));
        let slot = if kind == TOKEN_REPAINT { self.repaint_due } else { self.wake_due };
        if slot.is_some_and(|(d, _)| d <= due) {
            return;
        }
        self.token = (self.token + 1) & !TOKEN_KIND;
        let token = kind | self.token;
        self.platform.set_timer(self.id, Duration::from_millis(u64::from(ms.max(1))), token);
        if kind == TOKEN_REPAINT {
            self.repaint_due = Some((due, token));
        } else {
            self.wake_due = Some((due, token));
        }
    }

    fn event(&mut self, e: &Event) {
        match *e {
            Event::Configured { width, height, scale, .. } => {
                let changed = (width, height) != self.size_px || (scale - self.scale).abs() > 0.001;
                if (scale - self.scale).abs() > 0.001 {
                    let old = (self.scale * 96.0) as u32;
                    self.visuals = Visuals::current(96.0 * scale * input::zoom());
                    chrome::push_event(chrome::WindowEvent::DpiChanged { old, new: (scale * 96.0) as u32 });
                }
                self.size_px = (width.max(1), height.max(1));
                self.scale = scale.max(0.1);
                if changed {
                    self.damage.invalidate();
                }
            }
            Event::Redraw { .. } => self.render(),
            Event::CloseRequested { .. } => self.close_requested(input::CloseReason::UserClosing),
            Event::Maximized { maximized, .. } => {
                self.maximized = maximized;
                self.request_redraw();
            }
            Event::Focus { focused, .. } => {
                self.window_focused = focused;
                if !focused {
                    self.dismiss_pending = true;
                }
                input::push(InputEvent::WindowFocus(focused));
                self.request_redraw();
            }
            Event::PointerMove { x, y, .. } => self.pointer_move(x, y),
            Event::PointerLeave { .. } => {
                if !self.mouse_down && !self.click_in_flight() {
                    self.mouse = (POINTER_AWAY, POINTER_AWAY);
                }
                self.set_chrome_hot(None);
                self.request_redraw();
            }
            Event::PointerButton { x, y, button, pressed, clicks, .. } => self.pointer_button(x, y, button, pressed, clicks, false),
            Event::Wheel { dx, dy, .. } => {
                self.wheel.0 += dx / super::WHEEL_NOTCH_DIP;
                self.wheel.1 += dy / super::WHEEL_NOTCH_DIP;
                self.request_redraw();
            }
            Event::Key { vk, pressed, repeat, mods, .. } => {
                self.mods = convert_mods(mods);
                input::push(InputEvent::Key { vk, down: pressed, repeat, mods: self.mods });
                self.request_redraw();
            }
            Event::Text { ref text, .. } => {
                let text: String = text.chars().filter(|c| !c.is_control()).collect();
                if !text.is_empty() {
                    input::push(InputEvent::Text(text));
                    self.request_redraw();
                }
            }
            Event::Preedit { ref text, cursor, .. } => {
                let caret = cursor.map_or_else(|| text.chars().count(), |b| text.get(..b.min(text.len())).map_or(0, |s| s.chars().count()));
                input::push(InputEvent::Composition { text: text.clone(), caret });
                self.request_redraw();
            }
            Event::Timer { token, .. } => match token & TOKEN_KIND {
                TOKEN_REPAINT if self.repaint_due.is_some_and(|(_, t)| t == token) => {
                    self.repaint_due = None;
                    self.request_redraw();
                }
                TOKEN_WAKE if self.wake_due.is_some_and(|(_, t)| t == token) => {
                    self.wake_due = None;
                    self.request_redraw();
                }
                TOKEN_TRIM if self.last_frame.elapsed() >= IDLE_TRIM => self.raster.trim(),
                _ => {}
            },
            Event::Woken { .. } => {
                input::wake_received(handle_of(self.id));
                self.request_redraw();
            }
            Event::PopupPlaced { .. } | Event::PopupDismissed { .. } => {}
        }
    }

    fn click_in_flight(&self) -> bool {
        self.left_latch || self.right_latch || self.middle_latch || self.release_in_flight
    }

    fn set_chrome_hot(&mut self, hot: Option<crate::window_chrome::Part>) {
        if hot != self.chrome_hot {
            self.chrome_hot = hot;
            let caption = hot.and_then(|p| match p {
                crate::window_chrome::Part::Minimize => Some(super::CaptionHot::Min),
                crate::window_chrome::Part::Maximize => Some(super::CaptionHot::Max),
                crate::window_chrome::Part::Close => Some(super::CaptionHot::Close),
                _ => None,
            });
            CAPTION_HOT.with(|c| c.set(caption));
            self.request_redraw();
        }
    }

    /// The caption part under `(x, y)` for a hit code (the Kubuno band's, or the custom bar's buttons).
    fn part_at(&self, code: u32, x: f32, y: f32) -> Option<crate::window_chrome::Part> {
        if let Some(layout) = self.kubuno_layout(self.size_dip()) {
            return chrome::part_of_ht(code, &layout, x, y);
        }
        match code {
            ht::HTMINBUTTON => Some(crate::window_chrome::Part::Minimize),
            ht::HTMAXBUTTON => Some(crate::window_chrome::Part::Maximize),
            ht::HTCLOSE => Some(crate::window_chrome::Part::Close),
            _ => None,
        }
    }

    fn pointer_move(&mut self, x: f32, y: f32) {
        // A drag keeps reporting to the page, wherever the pointer goes.
        if self.mouse_down {
            self.mouse = (x, y);
            self.request_redraw();
            return;
        }
        let code = self.hit(x, y);
        let edge = edge_of(code);
        self.in_border = edge.is_some();
        if let Some(edge) = edge {
            self.platform.set_cursor(self.id, edge.cursor());
            self.cursor = None;
        }
        match code {
            ht::HTCLIENT => {
                self.mouse = (x, y);
                self.set_chrome_hot(None);
            }
            _ => {
                // The title band and the borders are not the page's: its hover clears.
                self.mouse = (POINTER_AWAY, POINTER_AWAY);
                let part = self.part_at(code, x, y);
                self.set_chrome_hot(part);
                if edge.is_none() {
                    self.platform.set_cursor(self.id, platform::Cursor::Arrow);
                    self.cursor = Some(platform::Cursor::Arrow);
                }
            }
        }
        self.request_redraw();
    }

    /// A button; `page_only`: over a floating surface (never the band or a border).
    fn pointer_button(&mut self, x: f32, y: f32, button: MouseButton, pressed: bool, clicks: u8, page_only: bool) {
        if pressed && !self.mouse_down && !page_only {
            let code = self.hit(x, y);
            if code != ht::HTCLIENT {
                self.chrome_press(code, x, y, button, clicks);
                return;
            }
        }
        if !pressed && button == MouseButton::Left {
            if let Some(part) = self.chrome_pressed.take() {
                let code = self.hit(x, y);
                if self.part_at(code, x, y) == Some(part) {
                    self.chrome_click(part);
                }
                self.request_redraw();
                return;
            }
        }
        self.mouse = (x, y);
        match (button, pressed) {
            (MouseButton::Left, true) => {
                self.mouse_down = true;
                self.left_latch = true;
                self.click_count = clicks.clamp(1, 3);
            }
            (MouseButton::Left, false) => {
                self.mouse_down = false;
                self.release_in_flight = true;
            }
            (MouseButton::Right, true) => {
                self.right_down = true;
                self.right_latch = true;
            }
            (MouseButton::Right, false) => {
                self.right_down = false;
                self.release_in_flight = true;
            }
            (MouseButton::Middle, true) => {
                self.middle_down = true;
                self.middle_latch = true;
            }
            (MouseButton::Middle, false) => {
                self.middle_down = false;
                self.release_in_flight = true;
            }
        }
        self.request_redraw();
    }

    /// A press outside the page: the title band moves the window (a double click maximises), a border
    /// resizes it, a caption button is pressed (it acts on release), a right press opens the window menu.
    fn chrome_press(&mut self, code: u32, x: f32, y: f32, button: MouseButton, clicks: u8) {
        if let Some(edge) = edge_of(code) {
            if button == MouseButton::Left {
                self.platform.begin_resize(self.id, edge);
            }
            return;
        }
        match (code, button) {
            (ht::HTCAPTION | ht::HTSYSMENU, MouseButton::Left) => {
                if clicks >= 2 {
                    chrome::push_event(chrome::WindowEvent::TitleBarDoubleClick);
                    if self.form.resizable() && self.form.maximize_box {
                        let m = self.platform.is_maximized(self.id);
                        self.platform.set_maximized(self.id, !m);
                    }
                    self.request_redraw();
                } else {
                    self.platform.begin_move(self.id);
                }
            }
            (ht::HTCAPTION | ht::HTSYSMENU, MouseButton::Right) => self.platform.show_window_menu(self.id, x, y),
            (_, MouseButton::Left) => {
                self.chrome_pressed = self.part_at(code, x, y);
                self.request_redraw();
            }
            _ => {}
        }
    }

    fn chrome_click(&mut self, part: crate::window_chrome::Part) {
        use crate::window_chrome::Part;
        match part {
            Part::Minimize => self.platform.minimize(self.id),
            Part::Maximize => {
                let m = self.platform.is_maximized(self.id);
                self.platform.set_maximized(self.id, !m);
            }
            Part::Close => self.close_requested(input::CloseReason::UserClosing),
            Part::Help => {
                chrome::push_event(chrome::WindowEvent::HelpButtonClicked);
                self.request_redraw();
            }
            Part::Command(i) => {
                if let Some(c) = self.form.chrome.commands.get(i) {
                    chrome::push_event(chrome::WindowEvent::CaptionButtonClick(c.id.clone()));
                    self.request_redraw();
                }
            }
        }
    }

    /// `WM_CLOSE`: the close handler decides, a page that defers closing gets the request as an event,
    /// otherwise the window goes.
    fn close_requested(&mut self, reason: input::CloseReason) {
        if !super::close_allowed() {
            return;
        }
        if input::close_deferred() && !QUIT_REQUESTED.with(|q| q.get()) {
            input::queue_close_request(reason);
            self.request_redraw();
            return;
        }
        self.closed.set(true);
    }

    fn render(&mut self) {
        if self.rendering {
            // A modal loop opened from this frame: this window keeps its last frame.
            self.request_redraw();
            return;
        }
        self.rendering = true;
        if self.native_caption_buttons && self.has_band() {
            // The window system's own caption buttons sit vertically centred in our band, whatever its height.
            self.platform.set_native_caption_band(self.id, self.form.effective_chrome().band_height());
        }
        self.render_frame();
        self.rendering = false;
        if input::unconsumed_close_request().is_some() {
            super::quit();
        }
    }

    fn apply_pending(&mut self) {
        let (generation, shared) = super::thread_theme();
        let shared = if generation != self.theme_gen {
            self.theme_gen = generation;
            shared
        } else {
            None
        };
        if let Some(theme) = super::PENDING_THEME.with(|t| t.borrow_mut().take()).or(shared) {
            self.theme = theme;
            self.damage.invalidate();
        }
        if let Some(font) = super::PENDING_FONT.with(|f| f.borrow_mut().take()) {
            super::CURRENT_FONT.with(|f| *f.borrow_mut() = font.clone());
            self.formats = TextFormats::new(font.as_deref());
            self.font_override = font;
            self.damage.invalidate();
        }
    }

    fn render_frame(&mut self) {
        self.apply_pending();
        let (w, h) = self.size_px;
        let scale = self.scale * input::zoom();
        if !self.visuals.matches_dpi(96.0 * scale) {
            self.visuals = Visuals::current(96.0 * scale);
        }
        let dismiss = std::mem::take(&mut self.dismiss_pending);
        input::begin_frame();
        CONTENT_OFFSET.with(|c| c.set((0.0, 0.0)));
        let wheel = std::mem::take(&mut self.wheel);
        let mouse_down = self.mouse_down || std::mem::take(&mut self.left_latch);
        let right_down = self.right_down || std::mem::take(&mut self.right_latch);
        let middle_down = self.middle_down || std::mem::take(&mut self.middle_latch);
        if !mouse_down && !right_down && !middle_down {
            self.release_in_flight = false;
        }
        let size = (w as f32 / scale, h as f32 / scale);
        let geometry = self.platform.screen_geometry(self.id);
        let origin = geometry.and_then(|g| g.client_origin).unwrap_or((0.0, 0.0));
        let work = geometry.map_or((0.0, 0.0, size.0, size.1), |g| (g.work_area.x, g.work_area.y, g.work_area.right(), g.work_area.bottom()));
        let chrome_top = self.chrome_top();
        let frame = Frame {
            size,
            mouse: self.mouse,
            mouse_down,
            right_down,
            middle_down,
            dismiss,
            scale,
            client_origin: origin,
            work_area: work,
            chrome_top,
            mods: self.mods,
            wheel,
            click_count: self.click_count,
            window_focused: self.window_focused,
        };
        let ground = self.theme.window_background;
        let started = Instant::now();
        let band_ctx = self.has_band().then(|| {
            let mut c = self.chrome_context(size);
            if let Some((band, ink)) = self.caption_override {
                c.style.background = Some(band);
                c.style.foreground = Some(ink);
            }
            c
        });
        let maximized = self.maximized;
        let grip = self.grip_rect(size);
        let title = self.title.clone();
        let icon_glyph = self.form.icon.as_deref().and_then(kubuno_drive_desktop_app_controls::icon_name);
        let (chrome_hot, chrome_pressed) = (self.chrome_hot, self.chrome_pressed);
        let mut new_caption = self.caption_override;
        let stats;
        {
            let PHost { raster, formats, visuals, theme, on_paint, damage, platform, id, form, capture, last_capture, .. } = self;
            let painter = crate::raster::RasterPainter::recording(raster, (w, h), scale, theme, formats, visuals);
            painter.clear(ground);
            painter.set_ground(ground);
            TITLE_BAR.with(|t| *t.borrow_mut() = TitleBar::default());
            chrome::begin_frame(band_ctx.clone());
            input::set_band_ink(new_caption.map(|(_, ink)| ink).or(form.chrome.foreground));
            if let Some(c) = &band_ctx {
                let l = crate::window_chrome::layout(&c.style, c.bounds, c.has_icon, c.buttons, Default::default());
                crate::window_chrome::paint_band(&painter, &c.style, &l);
            }
            paint_debug::begin_frame();
            let start_ms = input::now_ms();
            let paint_start = Instant::now();
            diagnostics::run_frame(|| on_paint(&painter, &frame));
            paint_debug::record_frame(start_ms, paint_start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64);
            if let Some(c) = &band_ctx {
                let colors = input::frame_caption_colors();
                let mut style = c.style.clone();
                if let Some((band, ink)) = colors {
                    style.background = Some(band);
                    style.foreground = Some(ink);
                } else if new_caption.is_some() {
                    style.background = form.chrome.background;
                    style.foreground = form.chrome.foreground;
                }
                if colors != new_caption {
                    new_caption = colors;
                    input::request_repaint_after(1);
                }
                let layout = crate::window_chrome::layout(&style, c.bounds, c.has_icon, c.buttons, chrome::declared_slots());
                let icon = match icon_glyph {
                    Some(glyph) => crate::window_chrome::ChromeIcon::Glyph(glyph),
                    None => crate::window_chrome::ChromeIcon::None,
                };
                let state = crate::window_chrome::ChromeState { hot: chrome_hot, pressed: chrome_pressed, maximized };
                crate::window_chrome::paint_caption(&painter, &style, &layout, &title, icon, state);
            }
            if let Some(g) = grip {
                let hot = g.contains(frame.mouse.0, frame.mouse.1);
                crate::window_chrome::paint_grip(&painter, super::frame::grip_bounds(Rect::new(0.0, 0.0, size.0, size.1), 0.0), hot);
            }
            if paint_debug::paint(&painter, size, input::now_ms()) {
                input::request_repaint_after(16);
            }
            // The frame is recorded: the backend lends the window's buffer only to rasterise it.
            let mut result = None;
            let capture_due = last_capture.is_none_or(|t| t.elapsed() >= Duration::from_millis(400));
            let want_capture = capture.is_some() && capture_due;
            let mut held_back = false;
            let mut captured = None;
            platform.draw(*id, w, h, &mut |fb| {
                if fb.fresh {
                    damage.invalidate();
                }
                let surface = Surface { data: fb.data, width: fb.width, height: fb.height, stride: fb.stride, bgra: fb.bgra };
                result = Some(painter.finish_into(surface, Some(damage)));
                held_back = capture.is_some() && !capture_due && !damage.dirty.is_empty();
                if want_capture && !damage.dirty.is_empty() {
                    captured = Some(to_rgba(fb.data, fb.width, fb.height, fb.stride, fb.bgra));
                }
                damage.dirty.iter().map(|r| platform::PixelRect::new(r.x0, r.y0, r.x1, r.y1)).collect()
            });
            if held_back {
                // A changed frame the capture's rate limit skipped: paint again so the file ends on the final state.
                damage.invalidate();
                input::request_repaint_after(420);
            }
            if let (Some(path), Some(rgba)) = (capture.as_ref(), captured) {
                write_capture(path, w, h, &rgba);
                *last_capture = Some(Instant::now());
            }
            stats = result;
        }
        self.caption_override = new_caption;
        let main_ms = started.elapsed().as_secs_f64() * 1000.0;
        self.render_overlays(scale);
        if let (Some(path), Some(s)) = (self.stats.as_ref(), stats) {
            let total = started.elapsed().as_secs_f64() * 1000.0;
            let line = format!(
                "{} {total:.3} {:.3} {:.3} main {main_ms:.3} {}/{} {}\n",
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis()),
                s.record_ms,
                s.raster_ms,
                s.dirty_tiles,
                s.tiles,
                s.threads
            );
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = f.write_all(line.as_bytes());
            }
        }
        self.last_frame = Instant::now();
        self.platform.set_timer(self.id, IDLE_TRIM + Duration::from_millis(50), TOKEN_TRIM);
        self.apply_frame_requests();
    }

    /// The floating surfaces the frame asked for, each in a popup window placed in the parent's
    /// client coordinates (`Placement::At`) and painted by the renderer like the window itself.
    fn render_overlays(&mut self, scale: f32) {
        let reqs: Vec<OverlayReq> = OVERLAYS.with(|o| o.borrow_mut().drain(..).collect());
        LAST_POPUPS.with(|l| *l.borrow_mut() = reqs.iter().filter(|r| r.interactive).map(|r| r.bounds).collect());
        for p in &mut self.popups {
            p.used = false;
        }
        for req in reqs {
            let b = req.bounds;
            let px = ((b.left * scale).round() as i32, (b.top * scale).round() as i32);
            let size = (((b.right - b.left) * scale).round().max(1.0) as u32, ((b.bottom - b.top) * scale).round().max(1.0) as u32);
            let bounds_px = (px.0, px.1, size.0, size.1);
            let index = match self.popups.iter().position(|p| !p.used && p.interactive == req.interactive && p.bounds_px == bounds_px) {
                Some(i) => i,
                None => match self.open_popup(&req, bounds_px, scale) {
                    Some(p) => {
                        self.popups.push(p);
                        self.popups.len() - 1
                    }
                    None => continue,
                },
            };
            let popup = &mut self.popups[index];
            popup.used = true;
            if !popup.configured.get() {
                continue;
            }
            let painter = crate::raster::RasterPainter::recording(&self.raster, size, scale, &self.theme, &self.formats, &self.visuals);
            painter.clear(Color::TRANSPARENT);
            painter.set_ground(Color::TRANSPARENT);
            (req.paint)(&painter);
            let damage = &mut popup.damage;
            let capture = self.capture.as_ref().map(|p| p.with_extension("popup.png"));
            self.platform.draw(popup.id, size.0, size.1, &mut |fb| {
                if fb.fresh {
                    damage.invalidate();
                }
                let surface = Surface { data: fb.data, width: fb.width, height: fb.height, stride: fb.stride, bgra: fb.bgra };
                painter.finish_into(surface, Some(damage));
                if let Some(path) = capture.as_ref().filter(|_| !damage.dirty.is_empty()) {
                    write_capture(path, fb.width, fb.height, &to_rgba(fb.data, fb.width, fb.height, fb.stride, fb.bgra));
                }
                damage.dirty.iter().map(|r| platform::PixelRect::new(r.x0, r.y0, r.x1, r.y1)).collect()
            });
        }
        // Surfaces not asked for this frame go.
        let platform = self.platform.clone();
        self.popups.retain(|p| {
            if !p.used {
                platform.close(p.id);
            }
            p.used
        });
    }

    fn open_popup(&self, req: &OverlayReq, bounds_px: (i32, i32, u32, u32), scale: f32) -> Option<PPopup> {
        let b = req.bounds;
        let spec = PopupSpec {
            parent: self.id,
            anchor: RectD::new(bounds_px.0 as f32 / scale, bounds_px.1 as f32 / scale, 1.0, 1.0),
            width: (b.right - b.left).max(1.0),
            height: (b.bottom - b.top).max(1.0),
            placement: Placement::At,
            grab: req.interactive,
        };
        let placed = Rc::new(Cell::new((spec.anchor.x, spec.anchor.y)));
        let configured = Rc::new(Cell::new(false));
        let (p2, c2) = (placed, configured.clone());
        let parent = self.id;
        let interactive = req.interactive;
        let made = self.platform.create_popup(&spec, move |p, e| popup_event(p, parent, interactive, &p2, &c2, e));
        match made {
            Ok(id) => Some(PPopup { id, interactive: req.interactive, bounds_px, configured, damage: Damage::new(), used: true }),
            Err(e) => {
                tracing::warn!("a floating surface could not be opened: {e}");
                None
            }
        }
    }

    /// Applies what the frame asked for: the cursor, the next repaint, a wake-up, a new `Form`.
    fn apply_frame_requests(&mut self) {
        if let Some(form) = super::form::take_pending() {
            if form != self.form {
                if form.title != self.form.title {
                    if let Some(t) = &form.title {
                        self.title = t.clone();
                        self.platform.set_title(self.id, t);
                    }
                }
                if form.full_screen != self.form.full_screen {
                    self.platform.set_fullscreen(self.id, form.full_screen);
                }
                if let Some((w, h)) = form.min_client_size {
                    self.platform.set_min_size(self.id, w, h + self.chrome_top());
                }
                caption::set_buttons(super::form::caption_buttons(&form));
                self.form = form;
                self.request_redraw();
            }
        }
        // The page's cursor, unless the pointer is on the window's own border or band.
        if !self.in_border {
            let wanted = cursor_of(input::frame_cursor());
            if self.cursor != Some(wanted) && self.mouse.0 > POINTER_AWAY {
                self.cursor = Some(wanted);
                self.platform.set_cursor(self.id, wanted);
                for p in &self.popups {
                    self.platform.set_cursor(p.id, wanted);
                }
            }
        }
        if let Some(ms) = input::take_repaint_after() {
            self.arm(TOKEN_REPAINT, ms);
        }
        if let Some(ms) = input::take_wake_after() {
            self.arm(TOKEN_WAKE, ms);
        }
        // An IME's candidate window goes near the pointer until the page tells where its caret is.
        if let Some(area) = super::take_ime_area() {
            self.platform.set_ime_area(self.id, Some(RectD::new(area.left, area.top, (area.right - area.left).max(1.0), (area.bottom - area.top).max(1.0))));
        }
        let accept = super::ACCEPT_FILES.with(|a| a.replace(false));
        super::ACCEPT_FILES_LAST.with(|a| a.set(accept));
        let _ = super::dnd::take_accept();
    }
}

/// A popup window's events: its pointer is reported to the window that opened it, in that window's
/// client coordinates (the page hit-tests the surface with the rectangles it placed it with).
fn popup_event(p: &Platform, parent: WindowId, interactive: bool, placed: &Cell<(f32, f32)>, configured: &Cell<bool>, e: &Event) {
    match *e {
        Event::PopupPlaced { x, y, .. } => placed.set((x, y)),
        Event::Configured { .. } => {
            let first = !configured.replace(true);
            if first {
                p.request_redraw(parent);
            }
        }
        // The surface is painted by its parent's frame.
        Event::Redraw { .. } => p.request_redraw(parent),
        _ => {}
    }
    if !interactive {
        return;
    }
    let Some(host) = host_of(parent) else { return };
    let _state = window_tls::enter(handle_of(parent));
    let (ox, oy) = placed.get();
    let mapped = match *e {
        Event::PointerMove { x, y, .. } => Some(Event::PointerMove { window: parent, x: x + ox, y: y + oy }),
        Event::PointerButton { x, y, button, pressed, clicks, .. } => Some(Event::PointerButton { window: parent, x: x + ox, y: y + oy, button, pressed, clicks }),
        Event::Wheel { dx, dy, .. } => Some(Event::Wheel { window: parent, dx, dy }),
        Event::Key { .. } | Event::Text { .. } | Event::Preedit { .. } => Some(retarget(e, parent)),
        Event::PopupDismissed { .. } => {
            if let Ok(mut h) = host.try_borrow_mut() {
                h.dismiss_pending = true;
                h.request_redraw();
            }
            None
        }
        _ => None,
    };
    if let Some(ev) = mapped {
        if let Ok(mut h) = host.try_borrow_mut() {
            match ev {
                // Over a surface, the pointer is the page's (no band, no border there).
                Event::PointerMove { x, y, .. } => {
                    h.mouse = (x, y);
                    h.request_redraw();
                }
                Event::PointerButton { x, y, button, pressed, clicks, .. } => {
                    h.chrome_pressed = None;
                    h.pointer_button(x, y, button, pressed, clicks, true);
                }
                other => h.event(&other),
            }
        }
    }
}

/// `e` addressed to `window` instead.
fn retarget(e: &Event, window: WindowId) -> Event {
    match e.clone() {
        Event::Key { vk, pressed, repeat, mods, .. } => Event::Key { window, vk, pressed, repeat, mods },
        Event::Text { text, .. } => Event::Text { window, text },
        Event::Preedit { text, cursor, .. } => Event::Preedit { window, text, cursor },
        other => other,
    }
}

fn convert_mods(m: platform::Modifiers) -> Modifiers {
    Modifiers { ctrl: m.ctrl, shift: m.shift, alt: m.alt, meta: m.meta }
}

fn edge_of(code: u32) -> Option<platform::Edge> {
    use platform::Edge;
    Some(match code {
        ht::HTLEFT => Edge::Left,
        ht::HTRIGHT => Edge::Right,
        ht::HTTOP => Edge::Top,
        ht::HTBOTTOM => Edge::Bottom,
        ht::HTTOPLEFT => Edge::TopLeft,
        ht::HTTOPRIGHT => Edge::TopRight,
        ht::HTBOTTOMLEFT => Edge::BottomLeft,
        ht::HTBOTTOMRIGHT => Edge::BottomRight,
        _ => return None,
    })
}

fn cursor_of(c: input::Cursor) -> platform::Cursor {
    use input::Cursor as C;
    use platform::Cursor as P;
    match c {
        C::Arrow => P::Arrow,
        C::IBeam => P::IBeam,
        C::Hand => P::Hand,
        C::ResizeEW => P::SizeWE,
        C::ResizeNS => P::SizeNS,
        C::ResizeNWSE => P::SizeNWSE,
        C::ResizeNESW => P::SizeNESW,
        C::Move => P::Move,
        C::NotAllowed => P::NotAllowed,
        C::Wait => P::Wait,
        C::Crosshair => P::Crosshair,
    }
}

/// A frame buffer's rows as tightly packed RGBA (for a PNG capture).
fn to_rgba(data: &[u8], width: u32, height: u32, stride: usize, bgra: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(width as usize * height as usize * 4);
    for row in data.chunks(stride).take(height as usize) {
        for px in row[..width as usize * 4].as_chunks::<4>().0 {
            if bgra {
                out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            } else {
                out.extend_from_slice(px);
            }
        }
    }
    out
}

/// `KUBUNO_CAPTURE_FRAME=<file.png>`: the window's last presented frame (the parity comparisons and
/// the systems where a screenshot tool cannot run read it).
fn write_capture(path: &std::path::Path, width: u32, height: u32, rgba: &[u8]) {
    match kubuno_desktop_raster::encode_png(width, height, rgba) {
        Ok(png) => {
            if let Err(e) = std::fs::write(path, png) {
                tracing::warn!("frame capture {}: {e}", path.display());
            }
        }
        Err(e) => tracing::warn!("frame capture {}: {e}", path.display()),
    }
}

/// Creates a portable window for `opts` (see `super::run_with_options`).
fn create(opts: HostOptions, on_paint: PaintFn, role: Role) -> Result<(WindowId, Rc<Cell<bool>>), PortableHostError> {
    let HostOptions { title, width, height, theme, chrome, font_override, start_hidden, fit_work_area, client_size, diagnostics: with_diagnostics, form, owner, modal, .. } = opts;
    let title = form.title.clone().unwrap_or(title);
    let first_window = !window_tls::in_window() && role != Role::Modeless;
    if with_diagnostics {
        diagnostics::install(&diagnostics::exe_name(), true);
    }
    if first_window {
        diagnostics::set_display_name(&title);
    }
    diagnostics::name_ui_thread();
    let platform = platform()?;
    if first_window {
        // The application menu of a window system that has one (macOS) carries the app's name, not the executable's.
        platform.set_app_name(&diagnostics::display_name().unwrap_or_else(|| title.clone()));
    }
    let buttons = super::form::caption_buttons(&form);
    let font = font_override.clone();
    window_tls::prepare_next(first_window, move |mut state| {
        state.current_font = font;
        state.quit_requested = false;
        state.with_caption_buttons(buttons)
    });
    let chrome = if chrome == Chrome::System { Chrome::Kubuno } else { chrome };
    let host_probe = PHost::band_height_for(&form, chrome);
    let (mut w, mut h) = (width.max(1) as f32, height.max(1) as f32);
    if client_size {
        h += host_probe;
    }
    let mut spec = WindowSpec::new(title.clone(), w, h);
    spec.resizable = form.resizable();
    if let Some((mw, mh)) = form.min_client_size {
        spec.min_width = mw;
        spec.min_height = mh + host_probe;
    } else {
        spec.min_width = spec.min_width.min(w);
        spec.min_height = spec.min_height.min(h);
    }
    spec.owner = owner.filter(|o| *o != 0).map(id_of).filter(|o| host_of(*o).is_some());
    spec.modal = modal;
    spec.visible = !start_hidden;
    let closed = Rc::new(Cell::new(false));
    let slot: Rc<RefCell<Option<Rc<RefCell<PHost>>>>> = Rc::new(RefCell::new(None));
    let slot2 = slot.clone();
    let handler = move |_p: &Platform, e: &Event| {
        let Some(host) = slot2.borrow().clone() else { return };
        let Ok(id) = host.try_borrow().map(|h| h.id) else { return };
        let _state = window_tls::enter(handle_of(id));
        let Ok(mut h) = host.try_borrow_mut() else { return };
        h.event(e);
        // A modeless window has no loop of its own: it goes as soon as its close went through.
        let gone = h.role == Role::Modeless && h.closed.get();
        drop(h);
        if gone {
            if let Some(p) = current_platform() {
                destroy(&p, id);
            }
        }
    };
    let id = match platform.create_window(&spec, handler) {
        Ok(id) => id,
        Err(e) => {
            window_tls::discard_next();
            return Err(PortableHostError(format!("the window could not be created: {e}")));
        }
    };
    // Fit the work area when asked (the platform knows it once the window exists, where it can tell).
    if fit_work_area {
        if let Some(g) = platform.screen_geometry(id) {
            let (fw, fh) = (w.min(g.work_area.w), h.min(g.work_area.h));
            if (fw, fh) != (w, h) {
                w = fw;
                h = fh;
                platform.set_size(id, w, h);
            }
        }
    }
    note_visible(id, spec.visible);
    let guard = window_tls::enter(handle_of(id));
    input::set_main_hwnd(handle_of(id));
    input::register_waker(handle_of(id), platform.waker(id, 0));
    let host = PHost {
        id,
        platform: platform.clone(),
        role,
        on_paint,
        theme,
        theme_gen: super::thread_theme().0,
        formats: TextFormats::new(font_override.as_deref()),
        font_override,
        visuals: Visuals::current(96.0),
        raster: RasterContext::new(),
        damage: Damage::new(),
        title: title.clone(),
        chrome,
        form: form.clone(),
        size_px: (1, 1),
        scale: 1.0,
        mouse: (POINTER_AWAY, POINTER_AWAY),
        mouse_down: false,
        right_down: false,
        middle_down: false,
        left_latch: false,
        right_latch: false,
        middle_latch: false,
        release_in_flight: false,
        dismiss_pending: false,
        wheel: (0.0, 0.0),
        click_count: 0,
        mods: Modifiers::NONE,
        window_focused: true,
        maximized: false,
        native_caption_buttons: platform.capabilities().native_caption_buttons,
        in_border: false,
        chrome_hot: None,
        chrome_pressed: None,
        caption_override: None,
        cursor: None,
        popups: Vec::new(),
        rendering: false,
        repaint_due: None,
        wake_due: None,
        token: 0,
        closed: closed.clone(),
        capture: std::env::var_os("KUBUNO_CAPTURE_FRAME").filter(|p| !p.is_empty()).map(Into::into).filter(|_| role == Role::Main),
        last_capture: None,
        stats: std::env::var_os("KUBUNO_RASTER_STATS").filter(|p| !p.is_empty()).map(Into::into).filter(|_| role == Role::Main),
        last_frame: Instant::now(),
    };
    let host = Rc::new(RefCell::new(host));
    *slot.borrow_mut() = Some(host.clone());
    HOSTS.with(|h| h.borrow_mut().insert(id.0, host));
    ACTIVE.with(|a| a.set(true));
    match form.window_state {
        WindowState::Maximized => platform.set_maximized(id, true),
        WindowState::Minimized => platform.minimize(id),
        WindowState::Normal => {}
    }
    if form.full_screen {
        platform.set_fullscreen(id, true);
    }
    platform.request_redraw(id);
    drop(guard);
    Ok((id, closed))
}

impl PHost {
    /// The band height a window with `form` under `chrome` reserves (before the window exists).
    fn band_height_for(form: &super::FormOptions, chrome: Chrome) -> f32 {
        let band = matches!(chrome, Chrome::Kubuno | Chrome::System) && form.border_style.has_caption() && !form.full_screen;
        if !band {
            return 0.0;
        }
        let style = form.effective_chrome();
        if style.extend_content {
            0.0
        } else {
            style.band_height()
        }
    }
}

/// Destroys window `id` and forgets its host.
fn destroy(platform: &Platform, id: WindowId) {
    let host = HOSTS.with(|h| h.borrow_mut().remove(&id.0));
    if let Some(host) = &host {
        if let Ok(h) = host.try_borrow() {
            for p in &h.popups {
                platform.close(p.id);
            }
        }
    }
    platform.close(id);
    input::window_destroyed(handle_of(id));
    window_tls::destroyed(handle_of(id));
    if HOSTS.with(|h| h.borrow().is_empty()) {
        ACTIVE.with(|a| a.set(false));
    }
}

/// `super::run_with_options` on the portable host.
pub(super) fn run_boxed(opts: HostOptions, on_paint: PaintFn) -> Result<(), PortableHostError> {
    let role = if window_tls::in_window() { Role::Nested } else { Role::Main };
    let (id, closed) = create(opts, on_paint, role)?;
    let platform = platform()?;
    {
        let p = platform.clone();
        let c = closed.clone();
        platform.run_until(move || c.get() || !p.is_open(id));
    }
    destroy(&platform, id);
    if role == Role::Main {
        // The main window is gone: the thread's other windows go with it.
        let others: Vec<u64> = HOSTS.with(|h| h.borrow().keys().copied().collect());
        for other in others {
            destroy(&platform, WindowId(other));
        }
        crate::styled::release_images();
        crate::icon_image::release();
    }
    Ok(())
}

/// `super::open_window` on the portable host: no loop of its own.
pub(super) fn open_window(opts: HostOptions, on_paint: PaintFn) -> Result<HWND, PortableHostError> {
    let (id, _closed) = create(opts, on_paint, Role::Modeless)?;
    Ok(handle_of(id))
}

/// Where a portable window is on screen (`super::screen_geometry`).
pub(super) fn screen_geometry(handle: isize) -> Option<ScreenGeometry> {
    let platform = current_platform()?;
    let id = id_of(handle);
    if !platform.is_open(id) {
        return None;
    }
    let (w, h, scale) = platform.size(id);
    let g = platform.screen_geometry(id);
    let client = (w as f32 / scale.max(0.1), h as f32 / scale.max(0.1));
    let origin = g.and_then(|g| g.client_origin).unwrap_or((0.0, 0.0));
    let work = g.map_or((0.0, 0.0, client.0, client.1), |g| (g.work_area.x, g.work_area.y, g.work_area.right(), g.work_area.bottom()));
    Some(ScreenGeometry { scale, client_origin: origin, client_size: client, work_area: work })
}

/// `WM_CLOSE` posted to a portable window (`close_window`, `request_close`, `quit`).
pub(super) fn post_close(handle: isize, reason: input::CloseReason) {
    let Some(platform) = current_platform() else { return };
    let id = id_of(handle);
    if let Some(host) = host_of(id) {
        if let Ok(mut h) = host.try_borrow_mut() {
            h.close_requested(reason);
            return;
        }
    }
    // The window is busy (the close was asked from its own frame): delivered as an event.
    let _ = reason;
    platform.inject(Event::CloseRequested { window: id });
}

/// Repaints a portable window (`set_theme`, `set_font_override`, `set_theme_all`).
pub(super) fn invalidate(handle: Option<isize>) {
    let Some(platform) = current_platform() else { return };
    match handle {
        Some(h) => platform.request_redraw(id_of(h)),
        None => {
            let ids: Vec<u64> = HOSTS.with(|h| h.borrow().keys().copied().collect());
            for id in ids {
                platform.request_redraw(WindowId(id));
            }
        }
    }
}

/// Shows or hides a portable window.
pub(super) fn set_visible(handle: isize, visible: bool) {
    note_visible(id_of(handle), visible);
    if let Some(platform) = current_platform() {
        platform.set_visible(id_of(handle), visible);
        if visible {
            platform.request_redraw(id_of(handle));
        }
    }
}

/// Restores and brings a portable window to the front.
pub(super) fn activate(handle: isize) {
    if let Some(platform) = current_platform() {
        platform.set_visible(id_of(handle), true);
        platform.activate(id_of(handle));
    }
}

/// Resizes a portable window's page area (`resize_page`).
pub(super) fn resize_page(handle: isize, width: f32, height: f32) {
    let Some(platform) = current_platform() else { return };
    let id = id_of(handle);
    let band = host_of(id).and_then(|h| h.try_borrow().ok().map(|h| h.chrome_top())).unwrap_or(0.0);
    platform.set_size(id, width.max(1.0), height.max(1.0) + band);
}

thread_local! {
    /// The portable windows hidden by the application (`set_visible(false)`, `start_hidden`).
    static HIDDEN: RefCell<std::collections::HashSet<u64>> = RefCell::new(std::collections::HashSet::new());
}

/// Whether portable window `handle` is shown (not hidden by the application).
pub(super) fn window_visible(handle: isize) -> bool {
    !HIDDEN.with(|h| h.borrow().contains(&id_of(handle).0))
}

fn note_visible(id: WindowId, visible: bool) {
    HIDDEN.with(|h| {
        let mut h = h.borrow_mut();
        if visible {
            h.remove(&id.0);
        } else {
            h.insert(id.0);
        }
    });
}

/// Runs the host's event loop, nested, until `done()` (windows keep painting; input to the other windows is not
/// filtered, as for any worker the UI waits for), after calling `start` with a thread-safe wake-up for that loop:
/// a worker thread calls it when its answer is ready. `false` (nothing run) when no portable window exists on
/// this thread.
#[cfg_attr(windows, allow(dead_code))]
pub(super) fn wait_for(start: impl FnOnce(std::sync::Arc<dyn Fn() + Send + Sync>), done: impl Fn() -> bool) -> bool {
    let Some(platform) = current_platform() else { return false };
    let Some(window) = HOSTS.with(|h| h.borrow().keys().next().copied()) else { return false };
    let waker = platform.waker(WindowId(window), 0);
    start(std::sync::Arc::new(move || waker.wake()));
    platform.run_until(done);
    true
}
