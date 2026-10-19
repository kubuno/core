//! s2-demo: the platform spike's test application (PORTABLE-DESKTOP.md 5.2, S2).
//!
//! One window with a Kubuno-drawn title bar (drag to move, borders to resize, double click and the
//! caption button to maximise, minimise, close), a button opening a **modal dialog through a nested
//! `run_until`** that returns its result synchronously (the dialog can open a second one: depth 3),
//! a menu popup that **overflows the window**, and a text box fed by the IME (pre-edit drawn
//! underlined, commits inserted), everything painted by the portable raster canvas in Selawik
//! (medium = Semibold).
//!
//! ```text
//! s2-demo [--demo] [--seconds N] [--capture-dir DIR] [--log FILE] [--dark] [--present]
//! ```
//! `--demo` drives the scenario from inside (host-level input injection, 4.11): open the menu, pick
//! an item, open the dialog, open the nested dialog, OK twice, type text and a synthetic pre-edit,
//! show a tooltip, maximise and restore. `--capture-dir` saves each window's own presented frames
//! (PNG) at the key moments. Real OS input (mouse drags, IME) is driven from outside. The backend
//! is chosen by `KUBUNO_PLATFORM` (win32, x11, wayland, appkit, winit).
//!
//! Windows paint through [`Platform::draw`]: the raster canvas renders straight into the frame
//! buffer the backend lends, in its byte order, redrawing only the tiles that changed (tile
//! damage), and the backend shows the changed rectangles. `--present` uses the older path instead
//! (a full RGBA pixmap per window, presented whole) for comparison. The menu and the tooltip have
//! rounded corners and a shadow in a transparent margin (per-pixel alpha); the tooltip lets the
//! pointer through.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use kubuno_desktop_gfx::{Color, TextAlign, TextFormat};
use kubuno_desktop_platform::keys::vk;
use kubuno_desktop_platform::{
    Chrome, Cursor, Event, FrameBuffer, MouseButton, PixelRect, Placement, Platform, PopupSpec, RectD, WindowId, WindowSpec,
};
use kubuno_desktop_raster::tiny_skia::Pixmap;
use kubuno_desktop_raster::{encode_png, Damage, RasterCanvas, RasterContext};
use kubuno_drive_desktop_app_controls::{Canvas, Rect, TextFormats, Theme};

/// The framework's MEDIUM text step; the portable text engine draws it with Selawik Semibold.
const MEDIUM: u16 = 500;
const CAPTION_H: f32 = 40.0;
const BUTTON_W: f32 = 46.0;
const TOKEN_CARET: u64 = 1;
const TOKEN_SCRIPT: u64 = 100;
const TOKEN_EXIT: u64 = 2;
const TOKEN_WORKER: u64 = 7;
const TOKEN_TOOLTIP: u64 = 8;
/// The transparent margin around the menu and the tooltip that holds their shadow (DIP).
const SHADOW_M: f32 = 10.0;

struct Options {
    demo: bool,
    seconds: Option<f64>,
    capture_dir: Option<PathBuf>,
    log: Option<PathBuf>,
    dark: bool,
    /// The whole-frame `present` path instead of `draw` (comparison).
    present: bool,
}

/// Resident and peak memory of this process (Linux), in KB.
fn memory_kb() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    let field = |name: &str| s.lines().find(|l| l.starts_with(name)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse().ok());
    Some((field("VmRSS:")?, field("VmHWM:")?))
}

/// What every window paints with, and the run's log.
struct Ui {
    ctx: RasterContext,
    formats: TextFormats,
    theme: Theme,
    options: Options,
    start: Instant,
    log: RefCell<Vec<String>>,
    /// Frames to save on the window's next paint: (window, file name).
    captures: RefCell<Vec<(WindowId, String)>>,
    fallback_font: Option<String>,
    /// Frames drawn through `Platform::draw`, and the tiles they rasterised.
    frames: Cell<u64>,
    dirty_tiles: Cell<u64>,
}

impl Ui {
    fn note(&self, line: impl Into<String>) {
        let line = format!("[{:7.3}s] {}", self.start.elapsed().as_secs_f64(), line.into());
        if std::env::var_os("KUBUNO_PLATFORM_DEBUG").is_some() {
            eprintln!("{line}");
        }
        tracing::info!("{line}");
        self.log.borrow_mut().push(line);
    }

    fn capture(&self, p: &Platform, window: WindowId, name: &str) {
        if self.options.capture_dir.is_some() {
            self.captures.borrow_mut().push((window, name.to_string()));
            p.request_redraw(window);
        }
    }

    fn fmt(&self, size: f32, weight: u16) -> TextFormat {
        TextFormat::new("Segoe UI Variable Text", size, weight)
    }
}

fn r(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::new(x, y, x + w, y + h)
}

fn rd(rect: RectD) -> Rect {
    r(rect.x, rect.y, rect.w, rect.h)
}

/// A window's paint state: the tile damage of its frame buffer (and, for `--present`, its own
/// pixmap).
#[derive(Default)]
struct Surface {
    damage: Damage,
    pixmap: Option<Pixmap>,
}

