//! appkit_m4_test (macOS only): the M4 checks of the AppKit backend, run in the user's session.
//!
//! One window painted by the portable raster renderer straight into the frame buffer the backend
//! lends (`Platform::draw`, damage tracking: the path of the framework host), then a script:
//!
//! * presenter: timings of frames with a few dirty rectangles and of full frames (paint, the
//!   backend's own cost, the Core Animation commit), and a check that what the window server shows
//!   follows each in-place update (the window is captured back from the window server);
//! * window operations: `set_visible`, `screen_geometry`, `set_size`, `set_min_size`,
//!   `set_maximized`, `set_fullscreen`, `minimize`, `activate`;
//! * popups placed with `Placement::At`: a menu (`grab`) and a tooltip (click-through), their
//!   transparency, and the dismissal of the menu by a press outside it;
//! * input: decision D4 (Command = ctrl, Control = meta), modifier keys, wheel sign and scale,
//!   a dead key on the US layout (Option+e, e), the IME caret rectangle;
//! * live resize through the page's own border (`begin_resize`), driven by mouse events posted to
//!   this application (no Accessibility permission needed), with captures checking that the
//!   content follows the window.
//!
//! ```text
//! appkit_m4_test [--capture-dir DIR] [--log FILE] [--frames N] [--hold SECONDS] [--quick] [--no-inject]
//! ```
//! `--no-inject` skips the steps that post mouse/key events to the app (keys, dead keys, live
//! resize, caption clicks): those need the app to be the FOREGROUND/key app, which a headless run
//! (over SSH) is not, so they cannot be verified there and the resize loop would hang. The pure
//! platform operations (set_size, maximise, full screen, minimise, activate, hide, popups) still run.
//!
//! Every check prints `CHECK <name> PASS|FAIL|INFO <detail>` into the log.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("appkit_m4_test runs on macOS only");
}

