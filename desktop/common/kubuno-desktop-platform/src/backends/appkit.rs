//! The AppKit backend (macOS): `NSWindow`s with a transparent, hidden title bar over a full-size
//! content view (the page draws its own caption and buttons, decision D3; the window keeps the
//! system's edge resizing, shadow, Mission Control and full-screen behaviour), one `NSView`
//! subclass per window that queues mouse/keyboard events and implements `NSTextInputClient`
//! (marked text = pre-edit, `insertText:` = commits, dead keys included), borderless
//! non-activating `NSPanel` popups placed in screen coordinates, and a blocking wait built on
//! `nextEventMatchingMask:untilDate:inMode:dequeue:` + `sendEvent:` - re-entrant by nature, so the
//! platform's nested modal loops need nothing more.
//!
//! **Presenter.** Each window owns ONE `IOSurface` (premultiplied BGRA bytes, sRGB) that the
//! `CALayer` of its layer-hosting view shows as its `contents`. The window server composites
//! straight from that memory, so [`Backend::draw`] lends the locked surface to the paint callback,
//! which rewrites only its dirty rectangles in place, and `-[CALayer setContentsChanged]` makes
//! Core Animation composite it again: no copy and no new image per frame. That selector is not in
//! the public headers; where it is missing, two surfaces alternate instead and the previous frame's
//! damage is copied into the one being reused (buffer age 2). Windows and popups are transparent
//! where their frame is: rounded corners and popup shadows are the page's own pixels.
//!
//! The Objective-C callbacks only queue [`Event`]s into a thread-local queue; the exception is the
//! live pump while AppKit runs its own tracking loop (live resize by the window edges, and our own
//! edge-resize loop), so the content follows the frame.

mod services;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSCursor, NSCursorFrameResizeDirections, NSCursorFrameResizePosition, NSEvent, NSEventMask,
    NSEventModifierFlags, NSEventType, NSMenu, NSMenuItem, NSPanel, NSPopUpMenuWindowLevel, NSResponder, NSScreen, NSTextInputClient, NSTrackingArea, NSTrackingAreaOptions,
    NSView, NSWindow, NSWindowButton, NSWindowCollectionBehavior, NSWindowDelegate, NSWindowOrderingMode, NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CGFloat};
use objc2_foundation::{
    NSArray, NSAttributedString, NSAttributedStringKey, NSDate, NSDefaultRunLoopMode, NSNotification, NSPoint, NSRange, NSRangePointer, NSRect, NSSize,
    NSString, NSUInteger,
};
use objc2_io_surface::{
    kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow, kIOSurfaceColorSpace, kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth, IOSurfaceLockOptions, IOSurfaceRef,
};
use objc2_quartz_core::{kCAGravityTopLeft, CALayer, CATransaction};

use crate::keys::vk_from_mac_keycode;
use crate::{
    place_popup, Backend, Capabilities, Cursor, Edge, Event, FrameBuffer, Modifiers, MouseButton, PixelRect, PopupSpec, RectD, ScreenGeometry, WindowId, WindowSpec,
};

/// Subtype of the application-defined event that interrupts `wait`.
const WAKE_SUBTYPE: i16 = 0x4B57;

/// What Windows reports for a key the input method consumed (`VK_PROCESSKEY`): reported the
/// same way here, so a text box does not act on Return/Backspace/arrows that edit the pre-edit.
const VK_PROCESSKEY: u16 = 0xE5;

/// One mouse-wheel notch, in DIP (the host's `WHEEL_NOTCH_DIP`).
const WHEEL_NOTCH_DIP: f32 = 100.0;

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
    /// The last mouse-down, for `performWindowDragWithEvent:` and the start of an edge resize.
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

