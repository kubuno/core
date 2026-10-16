//! The AppKit backend (macOS): `NSWindow`s with a transparent, hidden title bar over a full-size
//! content view (the page draws its own caption and buttons, decision D3), one `NSView` subclass
//! per window that queues mouse/keyboard events and implements `NSTextInputClient` (marked text =
//! pre-edit, `insertText:` = commits, dead keys included), a layer-hosting view whose `CALayer`
//! shows the CPU frame as a `CGImage` (sRGB, premultiplied RGBA), borderless non-activating
//! `NSPanel` popups placed in screen coordinates, and a blocking wait built on
//! `nextEventMatchingMask:untilDate:inMode:dequeue:` + `sendEvent:` - re-entrant by nature, so the
//! platform's nested modal loops need nothing more.
//!
//! The Objective-C callbacks only queue [`Event`]s into a thread-local queue; the exception is the
//! live pump while AppKit runs its own tracking loop (live resize by the window edges, and our own
//! edge-resize loop), so the content follows the frame.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSCursor, NSCursorFrameResizeDirections, NSCursorFrameResizePosition, NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSPanel,
    NSPopUpMenuWindowLevel, NSResponder, NSScreen, NSTextInputClient, NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindow, NSWindowButton,
    NSWindowDelegate, NSWindowOrderingMode, NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_core_foundation::{CFData, CGFloat};
use objc2_core_graphics::{CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo};
use objc2_foundation::{
    NSArray, NSAttributedString, NSAttributedStringKey, NSDate, NSDefaultRunLoopMode, NSNotification, NSPoint, NSRange, NSRangePointer, NSRect, NSSize,
    NSString, NSUInteger,
};
use objc2_quartz_core::{kCAGravityTopLeft, CALayer, CATransaction};

use crate::keys::vk_from_mac_keycode;
use crate::{place_popup, Backend, Capabilities, Cursor, Edge, Event, Modifiers, MouseButton, PopupSpec, RectD, WindowId, WindowSpec};

/// Subtype of the application-defined event that interrupts `wait`.
const WAKE_SUBTYPE: i16 = 0x4B57;

/// The platform's hook delivering events while AppKit runs a tracking loop.
use crate::LivePump;

// ---------------------------------------------------------------------------------------------
// State shared with the Objective-C callbacks (main thread only)
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Shared {
    queue: RefCell<VecDeque<Event>>,
    live: RefCell<Option<LivePump>>,
    ime: RefCell<HashMap<WindowId, RectD>>,
    maximized: RefCell<HashMap<WindowId, bool>>,
    /// The last mouse-down, for `performWindowDragWithEvent:`.
    last_down: RefCell<Option<Retained<NSEvent>>>,
    /// Inside our own edge-resize tracking loop.
    resizing: Cell<bool>,
}

thread_local! {
    static SHARED: Rc<Shared> = Rc::new(Shared::default());
}

fn shared() -> Rc<Shared> {
    SHARED.with(|s| s.clone())
}

fn push(e: Event) {
    shared().queue.borrow_mut().push_back(e);
}

/// Hands the queued geometry events to the live pump when AppKit is inside a tracking loop.
fn live_if_tracking(window: &NSWindow) {
    let sh = shared();
    if !(window.inLiveResize() || sh.resizing.get()) {
        return;
    }
    let pump = sh.live.borrow().clone();
    if let Some(pump) = pump {
        let mut events: VecDeque<Event> = sh.queue.borrow_mut().drain(..).collect();
        pump(&mut events);
        sh.queue.borrow_mut().extend(events);
    }
}

fn modifiers(flags: NSEventModifierFlags) -> Modifiers {
    // Decision D4: Command is reported as Ctrl (code-behind shortcuts Ctrl+S work as Cmd+S), and
    // Control as the meta key.
    Modifiers {
        shift: flags.contains(NSEventModifierFlags::Shift),
        ctrl: flags.contains(NSEventModifierFlags::Command),
        alt: flags.contains(NSEventModifierFlags::Option),
        meta: flags.contains(NSEventModifierFlags::Control),
    }
}

