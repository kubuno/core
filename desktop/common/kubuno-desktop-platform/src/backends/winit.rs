//! The winit backend (comparison of spike S2): winit 0.30 windows driven through
//! `pump_app_events`, presented with softbuffer.
//!
//! The re-entrant loop works with winit because the platform only ever *pumps* winit and queues
//! what comes out: `run_until` (main loop or a nested modal loop) calls `wait`, which pumps the
//! event loop once; handlers run outside the pump, so a nested `run_until` can pump again.
//! What winit does not provide is listed in [`WinitBackend::capabilities`] and the S2 report:
//! popups cannot be placed on Wayland (no `xdg_popup`), owned/modal windows only on Windows,
//! no window-system modality, and no live repaint hook inside the OS move/size loops except the
//! one emulated here.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
use winit::event::{ElementState, Ime, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::platform::pump_events::EventLoopExtPumpEvents;
use winit::window::{CursorIcon, ResizeDirection, Window, WindowAttributes};

use crate::keys::vk;
use crate::{place_popup, Backend, Capabilities, LivePump, Cursor, Edge, Event, Modifiers, MouseButton, PopupSpec, RectD, WindowId, WindowSpec};

struct Win {
    window: Rc<Window>,
    // Dropped before `window` (field order): the surface borrows the window's handles.
    surface: RefCell<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    maximized: Cell<bool>,
}

pub struct WinitBackend {
    event_loop: RefCell<EventLoop<()>>,
    proxy: EventLoopProxy<()>,
    windows: RefCell<HashMap<WindowId, Rc<Win>>>,
    ids: RefCell<HashMap<winit::window::WindowId, WindowId>>,
    pending: RefCell<VecDeque<Event>>,
    mods: Cell<Modifiers>,
    pointer: RefCell<HashMap<WindowId, (f32, f32)>>,
    live_pump: RefCell<Option<LivePump>>,
}

impl WinitBackend {
    pub fn new() -> Result<Self, String> {
        let event_loop = EventLoop::<()>::with_user_event().build().map_err(|e| e.to_string())?;
        let proxy = event_loop.create_proxy();
        let this = Self {
            event_loop: RefCell::new(event_loop),
            proxy,
            windows: RefCell::new(HashMap::new()),
            ids: RefCell::new(HashMap::new()),
            pending: RefCell::new(VecDeque::new()),
            mods: Cell::new(Modifiers::default()),
            pointer: RefCell::new(HashMap::new()),
            live_pump: RefCell::new(None),
        };
        // macOS finishes launching the application on the first pump.
        let mut sink = VecDeque::new();
        this.pump(Some(Duration::ZERO), &mut sink);
        this.pending.borrow_mut().extend(sink);
        Ok(this)
    }

    fn win(&self, id: WindowId) -> Option<Rc<Win>> {
        self.windows.borrow().get(&id).cloned()
    }

    #[allow(deprecated)] // EventLoop::create_window: windows created outside the handler.
    fn build(&self, id: WindowId, attrs: WindowAttributes) -> Result<Rc<Win>, String> {
        let window = Rc::new(self.event_loop.borrow().create_window(attrs).map_err(|e| e.to_string())?);
        let context = softbuffer::Context::new(window.clone()).map_err(|e| e.to_string())?;
        let surface = softbuffer::Surface::new(&context, window.clone()).map_err(|e| e.to_string())?;
        let win = Rc::new(Win { window: window.clone(), surface: RefCell::new(surface), maximized: Cell::new(window.is_maximized()) });
        self.ids.borrow_mut().insert(window.id(), id);
        self.windows.borrow_mut().insert(id, win.clone());
        let size = window.inner_size();
        self.pending.borrow_mut().push_back(Event::Configured { window: id, width: size.width, height: size.height, scale: window.scale_factor() as f32 });
        Ok(win)
    }

    fn pump(&self, timeout: Option<Duration>, out: &mut VecDeque<Event>) {
        // Re-entered from the live pump (a handler painting during the OS move/size loop): the
        // loop is already being pumped.
        let Ok(mut event_loop) = self.event_loop.try_borrow_mut() else { return };
        let live = self.live_pump.borrow().clone();
        let mut collector = Collector { backend: self, out, live };
        let _ = event_loop.pump_app_events(timeout, &mut collector);
    }

    #[cfg(windows)]
    fn owner_attrs(&self, attrs: WindowAttributes, owner: Option<WindowId>) -> WindowAttributes {
        use winit::platform::windows::WindowAttributesExtWindows;
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let Some(owner) = owner.and_then(|o| self.win(o)) else { return attrs };
        match owner.window.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => attrs.with_owner_window(h.hwnd.get()),
            _ => attrs,
        }
    }

    #[cfg(not(windows))]
    fn owner_attrs(&self, attrs: WindowAttributes, _owner: Option<WindowId>) -> WindowAttributes {
        attrs
    }

    /// The parent's client origin and monitor work area in screen DIP, when the system tells.
    fn screen_geometry(&self, parent: &Win) -> Option<((f32, f32), RectD)> {
        let s = parent.window.scale_factor() as f32;
        let origin = parent.window.inner_position().ok()?;
        let monitor = parent.window.current_monitor()?;
        let (mp, ms) = (monitor.position(), monitor.size());
        Some((
            (origin.x as f32 / s, origin.y as f32 / s),
            RectD::new(mp.x as f32 / s, mp.y as f32 / s, ms.width as f32 / s, ms.height as f32 / s),
        ))
    }
}