/// The modifier flag a modifier key (`kVK_*`) sets, for `flagsChanged:`.
fn modifier_flag(code: u16) -> Option<NSEventModifierFlags> {
    Some(match code {
        0x38 | 0x3C => NSEventModifierFlags::Shift,
        0x3B | 0x3E => NSEventModifierFlags::Control,
        0x3A | 0x3D => NSEventModifierFlags::Option,
        0x37 | 0x36 => NSEventModifierFlags::Command,
        0x39 => NSEventModifierFlags::CapsLock,
        _ => return None,
    })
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

/// A wheel event in the platform's convention: DIP, web sign (`dy > 0` scrolls down, the content
/// moves up). AppKit's `scrollingDelta*` is positive when the content moves down and already
/// includes the user's "natural scrolling" choice; precise deltas (trackpads, Magic Mouse) are
/// points, i.e. DIP, line deltas (wheel mice) are notches.
fn wheel_dip(dx: f64, dy: f64, precise: bool) -> (f32, f32) {
    let k = if precise { 1.0 } else { WHEEL_NOTCH_DIP };
    (-(dx as f32) * k, -(dy as f32) * k)
}

// ---------------------------------------------------------------------------------------------
// The presenter: IOSurface frame buffers shown by the view's layer
// ---------------------------------------------------------------------------------------------

/// `'BGRA'`: premultiplied B, G, R, A bytes per pixel (`kCVPixelFormatType_32BGRA`), what Core
/// Animation shows as `kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little`.
const FOURCC_BGRA: i32 = 0x4247_5241;

/// One frame buffer, shared with the window server (it composites from this memory).
struct Surface {
    io: CFRetained<IOSurfaceRef>,
}

impl Surface {
    fn new(width: u32, height: u32) -> Option<Self> {
        // SAFETY: the keys are IOSurface's documented property keys and every value is a CFNumber
        // of the documented meaning; the colour space value is a CFString name.
        unsafe {
            let stride = IOSurfaceRef::align_property(kIOSurfaceBytesPerRow, width as usize * 4);
            let (w, h) = (CFNumber::new_i32(width as i32), CFNumber::new_i32(height as i32));
            let bpe = CFNumber::new_i32(4);
            let bpr = CFNumber::new_isize(stride as isize);
            let format = CFNumber::new_i32(FOURCC_BGRA);
            let keys: [&CFString; 5] = [kIOSurfaceWidth, kIOSurfaceHeight, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow, kIOSurfacePixelFormat];
            let props = CFDictionary::<CFString, CFNumber>::from_slices(&keys, &[&*w, &*h, &*bpe, &*bpr, &*format]);
            let io = IOSurfaceRef::new(props.as_opaque())?;
            // The frames are sRGB on every platform: the window server colour-matches them to the
            // display (wide-gamut panels included), as it did for the S2 `CGImage`s.
            io.set_value(kIOSurfaceColorSpace, objc2_core_graphics::kCGColorSpaceSRGB);
            Some(Self { io })
        }
    }

    /// Locks the surface for the CPU and lends its pixels (rows of `stride` bytes) to `f`.
    fn with_pixels<R>(&self, read_only: bool, f: impl FnOnce(&mut [u8], usize) -> R) -> Option<R> {
        let options = if read_only { IOSurfaceLockOptions::ReadOnly } else { IOSurfaceLockOptions::empty() };
        // SAFETY: a null seed pointer is allowed.
        if unsafe { self.io.lock(options, std::ptr::null_mut()) } != 0 {
            return None;
        }
        let stride = self.io.bytes_per_row();
        let len = (stride * self.io.height()).min(self.io.alloc_size());
        // SAFETY: while the surface is locked its base address is valid for `alloc_size` bytes,
        // and nothing else in this process writes to it (the window server only reads).
        let data = unsafe { std::slice::from_raw_parts_mut(self.io.base_address().as_ptr().cast::<u8>(), len) };
        let result = f(data, stride);
        // SAFETY: as above; the slice is not used past this point.
        unsafe { self.io.unlock(options, std::ptr::null_mut()) };
        Some(result)
    }

    /// The surface as a layer's `contents` object (an `IOSurfaceRef` is toll-free bridged to the
    /// Objective-C `IOSurface` class).
    fn as_contents(&self) -> &AnyObject {
        let ptr: *const IOSurfaceRef = &*self.io;
        // SAFETY: every CF object is an Objective-C object; IOSurface is a valid layer content.
        unsafe { &*ptr.cast::<AnyObject>() }
    }
}

/// Copies the rectangles `rects` from `src` into `dst` (both `stride` bytes per row).
fn copy_rects(dst: &mut [u8], src: &[u8], stride: usize, rects: &[PixelRect], width: u32, height: u32) {
    for r in rects {
        let r = r.clamped(width, height);
        if r.is_empty() {
            continue;
        }
        let (x0, x1) = (r.x0 as usize * 4, r.x1 as usize * 4);
        for y in r.y0 as usize..r.y1 as usize {
            let o = y * stride;
            if o + x1 <= dst.len() && o + x1 <= src.len() {
                dst[o + x0..o + x1].copy_from_slice(&src[o + x0..o + x1]);
            }
        }
    }
}

/// A window's frame buffers: one surface written in place, or two alternating (fallback).
struct Buffer {
    surfaces: Vec<Surface>,
    /// The surface the layer shows.
    front: usize,
    width: u32,
    height: u32,
    /// The `contentsScale` the layer was given.
    scale: f64,
    /// Two surfaces: what the back one lacks of the front one (the front frame's damage); `None`
    /// when the back one holds no frame at all.
    behind: Option<Vec<PixelRect>>,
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
            let (dx, dy) = wheel_dip(event.scrollingDeltaX(), event.scrollingDeltaY(), event.hasPreciseScrollingDeltas());
            if dx != 0.0 || dy != 0.0 {
                push(Event::Wheel { window: self.wid(), dx, dy });
            }
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let mods = modifiers(event.modifierFlags());
            let sh = shared();
            let at = sh.queue.borrow().len();
            let had_marked = !self.ivars().marked.borrow().is_empty();
            // Text, dead keys and IME go through the input context (NSTextInputClient below);
            // Command shortcuts do not produce text.
            if !mods.ctrl {
                let events = NSArray::from_slice(&[event]);
                self.interpretKeyEvents(&events);
            }
            // A key the input method used (pre-edit before or after it) is VK_PROCESSKEY, like
            // Windows. The key comes before the text it produced, as WM_KEYDOWN before WM_CHAR.
            let ime = had_marked || !self.ivars().marked.borrow().is_empty();
            let vk = if ime { VK_PROCESSKEY } else { vk_from_mac_keycode(event.keyCode()) };
            let mut queue = sh.queue.borrow_mut();
            let at = at.min(queue.len());
            queue.insert(at, Event::Key { window: self.wid(), vk, pressed: true, repeat: event.isARepeat(), mods });
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            push(Event::Key { window: self.wid(), vk: vk_from_mac_keycode(event.keyCode()), pressed: false, repeat: false, mods: modifiers(event.modifierFlags()) });
        }

        /// Modifier keys alone (Shift, Control, Option, Command, Caps Lock) come here, not to
        /// `keyDown:`: reported as key presses/releases like on Windows.
        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            let code = event.keyCode();
            let Some(flag) = modifier_flag(code) else { return };
            let flags = event.modifierFlags();
            push(Event::Key { window: self.wid(), vk: vk_from_mac_keycode(code), pressed: flags.contains(flag), repeat: false, mods: modifiers(flags) });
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
            // The caret area the page declared (`set_ime_area`), in screen coordinates: the
            // candidate window opens under it.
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

        #[unsafe(method(windowDidEndLiveResize:))]
        fn window_did_end_live_resize(&self, notification: &NSNotification) {
            // The shadow follows the frame's alpha: recomputed once the size settles.
            if let Some(window) = window_of(notification) {
                window.invalidateShadow();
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
        let zoomed = is_zoomed(window);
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

/// Maximised = the window fills the work area of its screen (what `set_maximized` does, and what
/// the system's "Fill" tiling does).
fn is_zoomed(window: &NSWindow) -> bool {
    let Some(screen) = window.screen() else { return false };
    let (f, v) = (window.frame(), screen.visibleFrame());
    (f.origin.x - v.origin.x).abs() < 1.0 && (f.origin.y - v.origin.y).abs() < 1.0 && (f.size.width - v.size.width).abs() < 1.0 && (f.size.height - v.size.height).abs() < 1.0
}

// ---------------------------------------------------------------------------------------------
// The backend
// ---------------------------------------------------------------------------------------------

struct Win {
    window: Retained<NSWindow>,
    view: Retained<KubunoView>,
    layer: Retained<CALayer>,
    _delegate: Option<Retained<KubunoDelegate>>,
    /// The owner (dialogs) or parent (popups): this window is its child while shown.
    parent: Option<Retained<NSWindow>>,
    popup: bool,
    min: Cell<(f32, f32)>,
    buffer: RefCell<Option<Buffer>>,
    /// Shown with its next frame (created visible, or made visible before its first frame).
    show_pending: Cell<bool>,
    /// Attached to `parent` as a child window.
    attached: Cell<bool>,
    /// The frame to go back to when leaving the maximised state.
    restore: Cell<Option<NSRect>>,
    /// The app's title band height (DIP) the traffic lights are centred in; `0`: leave them where AppKit puts them.
    caption_band: Cell<f32>,
}


/// Debug aid: `KUBUNO_CAPTURE_NATIVE_CHROME=<dir>` writes, once, after the first frame of the first normal window,
/// the native chrome that `KUBUNO_CAPTURE_FRAME` cannot see (it only holds Kubuno's own pixels): the window's
/// frame view (`themeframe.png`) and its title-bar container (`titlebar.png`) through an in-process
/// `cacheDisplayInRect:` readback (no Screen Recording permission), plus `native-chrome.txt` with the frames of
/// the three standard buttons and the titles of the menu bar. It proves the real traffic lights and menu bar.
fn capture_native_chrome(win: &Win) {
    use std::sync::atomic::Ordering;
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(dir) = std::env::var_os("KUBUNO_CAPTURE_NATIVE_CHROME") else { return };
    if win.popup || DONE.load(Ordering::Relaxed) {
        return;
    }
    DONE.store(true, Ordering::Relaxed);
    let dir = std::path::PathBuf::from(dir);
    let _ = std::fs::create_dir_all(&dir);
    let mut report = String::new();
    for (name, b) in [("close", NSWindowButton::CloseButton), ("minimise", NSWindowButton::MiniaturizeButton), ("zoom", NSWindowButton::ZoomButton)] {
        match win.window.standardWindowButton(b) {
            Some(button) => {
                let f = button.frame();
                report.push_str(&format!(
                    "native {name} button: x={:.1} y={:.1} w={:.1} h={:.1} points (bottom-up), hidden={}\n",
                    f.origin.x,
                    f.origin.y,
                    f.size.width,
                    f.size.height,
                    button.isHidden()
                ));
            }
            None => report.push_str(&format!("native {name} button: MISSING\n")),
        }
    }
    report.push_str(&format!("window title: {}\n", win.window.title()));
    let app = NSApplication::sharedApplication(win.window.mtm());
    match app.mainMenu() {
        Some(bar) => {
            report.push_str(&format!("menu bar: {} top-level menus:", bar.numberOfItems()));
            for i in 0..bar.numberOfItems() {
                if let Some(sub) = bar.itemAtIndex(i).and_then(|item| item.submenu()) {
                    report.push_str(&format!(" \"{}\"", sub.title()));
                }
            }
            report.push('\n');
        }
        None => report.push_str("menu bar: NONE\n"),
    }
    fn png(view: &NSView) -> Option<Vec<u8>> {
        use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRepPropertyKey};
        use objc2_foundation::NSDictionary;
        let bounds = view.bounds();
        let rep = view.bitmapImageRepForCachingDisplayInRect(bounds)?;
        view.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
        let props: Retained<NSDictionary<NSBitmapImageRepPropertyKey, AnyObject>> = NSDictionary::new();
        // SAFETY: PNG is a valid storage type and the properties dictionary is empty.
        let data = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props) }?;
        Some(data.to_vec())
    }
    if let Some(content) = win.window.contentView() {
        // SAFETY: the content view is installed and alive.
        if let Some(frame_view) = unsafe { content.superview() } {
            if let Some(bytes) = png(&frame_view) {
                let _ = std::fs::write(dir.join("themeframe.png"), bytes);
            }
        }
    }
    if let Some(close) = win.window.standardWindowButton(NSWindowButton::CloseButton) {
        // SAFETY: the standard button is installed and alive.
        if let Some(titlebar) = unsafe { close.superview() } {
            if let Some(bytes) = png(&titlebar) {
                let _ = std::fs::write(dir.join("titlebar.png"), bytes);
            }
        }
    }
    let _ = std::fs::write(dir.join("native-chrome.txt"), report);
}


