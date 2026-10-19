//! appkit_native_chrome (macOS only): proves the macOS native window chrome of the AppKit backend
//! (decision D3, the 2026-10-19 exception): the window shows the REAL NSWindow traffic lights
//! (close / minimise / zoom) at the LEFT of the title bar, and the application has a native NSMenu
//! bar with a View menu titled "Affichage" (French). Kubuno draws the rest of the title bar (its
//! mark and the window title) around the traffic lights and draws NO caption buttons of its own
//! (the `native_caption_buttons` capability).
//!
//! It opens one window, lets it paint, then, without any Screen Recording permission:
//!   * saves Kubuno's own frame (`kubuno.png`): the full window as the portable renderer painted it,
//!     the left of the title bar left free for the traffic lights, and no caption buttons;
//!   * renders the window's frame view and its title-bar view with `cacheDisplayInRect:` (an
//!     in-process view readback) into `themeframe.png` and `titlebar.png`: these hold the native
//!     traffic lights;
//!   * logs the three `standardWindowButton` rectangles (so their top-left position is on record)
//!     and writes the whole native menu bar (every menu and its items), proving the "Affichage"
//!     menu and the command it carries.
//!
//! A combined picture (Kubuno's title bar with the real traffic lights composited into the free
//! area) is produced off-device from `kubuno.png` + `titlebar.png`.
//!
//! ```text
//! appkit_native_chrome [--capture-dir DIR] [--log FILE] [--hold SECONDS]
//! ```

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("appkit_native_chrome runs on macOS only");
}