/// UTF-16 offset to a byte offset in `s`.
fn utf16_to_byte(s: &str, units: usize) -> usize {
    let mut n = 0;
    for (i, c) in s.char_indices() {
        if n >= units {
            return i;
        }
        n += c.len_utf16();
    }
    s.len()
}

fn string_of(obj: &AnyObject) -> String {
    if let Some(a) = obj.downcast_ref::<NSAttributedString>() {
        a.string().to_string()
    } else if let Some(s) = obj.downcast_ref::<NSString>() {
        s.to_string()
    } else {
        String::new()
    }
}

// ---------------------------------------------------------------------------------------------
// The view
// ---------------------------------------------------------------------------------------------

struct ViewIvars {
    id: Cell<u64>,
    marked: RefCell<String>,
}

define_class!(
    // SAFETY: NSView has no subclassing requirements; KubunoView does not implement Drop.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "KubunoPlatformView"]
    #[ivars = ViewIvars]
    struct KubunoView;

    impl KubunoView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        /// The page's title bar decides what drags the window (`performWindowDragWithEvent:`).
        #[unsafe(method(mouseDownCanMoveWindow))]
        fn mouse_down_can_move_window(&self) -> bool {
            false
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            *shared().last_down.borrow_mut() = Some(event.retain());
            self.button(event, MouseButton::Left, true);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.button(event, MouseButton::Left, false);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.button(event, MouseButton::Right, true);
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.button(event, MouseButton::Right, false);
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.button(event, MouseButton::Middle, true);
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.button(event, MouseButton::Middle, false);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.moved(event);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.moved(event);
        }

        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            self.moved(event);
        }

        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            self.moved(event);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            push(Event::PointerLeave { window: self.wid() });
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let (dx, dy) = (event.scrollingDeltaX() as f32, event.scrollingDeltaY() as f32);
            let k = if event.hasPreciseScrollingDeltas() { 1.0 } else { 100.0 };
            push(Event::Wheel { window: self.wid(), dx: dx * k, dy: dy * k });
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let mods = modifiers(event.modifierFlags());
            push(Event::Key { window: self.wid(), vk: vk_from_mac_keycode(event.keyCode()), pressed: true, repeat: event.isARepeat(), mods });
            // Text, dead keys and IME go through the input context (NSTextInputClient below);
            // Command shortcuts do not produce text.
            if !mods.ctrl {
                let events = NSArray::from_slice(&[event]);
                self.interpretKeyEvents(&events);
            }
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            push(Event::Key { window: self.wid(), vk: vk_from_mac_keycode(event.keyCode()), pressed: false, repeat: false, mods: modifiers(event.modifierFlags()) });
        }
    }

    unsafe impl NSObjectProtocol for KubunoView {}

    unsafe impl NSTextInputClient for KubunoView {
        #[unsafe(method(insertText:replacementRange:))]
        fn insert_text(&self, string: &AnyObject, _replacement: NSRange) {
            let text = string_of(string);
            let id = self.wid();
            if !self.ivars().marked.borrow().is_empty() {
                self.ivars().marked.borrow_mut().clear();
                push(Event::Preedit { window: id, text: String::new(), cursor: None });
            }
            if !text.is_empty() && !text.chars().all(char::is_control) {
                push(Event::Text { window: id, text });
            }
        }

        #[unsafe(method(doCommandBySelector:))]
        fn do_command_by_selector(&self, selector: Sel) {
            // Keys are already reported as Event::Key; no text action here.
            if std::env::var_os("KUBUNO_APPKIT_TRACE").is_some() {
                eprintln!("appkit: doCommandBySelector {}", selector.name().to_string_lossy());
            }
        }

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        fn set_marked_text(&self, string: &AnyObject, selected: NSRange, _replacement: NSRange) {
            let text = string_of(string);
            let cursor = Some(utf16_to_byte(&text, selected.location));
            *self.ivars().marked.borrow_mut() = text.clone();
            push(Event::Preedit { window: self.wid(), text, cursor });
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            self.ivars().marked.borrow_mut().clear();
            push(Event::Preedit { window: self.wid(), text: String::new(), cursor: None });
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            NSRange::new(0, 0)
        }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            let n: usize = self.ivars().marked.borrow().encode_utf16().count();
            if n == 0 {
                NSRange::new(usize::MAX >> 1, 0)
            } else {
                NSRange::new(0, n)
            }
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool {
            !self.ivars().marked.borrow().is_empty()
        }

        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        fn attributed_substring(&self, _range: NSRange, _actual: NSRangePointer) -> Option<Retained<NSAttributedString>> {
            None
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes(&self) -> Retained<NSArray<NSAttributedStringKey>> {
            NSArray::new()
        }

        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        fn first_rect(&self, _range: NSRange, _actual: NSRangePointer) -> NSRect {
            // The caret area the page declared, in screen coordinates: the candidate window
            // opens under it.
            let area = shared().ime.borrow().get(&self.wid()).copied().unwrap_or(RectD::new(0.0, 0.0, 1.0, 20.0));
            let local = NSRect::new(NSPoint::new(area.x as f64, area.y as f64), NSSize::new(area.w.max(1.0) as f64, area.h as f64));
            let in_window = self.convertRect_toView(local, None);
            match self.window() {
                Some(w) => w.convertRectToScreen(in_window),
                None => in_window,
            }
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index(&self, _point: NSPoint) -> NSUInteger {
            0
        }
    }
);

impl KubunoView {
    fn new(mtm: MainThreadMarker, id: WindowId, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ViewIvars { id: Cell::new(id.0), marked: RefCell::new(String::new()) });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn wid(&self) -> WindowId {
        WindowId(self.ivars().id.get())
    }

    fn point(&self, event: &NSEvent) -> (f32, f32) {
        let p = self.convertPoint_fromView(event.locationInWindow(), None);
        (p.x as f32, p.y as f32)
    }

    fn button(&self, event: &NSEvent, button: MouseButton, pressed: bool) {
        let (x, y) = self.point(event);
        push(Event::PointerButton { window: self.wid(), x, y, button, pressed, clicks: 1 });
    }

    fn moved(&self, event: &NSEvent) {
        let (x, y) = self.point(event);
        push(Event::PointerMove { window: self.wid(), x, y });
    }
}

// ---------------------------------------------------------------------------------------------
// The window delegate
// ---------------------------------------------------------------------------------------------

struct DelegateIvars {
    id: Cell<u64>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "KubunoPlatformWindowDelegate"]
    #[ivars = DelegateIvars]
    struct KubunoDelegate;

    unsafe impl NSObjectProtocol for KubunoDelegate {}

    unsafe impl NSWindowDelegate for KubunoDelegate {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            push(Event::CloseRequested { window: self.wid() });
            false
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, notification: &NSNotification) {
            if let Some(window) = window_of(notification) {
                self.configured(&window);
                live_if_tracking(&window);
            }
        }

        #[unsafe(method(windowDidChangeBackingProperties:))]
        fn window_did_change_backing(&self, notification: &NSNotification) {
            if let Some(window) = window_of(notification) {
                self.configured(&window);
            }
        }

        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            push(Event::Focus { window: self.wid(), focused: true });
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            push(Event::Focus { window: self.wid(), focused: false });
        }
    }
);