/// Centres the traffic lights vertically in the app's title band of `band` DIP, like Finder or Safari do in a
/// taller (unified) title bar: the title-bar container is resized to the band (it hangs from the window's top
/// edge) and each button keeps its native x and size, at the band's centre line. AppKit puts the container back to
/// its own height on a resize or a full-screen change, so this is applied again with every frame.
fn layout_caption(win: &Win) {
    let band = win.caption_band.get() as CGFloat;
    if band <= 0.0 {
        return;
    }
    let Some(close) = win.window.standardWindowButton(NSWindowButton::CloseButton) else { return };
    // SAFETY: the standard button is installed and alive, as are its ancestors for the window's life.
    let Some(titlebar) = (unsafe { close.superview() }) else { return };
    let Some(container) = (unsafe { titlebar.superview() }) else { return };
    let Some(content) = win.window.contentView() else { return };
    let (width, height) = (content.frame().size.width, content.frame().size.height);
    let want = NSRect::new(NSPoint::new(0.0, height - band), NSSize::new(width, band));
    let have = container.frame();
    if (have.origin.y - want.origin.y).abs() > 0.5 || (have.size.height - want.size.height).abs() > 0.5 || (have.size.width - want.size.width).abs() > 0.5 {
        container.setFrame(want);
        titlebar.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), want.size));
    }
    for b in [NSWindowButton::CloseButton, NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton] {
        if let Some(button) = win.window.standardWindowButton(b) {
            let f = button.frame();
            let y = ((band - f.size.height) / 2.0).round();
            if (f.origin.y - y).abs() > 0.5 {
                button.setFrameOrigin(NSPoint::new(f.origin.x, y));
            }
        }
    }
}