struct Collector<'a> {
    backend: &'a WinitBackend,
    out: &'a mut VecDeque<Event>,
    live: Option<LivePump>,
}

fn named_vk(key: &NamedKey) -> u16 {
    match key {
        NamedKey::Backspace => vk::BACK,
        NamedKey::Tab => vk::TAB,
        NamedKey::Enter => vk::RETURN,
        NamedKey::Shift => vk::SHIFT,
        NamedKey::Control => vk::CONTROL,
        NamedKey::Alt => vk::MENU,
        NamedKey::Escape => vk::ESCAPE,
        NamedKey::Space => vk::SPACE,
        NamedKey::PageUp => vk::PRIOR,
        NamedKey::PageDown => vk::NEXT,
        NamedKey::End => vk::END,
        NamedKey::Home => vk::HOME,
        NamedKey::ArrowLeft => vk::LEFT,
        NamedKey::ArrowUp => vk::UP,
        NamedKey::ArrowRight => vk::RIGHT,
        NamedKey::ArrowDown => vk::DOWN,
        NamedKey::Insert => vk::INSERT,
        NamedKey::Delete => vk::DELETE,
        NamedKey::Super => vk::LWIN,
        NamedKey::F1 => vk::F1,
        NamedKey::F2 => vk::F1 + 1,
        NamedKey::F3 => vk::F1 + 2,
        NamedKey::F4 => vk::F1 + 3,
        _ => 0,
    }
}

impl ApplicationHandler<()> for Collector<'_> {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: ()) {
        // A wake: the platform drains its wake list after `wait` returns.
    }

    fn window_event(&mut self, _event_loop: &ActiveEventLoop, wid: winit::window::WindowId, event: WindowEvent) {
        let b = self.backend;
        let Some(id) = b.ids.borrow().get(&wid).copied() else { return };
        let Some(win) = b.win(id) else { return };
        let scale = win.window.scale_factor() as f32;
        let mut live = false;
        let ev = match event {
            WindowEvent::Resized(size) => {
                let m = win.window.is_maximized();
                if m != win.maximized.get() {
                    win.maximized.set(m);
                    self.out.push_back(Event::Maximized { window: id, maximized: m });
                }
                live = true;
                Some(Event::Configured { window: id, width: size.width, height: size.height, scale })
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let size = win.window.inner_size();
                live = true;
                Some(Event::Configured { window: id, width: size.width, height: size.height, scale: scale_factor as f32 })
            }
            WindowEvent::RedrawRequested => {
                live = true;
                Some(Event::Redraw { window: id })
            }
            WindowEvent::CloseRequested => Some(Event::CloseRequested { window: id }),
            WindowEvent::Focused(f) => Some(Event::Focus { window: id, focused: f }),
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = (position.x as f32 / scale, position.y as f32 / scale);
                b.pointer.borrow_mut().insert(id, (x, y));
                Some(Event::PointerMove { window: id, x, y })
            }
            WindowEvent::CursorLeft { .. } => Some(Event::PointerLeave { window: id }),
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    winit::event::MouseButton::Left => MouseButton::Left,
                    winit::event::MouseButton::Right => MouseButton::Right,
                    winit::event::MouseButton::Middle => MouseButton::Middle,
                    _ => return,
                };
                let (x, y) = b.pointer.borrow().get(&id).copied().unwrap_or((0.0, 0.0));
                Some(Event::PointerButton { window: id, x, y, button, pressed: state == ElementState::Pressed, clicks: 1 })
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // winit reports a positive y when the wheel rolls up (away from the user); the web
                // sign (`Event::Wheel`) wants `dy > 0` for scroll down, so y is negated.
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x * 100.0, -y * 100.0),
                    MouseScrollDelta::PixelDelta(p) => (p.x as f32 / scale, -(p.y as f32) / scale),
                };
                Some(Event::Wheel { window: id, dx, dy })
            }
            WindowEvent::ModifiersChanged(m) => {
                let s = m.state();
                b.mods.set(Modifiers {
                    shift: s.contains(ModifiersState::SHIFT),
                    ctrl: s.contains(ModifiersState::CONTROL),
                    alt: s.contains(ModifiersState::ALT),
                    meta: s.contains(ModifiersState::SUPER),
                });
                None
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let code = match &event.logical_key {
                    Key::Named(n) => named_vk(n),
                    Key::Character(c) => c.chars().next().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase() as u16).unwrap_or(0),
                    _ => 0,
                };
                let pressed = event.state == ElementState::Pressed;
                if code != 0 {
                    self.out.push_back(Event::Key { window: id, vk: code, pressed, repeat: event.repeat, mods: b.mods.get() });
                }
                match event.text.filter(|_| pressed) {
                    Some(t) if !t.chars().all(char::is_control) => Some(Event::Text { window: id, text: t.to_string() }),
                    _ => None,
                }
            }
            WindowEvent::Ime(Ime::Preedit(text, cursor)) => Some(Event::Preedit { window: id, text, cursor: cursor.map(|c| c.0) }),
            WindowEvent::Ime(Ime::Commit(text)) => Some(Event::Text { window: id, text }),
            _ => None,
        };
        if let Some(ev) = ev {
            self.out.push_back(ev);
        }
        // Geometry and exposes are delivered at once (live resize inside the OS loops).
        if live {
            if let Some(pump) = &self.live {
                pump(self.out);
            }
        }
    }
}