impl Surface {
    /// Paints with `f(canvas, width_dip, height_dip)` on a `clear` background and shows the
    /// result; saves a capture if one is due.
    fn paint(&mut self, ui: &Ui, p: &Platform, id: WindowId, clear: Color, f: impl FnOnce(&RasterCanvas, f32, f32)) {
        let (w, h, scale) = p.size(id);
        if w == 0 || h == 0 {
            return;
        }
        let due: Vec<String> = {
            let mut c = ui.captures.borrow_mut();
            let (mine, rest): (Vec<_>, Vec<_>) = c.drain(..).partition(|(win, _)| *win == id);
            *c = rest;
            mine.into_iter().map(|(_, n)| n).collect()
        };
        // The frame as premultiplied RGBA, only when a capture is due.
        let mut captured: Option<Vec<u8>> = None;
        if ui.options.present {
            if self.pixmap.as_ref().is_none_or(|px| px.width() != w || px.height() != h) {
                self.pixmap = Pixmap::new(w, h);
            }
            let Some(pixmap) = self.pixmap.as_mut() else { return };
            {
                let canvas = RasterCanvas::new(&ui.ctx, pixmap, scale, &ui.theme, &ui.formats);
                canvas.clear(clear);
                f(&canvas, w as f32 / scale, h as f32 / scale);
            }
            p.present(id, w, h, pixmap.data());
            if !due.is_empty() {
                captured = Some(pixmap.data().to_vec());
            }
        } else {
            let damage = &mut self.damage;
            let mut f = Some(f);
            let want_capture = !due.is_empty();
            p.draw(id, w, h, &mut |fb: FrameBuffer<'_>| {
                if fb.fresh {
                    damage.invalidate();
                }
                {
                    let surface = kubuno_desktop_raster::Surface { data: &mut fb.data[..], width: fb.width, height: fb.height, stride: fb.stride, bgra: fb.bgra };
                    let canvas = RasterCanvas::with_surface(&ui.ctx, surface, scale, &ui.theme, &ui.formats).with_damage(&mut *damage);
                    canvas.clear(clear);
                    if let Some(f) = f.take() {
                        f(&canvas, fb.width as f32 / scale, fb.height as f32 / scale);
                    }
                    let stats = canvas.finish();
                    ui.frames.set(ui.frames.get() + 1);
                    ui.dirty_tiles.set(ui.dirty_tiles.get() + stats.dirty_tiles as u64);
                }
                if want_capture {
                    let mut rgba = Vec::with_capacity(fb.width as usize * fb.height as usize * 4);
                    for row in fb.data.chunks(fb.stride).take(fb.height as usize) {
                        for px in row[..fb.width as usize * 4].as_chunks::<4>().0 {
                            rgba.extend_from_slice(&if fb.bgra { [px[2], px[1], px[0], px[3]] } else { [px[0], px[1], px[2], px[3]] });
                        }
                    }
                    captured = Some(rgba);
                }
                damage.dirty.iter().map(|r| PixelRect::new(r.x0, r.y0, r.x1, r.y1)).collect()
            });
        }
        if let (Some(dir), Some(rgba)) = (&ui.options.capture_dir, captured) {
            for name in due {
                let path = dir.join(format!("{name}.png"));
                match encode_png(w, h, &rgba).map_err(|e| e.to_string()).and_then(|png| std::fs::write(&path, png).map_err(|e| e.to_string())) {
                    Ok(()) => ui.note(format!("capture {} ({w}x{h} px, scale {scale})", path.display())),
                    Err(e) => ui.note(format!("capture {name} failed: {e}")),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Shared chrome painting
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    None,
    Minimize,
    Maximize,
    Close,
    DialogButton,
    MenuButton,
    TextBox,
    Nested,
    Ok,
    Cancel,
}

/// The caption buttons of a window `w` DIP wide (Windows-style, on the right: decision D3).
fn caption_buttons(w: f32, with_min_max: bool) -> Vec<(Hit, RectD)> {
    let mut v = vec![(Hit::Close, RectD::new(w - BUTTON_W, 0.0, BUTTON_W, CAPTION_H))];
    if with_min_max {
        v.push((Hit::Maximize, RectD::new(w - 2.0 * BUTTON_W, 0.0, BUTTON_W, CAPTION_H)));
        v.push((Hit::Minimize, RectD::new(w - 3.0 * BUTTON_W, 0.0, BUTTON_W, CAPTION_H)));
    }
    v
}

#[allow(clippy::too_many_arguments)]
fn paint_title_bar(ui: &Ui, c: &RasterCanvas, w: f32, title: &str, hover: Hit, pressed: Hit, with_min_max: bool, maximized: bool) {
    let t = &ui.theme;
    c.fill_rounded(&r(0.0, 0.0, w, CAPTION_H), 0.0, &t.titlebar_background);
    // The Kubuno mark.
    c.fill_rounded(&r(14.0, 12.0, 16.0, 16.0), 4.0, &t.accent);
    c.text("K", &r(14.0, 12.0, 16.0, 16.0), &ui.fmt(10.5, 700), &Color::WHITE, true);
    c.text_ellipsis(title, &r(40.0, 0.0, (w - 40.0 - 3.0 * BUTTON_W - 8.0).max(10.0), CAPTION_H), &ui.fmt(12.0, 400), &t.text_primary);
    for (hit, rect) in caption_buttons(w, with_min_max) {
        let active = hover == hit || pressed == hit;
        let (bg, fg) = match (hit, active) {
            (Hit::Close, true) => (Some(Color::rgba8(196, 43, 28, if pressed == hit { 0.85 } else { 1.0 })), Color::WHITE),
            (_, true) => (Some(if pressed == hit { t.control_fill_pressed } else { t.control_fill_hover }), t.text_primary),
            _ => (None, t.text_primary),
        };
        if let Some(bg) = bg {
            c.fill_rounded(&rd(rect), 0.0, &bg);
        }
        let icon = match hit {
            Hit::Close => "X",
            Hit::Minimize => "Minus",
            _ if maximized => "Copy",
            _ => "Square",
        };
        c.vector_icon(icon, &rd(rect), 14.0, &fg);
    }
}

fn paint_button(ui: &Ui, c: &RasterCanvas, rect: RectD, label: &str, primary: bool, hover: bool, pressed: bool) {
    let t = &ui.theme;
    let (bg, fg) = if primary {
        (if pressed { t.accent.faded(0.8) } else if hover { t.accent_hover } else { t.accent }, t.accent_foreground)
    } else {
        (if pressed { t.control_fill_pressed } else if hover { t.control_fill_hover } else { t.card_background }, t.text_primary)
    };
    c.fill_rounded(&rd(rect), 6.0, &bg);
    if !primary {
        c.stroke_rounded(&rd(rect), 6.0, &t.card_stroke);
    }
    c.text(label, &rd(rect), &ui.fmt(13.5, MEDIUM), &fg, true);
}

// ---------------------------------------------------------------------------------------------
// The main window
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Checks {
    dialog_returns: Vec<String>,
    max_depth: u32,
    popup_overflow: Option<(f32, f32, f32)>,
    menu_choice: Option<String>,
    preedit_seen: Option<String>,
    texts: Vec<String>,
    maximized_seen: bool,
    sizes: Vec<(u32, u32, f32)>,
    keys: u32,
    /// Wheel travel in DIP (dx, dy) and the number of wheel events.
    wheel: (f32, f32, u32),
    tooltip_shown: bool,
}

struct Main {
    id: WindowId,
    surface: Surface,
    hover: Hit,
    pressed: Hit,
    pointer: Option<(f32, f32)>,
    text: String,
    caret: usize,
    preedit: String,
    preedit_cursor: Option<usize>,
    text_focused: bool,
    window_focused: bool,
    caret_on: bool,
    ticks: u64,
    wakes: u64,
    menu: Option<WindowId>,
    menu_choice: Rc<RefCell<Option<String>>>,
    tooltip: Option<WindowId>,
    dialog_result: String,
    last_event: String,
    script: usize,
    checks: Checks,
    maximized: bool,
}

struct Layout {
    h: f32,
    dialog_button: RectD,
    text_box: RectD,
    menu_button: RectD,
}

fn layout(w: f32, h: f32) -> Layout {
    Layout {
        h,
        dialog_button: RectD::new(24.0, 120.0, 210.0, 34.0),
        text_box: RectD::new(24.0, 226.0, (w - 48.0).min(560.0), 38.0),
        menu_button: RectD::new(w - 24.0 - 150.0, h - 24.0 - 34.0 - 30.0, 150.0, 34.0),
    }
}

impl Main {
    fn dims(&self, p: &Platform) -> (f32, f32) {
        let (w, h, s) = p.size(self.id);
        (w as f32 / s, h as f32 / s)
    }

    fn hit(&self, p: &Platform, x: f32, y: f32) -> Hit {
        let (w, h) = self.dims(p);
        if y < CAPTION_H {
            for (hit, rect) in caption_buttons(w, true) {
                if rect.contains(x, y) {
                    return hit;
                }
            }
            return Hit::None;
        }
        let l = layout(w, h);
        if l.dialog_button.contains(x, y) {
            Hit::DialogButton
        } else if l.menu_button.contains(x, y) {
            Hit::MenuButton
        } else if l.text_box.contains(x, y) {
            Hit::TextBox
        } else {
            Hit::None
        }
    }

    fn paint(&mut self, ui: &Ui, p: &Platform) {
        let id = self.id;
        let (pw, ph, scale) = p.size(id);
        let maximized = self.maximized;
        let (dw, dh) = self.dims(p);
        let l = layout(dw, dh);
        // The client-side title bar: drag band minus the caption buttons, 6 DIP resize border.
        p.set_chrome(id, Chrome { caption_height: CAPTION_H, holes: caption_buttons(dw, true).into_iter().map(|(_, r)| r).collect(), border: 6.0 });
        let fmt_body = ui.fmt(13.5, 400);
        let fmt_small = ui.fmt(11.5, 400);
        let fmt_head = ui.fmt(15.5, MEDIUM);
        let caret_x = l.text_box.x + 10.0 + ui.ctx.measure(&self.text[..self.caret], &fmt_body);
        let preedit_w = ui.ctx.measure(&self.preedit, &fmt_body);
        if self.text_focused {
            p.set_ime_area(id, Some(RectD::new(caret_x, l.text_box.y + 6.0, 1.0, l.text_box.h - 12.0)));
        }
        let (depth, max_depth) = p.loop_depth();
        let backend = p.backend_name();
        let mut surface = std::mem::take(&mut self.surface);
        let this = &*self;
        surface.paint(ui, p, id, ui.theme.window_background, |c, w, _h| {
            let t = &ui.theme;
            paint_title_bar(ui, c, w, &format!("Kubuno S2 - platform layer ({backend})"), this.hover, this.pressed, true, maximized);
            let mut y = CAPTION_H + 12.0;
            let info = format!(
                "Backend {backend}  |  scale {scale}  |  client {:.0} x {:.0} DIP = {pw} x {ph} px  |  run_until depth {depth} (deepest {max_depth})",
                dw, dh
            );
            c.text_ellipsis(&info, &r(24.0, y, w - 48.0, 20.0), &fmt_small, &t.text_secondary);
            y += 28.0;
            c.text("Modal dialog (nested run loop, synchronous result)", &r(24.0, y, w - 48.0, 24.0), &fmt_head, &t.text_primary, false);
            paint_button(ui, c, l.dialog_button, "Open modal dialog...", true, this.hover == Hit::DialogButton, this.pressed == Hit::DialogButton);
            let result = if this.dialog_result.is_empty() { "No dialog shown yet.".to_string() } else { this.dialog_result.clone() };
            c.text_ellipsis(&result, &r(250.0, l.dialog_button.y, w - 274.0, 34.0), &fmt_body, &t.text_secondary);

            c.text("Text input (IME pre-edit, dead keys, compose)", &r(24.0, l.text_box.y - 30.0, w - 48.0, 24.0), &fmt_head, &t.text_primary, false);
            let tb = l.text_box;
            c.fill_rounded(&rd(tb), 6.0, &t.card_background);
            c.stroke_rounded(&rd(tb), 6.0, if this.text_focused { &t.accent } else { &t.card_stroke });
            if this.text_focused {
                c.fill_rounded(&r(tb.x + 1.0, tb.bottom() - 2.0, tb.w - 2.0, 2.0), 1.0, &t.accent);
            }
            c.push_clip(&rd(tb));
            let before = &this.text[..this.caret];
            let after = &this.text[this.caret..];
            let x0 = tb.x + 10.0;
            let wb = ui.ctx.measure(before, &fmt_body);
            if this.text.is_empty() && this.preedit.is_empty() && !this.text_focused {
                c.text("Click here and type (try a dead key or the Japanese IME)", &r(x0, tb.y, tb.w - 20.0, tb.h), &fmt_body, &t.text_tertiary, false);
            }
            c.text(before, &r(x0, tb.y, wb + 4.0, tb.h), &fmt_body, &t.text_primary, false);
            if !this.preedit.is_empty() {
                // Pre-edit: drawn inline at the caret, underlined, like every system IME expects.
                c.fill_rounded(&r(x0 + wb, tb.y + 6.0, preedit_w, tb.h - 12.0), 2.0, &t.accent.faded(0.12));
                c.text(&this.preedit, &r(x0 + wb, tb.y, preedit_w + 4.0, tb.h), &fmt_body, &t.text_primary, false);
                c.fill_rounded(&r(x0 + wb, tb.bottom() - 9.0, preedit_w, 1.0), 0.0, &t.accent);
            }
            c.text(after, &r(x0 + wb + preedit_w, tb.y, tb.w, tb.h), &fmt_body, &t.text_primary, false);
            if this.text_focused && this.caret_on {
                let pc = this.preedit_cursor.map(|i| ui.ctx.measure(&this.preedit[..i.min(this.preedit.len())], &fmt_body)).unwrap_or(preedit_w);
                c.fill_rounded(&r(x0 + wb + pc, tb.y + 8.0, 1.0, tb.h - 16.0), 0.0, &t.text_primary);
            }
            c.pop_clip();

            // Checklist of the behaviours this run has demonstrated.
            let mut y = tb.bottom() + 18.0;
            c.text("What this run has shown", &r(24.0, y, w - 48.0, 24.0), &fmt_head, &t.text_primary, false);
            y += 28.0;
            let ck = &this.checks;
            let lines = [
                (!ck.dialog_returns.is_empty(), format!("Modal dialog returned synchronously: {}", if ck.dialog_returns.is_empty() { "-".into() } else { ck.dialog_returns.join(", ") })),
                (ck.max_depth >= 3, format!("Nested modal loops: deepest run_until = {}", ck.max_depth.max(max_depth))),
                (
                    ck.popup_overflow.is_some_and(|o| o.2 > 0.0),
                    match ck.popup_overflow {
                        Some((x, y, o)) => format!("Menu popup placed at ({x:.0}, {y:.0}) DIP, overflows the window by {o:.0} DIP"),
                        None => "Menu popup: not opened yet".into(),
                    },
                ),
                (ck.menu_choice.is_some(), format!("Menu choice: {}", ck.menu_choice.clone().unwrap_or("-".into()))),
                (ck.preedit_seen.is_some(), format!("IME pre-edit seen: {}", ck.preedit_seen.clone().unwrap_or("-".into()))),
                (!ck.texts.is_empty(), format!("Text committed: {}", ck.texts.iter().rev().take(4).rev().cloned().collect::<Vec<_>>().join(" | "))),
                (ck.sizes.len() > 1, format!("Configured sizes seen: {} (maximised: {})", ck.sizes.len(), ck.maximized_seen)),
                (this.ticks > 2 && this.wakes > 0, format!("Timer ticks {} | wakes from a worker thread {} | keys {}", this.ticks, this.wakes, ck.keys)),
                (
                    ck.wheel.2 > 0,
                    format!("Wheel: {} events, travel dx {:.0} dy {:.0} DIP (dy > 0 = down) | tooltip shown: {}", ck.wheel.2, ck.wheel.0, ck.wheel.1, ck.tooltip_shown),
                ),
            ];
            for (ok, line) in lines {
                let mark = if ok { t.success } else { t.text_tertiary };
                c.fill_rounded(&r(26.0, y + 5.0, 10.0, 10.0), 5.0, &mark);
                c.text_ellipsis(&line, &r(44.0, y, w - 68.0, 20.0), &fmt_body, &t.text_primary);
                y += 22.0;
            }

            c.text_aligned("Popup that overflows", &r(l.menu_button.x - 220.0, l.menu_button.y, 210.0, 34.0), &fmt_body, &t.text_secondary, TextAlign::Trailing);
            paint_button(ui, c, l.menu_button, "Menu  \u{25BE}", false, this.hover == Hit::MenuButton || this.menu.is_some(), this.pressed == Hit::MenuButton);
            c.text_ellipsis(&format!("Last event: {}", this.last_event), &r(24.0, l.h - 26.0, w - 48.0, 20.0), &fmt_small, &t.text_tertiary);
            if !maximized {
                c.stroke_rounded(&r(0.0, 0.0, w, l.h), 0.0, &t.border_strong);
            }
        });
        self.surface = surface;
    }
}

fn describe(e: &Event) -> String {
    match e {
        Event::PointerMove { x, y, .. } => format!("pointer move {x:.0},{y:.0}"),
        Event::Key { vk, pressed, mods, .. } => format!("key 0x{vk:02X} {} {mods:?}", if *pressed { "down" } else { "up" }),
        Event::Text { text, .. } => format!("text {text:?}"),
        Event::Preedit { text, cursor, .. } => format!("pre-edit {text:?} caret {cursor:?}"),
        other => format!("{other:?}"),
    }
}

/// Opens the modal dialog of nesting `level` (1 = from the main window) and returns its result
/// when it closes - synchronously, through a nested `run_until`.
fn open_dialog(p: &Platform, ui: &Rc<Ui>, owner: WindowId, level: u32) -> Option<&'static str> {
    let result: Rc<Cell<Option<&'static str>>> = Rc::new(Cell::new(None));
    let spec = WindowSpec {
        title: format!("Kubuno - modal dialog {level}"),
        width: 460.0,
        height: 230.0,
        min_width: 300.0,
        min_height: 180.0,
        resizable: false,
        owner: Some(owner),
        modal: true,
        visible: true,
    };
    struct Dialog {
        surface: Surface,
        hover: Hit,
        pressed: Hit,
        nested: String,
        first: bool,
        script: u32,
    }
    let state = Rc::new(RefCell::new(Dialog { surface: Surface::default(), hover: Hit::None, pressed: Hit::None, nested: String::new(), first: true, script: 0 }));
    let buttons = |w: f32, h: f32| {
        vec![
            (Hit::Nested, RectD::new(20.0, h - 54.0, 150.0, 34.0)),
            (Hit::Cancel, RectD::new(w - 20.0 - 100.0 - 10.0 - 100.0, h - 54.0, 100.0, 34.0)),
            (Hit::Ok, RectD::new(w - 20.0 - 100.0, h - 54.0, 100.0, 34.0)),
        ]
    };
    ui.note(format!("dialog {level}: opening (run_until depth before: {})", p.loop_depth().0));
    let ui2 = ui.clone();
    let res2 = result.clone();
    let handler = move |p: &Platform, e: &Event| {
        let id = e.window();
        let (pw, ph, s) = p.size(id);
        let (w, h) = (pw as f32 / s, ph as f32 / s);
        let hit_at = |x: f32, y: f32| -> Hit {
            if y < CAPTION_H {
                return if caption_buttons(w, false)[0].1.contains(x, y) { Hit::Close } else { Hit::None };
            }
            buttons(w, h).into_iter().find(|(_, r)| r.contains(x, y)).map(|(h, _)| h).unwrap_or(Hit::None)
        };
        let mut action = Hit::None;
        {
            let mut d = state.borrow_mut();
            match e {
                Event::Configured { .. } if d.first => {
                    d.first = false;
                    ui2.capture(p, id, &format!("dialog{level}"));
                    if ui2.options.demo {
                        p.set_timer(id, Duration::from_millis(1600), TOKEN_SCRIPT);
                    }
                }
                Event::Redraw { .. } => {
                    p.set_chrome(id, Chrome { caption_height: CAPTION_H, holes: caption_buttons(w, false).into_iter().map(|(_, r)| r).collect(), border: 0.0 });
                    let (hover, pressed, nested) = (d.hover, d.pressed, d.nested.clone());
                    let depth = p.loop_depth();
                    let ui3 = &*ui2;
                    let mut surface = std::mem::take(&mut d.surface);
                    surface.paint(ui3, p, id, ui3.theme.window_background, |c, w, h| {
                        let t = &ui3.theme;
                        paint_title_bar(ui3, c, w, &format!("Modal dialog {level}"), hover, pressed, false, false);
                        c.text("Save the changes to \"Rapport annuel.kbdoc\"?", &r(20.0, CAPTION_H + 14.0, w - 40.0, 26.0), &ui3.fmt(15.5, MEDIUM), &t.text_primary, false);
                        let body = format!(
                            "This dialog runs in a nested run_until (depth {}, deepest {}). The window below keeps its last frame and ignores input.{}",
                            depth.0, depth.1, if nested.is_empty() { String::new() } else { format!(" Nested dialog said: {nested}.") }
                        );
                        c.text(&body, &r(20.0, CAPTION_H + 44.0, w - 40.0, 60.0), &ui3.fmt(13.5, 400).with_wrap(kubuno_desktop_gfx::WordWrap::Wrap), &t.text_secondary, false);
                        for (hit, rect) in buttons(w, h) {
                            let label = match hit {
                                Hit::Nested => "Nested dialog...",
                                Hit::Cancel => "Cancel",
                                _ => "OK",
                            };
                            paint_button(ui3, c, rect, label, hit == Hit::Ok, hover == hit, pressed == hit);
                        }
                        c.stroke_rounded(&r(0.0, 0.0, w, h), 0.0, &t.border_strong);
                    });
                    d.surface = surface;
                }
                Event::PointerMove { x, y, .. } => {
                    let hv = hit_at(*x, *y);
                    if hv != d.hover {
                        d.hover = hv;
                        p.request_redraw(id);
                    }
                    p.set_cursor(id, if hv == Hit::None { Cursor::Arrow } else { Cursor::Hand });
                }
                Event::PointerLeave { .. } => {
                    d.hover = Hit::None;
                    p.request_redraw(id);
                }
                Event::PointerButton { x, y, button: MouseButton::Left, pressed, .. } => {
                    let hv = hit_at(*x, *y);
                    if *pressed {
                        d.pressed = hv;
                    } else {
                        if hv == d.pressed {
                            action = hv;
                        }
                        d.pressed = Hit::None;
                    }
                    p.request_redraw(id);
                }
                Event::Key { vk: vk::ESCAPE, pressed: true, .. } => action = Hit::Cancel,
                Event::Key { vk: vk::RETURN, pressed: true, .. } => action = Hit::Ok,
                Event::CloseRequested { .. } => action = Hit::Close,
                Event::Timer { token: TOKEN_SCRIPT, .. } => {
                    // Scripted: level 1 first opens the nested dialog, then OK; deeper levels OK.
                    let target = if level == 1 && d.script == 0 { Hit::Nested } else { Hit::Ok };
                    d.script += 1;
                    let rect = buttons(w, h).into_iter().find(|(h, _)| *h == target).map(|(_, r)| r);
                    if let Some(rc) = rect {
                        let (x, y) = (rc.x + rc.w / 2.0, rc.y + rc.h / 2.0);
                        p.inject(Event::PointerMove { window: id, x, y });
                        p.inject(Event::PointerButton { window: id, x, y, button: MouseButton::Left, pressed: true, clicks: 1 });
                        p.inject(Event::PointerButton { window: id, x, y, button: MouseButton::Left, pressed: false, clicks: 1 });
                    }
                    if target == Hit::Nested {
                        p.set_timer(id, Duration::from_millis(1600), TOKEN_SCRIPT);
                    }
                }
                _ => {}
            }
        }
        match action {
            Hit::Ok => res2.set(Some("OK")),
            Hit::Cancel | Hit::Close => res2.set(Some("Cancel")),
            Hit::Nested => {
                let r = open_dialog(p, &ui2, id, level + 1);
                state.borrow_mut().nested = r.unwrap_or("closed").to_string();
                p.request_redraw(id);
            }
            _ => {}
        }
    };
    let done = result.clone();
    if let Err(e) = p.show_dialog(&spec, handler, move || done.get().is_some()) {
        ui.note(format!("dialog {level}: failed: {e}"));
        return None;
    }
    let r = result.get();
    ui.note(format!("dialog {level}: returned {r:?} synchronously (depth now {}, deepest {})", p.loop_depth().0, p.loop_depth().1));
    r
}

const MENU_ITEMS: [&str; 8] = ["New document", "Open...", "Save", "-", "Export as PDF", "Print...", "Settings", "About Kubuno"];
const MENU_W: f32 = 240.0;
const ITEM_H: f32 = 34.0;
const SEP_H: f32 = 9.0;

fn menu_height() -> f32 {
    8.0 + MENU_ITEMS.iter().map(|i| if *i == "-" { SEP_H } else { ITEM_H }).sum::<f32>()
}

/// The item under popup coordinate `y` (the popup has a transparent shadow margin).
fn menu_item_at(y: f32) -> Option<usize> {
    let y = y - SHADOW_M;
    let mut top = 4.0;
    for (i, item) in MENU_ITEMS.iter().enumerate() {
        let h = if *item == "-" { SEP_H } else { ITEM_H };
        if y >= top && y < top + h {
            return (*item != "-").then_some(i);
        }
        top += h;
    }
    None
}

fn menu_item_center(index: usize) -> (f32, f32) {
    let mut top = 4.0;
    for (i, item) in MENU_ITEMS.iter().enumerate() {
        let h = if *item == "-" { SEP_H } else { ITEM_H };
        if i == index {
            return (SHADOW_M + MENU_W / 2.0, SHADOW_M + top + h / 2.0);
        }
        top += h;
    }
    (0.0, 0.0)
}

/// Opens the menu popup against `anchor` of `parent`.
fn open_menu(p: &Platform, ui: &Rc<Ui>, main: &Rc<RefCell<Main>>, parent: WindowId, anchor: RectD) -> Option<WindowId> {
    struct Menu {
        surface: Surface,
        hover: Option<usize>,
    }
    let state = Rc::new(RefCell::new(Menu { surface: Surface::default(), hover: None }));
    let ui2 = ui.clone();
    let main2 = Rc::downgrade(main);
    let choice = main.borrow().menu_choice.clone();
    // The popup holds the menu and its shadow margin: the anchor moves by the margin so the
    // visible menu starts at the button's bottom-left corner.
    let spec = PopupSpec {
        parent,
        anchor: anchor.offset(-SHADOW_M, -SHADOW_M),
        width: MENU_W + 2.0 * SHADOW_M,
        height: menu_height() + 2.0 * SHADOW_M,
        placement: Placement::Below,
        grab: true,
    };
    let (parent_w_px, parent_h_px, parent_scale) = p.size(parent);
    let (parent_w, parent_h) = (parent_w_px as f32 / parent_scale, parent_h_px as f32 / parent_scale);
    let result = p.create_popup(&spec, move |p, e| {
        let id = e.window();
        let mut close = false;
        {
            let mut m = state.borrow_mut();
            match e {
                Event::PopupPlaced { x, y, .. } => {
                    // How far the visible menu reaches outside the window, on whichever side (it
                    // may have flipped above the button or slid on a small screen).
                    let (x, y) = (*x + SHADOW_M, *y + SHADOW_M);
                    let overflow = [(y + menu_height()) - parent_h, (x + MENU_W) - parent_w, -y, -x].into_iter().fold(f32::MIN, f32::max);
                    ui2.note(format!(
                        "menu popup placed at ({x:.1}, {y:.1}) DIP relative to the window ({parent_w:.1} x {parent_h:.1} DIP, popup {MENU_W} x {:.1}): overflow {overflow:.1} DIP",
                        menu_height()
                    ));
                    if let Some(main) = main2.upgrade() {
                        if let Ok(mut mm) = main.try_borrow_mut() {
                            mm.checks.popup_overflow = Some((x, y, overflow));
                        }
                    }
                }
                Event::Redraw { .. } => {
                    let hover = m.hover;
                    let ui3 = &*ui2;
                    // Rounded corners in the margin where the window system shows per-pixel alpha
                    // (a compositing manager); an opaque window (X11 without one) fills the margin
                    // with the flyout colour so it is not a black border.
                    let transparent = p.capabilities().transparent_windows;
                    let clear = if transparent { Color::TRANSPARENT } else { ui3.theme.flyout_background };
                    let mut surface = std::mem::take(&mut m.surface);
                    surface.paint(ui3, p, id, clear, |c, w, h| {
                        let t = &ui3.theme;
                        let card = r(SHADOW_M, SHADOW_M, w - 2.0 * SHADOW_M, h - 2.0 * SHADOW_M);
                        c.fill_rounded(&card, 8.0, &t.flyout_background);
                        c.stroke_rounded(&card, 8.0, &t.flyout_border);
                        let (x0, w) = (SHADOW_M, w - 2.0 * SHADOW_M);
                        let mut top = SHADOW_M + 4.0;
                        for (i, item) in MENU_ITEMS.iter().enumerate() {
                            if *item == "-" {
                                c.fill_rounded(&r(x0 + 12.0, top + 4.0, w - 24.0, 1.0), 0.0, &t.divider);
                                top += SEP_H;
                                continue;
                            }
                            let rect = r(x0 + 4.0, top, w - 8.0, ITEM_H);
                            if hover == Some(i) {
                                c.fill_rounded(&rect, 4.0, &t.control_fill_hover);
                            }
                            c.text(item, &r(x0 + 16.0, top, w - 32.0, ITEM_H), &ui3.fmt(13.5, if i == 0 { MEDIUM } else { 400 }), &t.text_primary, false);
                            top += ITEM_H;
                        }
                    });
                    m.surface = surface;
                }
                Event::PointerMove { y, .. } => {
                    let hv = menu_item_at(*y);
                    if hv != m.hover {
                        m.hover = hv;
                        p.request_redraw(id);
                    }
                    p.set_cursor(id, Cursor::Arrow);
                }
                Event::PointerLeave { .. } => {
                    m.hover = None;
                    p.request_redraw(id);
                }
                Event::PointerButton { y, button: MouseButton::Left, pressed: false, .. } => {
                    if let Some(i) = menu_item_at(*y) {
                        *choice.borrow_mut() = Some(MENU_ITEMS[i].to_string());
                        ui2.note(format!("menu: chose {:?}", MENU_ITEMS[i]));
                        close = true;
                    }
                }
                Event::Key { vk: vk::ESCAPE, pressed: true, .. } => close = true,
                Event::PopupDismissed { .. } => {
                    ui2.note("menu popup dismissed");
                    close = true;
                }
                _ => {}
            }
        }
        if close {
            p.close(id);
            if let Some(main) = main2.upgrade() {
                if let Ok(mut mm) = main.try_borrow_mut() {
                    mm.menu = None;
                    let mid = mm.id;
                    let chosen = mm.menu_choice.borrow().clone();
                    if let Some(c) = chosen {
                        mm.checks.menu_choice = Some(c);
                    }
                    p.request_redraw(mid);
                }
            }
        }
    });
    match result {
        Ok(id) => Some(id),
        Err(e) => {
            ui.note(format!("menu popup failed: {e}"));
            None
        }
    }
}

/// Opens a tooltip popup (no grab: the pointer goes through it) with its top-left corner at
/// (x, y) of `parent`, placed exactly (`Placement::At`).
fn open_tooltip(p: &Platform, ui: &Rc<Ui>, parent: WindowId, x: f32, y: f32) -> Option<WindowId> {
    const TEXT: &str = "Opens a modal dialog. This tooltip lets the pointer through.";
    let fmt = ui.fmt(12.0, 400);
    let (tw, th) = (ui.ctx.measure(TEXT, &fmt) + 24.0, 30.0);
    let spec = PopupSpec {
        parent,
        anchor: RectD::new(x - SHADOW_M, y - SHADOW_M, 1.0, 1.0),
        width: tw + 2.0 * SHADOW_M,
        height: th + 2.0 * SHADOW_M,
        placement: Placement::At,
        grab: false,
    };
    let surface = Rc::new(RefCell::new(Surface::default()));
    let ui2 = ui.clone();
    let result = p.create_popup(&spec, move |p, e| {
        let id = e.window();
        match e {
            Event::Redraw { .. } => {
                let mut s = surface.borrow_mut();
                let ui3 = &*ui2;
                let transparent = p.capabilities().transparent_windows;
                let clear = if transparent { Color::TRANSPARENT } else { ui3.theme.flyout_background };
                s.paint(ui3, p, id, clear, |c, w, h| {
                    let t = &ui3.theme;
                    let card = r(SHADOW_M, SHADOW_M, w - 2.0 * SHADOW_M, h - 2.0 * SHADOW_M);
                    c.fill_rounded(&card, 6.0, &t.flyout_background);
                    c.stroke_rounded(&card, 6.0, &t.flyout_border);
                    c.text(TEXT, &r(card.left + 12.0, card.top, card.right - card.left - 24.0, card.bottom - card.top), &ui3.fmt(12.0, 400), &t.text_primary, false);
                });
            }
            Event::PopupPlaced { x, y, .. } => ui2.note(format!("tooltip placed at ({x:.1}, {y:.1}) DIP")),
            other if other.is_input() => ui2.note(format!("tooltip received input (it should not): {}", describe(other))),
            _ => {}
        }
    });
    match result {
        Ok(id) => Some(id),
        Err(e) => {
            ui.note(format!("tooltip failed: {e}"));
            None
        }
    }
}

/// Finds a font with Japanese glyphs on this OS (the UI font has none): the fallback the IME text
/// is drawn with.
fn find_cjk_font() -> Option<(String, Vec<u8>)> {
    let candidates: &[&str] = if cfg!(windows) {
        &["C:\\Windows\\Fonts\\YuGothM.ttc", "C:\\Windows\\Fonts\\meiryo.ttc", "C:\\Windows\\Fonts\\msgothic.ttc"]
    } else if cfg!(target_os = "macos") {
        &["/System/Library/Fonts/\u{30D2}\u{30E9}\u{30AE}\u{30CE}\u{89D2}\u{30B4}\u{30B7}\u{30C3}\u{30AF} W3.ttc", "/System/Library/Fonts/Hiragino Sans GB.ttc", "/Library/Fonts/Arial Unicode.ttf", "/System/Library/Fonts/Supplemental/Arial Unicode.ttf"]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
            "/usr/share/fonts/truetype/fonts-japanese-gothic.ttf",
        ]
    };
    candidates.iter().find_map(|p| std::fs::read(p).ok().map(|d| (p.to_string(), d)))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let options = Options {
        demo: args.iter().any(|a| a == "--demo"),
        seconds: value("--seconds").and_then(|s| s.parse().ok()),
        capture_dir: value("--capture-dir").map(PathBuf::from),
        log: value("--log").map(PathBuf::from),
        dark: args.iter().any(|a| a == "--dark"),
        present: args.iter().any(|a| a == "--present"),
    };
    if let Some(dir) = &options.capture_dir {
        let _ = std::fs::create_dir_all(dir);
    }
    let platform = match Platform::new() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("s2-demo: no platform backend: {e}");
            std::process::exit(1);
        }
    };
    let ctx = RasterContext::new();
    let fallback_font = find_cjk_font().and_then(|(path, data)| ctx.add_fallback_font(data).then_some(path));
    let ui = Rc::new(Ui {
        ctx,
        formats: TextFormats::new(None),
        theme: if options.dark { Theme::dark() } else { Theme::light() },
        options,
        start: Instant::now(),
        log: RefCell::new(Vec::new()),
        captures: RefCell::new(Vec::new()),
        fallback_font,
        frames: Cell::new(0),
        dirty_tiles: Cell::new(0),
    });
    ui.note(format!(
        "s2-demo on {}-{}, backend {}, capabilities {:?}, CJK fallback font {:?}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        platform.backend_name(),
        platform.capabilities(),
        ui.fallback_font
    ));

    let main_state = Rc::new(RefCell::new(Main {
        id: WindowId(0),
        surface: Surface::default(),
        hover: Hit::None,
        pressed: Hit::None,
        pointer: None,
        text: String::new(),
        caret: 0,
        preedit: String::new(),
        preedit_cursor: None,
        text_focused: false,
        window_focused: false,
        caret_on: true,
        ticks: 0,
        wakes: 0,
        menu: None,
        menu_choice: Rc::new(RefCell::new(None)),
        tooltip: None,
        dialog_result: String::new(),
        last_event: String::new(),
        script: 0,
        checks: Checks::default(),
        maximized: false,
    }));
    let spec = WindowSpec { min_width: 520.0, min_height: 460.0, ..WindowSpec::new("Kubuno S2 - platform layer", 820.0, 600.0) };
    let ui2 = ui.clone();
    let st = main_state.clone();
    let started = Rc::new(Cell::new(false));
    let main_id = platform.create_window(&spec, move |p, e| main_event(p, &ui2, &st, &started, e));
    let main_id = match main_id {
        Ok(id) => id,
        Err(e) => {
            eprintln!("s2-demo: cannot create the window: {e}");
            std::process::exit(1);
        }
    };
    main_state.borrow_mut().id = main_id;

    // A worker thread waking the UI thread once a second (cross-thread waker).
    let waker = platform.waker(main_id, TOKEN_WORKER);
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(1000));
        waker.wake();
    });

    let p2 = platform.clone();
    platform.run_until(move || !p2.is_open(main_id));
    ui.note(format!("main loop ended (deepest run_until {})", platform.loop_depth().1));
    if let Some(path) = &ui.options.log {
        let mut s = String::new();
        for line in ui.log.borrow().iter() {
            let _ = writeln!(s, "{line}");
        }
        let m = main_state.borrow();
        let _ = writeln!(s, "\nSUMMARY backend={} os={}-{}", platform.backend_name(), std::env::consts::OS, std::env::consts::ARCH);
        let _ = writeln!(s, "dialog_returns={:?} deepest_loop={}", m.checks.dialog_returns, platform.loop_depth().1);
        let _ = writeln!(s, "popup_overflow={:?} menu_choice={:?}", m.checks.popup_overflow, m.checks.menu_choice);
        let _ = writeln!(s, "preedit_seen={:?} texts={:?} keys={}", m.checks.preedit_seen, m.checks.texts, m.checks.keys);
        let _ = writeln!(s, "sizes={:?} maximized_seen={}", m.checks.sizes, m.checks.maximized_seen);
        let _ = writeln!(s, "timer_ticks={} wakes={}", m.ticks, m.wakes);
        let _ = writeln!(s, "wheel={:?} tooltip_shown={}", m.checks.wheel, m.checks.tooltip_shown);
        let _ = writeln!(s, "frames={} dirty_tiles={} memory_kb(rss, peak)={:?} present_path={}", ui.frames.get(), ui.dirty_tiles.get(), memory_kb(), if ui.options.present { "present" } else { "draw" });
        let _ = std::fs::write(path, s);
    }
}