pub struct AppKitBackend {
    mtm: MainThreadMarker,
    app: Retained<NSApplication>,
    shared: Rc<Shared>,
    windows: RefCell<HashMap<WindowId, Rc<Win>>>,
    /// `-[CALayer setContentsChanged]` exists: one surface per window, updated in place.
    in_place: bool,
    /// The application delegate (receives `kubuno://` URLs); AppKit keeps only a weak reference.
    _app_delegate: Retained<services::KubunoAppDelegate>,
}

/// Height of the primary screen: Cocoa's global coordinates grow upwards from its bottom edge.
fn primary_height(mtm: MainThreadMarker) -> f64 {
    NSScreen::screens(mtm).firstObject().map(|s| s.frame().size.height).unwrap_or(0.0)
}

/// A Cocoa screen rectangle as top-down screen DIP.
fn top_down(r: NSRect, h0: f64) -> RectD {
    RectD::new(r.origin.x as f32, (h0 - (r.origin.y + r.size.height)) as f32, r.size.width as f32, r.size.height as f32)
}

/// The application's short name (the executable's file stem), for the menu bar titles.
/// The name the app showed the user ([`Backend::set_app_name`]), for the application menu.
static APP_NAME: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn app_name() -> String {
    if let Some(name) = APP_NAME.lock().ok().and_then(|n| n.clone()) {
        return name;
    }
    std::env::current_exe().ok().and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned())).unwrap_or_else(|| "Kubuno".into())
}

/// Installs the native macOS menu bar (decision D3, 2026-10-19 exception): the app menu (About,
/// Settings, Hide, Quit), File, Edit, a View menu ("Affichage" in French), Window and Help, with the
/// standard selectors that route through the responder chain to `NSApp` and the key window (an item
/// whose selector nobody handles disables itself, as on any native app). Titles follow the UI
/// language (French when `LANG` starts with `fr`). An application that wants its own commands in a
/// menu adds or replaces items after the window opens; this is the native default every Kubuno macOS
/// app shows.
fn install_menu_bar(mtm: MainThreadMarker, app: &NSApplication) {
    let french = std::env::var("LANG").is_ok_and(|l| l.to_ascii_lowercase().starts_with("fr"));
    let tr = |fr: &str, en: &str| -> String { if french { fr } else { en }.to_string() };
    let name = app_name();
    let cmd = NSEventModifierFlags::Command;
    let cmd_shift = NSEventModifierFlags::Command | NSEventModifierFlags::Shift;
    let cmd_opt = NSEventModifierFlags::Command | NSEventModifierFlags::Option;
    let cmd_ctrl = NSEventModifierFlags::Command | NSEventModifierFlags::Control;

    // Adds an item (title, selector, key equivalent, modifiers) to `menu` and returns it.
    let item = |menu: &NSMenu, title: &str, action: Option<Sel>, key: &str, mods: NSEventModifierFlags| {
        let it = NSMenuItem::alloc(mtm);
        // SAFETY: standard NSMenuItem initialiser with owned NSStrings and a standard selector.
        let it = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(it, &NSString::from_str(title), action, &NSString::from_str(key)) };
        if !key.is_empty() {
            it.setKeyEquivalentModifierMask(mods);
        }
        menu.addItem(&it);
        it
    };
    let sep = |menu: &NSMenu| menu.addItem(&NSMenuItem::separatorItem(mtm));
    // A submenu attached to the bar under `title`.
    let submenu = |bar: &NSMenu, title: &str| -> Retained<NSMenu> {
        let holder = NSMenuItem::new(mtm);
        let menu = NSMenu::alloc(mtm);
        let menu = NSMenu::initWithTitle(menu, &NSString::from_str(title));
        holder.setSubmenu(Some(&menu));
        bar.addItem(&holder);
        menu
    };

    let bar = NSMenu::new(mtm);

    // The application menu (shown under the bold app name, whatever the first submenu's title is).
    let app_menu = submenu(&bar, &name);
    item(&app_menu, &format!("{} {name}", tr("À propos de", "About")), Some(sel!(orderFrontStandardAboutPanel:)), "", cmd);
    sep(&app_menu);
    item(&app_menu, &tr("Réglages…", "Settings…"), Some(sel!(showSettings:)), ",", cmd);
    sep(&app_menu);
    item(&app_menu, &format!("{} {name}", tr("Masquer", "Hide")), Some(sel!(hide:)), "h", cmd);
    item(&app_menu, &tr("Masquer les autres", "Hide Others"), Some(sel!(hideOtherApplications:)), "h", cmd_opt);
    item(&app_menu, &tr("Tout afficher", "Show All"), Some(sel!(unhideAllApplications:)), "", cmd);
    sep(&app_menu);
    item(&app_menu, &format!("{} {name}", tr("Quitter", "Quit")), Some(sel!(terminate:)), "q", cmd);

    // File.
    let file = submenu(&bar, &tr("Fichier", "File"));
    item(&file, &tr("Nouveau", "New"), Some(sel!(newDocument:)), "n", cmd);
    item(&file, &tr("Ouvrir…", "Open…"), Some(sel!(openDocument:)), "o", cmd);
    sep(&file);
    item(&file, &tr("Fermer", "Close"), Some(sel!(performClose:)), "w", cmd);
    item(&file, &tr("Enregistrer", "Save"), Some(sel!(saveDocument:)), "s", cmd);
    item(&file, &tr("Enregistrer sous…", "Save As…"), Some(sel!(saveDocumentAs:)), "s", cmd_shift);
    sep(&file);
    item(&file, &tr("Imprimer…", "Print…"), Some(sel!(printDocument:)), "p", cmd);

    // Edit.
    let edit = submenu(&bar, &tr("Édition", "Edit"));
    item(&edit, &tr("Annuler", "Undo"), Some(sel!(undo:)), "z", cmd);
    item(&edit, &tr("Rétablir", "Redo"), Some(sel!(redo:)), "z", cmd_shift);
    sep(&edit);
    item(&edit, &tr("Couper", "Cut"), Some(sel!(cut:)), "x", cmd);
    item(&edit, &tr("Copier", "Copy"), Some(sel!(copy:)), "c", cmd);
    item(&edit, &tr("Coller", "Paste"), Some(sel!(paste:)), "v", cmd);
    sep(&edit);
    item(&edit, &tr("Tout sélectionner", "Select All"), Some(sel!(selectAll:)), "a", cmd);

    // View ("Affichage").
    let view = submenu(&bar, &tr("Affichage", "View"));
    item(&view, &tr("Activer le mode plein écran", "Enter Full Screen"), Some(sel!(toggleFullScreen:)), "f", cmd_ctrl);

    // Window ("Fenêtre"): the standard windows menu.
    let window_menu = submenu(&bar, &tr("Fenêtre", "Window"));
    item(&window_menu, &tr("Réduire", "Minimize"), Some(sel!(performMiniaturize:)), "m", cmd);
    item(&window_menu, &tr("Zoom", "Zoom"), Some(sel!(performZoom:)), "", cmd);
    sep(&window_menu);
    item(&window_menu, &tr("Tout ramener au premier plan", "Bring All to Front"), Some(sel!(arrangeInFront:)), "", cmd);
    app.setWindowsMenu(Some(&window_menu));

    // Help ("Aide").
    let help = submenu(&bar, &tr("Aide", "Help"));
    item(&help, &format!("{} {}", name, tr("Aide", "Help")), Some(sel!(showHelp:)), "?", cmd);
    app.setHelpMenu(Some(&help));

    app.setMainMenu(Some(&bar));
}