fn window_of(notification: &NSNotification) -> Option<Retained<NSWindow>> {
    notification.object().and_then(|o| o.downcast::<NSWindow>().ok())
}

impl KubunoDelegate {
    fn new(mtm: MainThreadMarker, id: WindowId) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DelegateIvars { id: Cell::new(id.0) });
        unsafe { msg_send![super(this), init] }
    }

    fn wid(&self) -> WindowId {
        WindowId(self.ivars().id.get())
    }

    fn configured(&self, window: &NSWindow) {
        let id = self.wid();
        let zoomed = window.isZoomed();
        let sh = shared();
        let was = sh.maximized.borrow_mut().insert(id, zoomed);
        if was.is_some_and(|w| w != zoomed) {
            push(Event::Maximized { window: id, maximized: zoomed });
        }
        push(configured_event(id, window));
    }
}

fn configured_event(id: WindowId, window: &NSWindow) -> Event {
    let scale = window.backingScaleFactor() as f32;
    let size = window.contentView().map(|v| v.bounds().size).unwrap_or(NSSize::new(0.0, 0.0));
    Event::Configured { window: id, width: (size.width as f32 * scale).round() as u32, height: (size.height as f32 * scale).round() as u32, scale }
}

// ---------------------------------------------------------------------------------------------
// The backend
// ---------------------------------------------------------------------------------------------