#[cfg(target_os = "macos")]
fn main() {
    mac::main();
}

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::{c_char, c_void, CStr};
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use kubuno_desktop_gfx::{Color, TextFormat};
    use kubuno_desktop_platform::keys::vk;
    use kubuno_desktop_platform::{Chrome, Event, FrameBuffer, PixelRect, Placement, Platform, PopupSpec, RectD, WindowId, WindowSpec};
    use kubuno_desktop_raster::{encode_png, Damage, RasterCanvas, RasterContext, Surface};
    use kubuno_drive_desktop_app_controls::{Canvas, Rect, TextFormats, Theme};
    use objc2::rc::Retained;
    use objc2::{msg_send, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSPanel, NSScreen, NSWindow, NSWindowStyleMask};
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{CGBitmapInfo, CGDataProvider, CGEvent, CGEventFlags, CGEventType, CGImage, CGScrollEventUnit, CGWindowImageOption, CGWindowListOption};
    use objc2_foundation::{NSPoint, NSProcessInfo, NSRange, NSRect, NSString};
    use objc2_quartz_core::CATransaction;

    const TITLE: &str = "Kubuno M4 - AppKit backend test";
    const CAPTION_H: f32 = 40.0;
    const BUTTON_W: f32 = 46.0;
    const TOKEN_SCRIPT: u64 = 1;
    const TOKEN_WORKER: u64 = 2;
    /// The page's edge colour: the captures look for it at the window's right edge.
    const EDGE: (u8, u8, u8) = (220, 0, 160);
    const PROBE: RectD = RectD::new(24.0, 196.0, 48.0, 48.0);

    // ---- Text Input Sources (Carbon / HIToolbox), raw FFI, for the dead-key check -----------
    type CFTypeRef = *const c_void;
    #[link(name = "Carbon", kind = "framework")]
    extern "C" {
        static kTISPropertyInputSourceID: CFTypeRef;
        static kTISPropertyInputSourceIsEnabled: CFTypeRef;
        fn TISCreateInputSourceList(properties: CFTypeRef, include_all_installed: u8) -> CFTypeRef;
        fn TISGetInputSourceProperty(source: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
        fn TISCopyCurrentKeyboardInputSource() -> CFTypeRef;
        fn TISSelectInputSource(source: CFTypeRef) -> i32;
        fn TISEnableInputSource(source: CFTypeRef) -> i32;
        fn TISDisableInputSource(source: CFTypeRef) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFArrayGetCount(array: CFTypeRef) -> isize;
        fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
        fn CFStringGetCString(s: CFTypeRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFBooleanGetValue(b: CFTypeRef) -> u8;
        fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
    }

    fn source_id(source: CFTypeRef) -> String {
        // SAFETY: `source` is a TIS input source; the property is a CFString or null.
        unsafe {
            let s = TISGetInputSourceProperty(source, kTISPropertyInputSourceID);
            if s.is_null() {
                return String::new();
            }
            let mut buf = [0 as c_char; 256];
            if CFStringGetCString(s, buf.as_mut_ptr(), 256, 0x0800_0100) == 0 {
                return String::new();
            }
            CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
        }
    }

    fn find_source(id: &str) -> Option<CFTypeRef> {
        // SAFETY: plain TIS/CF calls; the list is released, the found source retained.
        unsafe {
            let list = TISCreateInputSourceList(std::ptr::null(), 1);
            if list.is_null() {
                return None;
            }
            let mut found = None;
            for i in 0..CFArrayGetCount(list) {
                let s = CFArrayGetValueAtIndex(list, i);
                if source_id(s) == id {
                    found = Some(CFRetain(s));
                    break;
                }
            }
            CFRelease(list);
            found
        }
    }

    /// The keyboard layout selected for the dead-key check, and how to go back.
    struct Sources {
        previous: CFTypeRef,
        enabled_by_us: Option<CFTypeRef>,
    }

    impl Sources {
        fn select(ids: &[&str], log: &mut Vec<String>) -> Option<(Sources, String)> {
            // SAFETY: TIS calls on sources found above.
            unsafe {
                let previous = TISCopyCurrentKeyboardInputSource();
                log.push(format!("previous input source: {}", source_id(previous)));
                for id in ids {
                    let Some(s) = find_source(id) else { continue };
                    let b = TISGetInputSourceProperty(s, kTISPropertyInputSourceIsEnabled);
                    let enabled = !b.is_null() && CFBooleanGetValue(b) != 0;
                    let mut enabled_by_us = None;
                    if !enabled {
                        log.push(format!("TISEnableInputSource({id}) = {}", TISEnableInputSource(s)));
                        enabled_by_us = Some(s);
                    }
                    log.push(format!("TISSelectInputSource({id}) = {}", TISSelectInputSource(s)));
                    return Some((Sources { previous, enabled_by_us }, id.to_string()));
                }
                None
            }
        }

        fn restore(&self, log: &mut Vec<String>) {
            // SAFETY: as above.
            unsafe {
                log.push(format!("restored input source {} ({})", source_id(self.previous), TISSelectInputSource(self.previous)));
                if let Some(s) = self.enabled_by_us {
                    log.push(format!("TISDisableInputSource({}) = {}", source_id(s), TISDisableInputSource(s)));
                }
            }
        }
    }

    // ---- Window-server captures -------------------------------------------------------------

    /// A window as the window server composites it (premultiplied RGBA, top-down).
    struct Cap {
        w: u32,
        h: u32,
        rgba: Vec<u8>,
        info: String,
    }

    impl Cap {
        fn px(&self, x: u32, y: u32) -> [u8; 4] {
            let i = (y.min(self.h.saturating_sub(1)) as usize * self.w as usize + x.min(self.w.saturating_sub(1)) as usize) * 4;
            [self.rgba[i], self.rgba[i + 1], self.rgba[i + 2], self.rgba[i + 3]]
        }
    }

    #[allow(deprecated)]
    fn capture(number: isize) -> Option<Cap> {
        let null = CGRect::new(CGPoint::new(f64::INFINITY, f64::INFINITY), CGSize::new(0.0, 0.0));
        let image = objc2_core_graphics::CGWindowListCreateImage(
            null,
            CGWindowListOption::OptionIncludingWindow,
            number as u32,
            CGWindowImageOption::BoundsIgnoreFraming | CGWindowImageOption::BestResolution,
        )?;
        let img = Some(&*image);
        let (w, h, bpr, bpp) = (CGImage::width(img), CGImage::height(img), CGImage::bytes_per_row(img), CGImage::bits_per_pixel(img));
        let info = CGImage::bitmap_info(img);
        let data = CGDataProvider::data(CGImage::data_provider(img).as_deref())?.to_vec();
        if bpp != 32 || w == 0 || h == 0 {
            return None;
        }
        let alpha = info.0 & CGBitmapInfo::AlphaInfoMask.0;
        let little = info.0 & CGBitmapInfo::ByteOrderMask.0 == CGBitmapInfo::ByteOrder32Little.0;
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let s = y * bpr + x * 4;
                let p = &data[s..s + 4];
                // Little-endian 32-bit with alpha first = B, G, R, A in memory; big/default with
                // alpha last = R, G, B, A.
                let px = match (little, alpha) {
                    (true, 1 | 3 | 5) => [p[3], p[2], p[1], p[0]],
                    (true, _) => [p[2], p[1], p[0], p[3]],
                    (false, 2 | 4 | 6) => [p[1], p[2], p[3], p[0]],
                    (false, _) => [p[0], p[1], p[2], p[3]],
                };
                rgba[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&px);
            }
        }
        Some(Cap { w: w as u32, h: h as u32, rgba, info: format!("bitmapInfo 0x{:x}, {bpr} bytes/row", info.0) })
    }

    fn near(a: [u8; 4], b: (u8, u8, u8), tol: i32) -> bool {
        (a[0] as i32 - b.0 as i32).abs() <= tol && (a[1] as i32 - b.1 as i32).abs() <= tol && (a[2] as i32 - b.2 as i32).abs() <= tol && a[3] > 200
    }

    // ---- Painting ---------------------------------------------------------------------------

    #[derive(Clone, Copy)]
    enum Kind {
        Main,
        Menu,
        Tooltip,
    }

    #[derive(Clone, Default)]
    struct Model {
        counter: u64,
        tint: u32,
        probe: (u8, u8, u8),
        info: String,
        maximized: bool,
    }

    struct Painter {
        ctx: RasterContext,
        theme: Theme,
        formats: TextFormats,
    }

    fn r(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect::new(x, y, x + w, y + h)
    }

    fn fmt(size: f32, weight: u16) -> TextFormat {
        TextFormat::new("Segoe UI Variable Text", size, weight)
    }

    fn rgb((r, g, b): (u8, u8, u8)) -> Color {
        Color::rgba8(r, g, b, 1.0)
    }

    /// Paints a window into the lent frame buffer through the raster renderer with damage tracking
    /// and returns the changed rectangles (what the framework host does).
    fn paint(pt: &Painter, kind: Kind, m: &Model, fb: FrameBuffer<'_>, scale: f32, damage: &mut Damage) -> Vec<PixelRect> {
        if fb.fresh {
            damage.invalidate();
        }
        let (w, h) = (fb.width as f32 / scale, fb.height as f32 / scale);
        let surface = Surface { data: fb.data, width: fb.width, height: fb.height, stride: fb.stride, bgra: fb.bgra };
        {
            let c = RasterCanvas::with_surface(&pt.ctx, surface, scale, &pt.theme, &pt.formats).with_damage(damage);
            let t = &pt.theme;
            c.clear(Color::rgba8(0, 0, 0, 0.0));
            match kind {
                Kind::Main => {
                    // Rounded corners drawn by the page (transparent outside), D3 caption buttons.
                    let k = (m.tint % 64) as u8;
                    let bg = Color::rgba8(243 - k, 244, 246 - k / 2, 1.0);
                    c.fill_rounded(&r(0.0, 0.0, w, h), 8.0, &t.titlebar_background);
                    c.fill_rounded(&r(0.0, CAPTION_H, w, h - CAPTION_H), 8.0, &bg);
                    c.fill_rounded(&r(0.0, CAPTION_H, w, 16.0), 0.0, &bg);
                    c.fill_rounded(&r(14.0, 12.0, 16.0, 16.0), 4.0, &t.accent);
                    c.text("K", &r(14.0, 12.0, 16.0, 16.0), &fmt(10.5, 700), &Color::WHITE, true);
                    c.text_ellipsis(TITLE, &r(40.0, 0.0, (w - 40.0 - 3.0 * BUTTON_W - 8.0).max(10.0), CAPTION_H), &fmt(12.0, 400), &t.text_primary);
                    for (i, icon) in ["X", if m.maximized { "Copy" } else { "Square" }, "Minus"].iter().enumerate() {
                        c.vector_icon(icon, &r(w - (i as f32 + 1.0) * BUTTON_W, 0.0, BUTTON_W, CAPTION_H), 14.0, &t.text_primary);
                    }
                    c.text_ellipsis(&m.info, &r(24.0, CAPTION_H + 12.0, w - 48.0, 20.0), &fmt(11.5, 400), &t.text_secondary);
                    c.text("Presenter: one IOSurface per window, written in place over the dirty tiles", &r(24.0, CAPTION_H + 40.0, w - 48.0, 24.0), &fmt(15.5, 500), &t.text_primary, false);
                    c.fill_rounded(&r(PROBE.x, PROBE.y, PROBE.w, PROBE.h), 6.0, &rgb(m.probe));
                    c.text("probe (verified in window-server captures)", &r(PROBE.x + 60.0, PROBE.y, 400.0, PROBE.h), &fmt(13.5, 400), &t.text_secondary, false);
                    // Three counters in different tiles: a frame with "a few dirty rectangles".
                    for (i, (x, y)) in [(24.0, 280.0), (w * 0.45, h * 0.5), (w - 200.0, h - 90.0)].iter().enumerate() {
                        c.fill_rounded(&r(*x, *y, 150.0, 40.0), 6.0, &t.card_background);
                        c.stroke_rounded(&r(*x, *y, 150.0, 40.0), 6.0, &t.card_stroke);
                        c.text(&format!("#{} frame {}", i + 1, m.counter), &r(*x, *y, 150.0, 40.0), &fmt(13.5, 500), &t.text_primary, true);
                    }
                    // The edges, for the live-resize captures.
                    c.fill_rounded(&r(w - 3.0, CAPTION_H + 10.0, 3.0, h - CAPTION_H - 20.0), 0.0, &rgb(EDGE));
                    c.fill_rounded(&r(10.0, h - 3.0, w - 20.0, 3.0), 0.0, &rgb(EDGE));
                    c.fill_rounded(&r(0.0, CAPTION_H + 10.0, 3.0, h - CAPTION_H - 20.0), 0.0, &rgb(EDGE));
                }
                Kind::Menu | Kind::Tooltip => {
                    // The popup's own shadow (a few translucent rounded rectangles in an 8 DIP
                    // margin) and rounded body: everything outside is transparent.
                    for (i, a) in [0.05f32, 0.06, 0.08].iter().enumerate() {
                        let d = 8.0 - 2.0 * i as f32;
                        c.fill_rounded(&r(8.0 - d, 8.0 - d + 2.0, w - 16.0 + 2.0 * d, h - 16.0 + 2.0 * d), 8.0 + d, &Color::rgba8(0, 0, 0, *a));
                    }
                    c.fill_rounded(&r(8.0, 8.0, w - 16.0, h - 16.0), 8.0, &t.flyout_background);
                    c.stroke_rounded(&r(8.0, 8.0, w - 16.0, h - 16.0), 8.0, &t.flyout_border);
                    let label = match kind {
                        Kind::Menu => "Menu (grab: true)",
                        _ => "Tooltip (grab: false, click-through)",
                    };
                    c.text(label, &r(8.0, 8.0, w - 16.0, h - 16.0), &fmt(13.5, 500), &t.text_primary, true);
                }
            }
            c.finish();
        }
        damage.dirty.iter().map(|d| PixelRect::new(d.x0, d.y0, d.x1, d.y1)).collect()
    }

    // ---- Statistics ---------------------------------------------------------------------------

    fn stats(v: &[f64]) -> String {
        if v.is_empty() {
            return "-".into();
        }
        let mut s = v.to_vec();
        s.sort_by(|a, b| a.total_cmp(b));
        let mean = s.iter().sum::<f64>() / s.len() as f64;
        let p = |q: f64| s[((s.len() - 1) as f64 * q).round() as usize];
        format!("median {:.3} ms, mean {:.3}, p95 {:.3}, max {:.3} (n={})", p(0.5), mean, p(0.95), s[s.len() - 1], s.len())
    }

    // ---- The test -----------------------------------------------------------------------------

    struct State {
        mtm: MainThreadMarker,
        start: Instant,
        log_file: Option<std::fs::File>,
        lines: Vec<String>,
        capture_dir: Option<PathBuf>,
        frames: usize,
        hold: f64,
        main: WindowId,
        model: Model,
        kinds: HashMap<WindowId, Kind>,
        damages: HashMap<WindowId, Damage>,
        script: Vec<(u64, &'static str)>,
        step: usize,
        events: Vec<Event>,
        configured: Vec<(u32, u32, f32)>,
        maximized: Vec<bool>,
        placed: HashMap<WindowId, (f32, f32)>,
        dismissed: Vec<WindowId>,
        menu: Option<WindowId>,
        tooltip: Option<WindowId>,
        in_resize: bool,
        resize_frames: Vec<f64>,
        resize_caps: Vec<(u32, u32, u32, u32, bool)>,
        sources: Option<Sources>,
        geometry: Option<kubuno_desktop_platform::ScreenGeometry>,
        frame_before: Option<NSRect>,
        wakes: u32,
        /// The window server lets this process capture its windows (Screen Recording granted,
        /// session unlocked).
        can_capture: bool,
        done: bool,
    }

    impl State {
        fn note(&mut self, line: impl Into<String>) {
            let line = format!("[{:8.3}s] {}", self.start.elapsed().as_secs_f64(), line.into());
            println!("{line}");
            if let Some(f) = self.log_file.as_mut() {
                let _ = writeln!(f, "{line}");
                let _ = f.flush();
            }
            self.lines.push(line);
        }

        fn check(&mut self, name: &str, pass: Option<bool>, detail: impl Into<String>) {
            let verdict = match pass {
                Some(true) => "PASS",
                Some(false) => "FAIL",
                None => "INFO",
            };
            self.note(format!("CHECK {name} {verdict} {}", detail.into()));
        }

        fn ns_window(&self, title: &str) -> Option<Retained<NSWindow>> {
            NSApplication::sharedApplication(self.mtm).windows().iter().find(|w| w.title().to_string() == title)
        }

        fn main_window(&self) -> Option<Retained<NSWindow>> {
            self.ns_window(TITLE)
        }

        /// The visible panels (popups), with their frames.
        fn panels(&self) -> Vec<Retained<NSWindow>> {
            NSApplication::sharedApplication(self.mtm).windows().iter().filter(|w| w.isVisible() && w.downcast_ref::<NSPanel>().is_some()).collect()
        }

        fn save(&mut self, name: &str, cap: &Cap) {
            let Some(dir) = self.capture_dir.clone() else { return };
            let path = dir.join(format!("{name}.png"));
            match encode_png(cap.w, cap.h, &cap.rgba).map_err(|e| e.to_string()).and_then(|png| std::fs::write(&path, png).map_err(|e| e.to_string())) {
                Ok(()) => self.note(format!("saved {} ({} x {}, {})", path.display(), cap.w, cap.h, cap.info)),
                Err(e) => self.note(format!("saving {name} failed: {e}")),
            }
        }
    }

    /// Draws a window now; returns (draw ms, paint ms).
    fn redraw(p: &Platform, pt: &Painter, s: &mut State, id: WindowId) -> (f64, f64) {
        let (w, h, scale) = p.size(id);
        if w == 0 || h == 0 {
            return (0.0, 0.0);
        }
        let kind = s.kinds.get(&id).copied().unwrap_or(Kind::Main);
        let model = &s.model;
        let damage = s.damages.entry(id).or_default();
        let mut paint_ms = 0.0;
        let t0 = Instant::now();
        p.draw(id, w, h, &mut |fb| {
            let t = Instant::now();
            let dirty = paint(pt, kind, model, fb, scale, damage);
            paint_ms = t.elapsed().as_secs_f64() * 1000.0;
            dirty
        });
        (t0.elapsed().as_secs_f64() * 1000.0, paint_ms)
    }

    fn uptime() -> f64 {
        NSProcessInfo::processInfo().systemUptime()
    }

    /// Posts a mouse event to this application, at (x, y) DIP in `window`'s client area.
    fn post_mouse(app: &NSApplication, window: &NSWindow, kind: NSEventType, x: f64, y: f64, clicks: isize) {
        let height = window.frame().size.height;
        let ev = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind,
            NSPoint::new(x, height - y),
            NSEventModifierFlags::empty(),
            uptime(),
            window.windowNumber(),
            None,
            0,
            clicks,
            1.0,
        );
        if let Some(ev) = ev {
            app.postEvent_atStart(&ev, false);
        }
    }

    /// Posts a drag to screen point (x, y) (Cocoa coordinates, no window: screen coordinates).
    fn post_drag(app: &NSApplication, x: f64, y: f64) {
        let ev = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            NSEventType::LeftMouseDragged,
            NSPoint::new(x, y),
            NSEventModifierFlags::empty(),
            uptime(),
            0,
            None,
            0,
            1,
            1.0,
        );
        if let Some(ev) = ev {
            app.postEvent_atStart(&ev, false);
        }
    }

    /// Where synthetic keys go: the application's queue (they reach the key window like the
    /// window server's), or straight to a window that cannot be key (a locked session: no
    /// application can be activated).
    enum KeyTarget<'a> {
        Queue(&'a NSApplication),
        Window(&'a NSWindow),
    }

    impl KeyTarget<'_> {
        fn send(&self, e: &NSEvent) {
            match self {
                KeyTarget::Queue(app) => app.postEvent_atStart(e, false),
                KeyTarget::Window(w) => w.sendEvent(e),
            }
        }
    }

    /// Posts a key (down + up) with `flags`, built as the window server builds it.
    fn post_key(to: &KeyTarget<'_>, code: u16, flags: CGEventFlags) {
        for down in [true, false] {
            let Some(cg) = CGEvent::new_keyboard_event(None, code, down) else { continue };
            CGEvent::set_flags(Some(&cg), flags);
            if let Some(e) = NSEvent::eventWithCGEvent(&cg) {
                to.send(&e);
            }
        }
    }

    /// Posts a modifier key change (`flagsChanged:`).
    fn post_flags(to: &KeyTarget<'_>, code: u16, flags: CGEventFlags) {
        let Some(cg) = CGEvent::new_keyboard_event(None, code, true) else { return };
        CGEvent::set_type(Some(&cg), CGEventType::FlagsChanged);
        CGEvent::set_flags(Some(&cg), flags);
        if let Some(e) = NSEvent::eventWithCGEvent(&cg) {
            to.send(&e);
        }
    }

    const SCRIPT: &[(u64, &str)] = &[
        (700, "show"),
        (400, "geometry"),
        (400, "bench-small"),
        (400, "bench-full"),
        (400, "bench-idle"),
        (400, "verify"),
        (300, "capture-main"),
        (300, "set-size"),
        (700, "check-size"),
        (200, "min-size"),
        (300, "maximize"),
        (900, "check-max"),
        (200, "restore"),
        (900, "check-restore"),
        (300, "popups"),
        (900, "check-popups"),
        (200, "dismiss"),
        (700, "check-dismiss"),
        (300, "keys-d4"),
        (900, "check-d4"),
        (200, "wheel"),
        (300, "check-wheel"),
        (300, "dead-keys-layout"),
        (900, "dead-keys-type"),
        (1200, "check-dead-keys"),
        (300, "ime-rect"),
        (300, "resize"),
        (3000, "check-resize"),
        (300, "fullscreen"),
        (2500, "check-fullscreen"),
        (300, "exit-fullscreen"),
        (2500, "check-exit-fullscreen"),
        (300, "minimize"),
        (1500, "check-minimize"),
        (300, "activate"),
        (1500, "check-activate"),
        (300, "hide"),
        (600, "check-hide"),
        (300, "show-again"),
        (600, "click-caption"),
        (1500, "check-caption"),
        (300, "idle"),
    ];

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
        let capture_dir = value("--capture-dir").map(PathBuf::from);
        if let Some(d) = &capture_dir {
            let _ = std::fs::create_dir_all(d);
        }
        let log_path = value("--log").map(PathBuf::from);
        let frames: usize = value("--frames").and_then(|v| v.parse().ok()).unwrap_or(120);
        let hold: f64 = value("--hold").and_then(|v| v.parse().ok()).unwrap_or(4.0);
        let quick = args.iter().any(|a| a == "--quick");
        // `--no-inject` drops the steps that need posted mouse/key events to reach a FOREGROUND app
        // (keys, dead keys, live resize, caption clicks). An app launched headless (over SSH, not
        // the frontmost app) never becomes key/active, so those events are not delivered and the
        // nested resize loop would otherwise hang until the watchdog; the pure platform operations
        // (full screen, minimise, activate, hide) still run and are checked.
        let no_inject = args.iter().any(|a| a == "--no-inject");
        let Some(mtm) = MainThreadMarker::new() else { return };
        // A watchdog: whatever happens, the process ends (a test must never stay on screen).
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(240));
            eprintln!("appkit_m4_test: watchdog fired");
            std::process::exit(3);
        });
        let platform = match kubuno_desktop_platform::backends::create("appkit") {
            Ok(b) => Platform::with_backend(b),
            Err(e) => {
                eprintln!("{e}");
                return;
            }
        };
        let painter = Rc::new(Painter { ctx: RasterContext::new(), theme: Theme::light(), formats: TextFormats::new(None) });
        let script: Vec<(u64, &'static str)> = if quick {
            SCRIPT.iter().copied().filter(|(_, n)| matches!(*n, "show" | "geometry" | "bench-small" | "bench-full" | "bench-idle" | "verify" | "capture-main" | "idle")).collect()
        } else if no_inject {
            SCRIPT
                .iter()
                .copied()
                .filter(|(_, n)| !matches!(*n, "keys-d4" | "check-d4" | "dead-keys-layout" | "dead-keys-type" | "check-dead-keys" | "resize" | "check-resize" | "click-caption" | "check-caption"))
                .collect()
        } else {
            SCRIPT.to_vec()
        };
        let st = Rc::new(RefCell::new(State {
            mtm,
            start: Instant::now(),
            log_file: log_path.as_ref().and_then(|p| std::fs::File::create(p).ok()),
            lines: Vec::new(),
            capture_dir,
            frames,
            hold,
            main: WindowId(0),
            model: Model { probe: (40, 160, 60), ..Model::default() },
            kinds: HashMap::new(),
            damages: HashMap::new(),
            script,
            step: 0,
            events: Vec::new(),
            configured: Vec::new(),
            maximized: Vec::new(),
            placed: HashMap::new(),
            dismissed: Vec::new(),
            menu: None,
            tooltip: None,
            in_resize: false,
            resize_frames: Vec::new(),
            resize_caps: Vec::new(),
            sources: None,
            geometry: None,
            frame_before: None,
            wakes: 0,
            can_capture: objc2_core_graphics::CGPreflightScreenCaptureAccess(),
            done: false,
        }));
        st.borrow_mut().note(format!(
            "appkit_m4_test pid {} on {}-{}, backend {}, KUBUNO_APPKIT_BUFFERS={:?}, screen-capture access {}",
            std::process::id(),
            std::env::consts::OS,
            std::env::consts::ARCH,
            platform.backend_name(),
            std::env::var("KUBUNO_APPKIT_BUFFERS").ok(),
            objc2_core_graphics::CGPreflightScreenCaptureAccess()
        ));
        // Created hidden: shown by the script (`set_visible`).
        let spec = WindowSpec { min_width: 480.0, min_height: 360.0, visible: false, ..WindowSpec::new(TITLE, 1280.0, 800.0) };
        let (st2, pt2) = (st.clone(), painter.clone());
        let main = platform.create_window(&spec, move |p, e| main_event(p, &pt2, &st2, e));
        let Ok(main) = main else { return };
        {
            let mut s = st.borrow_mut();
            s.main = main;
            s.kinds.insert(main, Kind::Main);
        }
        platform.set_timer(main, Duration::from_millis(SCRIPT[0].0), TOKEN_SCRIPT);
        let waker = platform.waker(main, TOKEN_WORKER);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(500));
            waker.wake();
        });
        let (st3, p2) = (st.clone(), platform.clone());
        platform.run_until(move || st3.borrow().done || !p2.is_open(main));
        let mut s = st.borrow_mut();
        if let Some(src) = s.sources.take() {
            let mut log = Vec::new();
            src.restore(&mut log);
            for l in log {
                s.note(l);
            }
        }
        let wakes = s.wakes;
        s.note(format!("end: cross-thread wakes received {wakes}"));
        drop(s);
        if platform.is_open(main) {
            platform.close(main);
        }
    }

    fn main_event(p: &Platform, pt: &Rc<Painter>, st: &Rc<RefCell<State>>, e: &Event) {
        let id = e.window();
        let mut guard = st.borrow_mut();
        let s = &mut *guard;
        match e {
            Event::Configured { width, height, scale, .. } => {
                s.configured.push((*width, *height, *scale));
                s.note(format!("main configured {width} x {height} px, scale {scale}"));
            }
            Event::Redraw { .. } => {
                let (pw, ph, scale) = p.size(id);
                let (w, h) = (pw as f32 / scale, ph as f32 / scale);
                let holes = (1..=3).map(|i| RectD::new(w - i as f32 * BUTTON_W, 0.0, BUTTON_W, CAPTION_H)).collect();
                p.set_chrome(id, Chrome { caption_height: CAPTION_H, holes, border: 6.0 });
                s.model.info = format!("backend {} | {pw} x {ph} px at scale {scale} = {w:.0} x {h:.0} DIP", p.backend_name());
                s.model.maximized = p.is_maximized(id);
                let (draw_ms, _) = redraw(p, pt, s, id);
                if s.in_resize {
                    s.resize_frames.push(draw_ms);
                    // Every few frames: what the window server shows right now, at the right edge.
                    if s.can_capture && s.resize_frames.len() % 4 == 1 {
                        CATransaction::flush();
                        std::thread::sleep(Duration::from_millis(40));
                        if let Some(win) = s.main_window() {
                            if let Some(cap) = capture(win.windowNumber()) {
                                let edge = cap.px(cap.w.saturating_sub((1.5 * scale) as u32), cap.h / 2);
                                let n = s.resize_frames.len();
                                if n == 1 {
                                    s.save("live-resize-first", &cap);
                                }
                                s.resize_caps.push((pw, ph, cap.w, cap.h, near(edge, EDGE, 40)));
                            }
                        }
                    }
                }
            }
            Event::Maximized { maximized, .. } => {
                s.maximized.push(*maximized);
                s.note(format!("main maximised = {maximized}"));
                p.request_redraw(id);
            }
            Event::CloseRequested { .. } => s.done = true,
            Event::Woken { token: TOKEN_WORKER, .. } => s.wakes += 1,
            Event::Timer { token: TOKEN_SCRIPT, .. } => {
                let i = s.step;
                s.step += 1;
                if let Some(next) = s.script.get(i + 1).map(|x| x.0) {
                    p.set_timer(id, Duration::from_millis(next), TOKEN_SCRIPT);
                }
                if let Some((_, name)) = s.script.get(i).copied() {
                    s.note(format!("step {name}"));
                    step(p, pt, st, s, name);
                }
            }
            Event::Key { .. } | Event::Text { .. } | Event::Preedit { .. } | Event::Wheel { .. } | Event::PointerButton { .. } | Event::Focus { .. } => {
                if !matches!(e, Event::Focus { .. }) {
                    s.note(format!("event {e:?}"));
                }
                s.events.push(e.clone());
            }
            _ => {}
        }
    }

    fn popup_event(p: &Platform, pt: &Painter, st: &Rc<RefCell<State>>, e: &Event) {
        let id = e.window();
        let mut guard = st.borrow_mut();
        let s = &mut *guard;
        match e {
            Event::PopupPlaced { x, y, .. } => {
                s.placed.insert(id, (*x, *y));
            }
            Event::Redraw { .. } => {
                redraw(p, pt, s, id);
            }
            Event::PopupDismissed { .. } => {
                s.dismissed.push(id);
                s.note(format!("popup {id:?} dismissed"));
                p.close(id);
            }
            _ => {}
        }
    }

    fn step(p: &Platform, pt: &Rc<Painter>, st: &Rc<RefCell<State>>, s: &mut State, name: &str) {
        let main = s.main;
        let app = NSApplication::sharedApplication(s.mtm);
        let (pw, ph, scale) = p.size(main);
        let (w, h) = (pw as f64 / scale as f64, ph as f64 / scale as f64);
        match name {
            "show" => {
                let before = s.main_window().is_some_and(|w| w.isVisible());
                p.set_visible(main, true);
                let after = s.main_window().is_some_and(|w| w.isVisible());
                s.check("set_visible(true)", Some(!before && after), format!("created hidden (visible before: {before}), visible after: {after}; app active {}", app.isActive()));
            }
            "geometry" => {
                let g = p.screen_geometry(main);
                let Some(win) = s.main_window() else { return };
                let h0 = NSScreen::screens(s.mtm).firstObject().map(|sc| sc.frame().size.height).unwrap_or(0.0);
                let f = win.frame();
                let expected = (f.origin.x as f32, (h0 - (f.origin.y + f.size.height)) as f32);
                let ok = g.is_some_and(|g| g.client_origin.is_some_and(|o| (o.0 - expected.0).abs() < 0.5 && (o.1 - expected.1).abs() < 0.5));
                s.check("screen_geometry", Some(ok), format!("{g:?}; NSWindow frame {f:?} (primary screen height {h0}) -> top-left origin {expected:?}"));
                s.geometry = g;
            }
            "bench-small" | "bench-full" => {
                let full = name == "bench-full";
                let (mut total, mut paint_v, mut over, mut flush) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
                for _ in 0..s.frames {
                    s.model.counter += 1;
                    if full {
                        s.model.tint += 1;
                    }
                    let (d, pm) = redraw(p, pt, s, main);
                    let t = Instant::now();
                    CATransaction::flush();
                    flush.push(t.elapsed().as_secs_f64() * 1000.0);
                    total.push(d);
                    paint_v.push(pm);
                    over.push(d - pm);
                }
                let dirty = s.damages.get(&main).map(|d| d.dirty.iter().map(|r| ((r.x1 - r.x0) * (r.y1 - r.y0)) as i64).sum::<i64>()).unwrap_or(0);
                let rects = s.damages.get(&main).map(|d| d.dirty.len()).unwrap_or(0);
                s.check(name, None, format!("{pw} x {ph} px, last frame {rects} dirty rectangles = {dirty} px"));
                s.check(&format!("{name} draw total"), None, stats(&total));
                s.check(&format!("{name} paint (raster)"), None, stats(&paint_v));
                s.check(&format!("{name} present (draw minus paint)"), None, stats(&over));
                s.check(&format!("{name} CATransaction flush"), None, stats(&flush));
            }
            "bench-idle" => {
                // Nothing changed: no rectangles, nothing shown.
                let mut v = Vec::new();
                for _ in 0..s.frames {
                    v.push(redraw(p, pt, s, main).0);
                }
                s.check("bench-idle draw (nothing changed)", None, stats(&v));
            }
            "verify" => {
                if !s.can_capture {
                    s.check("in-place updates reach the window server", None, "not verifiable here: no screen-capture access for this process (CGPreflightScreenCaptureAccess false: session locked or Screen Recording not granted); window captures come back fully transparent");
                    return;
                }
                let Some(win) = s.main_window() else { return };
                let colours = [(230, 40, 40), (40, 80, 230), (250, 200, 0), (20, 150, 90)];
                let (mut ok, mut n, mut first_fail) = (0, 0, None);
                let mut latency = Vec::new();
                for i in 0..16 {
                    let c = colours[i % colours.len()];
                    s.model.probe = c;
                    redraw(p, pt, s, main);
                    CATransaction::flush();
                    let t = Instant::now();
                    n += 1;
                    let mut seen = false;
                    while t.elapsed() < Duration::from_millis(300) {
                        if let Some(cap) = capture(win.windowNumber()) {
                            let px = cap.px(((PROBE.x + PROBE.w / 2.0) * scale) as u32, ((PROBE.y + PROBE.h / 2.0) * scale) as u32);
                            if near(px, c, 24) {
                                seen = true;
                                break;
                            }
                            if first_fail.is_none() && t.elapsed() > Duration::from_millis(250) {
                                first_fail = Some(format!("expected {c:?}, window server shows {px:?}"));
                            }
                        } else {
                            first_fail = Some("CGWindowListCreateImage returned nothing".into());
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    if seen {
                        ok += 1;
                        latency.push(t.elapsed().as_secs_f64() * 1000.0);
                    }
                }
                s.check("in-place updates reach the window server", Some(ok == n), format!("{ok}/{n} probe colours seen in captures; time to visible: {}; {}", stats(&latency), first_fail.unwrap_or_default()));
            }
            "capture-main" => {
                if !s.can_capture {
                    s.check("transparent corner", None, "not verifiable here (no screen-capture access)");
                    return;
                }
                let Some(win) = s.main_window() else { return };
                match capture(win.windowNumber()) {
                    Some(cap) => {
                        let corner = cap.px(0, 0);
                        let inside = cap.px(cap.w / 2, (CAPTION_H * scale / 2.0) as u32);
                        s.check("transparent corner", Some(corner[3] < 40 && inside[3] > 240), format!("alpha at (0,0) = {}, in the title bar = {}", corner[3], inside[3]));
                        // The system's own corner radius, where the frame is opaque: the first
                        // opaque pixel along the top row.
                        let first = (0..cap.w / 4).find(|&x| cap.px(x, 0)[3] > 200).unwrap_or(0);
                        s.check("corner radius (top row, first opaque px)", None, format!("{first} px at scale {scale}"));
                        s.save("main-window-server", &cap);
                    }
                    None => s.check("capture main", Some(false), "CGWindowListCreateImage returned nothing"),
                }
            }
            "set-size" => {
                s.geometry = p.screen_geometry(main);
                s.configured.clear();
                p.set_size(main, 1100.0, 720.0);
            }
            "check-size" => {
                let g = p.screen_geometry(main);
                let want = ((1100.0 * scale) as u32, (720.0 * scale) as u32);
                let got = s.configured.last().map(|c| (c.0, c.1));
                let same_origin = matches!((s.geometry.and_then(|g| g.client_origin), g.and_then(|g| g.client_origin)), (Some(a), Some(b)) if (a.0 - b.0).abs() < 0.5 && (a.1 - b.1).abs() < 0.5);
                s.check("set_size", Some(got == Some(want) && same_origin), format!("Configured {got:?}, wanted {want:?}; top-left kept: {same_origin} ({:?} -> {:?})", s.geometry.and_then(|g| g.client_origin), g.and_then(|g| g.client_origin)));
            }
            "min-size" => {
                p.set_min_size(main, 640.0, 420.0);
                let min = s.main_window().map(|w| w.contentMinSize());
                s.check("set_min_size", Some(min.is_some_and(|m| m.width == 640.0 && m.height == 420.0)), format!("contentMinSize {min:?}"));
            }
            "maximize" => {
                s.frame_before = s.main_window().map(|w| w.frame());
                s.configured.clear();
                s.maximized.clear();
                p.set_maximized(main, true);
            }
            "check-max" => {
                let Some(win) = s.main_window() else { return };
                let vf = win.screen().map(|sc| sc.visibleFrame());
                let got = s.configured.last().copied();
                let want = vf.map(|v| ((v.size.width * scale as f64).round() as u32, (v.size.height * scale as f64).round() as u32));
                let ok = p.is_maximized(main) && s.maximized == [true] && got.map(|g| (g.0, g.1)) == want;
                s.check("set_maximized(true)", Some(ok), format!("is_maximized {}, Maximized events {:?}, Configured {got:?}, work area {want:?}", p.is_maximized(main), s.maximized));
                if let Some(cap) = capture(win.windowNumber()).filter(|_| s.can_capture) {
                    s.save("main-maximized", &cap);
                }
            }
            "restore" => {
                s.maximized.clear();
                p.set_maximized(main, false);
            }
            "check-restore" => {
                let f = s.main_window().map(|w| w.frame());
                s.check("set_maximized(false)", Some(f == s.frame_before && s.maximized == [false]), format!("frame {f:?}, before {:?}, events {:?}", s.frame_before, s.maximized));
            }
            "popups" => {
                s.placed.clear();
                s.dismissed.clear();
                let menu = PopupSpec { parent: main, anchor: RectD::new(140.0, h as f32 - 160.0, 0.0, 0.0), width: 256.0, height: 216.0, placement: Placement::At, grab: true };
                let tip = PopupSpec { parent: main, anchor: RectD::new(w as f32 - 150.0, 150.0, 0.0, 0.0), width: 280.0, height: 56.0, placement: Placement::At, grab: false };
                for (spec, kind) in [(menu, Kind::Menu), (tip, Kind::Tooltip)] {
                    let (painter, st_rc) = (pt.clone(), st.clone());
                    match p.create_popup(&spec, move |p, e| popup_event(p, &painter, &st_rc, e)) {
                        Ok(pid) => {
                            s.kinds.insert(pid, kind);
                            if matches!(kind, Kind::Menu) {
                                s.menu = Some(pid);
                            } else {
                                s.tooltip = Some(pid);
                            }
                        }
                        Err(e) => s.check("create_popup", Some(false), e),
                    }
                }
            }
            "check-popups" => {
                let mut details = Vec::new();
                let mut ok = true;
                for (pid, want) in [(s.menu, (140.0, h as f32 - 160.0)), (s.tooltip, (w as f32 - 150.0, 150.0))] {
                    let Some(pid) = pid else { ok = false; continue };
                    let placed = s.placed.get(&pid).copied();
                    let at = placed.is_some_and(|pl| (pl.0 - want.0).abs() < 0.5 && (pl.1 - want.1).abs() < 0.5);
                    ok &= at;
                    details.push(format!("{pid:?} placed {placed:?} (anchor {want:?}) {}", if at { "exact" } else { "MOVED" }));
                }
                let panels = s.panels();
                let mut caps = Vec::new();
                for (i, panel) in panels.iter().enumerate() {
                    let ignores = panel.ignoresMouseEvents();
                    let f = panel.frame();
                    details.push(format!("panel {i}: frame {f:?}, ignoresMouseEvents {ignores}, opaque {}, shadow {}", panel.isOpaque(), panel.hasShadow()));
                    if let Some(cap) = capture(panel.windowNumber()).filter(|_| s.can_capture) {
                        let corner = cap.px(0, 0);
                        let body = cap.px(cap.w / 2, cap.h / 2);
                        ok &= corner[3] < 30 && body[3] > 240;
                        details.push(format!("panel {i} capture {}x{}: corner alpha {}, body alpha {}", cap.w, cap.h, corner[3], body[3]));
                        caps.push((format!("popup-{}", if ignores { "tooltip" } else { "menu" }), cap));
                    }
                }
                let flags: Vec<bool> = panels.iter().map(|p| p.ignoresMouseEvents()).collect();
                ok &= panels.len() == 2 && flags.contains(&true) && flags.contains(&false);
                s.check("popups (Placement::At, transparency, click-through tooltip)", Some(ok), details.join("; "));
                for (name, cap) in caps {
                    s.save(&name, &cap);
                }
            }
            "dismiss" => {
                s.events.clear();
                if let Some(win) = s.main_window() {
                    post_mouse(&app, &win, NSEventType::LeftMouseDown, 300.0, 400.0, 1);
                    post_mouse(&app, &win, NSEventType::LeftMouseUp, 300.0, 400.0, 1);
                }
            }
            "check-dismiss" => {
                let menu_gone = s.menu.is_some_and(|m| !p.is_open(m) && s.dismissed.contains(&m));
                let tip_stays = s.tooltip.is_some_and(|t| p.is_open(t));
                let swallowed = !s.events.iter().any(|e| matches!(e, Event::PointerButton { pressed: true, .. }));
                s.check("press outside dismisses the menu only", Some(menu_gone && tip_stays && swallowed), format!("menu closed {menu_gone}, tooltip kept {tip_stays}, press swallowed {swallowed}"));
                if let Some(t) = s.tooltip.take() {
                    p.close(t);
                }
            }
            "keys-d4" => {
                s.events.clear();
                let Some(win) = s.main_window() else { return };
                let key = win.isKeyWindow();
                s.note(format!("main is key window: {key}, app active: {}", app.isActive()));
                let to = if key { KeyTarget::Queue(&app) } else { KeyTarget::Window(&win) };
                post_key(&to, 0x01, CGEventFlags::MaskCommand); // Cmd+S
                post_key(&to, 0x01, CGEventFlags::MaskControl); // Ctrl+S
                post_flags(&to, 0x37, CGEventFlags::MaskCommand); // Command down
                post_flags(&to, 0x37, CGEventFlags::empty()); // Command up
                post_key(&to, 0x00, CGEventFlags::empty()); // a
            }
            "check-d4" => {
                let downs: Vec<(u16, kubuno_desktop_platform::Modifiers)> = s.events.iter().filter_map(|e| match e {
                    Event::Key { vk, pressed: true, mods, .. } => Some((*vk, *mods)),
                    _ => None,
                }).collect();
                let texts: Vec<String> = s.events.iter().filter_map(|e| match e {
                    Event::Text { text, .. } => Some(text.clone()),
                    _ => None,
                }).collect();
                let cmd_s = downs.iter().any(|(k, m)| *k == vk::KEY_A + 18 && m.ctrl && !m.meta);
                let ctrl_s = downs.iter().any(|(k, m)| *k == vk::KEY_A + 18 && m.meta && !m.ctrl);
                let cmd_key = s.events.iter().any(|e| matches!(e, Event::Key { vk: vk::CONTROL, pressed: true, .. })) && s.events.iter().any(|e| matches!(e, Event::Key { vk: vk::CONTROL, pressed: false, .. }));
                let text_ok = texts == ["a"];
                s.check("D4 Command = ctrl, Control = meta", Some(cmd_s && ctrl_s && cmd_key && text_ok), format!("Cmd+S {cmd_s}, Ctrl+S {ctrl_s}, Command key as VK_CONTROL {cmd_key}, texts {texts:?} (only the plain a)"));
            }
            "wheel" => {
                s.events.clear();
                if let Some(view) = s.main_window().and_then(|w| w.contentView()) {
                    // A wheel notch toward the user (line units) and a trackpad move (pixels).
                    for (units, delta) in [(CGScrollEventUnit::Line, -1), (CGScrollEventUnit::Pixel, -30)] {
                        if let Some(cg) = CGEvent::new_scroll_wheel_event2(None, units, 1, delta, 0, 0) {
                            if let Some(ev) = NSEvent::eventWithCGEvent(&cg) {
                                s.note(format!("scroll event: scrollingDeltaY {} precise {}", ev.scrollingDeltaY(), ev.hasPreciseScrollingDeltas()));
                                view.scrollWheel(&ev);
                            }
                        }
                    }
                }
            }
            "check-wheel" => {
                let wheels: Vec<(f32, f32)> = s.events.iter().filter_map(|e| match e {
                    Event::Wheel { dx, dy, .. } => Some((*dx, *dy)),
                    _ => None,
                }).collect();
                let ok = wheels.len() == 2 && wheels[0].1 > 0.0 && (wheels[0].1 % 100.0).abs() < 0.01 && wheels[1].1 > 0.0;
                s.check("wheel sign (dy > 0 = scroll down) and scale", Some(ok), format!("line notch toward the user -> {:?}; trackpad 30 px -> {:?}", wheels.first(), wheels.get(1)));
            }
            "dead-keys-layout" => {
                let mut log = Vec::new();
                let chosen = Sources::select(&["com.apple.keylayout.US", "com.apple.keylayout.ABC"], &mut log);
                for l in log {
                    s.note(l);
                }
                if let Some((src, id)) = chosen {
                    if let Some(ctx) = objc2_app_kit::NSTextInputContext::currentInputContext(s.mtm) {
                        ctx.setSelectedKeyboardInputSource(Some(&NSString::from_str(&id)));
                        s.note(format!("input context source {:?}", ctx.selectedKeyboardInputSource().map(|x| x.to_string())));
                    }
                    s.sources = Some(src);
                }
            }
            "dead-keys-type" => {
                s.events.clear();
                let Some(win) = s.main_window() else { return };
                let to = if win.isKeyWindow() { KeyTarget::Queue(&app) } else { KeyTarget::Window(&win) };
                post_key(&to, 0x0E, CGEventFlags::MaskAlternate); // Option+e: dead acute
                post_key(&to, 0x0E, CGEventFlags::empty()); // e
            }
            "check-dead-keys" => {
                let pre: Vec<String> = s.events.iter().filter_map(|e| match e {
                    Event::Preedit { text, .. } => Some(text.clone()),
                    _ => None,
                }).collect();
                let texts: Vec<String> = s.events.iter().filter_map(|e| match e {
                    Event::Text { text, .. } => Some(text.clone()),
                    _ => None,
                }).collect();
                let keys: Vec<u16> = s.events.iter().filter_map(|e| match e {
                    Event::Key { vk, pressed: true, .. } => Some(*vk),
                    _ => None,
                }).collect();
                s.check("dead key Option+e, e = \u{e9}", Some(texts == ["\u{e9}"]), format!("pre-edit {pre:?}, texts {texts:?}, key-downs {keys:02X?}"));
                if let Some(src) = s.sources.take() {
                    let mut log = Vec::new();
                    src.restore(&mut log);
                    for l in log {
                        s.note(l);
                    }
                }
            }
            "ime-rect" => {
                let area = RectD::new(120.0, 330.0, 2.0, 24.0);
                p.set_ime_area(main, Some(area));
                let Some(win) = s.main_window() else { return };
                let Some(view) = win.contentView() else { return };
                let mut actual = NSRange::new(0, 0);
                let rect: NSRect = unsafe { msg_send![&*view, firstRectForCharacterRange: NSRange::new(0, 0), actualRange: &mut actual as *mut NSRange] };
                let h0 = NSScreen::screens(s.mtm).firstObject().map(|sc| sc.frame().size.height).unwrap_or(0.0);
                let o = p.screen_geometry(main).and_then(|g| g.client_origin).unwrap_or((0.0, 0.0));
                let want = (o.0 as f64 + 120.0, h0 - (o.1 as f64 + 330.0 + 24.0));
                let ok = (rect.origin.x - want.0).abs() < 0.5 && (rect.origin.y - want.1).abs() < 0.5 && (rect.size.height - 24.0).abs() < 0.5;
                s.check("IME firstRectForCharacterRange from set_ime_area", Some(ok), format!("{rect:?}, expected origin {want:?} (Cocoa screen coordinates)"));
                p.set_ime_area(main, None);
            }
            "resize" => {
                // A press 3 DIP inside the bottom-right corner (the page's 6 DIP border), then 24
                // drags of +12/+8 points and a release, all posted to this application: the
                // platform turns the press into `begin_resize`, whose loop takes the drags.
                let Some(win) = s.main_window() else { return };
                s.frame_before = Some(win.frame());
                s.resize_frames.clear();
                s.resize_caps.clear();
                s.configured.clear();
                s.in_resize = true;
                post_mouse(&app, &win, NSEventType::LeftMouseDown, w - 3.0, h - 3.0, 1);
                let start = win.convertPointToScreen(NSPoint::new(w - 3.0, 3.0));
                for i in 1..=24 {
                    post_drag(&app, start.x + 12.0 * i as f64, start.y - 8.0 * i as f64);
                }
                let up = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                    NSEventType::LeftMouseUp,
                    NSPoint::new(start.x + 288.0, start.y - 192.0),
                    NSEventModifierFlags::empty(),
                    uptime(),
                    0,
                    None,
                    0,
                    1,
                    1.0,
                );
                if let Some(up) = up {
                    app.postEvent_atStart(&up, false);
                }
            }
            "check-resize" => {
                s.in_resize = false;
                let f = s.main_window().map(|w| w.frame());
                let grew = match (s.frame_before, f) {
                    (Some(a), Some(b)) => (b.size.width - a.size.width, b.size.height - a.size.height),
                    _ => (0.0, 0.0),
                };
                let n = s.resize_frames.len();
                let synced = s.resize_caps.iter().filter(|c| c.0 == c.2 && c.1 == c.3 && c.4).count();
                let caps = s.resize_caps.len();
                s.check(
                    "live resize by the page border (begin_resize loop + live pump)",
                    Some((grew.0 - 288.0).abs() < 1.0 && (grew.1 - 192.0).abs() < 1.0 && n >= 20 && synced == caps),
                    format!("window grew by {grew:?} pt (expected 288 x 192), {n} frames painted inside the loop, draw {}; captures with the new size and the edge at the right border: {synced}/{caps} {:?}", stats(&s.resize_frames), s.resize_caps),
                );
                if let Some(win) = s.main_window() {
                    if let Some(cap) = capture(win.windowNumber()).filter(|_| s.can_capture) {
                        s.save("after-live-resize", &cap);
                    }
                }
            }
            "fullscreen" => {
                s.configured.clear();
                p.set_fullscreen(main, true);
            }
            "check-fullscreen" => {
                let fs = s.main_window().is_some_and(|w| w.styleMask().contains(NSWindowStyleMask::FullScreen));
                let screen = s.main_window().and_then(|w| w.screen()).map(|sc| sc.frame().size);
                s.check("set_fullscreen(true)", Some(fs), format!("style mask full screen {fs}, Configured {:?}, screen {screen:?}", s.configured.last()));
            }
            "exit-fullscreen" => {
                s.configured.clear();
                p.set_fullscreen(main, false);
            }
            "check-exit-fullscreen" => {
                let fs = s.main_window().is_some_and(|w| w.styleMask().contains(NSWindowStyleMask::FullScreen));
                s.check("set_fullscreen(false)", Some(!fs), format!("style mask full screen {fs}, Configured {:?}", s.configured.last()));
            }
            "minimize" => p.minimize(main),
            "check-minimize" => {
                let mini = s.main_window().is_some_and(|w| w.isMiniaturized());
                s.check("minimize", Some(mini), format!("isMiniaturized {mini}"));
            }
            "activate" => p.activate(main),
            "check-activate" => {
                let (mini, key) = s.main_window().map(|w| (w.isMiniaturized(), w.isKeyWindow())).unwrap_or((true, false));
                s.check("activate", Some(!mini && key), format!("isMiniaturized {mini}, key {key}, app active {}", app.isActive()));
            }
            "hide" => p.set_visible(main, false),
            "check-hide" => {
                let vis = s.main_window().is_some_and(|w| w.isVisible());
                s.check("set_visible(false)", Some(!vis), format!("isVisible {vis}"));
            }
            "show-again" => {
                p.set_visible(main, true);
                p.activate(main);
            }
            "click-caption" => {
                // Real hit-testing of AppKit with posted events: a click on the maximise button
                // (in the title-bar strip AppKit keeps above a full-size content view), then a
                // double click on the drag band.
                s.events.clear();
                s.maximized.clear();
                let Some(win) = s.main_window() else { return };
                let (bx, by) = (w - 1.5 * BUTTON_W as f64, CAPTION_H as f64 / 2.0);
                post_mouse(&app, &win, NSEventType::LeftMouseDown, bx, by, 1);
                post_mouse(&app, &win, NSEventType::LeftMouseUp, bx, by, 1);
                post_mouse(&app, &win, NSEventType::LeftMouseDown, 300.0, 20.0, 1);
                post_mouse(&app, &win, NSEventType::LeftMouseUp, 300.0, 20.0, 1);
                post_mouse(&app, &win, NSEventType::LeftMouseDown, 300.0, 20.0, 2);
                post_mouse(&app, &win, NSEventType::LeftMouseUp, 300.0, 20.0, 2);
            }
            "check-caption" => {
                let (bx, by) = ((w - 1.5 * BUTTON_W as f64) as f32, CAPTION_H / 2.0);
                let button_seen = s.events.iter().any(|e| matches!(e, Event::PointerButton { x, y, pressed: true, .. } if (x - bx).abs() < 1.0 && (y - by).abs() < 1.0));
                s.check("press on a caption button reaches the page (title-bar strip)", Some(button_seen), format!("events {:?}", s.events.iter().filter(|e| matches!(e, Event::PointerButton { .. })).collect::<Vec<_>>()));
                s.check("double click on the drag band maximises", Some(s.maximized.first() == Some(&true)), format!("Maximized events {:?}", s.maximized));
                if p.is_maximized(main) {
                    p.set_maximized(main, false);
                }
            }
            "idle" => {
                let hold = s.hold;
                s.note(format!("idle for {hold} s: pid {} (measure the memory from outside now)", std::process::id()));
                // The end is a timer, so the loop stays idle (waiting in AppKit) meanwhile.
                p.set_timer(main, Duration::from_secs_f64(hold), TOKEN_SCRIPT);
                s.script.push((0, "end"));
            }
            "end" => s.done = true,
            _ => {}
        }
    }
}