impl AppKitBackend {
    pub fn new() -> Result<Self, String> {
        let mtm = MainThreadMarker::new().ok_or("the AppKit backend must run on the main thread")?;
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        install_menu_bar(mtm, &app);
        let app_delegate = services::KubunoAppDelegate::new(mtm);
        app.setDelegate(Some(ProtocolObject::from_ref(&*app_delegate)));
        app.finishLaunching();
        // `KUBUNO_APPKIT_BUFFERS=2` forces the two-surface presenter (measurements, fallback test).
        let forced_double = std::env::var("KUBUNO_APPKIT_BUFFERS").is_ok_and(|v| v.trim() == "2");
        let in_place = !forced_double && CALayer::new().respondsToSelector(sel!(setContentsChanged));
        tracing::debug!("appkit: presenter with {} surface(s) per window", if in_place { 1 } else { 2 });
        Ok(Self { mtm, app, shared: shared(), windows: RefCell::new(HashMap::new()), in_place, _app_delegate: app_delegate })
    }

    /// Frame buffers per window of the presenter (1: in place, 2: alternating).
    pub fn buffers_per_window(&self) -> usize {
        if self.in_place {
            1
        } else {
            2
        }
    }

    fn win(&self, id: WindowId) -> Option<Rc<Win>> {
        self.windows.borrow().get(&id).cloned()
    }