struct Win {
    window: Retained<NSWindow>,
    view: Retained<KubunoView>,
    layer: Retained<CALayer>,
    _delegate: Option<Retained<KubunoDelegate>>,
    parent: Option<Retained<NSWindow>>,
    min: (f32, f32),
}

pub struct AppKitBackend {
    mtm: MainThreadMarker,
    app: Retained<NSApplication>,
    shared: Rc<Shared>,
    windows: RefCell<HashMap<WindowId, Rc<Win>>>,
}

/// Height of the primary screen: Cocoa's global coordinates grow upwards from its bottom edge.
fn primary_height(mtm: MainThreadMarker) -> f64 {
    NSScreen::screens(mtm).firstObject().map(|s| s.frame().size.height).unwrap_or(0.0)
}

impl AppKitBackend {
    pub fn new() -> Result<Self, String> {
        let mtm = MainThreadMarker::new().ok_or("the AppKit backend must run on the main thread")?;
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        app.finishLaunching();
        Ok(Self { mtm, app, shared: shared(), windows: RefCell::new(HashMap::new()) })
    }

    fn win(&self, id: WindowId) -> Option<Rc<Win>> {
        self.windows.borrow().get(&id).cloned()
    }

    /// The content view hosting our layer, with a tracking area for moves and exits.
    fn make_view(&self, id: WindowId, w: f64, h: f64) -> (Retained<KubunoView>, Retained<CALayer>) {
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h));
        let view = KubunoView::new(self.mtm, id, frame);
        let layer = CALayer::new();
        layer.setContentsGravity(unsafe { kCAGravityTopLeft });
        // Layer-hosting: AppKit never draws into this layer; we set its contents.
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        let options = NSTrackingAreaOptions::MouseEnteredAndExited | NSTrackingAreaOptions::MouseMoved | NSTrackingAreaOptions::ActiveAlways | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe { NSTrackingArea::initWithRect_options_owner_userInfo(NSTrackingArea::alloc(), NSRect::ZERO, options, Some(&view), None) };
        view.addTrackingArea(&area);
        (view, layer)
    }

    fn register(&self, id: WindowId, win: Win) {
        self.shared.maximized.borrow_mut().insert(id, win.window.isZoomed());
        push(configured_event(id, &win.window));
        self.windows.borrow_mut().insert(id, Rc::new(win));
    }

    /// Our own resize loop for the page's resize border (`begin_resize`): tracks the mouse until
    /// it is released, resizing the frame and live-pumping the repaints.
    fn resize_loop(&self, win: &Win, edge: Edge) {
        let start_mouse = NSEvent::mouseLocation();
        let start = win.window.frame();
        let min_frame = win.window.frameRectForContentRect(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(win.min.0 as f64, win.min.1 as f64))).size;
        self.shared.resizing.set(true);
        let mask = NSEventMask::LeftMouseDragged | NSEventMask::LeftMouseUp;
        let mode = unsafe { objc2_app_kit::NSEventTrackingRunLoopMode };
        loop {
            let Some(ev) = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(mask, Some(&NSDate::distantFuture()), mode, true) else { break };
            if ev.r#type() == NSEventType::LeftMouseUp {
                break;
            }
            let m = NSEvent::mouseLocation();
            let (dx, dy) = (m.x - start_mouse.x, m.y - start_mouse.y);
            let mut f = start;
            let (left, right, top, bottom) = match edge {
                Edge::Left => (true, false, false, false),
                Edge::Right => (false, true, false, false),
                Edge::Top => (false, false, true, false),
                Edge::Bottom => (false, false, false, true),
                Edge::TopLeft => (true, false, true, false),
                Edge::TopRight => (false, true, true, false),
                Edge::BottomLeft => (true, false, false, true),
                Edge::BottomRight => (false, true, false, true),
            };
            if right {
                f.size.width = (start.size.width + dx).max(min_frame.width);
            }
            if left {
                f.size.width = (start.size.width - dx).max(min_frame.width);
                f.origin.x = start.origin.x + start.size.width - f.size.width;
            }
            // Cocoa y grows upwards: the top edge follows +dy, the bottom edge moves the origin.
            if top {
                f.size.height = (start.size.height + dy).max(min_frame.height);
            }
            if bottom {
                f.size.height = (start.size.height - dy).max(min_frame.height);
                f.origin.y = start.origin.y + start.size.height - f.size.height;
            }
            win.window.setFrame_display(f, true);
            live_if_tracking(&win.window);
        }
        self.shared.resizing.set(false);
    }
}