/// The scripted scenario of `--demo`: (delay before the step, step).
const SCRIPT: &[(u64, &str)] = &[
    (1500, "open-menu"),
    (1500, "capture-menu"),
    (1200, "pick-menu"),
    (1200, "open-dialog"),
    (800, "type"),
    (1200, "preedit"),
    (1500, "commit"),
    (900, "tooltip"),
    (1200, "capture-tooltip"),
    (800, "untooltip"),
    (1000, "maximize"),
    (1500, "capture-max"),
    (1000, "restore"),
    (1200, "capture-final"),
];

fn main_event(p: &Platform, ui: &Rc<Ui>, st: &Rc<RefCell<Main>>, started: &Rc<Cell<bool>>, e: &Event) {
    let id = e.window();
    if !started.get() {
        started.set(true);
        p.set_timer(id, Duration::from_millis(530), TOKEN_CARET);
        if ui.options.demo {
            p.set_timer(id, Duration::from_millis(SCRIPT[0].0), TOKEN_SCRIPT);
        }
        if let Some(s) = ui.options.seconds {
            p.set_timer(id, Duration::from_secs_f64(s), TOKEN_EXIT);
        }
    }
    enum Action {
        None,
        Dialog,
        Menu(RectD),
        Tooltip(f32, f32),
        Script(&'static str),
    }
    let mut action = Action::None;
    {
        let mut m = st.borrow_mut();
        if !matches!(e, Event::Redraw { .. } | Event::Timer { .. } | Event::Woken { .. }) {
            m.last_event = describe(e);
        }
        match e {
            Event::Configured { width, height, scale, .. } => {
                m.checks.sizes.push((*width, *height, *scale));
                ui.note(format!("main configured {width}x{height} px at scale {scale}"));
            }
            Event::Redraw { .. } => m.paint(ui, p),
            Event::Maximized { maximized, .. } => {
                m.maximized = *maximized;
                m.checks.maximized_seen |= *maximized;
                ui.note(format!("main maximised = {maximized}"));
                p.request_redraw(id);
            }
            Event::Focus { focused, .. } => {
                m.window_focused = *focused;
                p.request_redraw(id);
            }
            Event::CloseRequested { .. } => {
                p.close(id);
                return;
            }
            Event::PointerMove { x, y, .. } => {
                m.pointer = Some((*x, *y));
                let hv = m.hit(p, *x, *y);
                if hv != m.hover {
                    if hv == Hit::DialogButton {
                        p.set_timer(id, Duration::from_millis(700), TOKEN_TOOLTIP);
                    } else if let Some(t) = m.tooltip.take() {
                        p.close(t);
                    }
                    m.hover = hv;
                    p.request_redraw(id);
                }
                p.set_cursor(
                    id,
                    match hv {
                        Hit::TextBox => Cursor::IBeam,
                        Hit::None | Hit::Minimize | Hit::Maximize | Hit::Close => Cursor::Arrow,
                        _ => Cursor::Hand,
                    },
                );
            }
            Event::PointerLeave { .. } => {
                m.pointer = None;
                if let Some(t) = m.tooltip.take() {
                    p.close(t);
                }
                if m.hover != Hit::None {
                    m.hover = Hit::None;
                    p.request_redraw(id);
                }
            }
            Event::Wheel { dx, dy, .. } => {
                m.checks.wheel.0 += dx;
                m.checks.wheel.1 += dy;
                m.checks.wheel.2 += 1;
                ui.note(format!("wheel dx {dx:.2} dy {dy:.2} DIP"));
                p.request_redraw(id);
            }
            Event::PointerButton { x, y, button: MouseButton::Left, pressed, .. } => {
                let hv = m.hit(p, *x, *y);
                if *pressed {
                    if let Some(t) = m.tooltip.take() {
                        p.close(t);
                    }
                    m.pressed = hv;
                    let focus = hv == Hit::TextBox;
                    if focus != m.text_focused {
                        m.text_focused = focus;
                        if !focus {
                            p.set_ime_area(id, None);
                        }
                    }
                    if focus {
                        // Caret at the click.
                        let (w, h) = m.dims(p);
                        let x0 = layout(w, h).text_box.x + 10.0;
                        let fmt = ui.fmt(13.5, 400);
                        let mut best = (0usize, f32::MAX);
                        let bounds: Vec<usize> = m.text.char_indices().map(|(i, _)| i).chain(std::iter::once(m.text.len())).collect();
                        for b in bounds {
                            let d = (x0 + ui.ctx.measure(&m.text[..b], &fmt) - x).abs();
                            if d < best.1 {
                                best = (b, d);
                            }
                        }
                        m.caret = best.0;
                    }
                } else {
                    if hv == m.pressed {
                        match hv {
                            Hit::Close => {
                                p.close(id);
                                return;
                            }
                            Hit::Minimize => p.minimize(id),
                            Hit::Maximize => {
                                let mx = p.is_maximized(id);
                                p.set_maximized(id, !mx);
                            }
                            Hit::DialogButton => action = Action::Dialog,
                            Hit::MenuButton => {
                                if let Some(menu) = m.menu.take() {
                                    p.close(menu);
                                } else {
                                    let (w, h) = m.dims(p);
                                    action = Action::Menu(layout(w, h).menu_button);
                                }
                            }
                            _ => {}
                        }
                    }
                    m.pressed = Hit::None;
                }
                p.request_redraw(id);
            }
            Event::Key { vk: code, pressed: true, mods, .. } => {
                m.checks.keys += 1;
                if *code == vk::ESCAPE {
                    if let Some(menu) = m.menu.take() {
                        p.close(menu);
                    }
                }
                if m.text_focused && m.preedit.is_empty() {
                    let caret = m.caret;
                    match *code {
                        vk::BACK if caret > 0 => {
                            let prev = m.text[..caret].char_indices().last().map(|(i, _)| i).unwrap_or(0);
                            m.text.replace_range(prev..caret, "");
                            m.caret = prev;
                        }
                        vk::DELETE if caret < m.text.len() => {
                            let next = m.text[caret..].char_indices().nth(1).map(|(i, _)| caret + i).unwrap_or(m.text.len());
                            m.text.replace_range(caret..next, "");
                        }
                        vk::LEFT => m.caret = m.text[..caret].char_indices().last().map(|(i, _)| i).unwrap_or(0),
                        vk::RIGHT => m.caret = m.text[caret..].char_indices().nth(1).map(|(i, _)| caret + i).unwrap_or(m.text.len()),
                        vk::HOME => m.caret = 0,
                        vk::END => m.caret = m.text.len(),
                        _ => {}
                    }
                    let _ = mods;
                    m.caret_on = true;
                    p.request_redraw(id);
                }
            }
            Event::Text { text, .. } => {
                if m.text_focused {
                    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        let caret = m.caret;
                        m.text.insert_str(caret, &clean);
                        m.caret += clean.len();
                        m.checks.texts.push(clean.clone());
                        ui.note(format!("text committed {clean:?}"));
                    }
                    m.caret_on = true;
                    p.request_redraw(id);
                }
            }
            Event::Preedit { text, cursor, .. } => {
                if m.text_focused {
                    if !text.is_empty() {
                        m.checks.preedit_seen = Some(text.clone());
                        ui.note(format!("pre-edit {text:?} caret {cursor:?}"));
                    }
                    m.preedit = text.clone();
                    m.preedit_cursor = *cursor;
                    p.request_redraw(id);
                }
            }
            Event::Timer { token: TOKEN_TOOLTIP, .. } => {
                if let (Hit::DialogButton, None, Some((x, y))) = (m.hover, m.tooltip, m.pointer) {
                    action = Action::Tooltip(x + 8.0, y + 20.0);
                }
            }
            Event::Timer { token: TOKEN_CARET, .. } => {
                m.ticks += 1;
                if m.ticks.is_multiple_of(20) {
                    if let Some((rss, peak)) = memory_kb() {
                        ui.note(format!("memory: RSS {:.1} MB, peak {:.1} MB, {} frames drawn, {} tiles", rss as f64 / 1024.0, peak as f64 / 1024.0, ui.frames.get(), ui.dirty_tiles.get()));
                    }
                }
                m.caret_on = !m.caret_on;
                p.set_timer(id, Duration::from_millis(530), TOKEN_CARET);
                if m.text_focused {
                    p.request_redraw(id);
                }
            }
            Event::Timer { token: TOKEN_EXIT, .. } => {
                ui.note("--seconds elapsed: closing");
                p.close(id);
                return;
            }
            Event::Timer { token: TOKEN_SCRIPT, .. } => {
                let step = m.script;
                m.script += 1;
                if let Some(next) = SCRIPT.get(step + 1) {
                    p.set_timer(id, Duration::from_millis(next.0), TOKEN_SCRIPT);
                }
                if let Some((_, name)) = SCRIPT.get(step) {
                    action = Action::Script(name);
                }
            }
            Event::Woken { token: TOKEN_WORKER, .. } => {
                m.wakes += 1;
                p.request_redraw(id);
            }
            _ => {}
        }
    }
    match action {
        Action::None => {}
        Action::Dialog => {
            let r = open_dialog(p, ui, id, 1);
            let (depth, deepest) = p.loop_depth();
            let mut m = st.borrow_mut();
            let r = r.unwrap_or("none");
            m.dialog_result = format!("Returned \"{r}\" synchronously (back at depth {depth}, deepest {deepest})");
            m.checks.dialog_returns.push(r.to_string());
            m.checks.max_depth = m.checks.max_depth.max(deepest);
            p.request_redraw(id);
        }
        Action::Menu(anchor) => {
            let menu = open_menu(p, ui, st, id, anchor);
            st.borrow_mut().menu = menu;
            p.request_redraw(id);
        }
        Action::Tooltip(x, y) => {
            let tip = open_tooltip(p, ui, id, x, y);
            let mut m = st.borrow_mut();
            m.tooltip = tip;
            m.checks.tooltip_shown |= tip.is_some();
            p.request_redraw(id);
        }
        Action::Script(name) => script_step(p, ui, st, id, name),
    }
}