    /// The content view hosting our layer, with a tracking area for moves and exits.
    fn make_view(&self, id: WindowId, w: f64, h: f64) -> (Retained<KubunoView>, Retained<CALayer>) {
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h));
        let view = KubunoView::new(self.mtm, id, frame);
        let layer = CALayer::new();
        // Never stretched: a frame of another size (during a resize) stays at the top left.
        layer.setContentsGravity(unsafe { kCAGravityTopLeft });
        layer.setOpaque(false);
        // Layer-hosting: AppKit never draws into this layer; we set its contents.
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        let options = NSTrackingAreaOptions::MouseEnteredAndExited | NSTrackingAreaOptions::MouseMoved | NSTrackingAreaOptions::ActiveAlways | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe { NSTrackingArea::initWithRect_options_owner_userInfo(NSTrackingArea::alloc(), NSRect::ZERO, options, Some(&view), None) };
        view.addTrackingArea(&area);
        (view, layer)
    }

    fn register(&self, id: WindowId, win: Win) {
        self.shared.maximized.borrow_mut().insert(id, is_zoomed(&win.window));
        push(configured_event(id, &win.window));
        self.windows.borrow_mut().insert(id, Rc::new(win));
    }

    fn activate_app(&self) {
        if self.app.respondsToSelector(sel!(activate)) {
            self.app.activate();
        } else {
            #[allow(deprecated)]
            self.app.activateIgnoringOtherApps(true);
        }
    }

    /// Orders a window in: attached to its owner/parent, key for a top-level window.
    fn show(&self, win: &Win) {
        win.show_pending.set(false);
        if let Some(parent) = &win.parent {
            if !win.attached.get() {
                // SAFETY: both windows are alive; the child is detached again before it closes.
                unsafe { parent.addChildWindow_ordered(&win.window, NSWindowOrderingMode::Above) };
                win.attached.set(true);
            }
        }
        if win.popup {
            win.window.orderFront(None);
        } else {
            if !self.app.isActive() {
                self.activate_app();
            }
            win.window.makeKeyAndOrderFront(None);
            win.window.makeFirstResponder(Some(&win.view));
        }
    }

    fn hide(&self, win: &Win) {
        win.show_pending.set(false);
        if let Some(parent) = &win.parent {
            if win.attached.replace(false) {
                parent.removeChildWindow(&win.window);
            }
        }
        win.window.orderOut(None);
    }

    /// Paints into the window's frame buffer and shows the result (see the module docs).
    fn draw_into(&self, win: &Win, width: u32, height: u32, paint: &mut dyn FnMut(FrameBuffer<'_>) -> Vec<PixelRect>) {
        let (width, height) = (width.max(1), height.max(1));
        let count = self.buffers_per_window();
        let scale = win.window.backingScaleFactor();
        let mut slot = win.buffer.borrow_mut();
        let realloc = slot.as_ref().is_none_or(|b| (b.width, b.height) != (width, height) || b.surfaces.len() != count);
        if realloc {
            // Our references go first; the layer keeps the old surface until it gets the new one.
            *slot = None;
            let surfaces: Option<Vec<Surface>> = (0..count).map(|_| Surface::new(width, height)).collect();
            let Some(surfaces) = surfaces else {
                tracing::error!("appkit: cannot allocate a {width} x {height} IOSurface");
                return;
            };
            *slot = Some(Buffer { surfaces, front: 0, width, height, scale: 0.0, behind: None });
        }
        let Some(buf) = slot.as_mut() else { return };
        let full = PixelRect::new(0, 0, width as i32, height as i32);
        let target = if count == 1 { 0 } else { 1 - buf.front };
        // Two surfaces: bring the reused one up to the shown frame first (buffer age 2).
        let catch_up: Option<Vec<PixelRect>> = match (count, realloc, &buf.behind) {
            (1, _, _) | (_, true, _) => None,
            (_, false, None) => Some(vec![full]),
            (_, false, Some(rects)) => Some(rects.clone()),
        };
        let fresh = realloc;
        let front = buf.front;
        let surfaces = &buf.surfaces;
        let painted = surfaces[target].with_pixels(false, |data, stride| {
            if let Some(rects) = &catch_up {
                let _ = surfaces[front].with_pixels(true, |src, _| copy_rects(data, src, stride, rects, width, height));
            }
            paint(FrameBuffer { data, width, height, stride, bgra: true, fresh })
        });
        let Some(mut dirty) = painted else {
            tracing::error!("appkit: cannot lock the frame buffer");
            return;
        };
        if fresh {
            dirty = vec![full];
        }
        dirty.retain(|r| !r.clamped(width, height).is_empty());
        let new_object = realloc || count == 2;
        if count == 2 {
            buf.behind = if realloc { None } else { Some(dirty.clone()) };
            buf.front = target;
        }
        if dirty.is_empty() && !new_object && buf.scale == scale {
            drop(slot);
            if win.show_pending.get() {
                self.show(win);
            }
            return;
        }
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        if buf.scale != scale {
            win.layer.setContentsScale(scale as CGFloat);
            buf.scale = scale;
        }
        if new_object {
            // SAFETY: an IOSurface is a valid `contents` object of a CALayer.
            unsafe { win.layer.setContents(Some(buf.surfaces[buf.front].as_contents())) };
        } else {
            // SAFETY: checked at start-up that CALayer responds to it; no arguments, no result.
            let _: () = unsafe { msg_send![&*win.layer, setContentsChanged] };
        }
        CATransaction::commit();
        drop(slot);
        if realloc && !win.popup && !win.window.inLiveResize() && !self.shared.resizing.get() {
            win.window.invalidateShadow();
        }
        if win.show_pending.get() {
            self.show(win);
        }
    }

    /// Our own resize loop for the page's resize border (`begin_resize`): tracks the mouse until
    /// it is released, resizing the frame and live-pumping the repaints.
    fn resize_loop(&self, win: &Win, edge: Edge) {
        // From where the button went down (the press that asked for the resize), in screen points.
        let start_mouse = match self.shared.last_down.borrow().as_ref() {
            Some(down) => match down.window(self.mtm) {
                Some(w) => w.convertPointToScreen(down.locationInWindow()),
                None => down.locationInWindow(),
            },
            None => NSEvent::mouseLocation(),
        };
        let start = win.window.frame();
        let min = win.min.get();
        let min_frame = win.window.frameRectForContentRect(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(min.0 as f64, min.1 as f64))).size;
        self.shared.resizing.set(true);
        let mask = NSEventMask::LeftMouseDragged | NSEventMask::LeftMouseUp;
        let mode = unsafe { objc2_app_kit::NSEventTrackingRunLoopMode };
        loop {
            let Some(ev) = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(mask, Some(&NSDate::distantFuture()), mode, true) else { break };
            if ev.r#type() == NSEventType::LeftMouseUp {
                break;
            }
            // Events of the window server carry a window (the cursor is the truth); an event
            // without one (posted by the application itself) carries screen coordinates.
            let m = if ev.windowNumber() == 0 { ev.locationInWindow() } else { NSEvent::mouseLocation() };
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
            // `windowDidResize:` repaints through the live pump inside this call, so the new
            // frame and its content reach Core Animation in the same transaction.
            win.window.setFrame_display(f, true);
            live_if_tracking(&win.window);
        }
        self.shared.resizing.set(false);
        win.window.invalidateShadow();
    }
}