impl Backend for AppKitBackend {
    fn name(&self) -> &'static str {
        "appkit"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { native_hit_test: false, native_popup_grab: false, popup_positioning: true, owned_windows: true, os_modal: false }
    }

    fn create_window(&self, id: WindowId, spec: &WindowSpec) -> Result<(), String> {
        let mtm = self.mtm;
        let mut style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable | NSWindowStyleMask::FullSizeContentView;
        if spec.resizable {
            style |= NSWindowStyleMask::Resizable;
        }
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(spec.width as f64, spec.height as f64));
        let window = unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), rect, style, NSBackingStoreType::Buffered, false) };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str(&spec.title));
        window.setTitlebarAppearsTransparent(true);
        window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        for b in [NSWindowButton::CloseButton, NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton] {
            if let Some(button) = window.standardWindowButton(b) {
                button.setHidden(true);
            }
        }
        window.setContentMinSize(NSSize::new(spec.min_width as f64, spec.min_height as f64));
        window.setAcceptsMouseMovedEvents(true);
        let (view, layer) = self.make_view(id, spec.width as f64, spec.height as f64);
        window.setContentView(Some(&view));
        let delegate = KubunoDelegate::new(mtm, id);
        window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        let parent = spec.owner.and_then(|o| self.win(o)).map(|o| o.window.clone());
        match &parent {
            Some(owner) => {
                // Centred on the owner, and attached to it (moves and orders with it).
                let of = owner.frame();
                let f = window.frame();
                window.setFrameOrigin(NSPoint::new(of.origin.x + (of.size.width - f.size.width) / 2.0, of.origin.y + (of.size.height - f.size.height) / 2.0));
                unsafe { owner.addChildWindow_ordered(&window, NSWindowOrderingMode::Above) };
            }
            None => {
                // Centred horizontally, near the top of the work area (like CW_USEDEFAULT on
                // Windows), so a menu opened low in the window can still drop below it.
                match window.screen().or_else(|| NSScreen::mainScreen(mtm)) {
                    Some(screen) => {
                        let vf = screen.visibleFrame();
                        let f = window.frame();
                        let top = vf.origin.y + vf.size.height - 24.0;
                        window.setFrameOrigin(NSPoint::new(vf.origin.x + (vf.size.width - f.size.width) / 2.0, (top - f.size.height).max(vf.origin.y)));
                    }
                    None => window.center(),
                }
            }
        }
        window.makeKeyAndOrderFront(None);
        window.makeFirstResponder(Some(&view));
        #[allow(deprecated)]
        self.app.activateIgnoringOtherApps(true);
        self.register(id, Win { window, view, layer, _delegate: Some(delegate), parent, min: (spec.min_width, spec.min_height) });
        Ok(())
    }

    fn create_popup(&self, id: WindowId, spec: &PopupSpec) -> Result<(), String> {
        let mtm = self.mtm;
        let parent = self.win(spec.parent).ok_or("no parent window")?;
        let h0 = primary_height(mtm);
        // The parent's client area and the work area in top-down screen points.
        let content = parent.window.convertRectToScreen(parent.view.frame());
        let (ox, oy) = (content.origin.x as f32, (h0 - (content.origin.y + content.size.height)) as f32);
        let vf = parent.window.screen().map(|s| s.visibleFrame()).unwrap_or(content);
        let work = RectD::new(vf.origin.x as f32, (h0 - (vf.origin.y + vf.size.height)) as f32, vf.size.width as f32, vf.size.height as f32);
        let (x, y) = place_popup(spec.anchor.offset(ox, oy), spec.width, spec.height, spec.placement, work);
        let frame = NSRect::new(NSPoint::new(x as f64, h0 - (y + spec.height) as f64), NSSize::new(spec.width as f64, spec.height as f64));
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(NSPanel::alloc(mtm), frame, NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel, NSBackingStoreType::Buffered, false);
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setLevel(NSPopUpMenuWindowLevel);
        panel.setHasShadow(true);
        panel.setAcceptsMouseMovedEvents(true);
        let (view, layer) = self.make_view(id, spec.width as f64, spec.height as f64);
        panel.setContentView(Some(&view));
        unsafe { parent.window.addChildWindow_ordered(&panel, NSWindowOrderingMode::Above) };
        panel.orderFront(None);
        let window: Retained<NSWindow> = Retained::into_super(panel);
        push(Event::PopupPlaced { window: id, x: x - ox, y: y - oy });
        self.register(id, Win { window, view, layer, _delegate: None, parent: Some(parent.window.clone()), min: (0.0, 0.0) });
        Ok(())
    }

    fn destroy(&self, id: WindowId) {
        let win = self.windows.borrow_mut().remove(&id);
        if let Some(win) = win {
            if let Some(parent) = &win.parent {
                parent.removeChildWindow(&win.window);
            }
            win.window.setDelegate(None);
            win.window.orderOut(None);
            win.window.close();
            // Keyboard focus back to the owner (the dialog was key).
            if let Some(parent) = &win.parent {
                if parent.isVisible() {
                    parent.makeKeyWindow();
                }
            }
        }
        self.shared.ime.borrow_mut().remove(&id);
        self.shared.maximized.borrow_mut().remove(&id);
    }

    fn present(&self, id: WindowId, width: u32, height: u32, rgba: &[u8]) {
        let Some(win) = self.win(id) else { return };
        if width == 0 || height == 0 || rgba.len() < (width * height * 4) as usize {
            return;
        }
        let data = unsafe { CFData::new(None, rgba.as_ptr(), rgba.len() as isize) };
        let Some(data) = data else { return };
        let Some(provider) = CGDataProvider::with_cf_data(Some(&data)) else { return };
        let space = CGColorSpace::with_name(Some(unsafe { objc2_core_graphics::kCGColorSpaceSRGB }));
        let image = unsafe {
            CGImage::new(
                width as usize,
                height as usize,
                8,
                32,
                width as usize * 4,
                space.as_deref(),
                CGBitmapInfo(CGImageAlphaInfo::PremultipliedLast.0),
                Some(&provider),
                std::ptr::null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        };
        let Some(image) = image else { return };
        let scale = win.window.backingScaleFactor();
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        win.layer.setContentsScale(scale as CGFloat);
        // SAFETY: a CGImage is a valid `contents` object of a CALayer.
        unsafe {
            let obj: &AnyObject = &*((&*image) as *const CGImage as *const AnyObject);
            win.layer.setContents(Some(obj));
        }
        CATransaction::commit();
    }

    fn set_title(&self, id: WindowId, title: &str) {
        if let Some(win) = self.win(id) {
            win.window.setTitle(&NSString::from_str(title));
        }
    }

    fn begin_move(&self, id: WindowId) {
        let Some(win) = self.win(id) else { return };
        let down = self.shared.last_down.borrow().clone();
        if let Some(event) = down {
            win.window.performWindowDragWithEvent(&event);
        }
    }

    fn begin_resize(&self, id: WindowId, edge: Edge) {
        // AppKit has no "start resizing from this edge" request: the system's own edges (a few
        // points around the frame) resize natively; the page's border runs our tracking loop.
        if let Some(win) = self.win(id) {
            self.resize_loop(&win, edge);
        }
    }

    fn set_maximized(&self, id: WindowId, maximized: bool) {
        if let Some(win) = self.win(id) {
            if win.window.isZoomed() != maximized {
                win.window.zoom(None);
            }
        }
    }

    fn is_maximized(&self, id: WindowId) -> bool {
        self.win(id).is_some_and(|w| w.window.isZoomed())
    }

    fn minimize(&self, id: WindowId) {
        if let Some(win) = self.win(id) {
            win.window.miniaturize(None);
        }
    }

    fn set_cursor(&self, _id: WindowId, cursor: Cursor) {
        let c = match cursor {
            Cursor::Arrow | Cursor::Wait => NSCursor::arrowCursor(),
            Cursor::IBeam => NSCursor::IBeamCursor(),
            Cursor::Hand => NSCursor::pointingHandCursor(),
            // The frame-resize cursors of macOS 15+ (the older resize cursors are deprecated).
            Cursor::SizeNS => NSCursor::frameResizeCursorFromPosition_inDirections(NSCursorFrameResizePosition::Top, NSCursorFrameResizeDirections::All),
            Cursor::SizeWE => NSCursor::frameResizeCursorFromPosition_inDirections(NSCursorFrameResizePosition::Left, NSCursorFrameResizeDirections::All),
            Cursor::SizeNWSE => NSCursor::frameResizeCursorFromPosition_inDirections(NSCursorFrameResizePosition::TopLeft, NSCursorFrameResizeDirections::All),
            Cursor::SizeNESW => NSCursor::frameResizeCursorFromPosition_inDirections(NSCursorFrameResizePosition::TopRight, NSCursorFrameResizeDirections::All),
            Cursor::Move => NSCursor::openHandCursor(),
            Cursor::NotAllowed => NSCursor::operationNotAllowedCursor(),
            Cursor::Crosshair => NSCursor::crosshairCursor(),
        };
        c.set();
    }

    fn set_ime_area(&self, id: WindowId, area: Option<RectD>) {
        let Some(win) = self.win(id) else { return };
        let changed = match area {
            Some(a) => self.shared.ime.borrow_mut().insert(id, a) != Some(a),
            None => self.shared.ime.borrow_mut().remove(&id).is_some(),
        };
        if changed {
            if let Some(ctx) = win.view.inputContext() {
                if area.is_none() {
                    ctx.discardMarkedText();
                }
                ctx.invalidateCharacterCoordinates();
            }
        }
    }

    fn double_click_time(&self) -> Duration {
        Duration::from_secs_f64(NSEvent::doubleClickInterval())
    }

    fn wait(&self, deadline: Option<Instant>, out: &mut VecDeque<Event>) {
        loop {
            out.extend(self.shared.queue.borrow_mut().drain(..));
            if !out.is_empty() {
                return;
            }
            let until = match deadline {
                Some(d) => {
                    let now = Instant::now();
                    if d <= now {
                        return;
                    }
                    NSDate::dateWithTimeIntervalSinceNow((d - now).as_secs_f64())
                }
                None => NSDate::distantFuture(),
            };
            let mode = unsafe { NSDefaultRunLoopMode };
            let Some(event) = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&until), mode, true) else {
                // Deadline reached.
                out.extend(self.shared.queue.borrow_mut().drain(..));
                return;
            };
            if event.r#type() == NSEventType::ApplicationDefined && event.subtype().0 == WAKE_SUBTYPE {
                out.extend(self.shared.queue.borrow_mut().drain(..));
                return;
            }
            // No borrow is held here: the view and delegate callbacks re-enter `Shared`.
            self.app.sendEvent(&event);
        }
    }

    fn wake_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::new(|| {
            dispatch2::DispatchQueue::main().exec_async(|| {
                let Some(mtm) = MainThreadMarker::new() else { return };
                let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                    NSEventType::ApplicationDefined,
                    NSPoint::new(0.0, 0.0),
                    NSEventModifierFlags::empty(),
                    0.0,
                    0,
                    None,
                    WAKE_SUBTYPE,
                    0,
                    0,
                );
                if let Some(event) = event {
                    NSApplication::sharedApplication(mtm).postEvent_atStart(&event, false);
                }
            });
        })
    }

    fn set_live_pump(&self, pump: LivePump) {
        *self.shared.live.borrow_mut() = Some(pump);
    }
}