#[cfg(target_os = "macos")]
fn main() {
    mac::main();
}

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::RefCell;
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::Duration;

    use kubuno_desktop_gfx::{Color, TextFormat};
    use kubuno_desktop_platform::{Chrome, Event, FrameBuffer, PixelRect, Platform, RectD, WindowId, WindowSpec};
    use kubuno_desktop_raster::{encode_png, Damage, RasterCanvas, RasterContext};
    use kubuno_drive_desktop_app_controls::{Canvas, Rect, TextFormats, Theme};
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSBitmapImageFileType, NSBitmapImageRepPropertyKey, NSView, NSWindow, NSWindowButton};
    use objc2_foundation::NSDictionary;

    const TITLE: &str = "Kubuno Desktop";
    const CAPTION_H: f32 = 44.0;
    /// The free strip at the left of the title bar, in DIP, kept for the native traffic lights.
    const TRAFFIC_W: f32 = 84.0;
    const TOKEN_ACTIVATE: u64 = 1;
    const TOKEN_CAPTURE: u64 = 2;
    const TOKEN_CLOSE: u64 = 3;

    struct Painter {
        ctx: RasterContext,
        theme: Theme,
        formats: TextFormats,
    }

    fn fmt(size: f32, weight: u16) -> TextFormat {
        TextFormat::new("Segoe UI Variable Text", size, weight)
    }

    fn r(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect::new(x, y, x + w, y + h)
    }

    struct State {
        id: WindowId,
        damage: Damage,
        /// The last frame Kubuno painted, as RGBA (width px, height px, scale, pixels).
        frame: Option<(u32, u32, f32, Vec<u8>)>,
        chrome_set: bool,
        capture_scheduled: bool,
        /// How many times we have nudged the app toward the foreground so the window becomes key
        /// (so the traffic lights render in their active, coloured state).
        nudge: u8,
        captured: bool,
        capture_dir: Option<PathBuf>,
        log: Vec<String>,
        log_path: Option<PathBuf>,
        hold: f64,
        mtm: MainThreadMarker,
    }

    impl State {
        fn note(&mut self, line: impl Into<String>) {
            let line = line.into();
            println!("{line}");
            let _ = std::io::stdout().flush();
            self.log.push(line);
        }
    }

    /// The window Kubuno paints: a title bar whose left strip is left free for the native traffic
    /// lights (and NO caption buttons of our own), then a short body.
    fn draw_window(c: &RasterCanvas, t: &Theme, w: f32, _h: f32) {
        // Title bar.
        c.fill_rounded(&r(0.0, 0.0, w, CAPTION_H), 0.0, &t.titlebar_background);
        // The Kubuno mark and the window title, placed AFTER the free traffic-light strip.
        let lx = TRAFFIC_W + 8.0;
        c.fill_rounded(&r(lx, 14.0, 16.0, 16.0), 4.0, &t.accent);
        c.text("K", &r(lx, 14.0, 16.0, 16.0), &fmt(10.5, 700), &Color::WHITE, true);
        c.text("Kubuno Desktop", &r(lx + 26.0, 0.0, 360.0, CAPTION_H), &fmt(13.5, 600), &t.text_primary, false);

        // Body.
        let bx = 28.0;
        let mut y = CAPTION_H + 22.0;
        c.text("Native macOS window chrome", &r(bx, y, w - 2.0 * bx, 28.0), &fmt(19.0, 700), &t.text_primary, false);
        y += 36.0;
        for line in [
            "The three buttons at the top-left are the real NSWindow traffic lights.",
            "Kubuno draws the rest of this title bar around them, and no caption buttons of its own.",
            "A native menu bar (app, Fichier, Edition, Affichage, Fenetre, Aide) is installed.",
        ] {
            c.text(line, &r(bx, y, w - 2.0 * bx, 22.0), &fmt(13.5, 400), &t.text_secondary, false);
            y += 26.0;
        }
        // A card with a primary button, so the window looks like a real app, not a test harness.
        y += 10.0;
        let card = r(bx, y, w - 2.0 * bx, 132.0);
        c.fill_rounded(&card, 12.0, &t.card_background);
        c.stroke_rounded(&card, 12.0, &t.card_stroke);
        c.text("Decision D3 exception (macOS only)", &r(bx + 18.0, y + 16.0, w - 2.0 * bx - 36.0, 24.0), &fmt(14.5, 600), &t.text_primary, false);
        c.text("Windows and Linux keep Kubuno's own title bar; macOS uses the platform's.", &r(bx + 18.0, y + 44.0, w - 2.0 * bx - 36.0, 22.0), &fmt(13.0, 400), &t.text_secondary, false);
        let btn = r(bx + 18.0, y + 82.0, 180.0, 34.0);
        c.fill_rounded(&btn, 6.0, &t.accent);
        c.text("Primary button", &btn, &fmt(13.5, 600), &t.accent_foreground, true);
    }

    fn paint(painter: &Painter, st: &Rc<RefCell<State>>, p: &Platform) {
        let (id, w, h, scale) = {
            let s = st.borrow();
            let (w, h, scale) = p.size(s.id);
            (s.id, w, h, scale)
        };
        if w == 0 || h == 0 {
            return;
        }
        let mut damage = std::mem::take(&mut st.borrow_mut().damage);
        let mut captured: Option<Vec<u8>> = None;
        p.draw(id, w, h, &mut |fb: FrameBuffer<'_>| {
            if fb.fresh {
                damage.invalidate();
            }
            {
                let surface = kubuno_desktop_raster::Surface { data: &mut fb.data[..], width: fb.width, height: fb.height, stride: fb.stride, bgra: fb.bgra };
                let c = RasterCanvas::with_surface(&painter.ctx, surface, scale, &painter.theme, &painter.formats).with_damage(&mut damage);
                c.clear(painter.theme.window_background);
                draw_window(&c, &painter.theme, fb.width as f32 / scale, fb.height as f32 / scale);
                c.finish();
            }
            // Keep the painted frame as RGBA for the proof capture.
            let mut rgba = Vec::with_capacity(fb.width as usize * fb.height as usize * 4);
            for row in fb.data.chunks(fb.stride).take(fb.height as usize) {
                for px in row[..fb.width as usize * 4].as_chunks::<4>().0 {
                    rgba.extend_from_slice(&if fb.bgra { [px[2], px[1], px[0], px[3]] } else { [px[0], px[1], px[2], px[3]] });
                }
            }
            captured = Some(rgba);
            damage.dirty.iter().map(|r| PixelRect::new(r.x0, r.y0, r.x1, r.y1)).collect()
        });
        let mut s = st.borrow_mut();
        s.damage = damage;
        if let Some(rgba) = captured {
            s.frame = Some((w, h, scale, rgba));
        }
    }

    /// Renders an AppKit view (and its subviews) into a PNG with `cacheDisplayInRect:` - an
    /// in-process readback that needs no Screen Recording permission.
    fn cache_png(view: &NSView) -> Option<Vec<u8>> {
        let bounds = view.bounds();
        let rep = view.bitmapImageRepForCachingDisplayInRect(bounds)?;
        view.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
        let props: Retained<NSDictionary<NSBitmapImageRepPropertyKey, AnyObject>> = NSDictionary::new();
        // SAFETY: PNG is a valid storage type and the properties dictionary is empty.
        let data = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props) }?;
        Some(data.to_vec())
    }

    /// Writes the whole native menu bar to the log, so the "Affichage" menu and its command are on
    /// record even without a screen capture.
    fn dump_menu_bar(app: &NSApplication, s: &mut State) {
        let Some(bar) = app.mainMenu() else {
            s.note("menu bar: NONE (no main menu installed)");
            return;
        };
        s.note(format!("menu bar: {} top-level menus", bar.numberOfItems()));
        for i in 0..bar.numberOfItems() {
            let Some(item) = bar.itemAtIndex(i) else { continue };
            match item.submenu() {
                Some(sub) => {
                    // The visible menu name is the submenu's own title ("Affichage", ...), not the
                    // holder item's (which AppKit leaves blank).
                    let title = sub.title().to_string();
                    s.note(format!("  menu[{i}] \"{title}\" ({} items)", sub.numberOfItems()));
                    for j in 0..sub.numberOfItems() {
                        let Some(si) = sub.itemAtIndex(j) else { continue };
                        if si.isSeparatorItem() {
                            s.note("      ----");
                        } else {
                            let key = si.keyEquivalent().to_string();
                            let key = if key.is_empty() { String::new() } else { format!("  [Cmd+{key}]") };
                            s.note(format!("      \"{}\"{key}", si.title()));
                        }
                    }
                }
                None => s.note(format!("  menu[{i}] \"{}\" (no submenu)", item.title())),
            }
        }
    }

    fn find_window(mtm: MainThreadMarker) -> Option<Retained<NSWindow>> {
        let app = NSApplication::sharedApplication(mtm);
        let windows = app.windows();
        for i in 0..windows.count() {
            let w = windows.objectAtIndex(i);
            if w.title().to_string() == TITLE {
                return Some(w);
            }
        }
        None
    }

    fn do_capture(p: &Platform, st: &Rc<RefCell<State>>) {
        let (mtm, have_frame) = {
            let s = st.borrow();
            (s.mtm, s.frame.is_some())
        };
        if !have_frame {
            // Paint once more and retry on the next tick.
            p.request_redraw(st.borrow().id);
            p.set_timer(st.borrow().id, Duration::from_millis(200), TOKEN_CAPTURE);
            return;
        }
        let app = NSApplication::sharedApplication(mtm);
        let mut s = st.borrow_mut();
        s.captured = true;
        s.note(format!("app active: {}, backend {}", app.isActive(), p.backend_name()));
        s.note(format!("capabilities: {:?}", p.capabilities()));

        let Some(window) = find_window(mtm) else {
            s.note("capture: window not found by title");
            return;
        };
        s.note(format!("window is key: {}", window.isKeyWindow()));
        for (name, b) in [("close", NSWindowButton::CloseButton), ("minimise", NSWindowButton::MiniaturizeButton), ("zoom", NSWindowButton::ZoomButton)] {
            match window.standardWindowButton(b) {
                Some(button) => {
                    let f = button.frame();
                    let hidden = button.isHidden();
                    s.note(format!("native {name} button: frame x={:.1} y={:.1} w={:.1} h={:.1} (points, bottom-up), hidden={hidden}", f.origin.x, f.origin.y, f.size.width, f.size.height));
                }
                None => s.note(format!("native {name} button: MISSING")),
            }
        }

        let dir = s.capture_dir.clone();
        // Kubuno's own frame.
        let frame = s.frame.clone();
        if let (Some(dir), Some((w, h, scale, rgba))) = (&dir, &frame) {
            let path = dir.join("kubuno.png");
            match encode_png(*w, *h, rgba).map_err(|e| e.to_string()).and_then(|png| std::fs::write(&path, png).map_err(|e| e.to_string())) {
                Ok(()) => s.note(format!("saved {} ({w}x{h} px, scale {scale})", path.display())),
                Err(e) => s.note(format!("kubuno.png failed: {e}")),
            }
        }
        // The native chrome, via in-process view readback (no Screen Recording needed).
        if let Some(dir) = &dir {
            if let Some(content) = window.contentView() {
                // The frame view (content view's superview = NSThemeFrame) holds the title bar.
                // SAFETY: the content view is installed and alive.
                if let Some(frame_view) = unsafe { content.superview() } {
                    if let Some(png) = cache_png(&frame_view) {
                        let path = dir.join("themeframe.png");
                        let _ = std::fs::write(&path, png).map(|_| s.note(format!("saved {}", path.display())));
                    }
                }
            }
            // The title-bar container that holds the traffic lights (the close button's superview).
            if let Some(close) = window.standardWindowButton(NSWindowButton::CloseButton) {
                // SAFETY: the standard button is installed and alive.
                if let Some(titlebar) = unsafe { close.superview() } {
                    let f = titlebar.frame();
                    s.note(format!("titlebar view: frame x={:.1} y={:.1} w={:.1} h={:.1} (points)", f.origin.x, f.origin.y, f.size.width, f.size.height));
                    if let Some(png) = cache_png(&titlebar) {
                        let path = dir.join("titlebar.png");
                        let _ = std::fs::write(&path, png).map(|_| s.note(format!("saved {}", path.display())));
                    }
                }
            }
        }
        dump_menu_bar(&app, &mut s);
        let hold = s.hold;
        let id = s.id;
        drop(s);
        p.set_timer(id, Duration::from_secs_f64(hold), TOKEN_CLOSE);
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
        let capture_dir = value("--capture-dir").map(PathBuf::from);
        if let Some(d) = &capture_dir {
            let _ = std::fs::create_dir_all(d);
        }
        let log_path = value("--log").map(PathBuf::from);
        let hold: f64 = value("--hold").and_then(|v| v.parse().ok()).unwrap_or(6.0);

        let mtm = match MainThreadMarker::new() {
            Some(m) => m,
            None => {
                eprintln!("appkit_native_chrome must run on the main thread");
                std::process::exit(1);
            }
        };
        let platform = match Platform::new() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("appkit_native_chrome: no platform backend: {e}");
                std::process::exit(1);
            }
        };
        let painter = Rc::new(Painter { ctx: RasterContext::new(), theme: Theme::light(), formats: TextFormats::new(None) });

        // A watchdog: whatever happens, the process ends (a GUI test must never stay on screen).
        let watchdog = hold + 30.0;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(watchdog));
            eprintln!("appkit_native_chrome: watchdog fired");
            std::process::exit(0);
        });

        let st = Rc::new(RefCell::new(State {
            id: WindowId(0),
            damage: Damage::default(),
            frame: None,
            chrome_set: false,
            capture_scheduled: false,
            nudge: 0,
            captured: false,
            capture_dir,
            log: Vec::new(),
            log_path,
            hold,
            mtm,
        }));

        let spec = WindowSpec { min_width: 560.0, min_height: 420.0, ..WindowSpec::new(TITLE, 900.0, 560.0) };
        let (st2, pt2) = (st.clone(), painter.clone());
        let p_for_handler = platform.clone();
        let id = match platform.create_window(&spec, move |p, e| {
            match e {
                Event::Configured { .. } => {
                    {
                        let mut s = st2.borrow_mut();
                        if !s.chrome_set {
                            s.chrome_set = true;
                            // The traffic-light strip is a hole in the drag band (its own clicks),
                            // the rest of the band drags, a 6 DIP resize border inside.
                            p.set_chrome(s.id, Chrome { caption_height: CAPTION_H, holes: vec![RectD::new(0.0, 0.0, TRAFFIC_W, CAPTION_H)], border: 6.0 });
                        }
                    }
                    paint(&pt2, &st2, p);
                    let (sched, id) = {
                        let mut s = st2.borrow_mut();
                        let first = !s.capture_scheduled;
                        s.capture_scheduled = true;
                        (first, s.id)
                    };
                    if sched {
                        p.activate(id);
                        p.set_timer(id, Duration::from_millis(700), TOKEN_ACTIVATE);
                    }
                }
                Event::Redraw { .. } => paint(&pt2, &st2, p),
                Event::Timer { token: TOKEN_ACTIVATE, .. } => {
                    // Bring the window to the foreground so the traffic lights are active (coloured).
                    // An app launched over SSH is not frontmost at first; a minimise then activate
                    // (deminiaturise) makes it key, as the window-op checks confirm. Give up after a
                    // couple of tries and capture anyway (the buttons are then simply inactive/grey).
                    let (id, mtm) = {
                        let s = st2.borrow();
                        (s.id, s.mtm)
                    };
                    let key = find_window(mtm).map(|w| w.isKeyWindow()).unwrap_or(false);
                    if key {
                        p.set_timer(id, Duration::from_millis(150), TOKEN_CAPTURE);
                    } else {
                        let nudge = {
                            let mut s = st2.borrow_mut();
                            s.nudge += 1;
                            s.nudge
                        };
                        match nudge {
                            1 => {
                                p.minimize(id);
                                p.set_timer(id, Duration::from_millis(600), TOKEN_ACTIVATE);
                            }
                            2 => {
                                p.activate(id);
                                p.set_timer(id, Duration::from_millis(700), TOKEN_ACTIVATE);
                            }
                            _ => p.set_timer(id, Duration::from_millis(150), TOKEN_CAPTURE),
                        }
                    }
                }
                Event::Timer { token: TOKEN_CAPTURE, .. } => {
                    if !st2.borrow().captured {
                        do_capture(p, &st2);
                    }
                }
                Event::Timer { token: TOKEN_CLOSE, .. } => p.close(st2.borrow().id),
                Event::CloseRequested { .. } => p.close(st2.borrow().id),
                _ => {}
            }
        }) {
            Ok(id) => id,
            Err(e) => {
                eprintln!("appkit_native_chrome: cannot create the window: {e}");
                std::process::exit(1);
            }
        };
        st.borrow_mut().id = id;

        let p2 = p_for_handler.clone();
        platform.run_until(move || !p2.is_open(id));

        let mut s = st.borrow_mut();
        let captured = s.captured;
        s.note(format!("done (captured: {captured})"));
        if let Some(path) = s.log_path.clone() {
            let body = s.log.join("\n");
            let _ = std::fs::write(path, body);
        }
    }
}
