//! The Kubuno iOS shell: a pure-Rust app host (no Swift/Objective-C of our own, no UIKit written by hand), shared
//! by every module's iOS app.
//!
//! winit owns the `UIWindow` and the run loop. The portable renderer ([`kubuno_mobile_render`]) paints the app's
//! `.kbview` screens - the very same files the Android shell renders - into one CPU frame buffer, and the frame is
//! shown through the window view's own Core Animation layer (`present`): strips of the layer whose contents are images
//! over the buffer's rows, so a change re-uploads only the strips it touched. No GPU device, texture or swap chain of
//! our own, and nothing is drawn while nothing changes. It holds no app: a module's iOS crate (e.g.
//! `maps/mobile/ios/kubuno-maps-mobile-ios`) calls [`run`] with its [`App`]. The `standalone` feature (on by
//! default) keeps a demo binary showing the renderer's sample screen. Packaged into a `.app` bundle and run in the
//! iOS Simulator or on an iPhone from a Mac. Tap anywhere to advance to the next screen.

#[cfg(target_os = "ios")]
mod camera;
#[cfg(target_os = "ios")]
mod clipboard;
#[cfg(target_os = "ios")]
mod location;
#[cfg(target_os = "ios")]
mod notify;
#[cfg(target_os = "ios")]
mod picker;
#[cfg(target_os = "ios")]
mod export;
mod platform;
mod present;
#[cfg(target_os = "ios")]
mod uikit;
mod secret_store;

pub use secret_store::KeychainSecretStore;

use std::sync::Arc;
use std::time::{Duration, Instant};

use kubuno_mobile_render::{
    gesture_pan, input_focused, input_key, scroll_by, App, Damage, FontHandle, Frame, InputKey, PressEnd, PressTracker, Tap, ViewRenderer,
};
use present::{FrameMem, Strips};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, Touch, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

/// Set at build time (`KUBUNO_PERF_LOG=1 cargo build …`) to log every presented frame's timing. Off in normal builds.
const PERF_LOG: bool = option_env!("KUBUNO_PERF_LOG").is_some();

/// How long after the last frame the renderer's scratch memory is released.
const IDLE_TRIM: Duration = Duration::from_secs(2);

/// Everything that only exists once a window is available.
struct Display {
    window: Arc<Window>,
    /// The frame buffer the renderer paints into and the layer shows.
    frame: Arc<FrameMem>,
    strips: Option<Strips>,
}

/// The winit application: the window once it exists, the renderer, the app (its screens, event handling and screen
/// choice) and the shell's own cycling index (used only until the app is wired with `view_index`), plus the one-finger
/// drag state (a tap fires on release when the finger did not move; a drag scrolls a `ScrollArea` under it or pans
/// the host controls).
struct Shell {
    display: Option<Display>,
    renderer: ViewRenderer,
    font: Option<FontHandle>,
    app: App,
    idx: usize,
    /// When to release the renderer's scratch memory (two seconds after the last frame).
    trim_at: Option<Instant>,
    /// The finger id of the drag in progress (one finger tracked; extra fingers are ignored - no pinch here yet).
    finger: Option<u64>,
    /// Where the tracked finger went down, and its last position (physical px).
    down: Option<(f32, f32)>,
    last: (f32, f32),
    /// Whether the tracked finger has moved past the tap threshold (then it is a drag, not a tap).
    moved: bool,
    /// Whether this drag's target has been resolved yet (once per gesture).
    drag_resolved: bool,
    /// The scroll area this drag scrolls (its id), or `None` to pan the host controls.
    scroll: Option<u64>,
    /// Tap versus long press of the tracked finger.
    press: PressTracker,
    /// The clock the long-press recogniser measures from.
    epoch: Instant,
}