impl Backend for AppKitBackend {
    fn name(&self) -> &'static str {
        "appkit"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { native_hit_test: false, native_popup_grab: false, popup_positioning: true, owned_windows: true, os_modal: false, native_caption_buttons: true, transparent_windows: true }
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
        // Decision D3 (2026-10-19 exception): macOS keeps the NATIVE window buttons (the traffic
        // lights) at their native positions, top left, with their native behaviour. The content view
        // is full-size (`FullSizeContentView`), so Kubuno draws its title bar under them and leaves
        // their area free; the host draws no caption buttons of its own (`native_caption_buttons`).
        // The buttons float above the content view, so they receive their own clicks.
        for b in [NSWindowButton::CloseButton, NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton] {
            if let Some(button) = window.standardWindowButton(b) {
                button.setHidden(false);
            }
        }
        // Transparent where the frame is (the page's rounded corners); the system shadow follows
        // the frame's alpha.
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setCollectionBehavior(if spec.owner.is_none() && spec.resizable {
            NSWindowCollectionBehavior::FullScreenPrimary
        } else {
            NSWindowCollectionBehavior::FullScreenAuxiliary
        });
        window.setContentMinSize(NSSize::new(spec.min_width as f64, spec.min_height as f64));
        window.setAcceptsMouseMovedEvents(true);
        let (view, layer) = self.make_view(id, spec.width as f64, spec.height as f64);
        window.setContentView(Some(&view));
        let delegate = KubunoDelegate::new(mtm, id);
        window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        let parent = spec.owner.and_then(|o| self.win(o)).map(|o| o.window.clone());
        match &parent {
            Some(owner) => {
                // Centred on the owner, and attached to it when shown (moves and orders with it).
                let of = owner.frame();
                let f = window.frame();
                window.setFrameOrigin(NSPoint::new(of.origin.x + (of.size.width - f.size.width) / 2.0, of.origin.y + (of.size.height - f.size.height) / 2.0));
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
        window.makeFirstResponder(Some(&view));
        // Shown with its first frame (never an empty window on screen).
        let win = Win {
            window,
            view,
            layer,
            _delegate: Some(delegate),
            parent,
            popup: false,
            min: Cell::new((spec.min_width, spec.min_height)),
            buffer: RefCell::new(None),
            show_pending: Cell::new(spec.visible),
            attached: Cell::new(false),
            restore: Cell::new(None),
            caption_band: Cell::new(0.0),
        };
        self.register(id, win);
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
        let work = top_down(vf, h0);
        let (x, y) = place_popup(spec.anchor.offset(ox, oy), spec.width, spec.height, spec.placement, work);
        let frame = NSRect::new(NSPoint::new(x as f64, h0 - (y + spec.height) as f64), NSSize::new(spec.width as f64, spec.height as f64));
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(NSPanel::alloc(mtm), frame, NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel, NSBackingStoreType::Buffered, false);
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setLevel(NSPopUpMenuWindowLevel);
        // The popup draws its own rounded corners and shadow: transparent, no system shadow.
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(false);
        // Dismissal is the platform's business (a press elsewhere, focus loss), not AppKit's.
        panel.setHidesOnDeactivate(false);
        panel.setCollectionBehavior(NSWindowCollectionBehavior::Transient | NSWindowCollectionBehavior::IgnoresCycle | NSWindowCollectionBehavior::FullScreenAuxiliary);
        // A tooltip lets the pointer through to what is under it.
        panel.setIgnoresMouseEvents(!spec.grab);
        panel.setAcceptsMouseMovedEvents(true);
        let (view, layer) = self.make_view(id, spec.width as f64, spec.height as f64);
        panel.setContentView(Some(&view));
        let window: Retained<NSWindow> = Retained::into_super(panel);
        push(Event::PopupPlaced { window: id, x: x - ox, y: y - oy });
        // Shown with its first frame.
        let win = Win {
            window,
            view,
            layer,
            _delegate: None,
            parent: Some(parent.window.clone()),
            popup: true,
            min: Cell::new((0.0, 0.0)),
            buffer: RefCell::new(None),
            show_pending: Cell::new(true),
            attached: Cell::new(false),
            restore: Cell::new(None),
            caption_band: Cell::new(0.0),
        };
        self.register(id, win);
        Ok(())
    }

    fn destroy(&self, id: WindowId) {
        let win = self.windows.borrow_mut().remove(&id);
        if let Some(win) = win {
            let was_key = win.window.isKeyWindow();
            if let Some(parent) = &win.parent {
                if win.attached.replace(false) {
                    parent.removeChildWindow(&win.window);
                }
            }
            win.window.setDelegate(None);
            win.window.orderOut(None);
            // The surfaces go with the window.
            unsafe { win.layer.setContents(None) };
            win.buffer.borrow_mut().take();
            win.window.close();
            // Keyboard focus back to the owner (the dialog was key).
            if let Some(parent) = &win.parent {
                if was_key && !win.popup && parent.isVisible() {
                    parent.makeKeyWindow();
                }
            }
        }
        self.shared.ime.borrow_mut().remove(&id);
        self.shared.maximized.borrow_mut().remove(&id);
    }

    fn present(&self, id: WindowId, width: u32, height: u32, rgba: &[u8]) {
        let row = width as usize * 4;
        if rgba.len() < row * height as usize {
            return;
        }
        self.draw(id, width, height, &mut |fb| {
            for (dst, src) in fb.data.chunks_mut(fb.stride).zip(rgba.chunks(row)) {
                for (d, s) in dst[..row].as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                    *d = [s[2], s[1], s[0], s[3]];
                }
            }
            vec![PixelRect::new(0, 0, width as i32, height as i32)]
        });
    }