/// One step of `--demo`: host-level injected input, so it goes through the same path as real input
/// (modality, popup dismissal, chrome, click counting).
fn script_step(p: &Platform, ui: &Rc<Ui>, st: &Rc<RefCell<Main>>, id: WindowId, name: &str) {
    ui.note(format!("script: {name}"));
    let click = |window: WindowId, x: f32, y: f32| {
        p.inject(Event::PointerMove { window, x, y });
        p.inject(Event::PointerButton { window, x, y, button: MouseButton::Left, pressed: true, clicks: 1 });
        p.inject(Event::PointerButton { window, x, y, button: MouseButton::Left, pressed: false, clicks: 1 });
    };
    let (w, h) = st.borrow().dims(p);
    let l = layout(w, h);
    match name {
        "open-menu" => click(id, l.menu_button.x + 40.0, l.menu_button.y + 17.0),
        "capture-menu" => {
            ui.capture(p, id, "main-with-menu");
            if let Some(menu) = st.borrow().menu {
                let (x, y) = menu_item_center(4);
                p.inject(Event::PointerMove { window: menu, x, y });
                ui.capture(p, menu, "menu-popup");
            }
        }
        "pick-menu" => {
            if let Some(menu) = st.borrow().menu {
                let (x, y) = menu_item_center(4);
                p.inject(Event::PointerButton { window: menu, x, y, button: MouseButton::Left, pressed: true, clicks: 1 });
                p.inject(Event::PointerButton { window: menu, x, y, button: MouseButton::Left, pressed: false, clicks: 1 });
            }
        }
        "open-dialog" => click(id, l.dialog_button.x + 60.0, l.dialog_button.y + 17.0),
        "type" => {
            click(id, l.text_box.x + 20.0, l.text_box.y + 19.0);
            p.inject(Event::Text { window: id, text: "Kubuno ".into() });
        }
        "preedit" => {
            // Synthetic pre-edit (what an IME sends); the real IME is exercised from outside.
            p.inject(Event::Preedit { window: id, text: "\u{306B}\u{307B}\u{3093}\u{3054}".into(), cursor: Some(12) });
            ui.capture(p, id, "main-preedit");
        }
        "commit" => {
            p.inject(Event::Preedit { window: id, text: String::new(), cursor: None });
            p.inject(Event::Text { window: id, text: "\u{65E5}\u{672C}\u{8A9E} ".into() });
        }
        "tooltip" => p.inject(Event::PointerMove { window: id, x: l.dialog_button.x + 100.0, y: l.dialog_button.y + 12.0 }),
        "capture-tooltip" => {
            if let Some(t) = st.borrow().tooltip {
                ui.capture(p, t, "tooltip-popup");
            }
            ui.capture(p, id, "main-tooltip");
        }
        "untooltip" => p.inject(Event::PointerMove { window: id, x: 20.0, y: h - 40.0 }),
        "maximize" => click(id, w - 1.5 * BUTTON_W, CAPTION_H / 2.0),
        "capture-max" => ui.capture(p, id, "main-maximized"),
        "restore" => click(id, w - 1.5 * BUTTON_W, CAPTION_H / 2.0),
        "capture-final" => ui.capture(p, id, "main-final"),
        _ => {}
    }
}
