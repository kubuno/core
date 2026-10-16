//! appkit-ime-test (macOS only): a real Japanese IME check of the AppKit backend without
//! Accessibility permission.
//!
//! The Japanese input method (Kotoeri, romaji) is enabled and selected through the Text Input
//! Sources API, then key-down events for "nihongo", Space (convert) and Return (commit) are posted
//! to this application's own event queue. They take the normal path - `sendEvent:` -> the view's
//! `keyDown:` -> `interpretKeyEvents:` -> the input method server -> `setMarkedText:` /
//! `insertText:` - and the platform reports them as `Preedit` / `Text`. The previous input source
//! is selected again and Kotoeri disabled (if it was disabled) before exiting.
//!
//! ```text
//! appkit-ime-test [--capture-dir DIR] [--log FILE]
//! ```

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("appkit-ime-test runs on macOS only");
}

#[cfg(target_os = "macos")]
fn main() {
    mac::main();
}

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::RefCell;
    use std::ffi::{c_char, c_void, CStr};
    use std::fmt::Write as _;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use kubuno_desktop_gfx::TextFormat;
    use kubuno_desktop_platform::{Event, Platform, RectD, WindowSpec};
    use kubuno_desktop_raster::tiny_skia::Pixmap;
    use kubuno_desktop_raster::{encode_png, RasterCanvas, RasterContext};
    use kubuno_drive_desktop_app_controls::{Canvas, Rect, TextFormats, Theme};
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSEvent};
    use objc2_foundation::NSString;

    // ---- Text Input Sources (Carbon / HIToolbox), raw FFI -------------------------------------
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

    fn is_enabled(source: CFTypeRef) -> bool {
        unsafe {
            let b = TISGetInputSourceProperty(source, kTISPropertyInputSourceIsEnabled);
            !b.is_null() && CFBooleanGetValue(b) != 0
        }
    }

    /// The installed source whose id is `id` (retained), if any.
    fn find_source(id: &str) -> Option<CFTypeRef> {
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

    const KOTOERI: &str = "com.apple.inputmethod.Kotoeri.RomajiTyping.Japanese";
    const KOTOERI_MODE_PARENT: &str = "com.apple.inputmethod.Kotoeri.RomajiTyping";

    struct Ime {
        previous: CFTypeRef,
        enabled_by_us: Vec<CFTypeRef>,
        japanese: Option<CFTypeRef>,
    }

    impl Ime {
        fn switch_to_japanese(log: &mut Vec<String>) -> Ime {
            let previous = unsafe { TISCopyCurrentKeyboardInputSource() };
            log.push(format!("previous input source: {}", source_id(previous)));
            let mut enabled_by_us = Vec::new();
            for id in [KOTOERI_MODE_PARENT, KOTOERI] {
                if let Some(s) = find_source(id) {
                    if !is_enabled(s) {
                        let r = unsafe { TISEnableInputSource(s) };
                        log.push(format!("TISEnableInputSource({id}) = {r}"));
                        enabled_by_us.push(s);
                    }
                } else {
                    log.push(format!("input source {id} not installed"));
                }
            }
            let japanese = find_source(KOTOERI);
            if let Some(s) = japanese {
                let r = unsafe { TISSelectInputSource(s) };
                log.push(format!("TISSelectInputSource({KOTOERI}) = {r}; current now {}", source_id(unsafe { TISCopyCurrentKeyboardInputSource() })));
            }
            Ime { previous, enabled_by_us, japanese }
        }

        fn restore(&self, log: &mut Vec<String>) {
            unsafe {
                let r = TISSelectInputSource(self.previous);
                log.push(format!("restored input source {} ({r})", source_id(self.previous)));
                for s in self.enabled_by_us.iter().rev() {
                    let r = TISDisableInputSource(*s);
                    log.push(format!("TISDisableInputSource({}) = {r}", source_id(*s)));
                }
                let _ = self.japanese;
            }
        }
    }

    /// Posts a key down + up for the macOS virtual key `code` to this application. The events are
    /// built as CGEvents (so they carry the window-server event record the input method server
    /// expects), wrapped in NSEvents and posted to our own queue: no Accessibility needed. `ch`
    /// is informational (the characters come from the keycode and the current input source).
    fn post_key(mtm: MainThreadMarker, _ch: &str, code: u16) {
        let app = NSApplication::sharedApplication(mtm);
        for down in [true, false] {
            let Some(cg) = objc2_core_graphics::CGEvent::new_keyboard_event(None, code, down) else { continue };
            if let Some(e) = NSEvent::eventWithCGEvent(&cg) {
                app.postEvent_atStart(&e, false);
            }
        }
    }
    #[derive(Default)]
    struct State {
        text: String,
        preedit: String,
        log: Vec<String>,
        step: usize,
        done: bool,
        pixmap: Option<Pixmap>,
        captures: Vec<String>,
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
        let capture_dir = value("--capture-dir").map(PathBuf::from);
        let log_path = value("--log").map(PathBuf::from);
        let Some(mtm) = MainThreadMarker::new() else { return };
        let platform = match kubuno_desktop_platform::backends::create("appkit") {
            Ok(b) => Platform::with_backend(b),
            Err(e) => {
                eprintln!("{e}");
                return;
            }
        };
        let ctx = RasterContext::new();
        for path in ["/System/Library/Fonts/\u{30D2}\u{30E9}\u{30AE}\u{30CE}\u{89D2}\u{30B4}\u{30B7}\u{30C3}\u{30AF} W3.ttc", "/System/Library/Fonts/Hiragino Sans GB.ttc"] {
            if let Ok(data) = std::fs::read(path) {
                if ctx.add_fallback_font(data) {
                    break;
                }
            }
        }
        let formats = TextFormats::new(None);
        let theme = Theme::light();
        let start = Instant::now();
        let st = Rc::new(RefCell::new(State::default()));
        let ime: Rc<RefCell<Option<Ime>>> = Rc::new(RefCell::new(None));
        let st2 = st.clone();
        let ime2 = ime.clone();
        // (delay ms, key characters, mac key code); "" = switch the input source.
        const STEPS: &[(u64, &str, u16)] = &[
            // Dead key first, on the user's own layout (French-PC: the ^ key, then e = ê).
            (1000, "^", 0x21),
            (300, "e", 0x0E),
            (300, "capture:dead-key", 0),
            (600, "", 0),
            (1500, "n", 0x2D),
            (250, "i", 0x22),
            (250, "h", 0x04),
            (250, "o", 0x1F),
            (250, "n", 0x2D),
            (250, "g", 0x05),
            (250, "o", 0x1F),
            (1500, "capture:ime-preedit", 0),
            (300, "\r", 0x24),
            (1500, "capture:ime-converted", 0),
            (300, "\r", 0x24),
            (2000, "capture:ime-committed", 0),
            (500, "end", 0),
        ];
        let spec = WindowSpec::new("Kubuno S2 - IME test (AppKit)", 640.0, 240.0);
        let id = platform.create_window(&spec, move |p, e| {
            let id = e.window();
            let mut s = st2.borrow_mut();
            let stamp = format!("[{:6.3}s]", start.elapsed().as_secs_f64());
            match e {
                Event::Configured { .. } if s.step == 0 => {
                    // Keyboard events go to the key window: make sure we are it.
                    NSApplication::sharedApplication(mtm).activate();
                    s.step = 1;
                    p.set_timer(id, Duration::from_millis(STEPS[0].0), 0);
                    p.set_ime_area(id, Some(RectD::new(24.0, 110.0, 1.0, 30.0)));
                }
                Event::Timer { token, .. } => {
                    let i = *token as usize;
                    let (_, what, code) = STEPS[i];
                    if what.is_empty() {
                        let mut log = Vec::new();
                        *ime2.borrow_mut() = Some(Ime::switch_to_japanese(&mut log));
                        // The view's input context keeps its own selected source: point it at Kotoeri too.
                        match objc2_app_kit::NSTextInputContext::currentInputContext(mtm) {
                            Some(ctx) => {
                                ctx.activate();
                                ctx.setSelectedKeyboardInputSource(Some(&NSString::from_str(KOTOERI)));
                                let sel = ctx.selectedKeyboardInputSource().map(|s| s.to_string());
                                log.push(format!("input context source now {sel:?}"));
                            }
                            None => log.push("no current input context".into()),
                        }
                        for l in log {
                            s.log.push(format!("{stamp} {l}"));
                        }
                    } else if let Some(name) = what.strip_prefix("capture:") {
                        s.captures.push(name.to_string());
                        p.request_redraw(id);
                    } else if what == "end" {
                        s.done = true;
                    } else {
                        post_key(mtm, what, code);
                    }
                    if i + 1 < STEPS.len() {
                        p.set_timer(id, Duration::from_millis(STEPS[i + 1].0), (i + 1) as u64);
                    }
                }
                Event::Preedit { text, cursor, .. } => {
                    s.log.push(format!("{stamp} Preedit {text:?} cursor {cursor:?}"));
                    s.preedit = text.clone();
                    p.request_redraw(id);
                }
                Event::Text { text, .. } => {
                    s.log.push(format!("{stamp} Text {text:?}"));
                    s.text.push_str(text);
                    p.request_redraw(id);
                }
                Event::Key { vk, pressed: true, .. } => s.log.push(format!("{stamp} Key 0x{vk:02X}")),
                Event::CloseRequested { .. } => s.done = true,
                Event::Redraw { .. } => {
                    let (w, h, scale) = p.size(id);
                    if s.pixmap.as_ref().is_none_or(|px| px.width() != w || px.height() != h) {
                        s.pixmap = Pixmap::new(w, h);
                    }
                    let (text, preedit) = (s.text.clone(), s.preedit.clone());
                    let Some(pixmap) = s.pixmap.as_mut() else { return };
                    {
                        let c = RasterCanvas::new(&ctx, pixmap, scale, &theme, &formats);
                        c.clear(theme.window_background);
                        let f = TextFormat::new("Segoe UI Variable Text", 13.5, 400);
                        let fh = TextFormat::new("Segoe UI Variable Text", 15.5, 500);
                        let r = |x: f32, y: f32, w: f32, h: f32| Rect::new(x, y, x + w, y + h);
                        c.fill_rounded(&r(0.0, 0.0, w as f32 / scale, 40.0), 0.0, &theme.titlebar_background);
                        c.text("IME test - Kotoeri selected through TIS, keys posted in-process", &r(16.0, 0.0, 600.0, 40.0), &f, &theme.text_primary, false);
                        c.text("Japanese input (pre-edit underlined, then committed)", &r(24.0, 60.0, 600.0, 30.0), &fh, &theme.text_primary, false);
                        c.fill_rounded(&r(24.0, 100.0, 592.0, 44.0), 6.0, &theme.card_background);
                        c.stroke_rounded(&r(24.0, 100.0, 592.0, 44.0), 6.0, &theme.accent);
                        let wt = ctx.measure(&text, &f);
                        let wp = ctx.measure(&preedit, &f);
                        c.text(&text, &r(36.0, 100.0, wt + 4.0, 44.0), &f, &theme.text_primary, false);
                        if !preedit.is_empty() {
                            c.fill_rounded(&r(36.0 + wt, 108.0, wp, 28.0), 2.0, &theme.accent.faded(0.12));
                            c.text(&preedit, &r(36.0 + wt, 100.0, wp + 4.0, 44.0), &f, &theme.text_primary, false);
                            c.fill_rounded(&r(36.0 + wt, 135.0, wp, 1.0), 0.0, &theme.accent);
                        }
                        c.fill_rounded(&r(36.0 + wt + wp, 110.0, 1.0, 24.0), 0.0, &theme.text_primary);
                        c.text(&format!("pre-edit: {preedit:?}   committed: {text:?}"), &r(24.0, 160.0, 600.0, 30.0), &f, &theme.text_secondary, false);
                    }
                    p.set_ime_area(id, Some(RectD::new(36.0 + ctx.measure(&text, &TextFormat::new("Segoe UI Variable Text", 13.5, 400)), 108.0, 1.0, 28.0)));
                    p.present(id, w, h, pixmap.data());
                    let names: Vec<String> = std::mem::take(&mut s.captures);
                    if let (Some(dir), Some(pixmap)) = (&capture_dir, s.pixmap.as_ref()) {
                        for n in names {
                            if let Ok(png) = encode_png(w, h, pixmap.data()) {
                                let _ = std::fs::write(dir.join(format!("{n}.png")), png);
                            }
                        }
                    }
                }
                _ => {}
            }
        });
        let Ok(id) = id else { return };
        let st3 = st.clone();
        let p2 = platform.clone();
        platform.run_until(move || st3.borrow().done || !p2.is_open(id));
        let mut log = Vec::new();
        if let Some(ime) = ime.borrow().as_ref() {
            ime.restore(&mut log);
        }
        let mut s = st.borrow_mut();
        s.log.extend(log);
        let mut out = String::new();
        for l in &s.log {
            let _ = writeln!(out, "{l}");
        }
        let _ = writeln!(out, "RESULT committed={:?} last_preedit={:?}", s.text, s.preedit);
        print!("{out}");
        if let Some(path) = log_path {
            let _ = std::fs::write(path, out);
        }
        platform.close(id);
    }
}