    fn draw(&self, id: WindowId, width: u32, height: u32, paint: &mut dyn FnMut(FrameBuffer<'_>) -> Vec<PixelRect>) {
        if let Some(win) = self.win(id) {
            self.draw_into(&win, width, height, paint);
            layout_caption(&win);
            capture_native_chrome(&win);
        }
    }

    fn set_visible(&self, id: WindowId, visible: bool) {
        let Some(win) = self.win(id) else { return };
        let has_frame = win.buffer.borrow().is_some();
        match (visible, has_frame) {
            (true, true) => self.show(&win),
            // No frame yet: it appears with its first one.
            (true, false) => win.show_pending.set(true),
            (false, _) => self.hide(&win),
        }
    }

    fn activate(&self, id: WindowId) {
        let Some(win) = self.win(id) else { return };
        if win.window.isMiniaturized() {
            win.window.deminiaturize(None);
        }
        self.activate_app();
        self.show(&win);
    }

    fn set_size(&self, id: WindowId, width: f32, height: f32) {
        let Some(win) = self.win(id) else { return };
        // The top-left corner stays where it is (Cocoa keeps the bottom-left one).
        let f = win.window.frame();
        let top_left = NSPoint::new(f.origin.x, f.origin.y + f.size.height);
        win.window.setContentSize(NSSize::new(width as f64, height as f64));
        win.window.setFrameTopLeftPoint(top_left);
    }

    fn set_native_caption_band(&self, id: WindowId, height: f32) {
        if let Some(win) = self.win(id) {
            if (win.caption_band.get() - height).abs() > f32::EPSILON {
                win.caption_band.set(height);
                layout_caption(&win);
            }
        }
    }

    fn set_app_name(&self, name: &str) {
        if let Ok(mut n) = APP_NAME.lock() {
            *n = Some(name.trim().to_string()).filter(|s| !s.is_empty());
        }
        install_menu_bar(self.mtm, &self.app);
    }

    fn set_min_size(&self, id: WindowId, width: f32, height: f32) {
        if let Some(win) = self.win(id) {
            win.min.set((width, height));
            win.window.setContentMinSize(NSSize::new(width as f64, height as f64));
        }
    }

    fn set_fullscreen(&self, id: WindowId, on: bool) {
        let Some(win) = self.win(id) else { return };
        // The system's full screen (its own Space, animated); the size arrives as `Configured`.
        if win.window.styleMask().contains(NSWindowStyleMask::FullScreen) != on {
            win.window.toggleFullScreen(None);
        }
    }

    fn screen_geometry(&self, id: WindowId) -> Option<ScreenGeometry> {
        let win = self.win(id)?;
        let h0 = primary_height(self.mtm);
        let content = top_down(win.window.convertRectToScreen(win.view.frame()), h0);
        let screen = win.window.screen().or_else(|| NSScreen::mainScreen(self.mtm))?;
        Some(ScreenGeometry { client_origin: Some((content.x, content.y)), work_area: top_down(screen.visibleFrame(), h0) })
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
        let Some(win) = self.win(id) else { return };
        if is_zoomed(&win.window) == maximized {
            return;
        }
        // Not `zoom:`: its animation resizes the window in steps while the page that asked is
        // still running, so the content could not follow. The new frame and the page's next
        // frame reach the screen together instead.
        if maximized {
            let Some(screen) = win.window.screen().or_else(|| NSScreen::mainScreen(self.mtm)) else { return };
            win.restore.set(Some(win.window.frame()));
            win.window.setFrame_display(screen.visibleFrame(), true);
        } else {
            let frame = win.restore.take().unwrap_or_else(|| {
                // Maximised by the system: three quarters of the work area, centred.
                let v = win.window.screen().map(|s| s.visibleFrame()).unwrap_or(win.window.frame());
                let (w, h) = (v.size.width * 0.75, v.size.height * 0.75);
                NSRect::new(NSPoint::new(v.origin.x + (v.size.width - w) / 2.0, v.origin.y + (v.size.height - h) / 2.0), NSSize::new(w, h))
            });
            win.window.setFrame_display(frame, true);
        }
    }

    fn is_maximized(&self, id: WindowId) -> bool {
        self.win(id).is_some_and(|w| is_zoomed(&w.window))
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

    fn clipboard_write(&self, items: &[crate::ClipboardItem]) -> bool {
        services::write(items)
    }

    fn clipboard_read(&self, mime: &str) -> Option<Vec<u8>> {
        services::read(mime)
    }

    fn clipboard_formats(&self) -> Vec<String> {
        services::formats()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_follows_the_web_sign() {
        // A wheel notch toward the user: AppKit reports -1 line; the platform scrolls down 100 DIP.
        assert_eq!(wheel_dip(0.0, -1.0, false), (0.0, 100.0));
        // A trackpad moving the content down by 30 points scrolls up 30 DIP.
        assert_eq!(wheel_dip(0.0, 30.0, true), (0.0, -30.0));
        assert_eq!(wheel_dip(2.0, 0.0, false), (-200.0, 0.0));
    }

    #[test]
    fn rects_copy_between_buffers() {
        let (w, h, stride) = (4u32, 3u32, 20usize);
        let src: Vec<u8> = (0..stride * h as usize).map(|i| i as u8).collect();
        let mut dst = vec![0u8; src.len()];
        copy_rects(&mut dst, &src, stride, &[PixelRect::new(1, 1, 3, 2), PixelRect::new(3, 2, 9, 9)], w, h);
        assert_eq!(&dst[stride + 4..stride + 12], &src[stride + 4..stride + 12]);
        assert_eq!(&dst[2 * stride + 12..2 * stride + 16], &src[2 * stride + 12..2 * stride + 16]);
        assert!(dst[..stride].iter().all(|&b| b == 0));
        assert_eq!(&dst[stride..stride + 4], &[0, 0, 0, 0]);
    }

    #[test]
    fn modifier_keys_have_flags() {
        assert_eq!(modifier_flag(0x37), Some(NSEventModifierFlags::Command));
        assert_eq!(modifier_flag(0x3B), Some(NSEventModifierFlags::Control));
        assert_eq!(modifier_flag(0x00), None);
    }
}