impl Backend for WinitBackend {
    fn name(&self) -> &'static str {
        "winit"
    }

    fn capabilities(&self) -> Capabilities {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some() && cfg!(all(unix, not(target_os = "macos")));
        Capabilities {
            native_hit_test: false,
            native_popup_grab: false,
            popup_positioning: !wayland,
            owned_windows: cfg!(windows),
            os_modal: false,
            native_caption_buttons: cfg!(target_os = "macos"),
            transparent_windows: false,
        }
    }

    fn create_window(&self, id: WindowId, spec: &WindowSpec) -> Result<(), String> {
        let mut attrs = Window::default_attributes()
            .with_title(spec.title.clone())
            .with_inner_size(LogicalSize::new(spec.width as f64, spec.height as f64))
            .with_min_inner_size(LogicalSize::new(spec.min_width as f64, spec.min_height as f64))
            .with_resizable(spec.resizable)
            .with_decorations(false);
        attrs = self.owner_attrs(attrs, spec.owner);
        // Centre a dialog on its owner where positions exist.
        if let Some(owner) = spec.owner.and_then(|o| self.win(o)) {
            if let Some(((ox, oy), _)) = self.screen_geometry(&owner) {
                let s = owner.window.scale_factor() as f32;
                let size = owner.window.inner_size();
                let (ow, oh) = (size.width as f32 / s, size.height as f32 / s);
                attrs = attrs.with_position(LogicalPosition::new((ox + (ow - spec.width) / 2.0) as f64, (oy + (oh - spec.height) / 2.0) as f64));
            }
        }
        self.build(id, attrs).map(|_| ())
    }

    fn create_popup(&self, id: WindowId, spec: &PopupSpec) -> Result<(), String> {
        let parent = self.win(spec.parent).ok_or("no parent")?;
        let mut attrs = Window::default_attributes()
            .with_title("popup")
            .with_inner_size(LogicalSize::new(spec.width as f64, spec.height as f64))
            .with_resizable(false)
            .with_decorations(false)
            .with_active(false)
            .with_window_level(winit::window::WindowLevel::AlwaysOnTop);
        let placed = self.screen_geometry(&parent).map(|((ox, oy), work)| {
            let (x, y) = place_popup(spec.anchor.offset(ox, oy), spec.width, spec.height, spec.placement, work);
            ((x, y), (x - ox, y - oy))
        });
        if let Some(((x, y), _)) = placed {
            attrs = attrs.with_position(LogicalPosition::new(x as f64, y as f64));
        }
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attrs = self.owner_attrs(attrs, Some(spec.parent)).with_skip_taskbar(true);
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            use winit::platform::x11::{WindowAttributesExtX11, WindowType};
            attrs = attrs.with_x11_window_type(vec![WindowType::PopupMenu]).with_override_redirect(true);
        }
        self.build(id, attrs)?;
        let (rx, ry) = placed.map(|p| p.1).unwrap_or((spec.anchor.x, spec.anchor.bottom()));
        self.pending.borrow_mut().push_back(Event::PopupPlaced { window: id, x: rx, y: ry });
        Ok(())
    }

    fn destroy(&self, id: WindowId) {
        if let Some(win) = self.windows.borrow_mut().remove(&id) {
            self.ids.borrow_mut().remove(&win.window.id());
        }
        self.pointer.borrow_mut().remove(&id);
    }

    fn present(&self, id: WindowId, width: u32, height: u32, rgba: &[u8]) {
        let Some(win) = self.win(id) else { return };
        let (Some(w), Some(h)) = (NonZeroU32::new(width), NonZeroU32::new(height)) else { return };
        let Ok(mut surface) = win.surface.try_borrow_mut() else { return };
        if surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buffer) = surface.buffer_mut() else { return };
        for (dst, src) in buffer.iter_mut().zip(rgba.as_chunks::<4>().0) {
            *dst = (src[0] as u32) << 16 | (src[1] as u32) << 8 | src[2] as u32;
        }
        let _ = buffer.present();
    }

    fn set_title(&self, id: WindowId, title: &str) {
        if let Some(w) = self.win(id) {
            w.window.set_title(title);
        }
    }

    fn begin_move(&self, id: WindowId) {
        if let Some(w) = self.win(id) {
            let _ = w.window.drag_window();
        }
    }

    fn begin_resize(&self, id: WindowId, edge: Edge) {
        let dir = match edge {
            Edge::Top => ResizeDirection::North,
            Edge::Bottom => ResizeDirection::South,
            Edge::Left => ResizeDirection::West,
            Edge::Right => ResizeDirection::East,
            Edge::TopLeft => ResizeDirection::NorthWest,
            Edge::TopRight => ResizeDirection::NorthEast,
            Edge::BottomLeft => ResizeDirection::SouthWest,
            Edge::BottomRight => ResizeDirection::SouthEast,
        };
        if let Some(w) = self.win(id) {
            if let Err(e) = w.window.drag_resize_window(dir) {
                tracing::warn!("winit: drag_resize_window: {e}");
            }
        }
    }

    fn set_maximized(&self, id: WindowId, maximized: bool) {
        if let Some(w) = self.win(id) {
            w.window.set_maximized(maximized);
        }
    }

    fn is_maximized(&self, id: WindowId) -> bool {
        self.win(id).is_some_and(|w| w.window.is_maximized())
    }

    fn minimize(&self, id: WindowId) {
        if let Some(w) = self.win(id) {
            w.window.set_minimized(true);
        }
    }

    fn show_window_menu(&self, id: WindowId, x: f32, y: f32) {
        if let Some(w) = self.win(id) {
            let s = w.window.scale_factor() as f32;
            w.window.show_window_menu(PhysicalPosition::new((x * s) as f64, (y * s) as f64));
        }
    }

    fn set_cursor(&self, id: WindowId, cursor: Cursor) {
        let icon = match cursor {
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
        };
        if let Some(w) = self.win(id) {
            w.window.set_cursor(icon);
        }
    }

    fn set_ime_area(&self, id: WindowId, area: Option<RectD>) {
        let Some(w) = self.win(id) else { return };
        match area {
            Some(a) => {
                w.window.set_ime_allowed(true);
                w.window.set_ime_cursor_area(LogicalPosition::new(a.x as f64, a.y as f64), LogicalSize::new(a.w.max(1.0) as f64, a.h as f64));
            }
            None => w.window.set_ime_allowed(false),
        }
    }

    fn wait(&self, deadline: Option<Instant>, out: &mut VecDeque<Event>) {
        out.extend(self.pending.borrow_mut().drain(..));
        if !out.is_empty() {
            return;
        }
        let timeout = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        self.pump(timeout, out);
        out.extend(self.pending.borrow_mut().drain(..));
    }

    fn wake_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        let proxy = self.proxy.clone();
        Arc::new(move || {
            let _ = proxy.send_event(());
        })
    }

    fn set_live_pump(&self, pump: LivePump) {
        *self.live_pump.borrow_mut() = Some(pump);
    }
}