impl ApplicationHandler for Shell {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.display.is_some() {
            return;
        }
        let window = match event_loop.create_window(Window::default_attributes()) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                log::error!("KUBUNO: create_window failed: {e}");
                return;
            }
        };
        let size = window.inner_size();
        let display = Display::new(window, size.width.max(1), size.height.max(1));
        log::info!("KUBUNO: window {}x{} (CPU frame, Core Animation strips)", display.frame.width, display.frame.height);
        display.window.request_redraw();
        self.display = Some(display);
        self.renderer.invalidate();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(d) = self.display.take() {
                    if size.width > 0 && size.height > 0 {
                        let window = d.window.clone();
                        // The old strips leave the layer before the new ones are added.
                        drop(d);
                        let d = Display::new(window, size.width, size.height);
                        d.window.request_redraw();
                        self.display = Some(d);
                        self.renderer.invalidate();
                    } else {
                        self.display = Some(d);
                    }
                }
            }
            // A touch: a drag scrolls / pans (on Moved); a tap fires on release when the finger did not move.
            WindowEvent::Touch(touch) => self.on_touch(touch),
            // Keyboard input (a hardware or Simulator keyboard) while a field is focused: the shell only translates the
            // key; the engine edits the field and returns the events the view declared, which go to the app.
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed && input_focused().is_some() =>
            {
                let key = match &event.logical_key {
                    Key::Named(NamedKey::Backspace) => Some(InputKey::Backspace),
                    Key::Named(NamedKey::Enter) => Some(InputKey::Enter),
                    Key::Named(NamedKey::Escape) => Some(InputKey::Escape),
                    Key::Named(NamedKey::ArrowLeft) => Some(InputKey::Left),
                    Key::Named(NamedKey::ArrowRight) => Some(InputKey::Right),
                    Key::Named(NamedKey::ArrowUp) => Some(InputKey::Up),
                    Key::Named(NamedKey::ArrowDown) => Some(InputKey::Down),
                    Key::Named(NamedKey::Home) => Some(InputKey::Home),
                    Key::Named(NamedKey::End) => Some(InputKey::End),
                    Key::Named(NamedKey::Delete) => Some(InputKey::Delete),
                    _ => event.text.as_ref().map(|t| InputKey::Text(t.to_string())),
                };
                for ev in key.map(input_key).unwrap_or_default() {
                    log::info!("KUBUNO: field {:?} -> {} (key {:?})", ev.name, ev.handler, ev.key);
                    if let Some(on_event) = self.app.on_event {
                        on_event(&ev);
                    }
                }
                if let Some(d) = self.display.as_ref() {
                    d.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                // Apply any results background work posted back to the UI thread before drawing.
                kubuno_mobile_render::run_ui_tasks();
                let idx = self.app.view_index.map(|f| f().min(self.app.views.len() - 1)).unwrap_or(self.idx);
                let view = self.app.views[idx];
                if let Some(d) = self.display.as_ref() {
                    if d.present(&mut self.renderer, self.font.as_ref(), view) {
                        self.trim_at = Some(Instant::now() + IDLE_TRIM);
                    }
                }
            }
            _ => {}
        }
    }

    // A worker thread posted a UI task and woke the loop (through the event-loop proxy): run it and redraw.
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: ()) {
        kubuno_mobile_render::run_ui_tasks();
        if let Some(d) = self.display.as_ref() {
            d.window.request_redraw();
        }
    }

    // Nothing to draw until the next event; release the renderer's scratch once the window has been idle a while.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // A finger held still on an element that declares `OnLongPress` fires that handler once, while it is down.
        let now = self.epoch.elapsed();
        let renderer = &self.renderer;
        if let Some((x, y)) = self.press.tick(now, |x, y| renderer.resolve_long_press(x, y).is_some()) {
            self.fire_long_press(x, y);
        }
        let press_due = self.press.due_in(self.epoch.elapsed()).map(|d| Instant::now() + d);
        if matches!(self.trim_at, Some(t) if Instant::now() >= t) {
            self.renderer.trim();
            self.trim_at = None;
        }
        // Wake at the earliest of the idle trim and the long press that is about to be due.
        match self.trim_at.into_iter().chain(press_due).min() {
            Some(t) => event_loop.set_control_flow(ControlFlow::WaitUntil(t)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

impl Shell {
    /// Handle a touch: track one finger, scroll / pan on drag, and fire a tap on release when it did not move.
    fn on_touch(&mut self, t: Touch) {
        // A drag beyond this many physical px is a drag, not a tap.
        const SLOP: f32 = 10.0;
        let (x, y) = (t.location.x as f32, t.location.y as f32);
        match t.phase {
            TouchPhase::Started => {
                // Track the first finger down; ignore extra fingers (no pinch here yet).
                if self.finger.is_none() {
                    self.finger = Some(t.id);
                    self.down = Some((x, y));
                    self.press.down(x, y, self.epoch.elapsed());
                    self.last = (x, y);
                    self.moved = false;
                    self.drag_resolved = false;
                    self.scroll = None;
                }
            }
            TouchPhase::Moved if self.finger == Some(t.id) => {
                let (dx, dy) = (x - self.last.0, y - self.last.1);
                self.last = (x, y);
                let down = self.down.unwrap_or((x, y));
                self.press.moved(x, y);
                if ((x - down.0).powi(2) + (y - down.1).powi(2)).sqrt() > SLOP {
                    self.moved = true;
                }
                // Resolve the drag target once, from where the finger went down.
                if !self.drag_resolved {
                    self.scroll = self.renderer.resolve_drag(down.0, down.1);
                    self.drag_resolved = true;
                }
                match self.scroll {
                    Some(id) => {
                        scroll_by(id, dy);
                    }
                    None => gesture_pan(dx, dy),
                }
                if let Some(d) = self.display.as_ref() {
                    d.window.request_redraw();
                }
            }
            TouchPhase::Ended if self.finger == Some(t.id) => {
                if let (false, PressEnd::Tap(tx, ty)) = (self.moved, self.press.up()) {
                    self.fire_tap(tx, ty);
                }
                self.finger = None;
                self.down = None;
            }
            TouchPhase::Cancelled if self.finger == Some(t.id) => {
                self.press.cancel();
                self.press.up();
                self.finger = None;
                self.down = None;
                self.moved = false;
            }
            _ => {}
        }
    }

    /// A long press at `(x, y)`: the app handles the element's `OnLongPress` handler.
    fn fire_long_press(&mut self, x: f32, y: f32) {
        if let (Some(ev), Some(on_event)) = (self.renderer.resolve_long_press(x, y), self.app.on_event) {
            log::info!("KUBUNO: long press -> {:?} / {}", ev.name, ev.handler);
            on_event(&ev);
            if let Some(d) = self.display.as_ref() {
                d.window.request_redraw();
            }
        }
    }

    /// A tap (finger down then up without moving): the app resolves and handles it when wired, else the demo advances.
    fn fire_tap(&mut self, x: f32, y: f32) {
        match self.app.on_event {
            Some(on_event) => match self.renderer.resolve_tap(x, y) {
                Tap::Event(ev) => {
                    log::info!("KUBUNO: tap -> {:?} / {}", ev.name, ev.handler);
                    on_event(&ev);
                }
                // A hardware or Simulator keyboard types into the field at once; showing the on-screen iOS keyboard
                // (a UIKeyInput first responder) is still to come.
                Tap::Focused => log::info!("KUBUNO: tap -> focus text field"),
                Tap::Ignored => {}
            },
            None => {
                self.idx = (self.idx + 1) % self.app.views.len();
                log::info!("KUBUNO: tap -> view {}/{}", self.idx + 1, self.app.views.len());
            }
        }
        if let Some(d) = self.display.as_ref() {
            d.window.request_redraw();
        }
    }
}

impl Display {
    fn new(window: Arc<Window>, width: u32, height: u32) -> Self {
        let frame = FrameMem::new(width, height);
        let strips = new_strips(&window, width, height);
        if strips.is_none() {
            log::error!("KUBUNO: no Core Animation layer to show the frame in");
        }
        Display { window, frame, strips }
    }

    /// Bring the window up to date with `view`: ask the renderer what changed, paint those rows into the frame and
    /// show the strips they touch. Returns whether anything was drawn.
    fn present(&self, renderer: &mut ViewRenderer, font: Option<&FontHandle>, view: &str) -> bool {
        // Lay the content out between the status bar / notch / Dynamic Island and the home indicator.
        if let Some((top, bottom)) = safe_area_px(&self.window) {
            renderer.set_safe_area(top, bottom);
        }
        let f = &self.frame;
        let t0 = Instant::now();
        let (top, bottom) = match renderer.prepare(view, f.width, f.height, font) {
            Damage::None => return false,
            Damage::Full => (0, f.height),
            Damage::Rows { top, bottom } => (top, bottom),
        };
        let t1 = Instant::now();
        // SAFETY: on the UI thread, and the slice lives only for this paint.
        let data = unsafe { f.bytes_mut() };
        let mut frame = Frame { data, width: f.width, height: f.height, stride: f.stride };
        renderer.paint(&mut frame, top, bottom, font);
        let t2 = Instant::now();
        if let Some(strips) = &self.strips {
            strips.show(&self.frame, top, bottom);
        }
        if PERF_LOG {
            log::info!(
                "KUBUNO: perf frame rows {top}..{bottom} of {} layout+prepare={:.2}ms paint={:.2}ms show={:.2}ms",
                f.height,
                (t1 - t0).as_secs_f64() * 1e3,
                (t2 - t1).as_secs_f64() * 1e3,
                t2.elapsed().as_secs_f64() * 1e3
            );
        }
        true
    }
}

/// The strips over the CALayer of the window's UIView.
#[cfg(target_os = "ios")]
fn new_strips(window: &Window, width: u32, height: u32) -> Option<Strips> {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let RawWindowHandle::UiKit(handle) = window.window_handle().ok()?.as_raw() else { return None };
    // SAFETY: winit hands out the live UIView backing this window; `layer` is a plain getter of the layer the view keeps
    // alive as long as itself, and the strips are added to it as sublayers.
    unsafe {
        let view: &AnyObject = handle.ui_view.cast::<AnyObject>().as_ref();
        let layer: *mut AnyObject = msg_send![view, layer];
        Strips::new(layer.as_ref()?, width, height, window.scale_factor())
    }
}

/// Off iOS (the shell is type-checked on the development host) there is no layer.
#[cfg(not(target_os = "ios"))]
fn new_strips(_window: &Window, _width: u32, _height: u32) -> Option<Strips> {
    Some(Strips)
}

/// The window's safe-area insets (top, bottom) in physical pixels, read from the UIKit view's `safeAreaInsets`.
#[cfg(target_os = "ios")]
fn safe_area_px(window: &Window) -> Option<(f32, f32)> {
    use objc2::runtime::AnyObject;
    use objc2::{msg_send, Encode, Encoding};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct UIEdgeInsets {
        top: f64,
        left: f64,
        bottom: f64,
        right: f64,
    }
    // SAFETY: matches UIKit's `UIEdgeInsets` (four CGFloat = f64 on 64-bit iOS).
    unsafe impl Encode for UIEdgeInsets {
        const ENCODING: Encoding =
            Encoding::Struct("UIEdgeInsets", &[f64::ENCODING, f64::ENCODING, f64::ENCODING, f64::ENCODING]);
    }

    let RawWindowHandle::UiKit(handle) = window.window_handle().ok()?.as_raw() else { return None };
    // SAFETY: winit hands out the live UIView backing this window; `safeAreaInsets` is a plain getter.
    let insets: UIEdgeInsets = unsafe {
        let view: &AnyObject = handle.ui_view.cast::<AnyObject>().as_ref();
        msg_send![view, safeAreaInsets]
    };
    let scale = window.scale_factor() as f32;
    Some((insets.top as f32 * scale, insets.bottom as f32 * scale))
}

#[cfg(not(target_os = "ios"))]
fn safe_area_px(_window: &Window) -> Option<(f32, f32)> {
    None
}

/// Sends the `log` records of the engine, the account layer and the app to stderr, which the run console
/// (`xcrun simctl launch --console-pty`) and the device log show: the iOS counterpart of the Android shell's logcat
/// logger.
struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!("{} {}: {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

static LOGGER: StderrLogger = StderrLogger;

fn init_logging() {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

/// Load a usable TTF. The packaging step copies a font next to the executable (the `.app` root), which is the
/// most reliable source inside the sandbox; a few system paths are tried as a fallback.
fn load_system_font() -> Option<FontHandle> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["font.ttf", "Roboto-Regular.ttf"] {
                if let Ok(bytes) = std::fs::read(dir.join(name)) {
                    log::info!("KUBUNO: loaded bundled font {name} ({} bytes)", bytes.len());
                    let mut font = FontHandle::from_bytes(bytes);
                    if let Ok(bold) = std::fs::read(dir.join("font-bold.ttf")) {
                        log::info!("KUBUNO: loaded bundled bold font ({} bytes)", bold.len());
                        font = font.with_bold(bold);
                    }
                    return Some(font);
                }
            }
        }
    }
    const CANDIDATES: &[&str] = &[
        "/System/Library/Fonts/Core/HelveticaNeue.ttc",
        "/System/Library/Fonts/LanguageSupport/NotoSans.ttc",
        "/System/Library/Fonts/Core/Helvetica.ttc",
    ];
    for path in CANDIDATES {
        if let Ok(bytes) = std::fs::read(path) {
            log::info!("KUBUNO: loaded system font {path} ({} bytes)", bytes.len());
            return Some(FontHandle::from_bytes(bytes));
        }
    }
    None
}

/// Run `app` until the window closes. A module's iOS entry point (`fn main`) calls it.
pub fn run(app: App) {
    init_logging();
    log::info!("KUBUNO: {} started (iOS shell)", app.label);
    if app.views.is_empty() {
        log::error!("KUBUNO: {} has no screen", app.label);
        return;
    }
    // The OS secret store (Keychain) for the account layer, before the app restores its session in `setup`.
    kubuno_mobile_account::set_platform_store(Arc::new(KeychainSecretStore::new(app.id)));
    platform::install_all(app.id);
    // Register the app's host controls before the first frame.
    (app.setup)();
    // Logs show up in `xcrun simctl spawn booted log stream` / the run output.
    let event_loop = EventLoop::new().expect("create event loop");
    event_loop.set_control_flow(ControlFlow::Wait);
    // Background work posts its result to the UI thread; waking the proxy makes the loop run it at once.
    let proxy = event_loop.create_proxy();
    kubuno_mobile_render::set_waker(move || {
        let _ = proxy.send_event(());
    });
    let font = load_system_font().map(|f| match load_emoji_font() {
        Some(emoji) => f.with_emoji(emoji),
        None => f,
    });
    if font.is_none() {
        log::warn!("KUBUNO: no usable font found; text will be skipped");
    }
    let mut shell = Shell {
        display: None,
        renderer: ViewRenderer::new(),
        font,
        app,
        idx: 0,
        trim_at: None,
        finger: None,
        down: None,
        last: (0.0, 0.0),
        moved: false,
        press: PressTracker::default(),
        epoch: Instant::now(),
        drag_resolved: false,
        scroll: None,
    };
    event_loop.run_app(&mut shell).expect("run app");
}

/// The system colour-emoji font (Apple Color Emoji: sbix PNG bitmaps, first face of the collection), if readable.
fn load_emoji_font() -> Option<Vec<u8>> {
    const CANDIDATES: &[&str] = &["/System/Library/Fonts/Core/AppleColorEmoji.ttc", "/System/Library/Fonts/Cache/AppleColorEmoji.ttc"];
    for path in CANDIDATES {
        if let Ok(bytes) = std::fs::read(path) {
            log::info!("KUBUNO: loaded emoji font {path} ({} bytes)", bytes.len());
            return Some(bytes);
        }
    }
    None
}
