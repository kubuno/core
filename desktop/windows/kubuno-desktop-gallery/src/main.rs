//! The Kubuno primitive gallery - a single navigable window over every family.
//!
//! One page per family, each showing every variant in every state - and, where
//! a primitive replaces a hand-written predecessor from `kubuno-drive-desktop-app-controls`,
//! the two painted **side by side from the same inputs**. That pairing is the
//! point: the shipping shell calls the predecessor 149 times, so the rebuild is
//! only acceptable if the pair is indistinguishable.
//!
//! Launch it and browse: a strip of tabs across the top switches pages, so the
//! whole design system is explorable from one window. Ctrl+Tab /
//! Ctrl+Shift+Tab (or Ctrl+PageDown / Ctrl+PageUp) switch pages from the
//! keyboard; Tab / Shift+Tab move the focus within the page.
//!
//! ```text
//! cargo run -p kubuno-desktop-gallery -j 1
//! cargo run -p kubuno-desktop-gallery -j 1 -- --page fields   # open on a page
//! ```
//!
//! `KUBUNO_UI_DARK=1` opens in the dark palette - several tokens differ, and a
//! primitive that hard-codes a colour shows up immediately. The window is painted by the portable
//! CPU renderer; `KUBUNO_RENDERER=d2d` paints it with Direct2D instead (Windows, for one release).
//!
//! Offscreen renders (no window; the portable renderer on every OS, Direct2D on Windows),
//! milestone M2 of PORTABLE-DESKTOP.md:
//!
//! ```text
//! kubuno-desktop-gallery --render-to-png DIR [--pages all|a,b] [--themes light,dark]
//!     [--backends raster,d2d] [--scales 1,2] [--size 1280x900] [--frames 4] [--time N] [--damage]
//! kubuno-desktop-gallery --compare DIR [--reference d2d] [--other raster]
//! ```
//!
//! `--render-to-png` writes `DIR/<backend>/<page>-<theme>-<scale>.png` (each render on a fresh UI
//! thread, so no page state leaks from one render into the next) and `DIR/times-<os>.txt`;
//! `--compare` writes the SSIM, the pixel and the shape comparison of every pair to
//! `DIR/compare.txt`, with a heat map of the differences per pair in `DIR/diff/`. `--damage` makes the raster frames after
//! the first redraw only the tiles whose content changed (as a window does); the PNG is the same.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod pages;

use std::cell::Cell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use kubuno_desktop_controls::host::{self, offscreen, vk, Cursor, Frame, Modifiers};
use kubuno_desktop_controls::ControlCanvas;
use kubuno_desktop_ui::navigation::{Tabs, TabsController};
use kubuno_desktop_ui::{containers::Splitter, Canvas, Rect, WidgetState};
use kubuno_drive_desktop_app_controls::Theme;

use pages::interact::{
    focus_begin, focus_end, focus_reset, set_panel_rect, set_panel_w, with_focus, DEFAULT_PANEL_W, MAX_PANEL_W,
    MIN_PANEL_W,
};

/// The page `steps` tabs away from `from`, wrapping - Ctrl+Tab / Ctrl+PageDown
/// go forward, Ctrl+Shift+Tab / Ctrl+PageUp back, as in a browser.
fn page_step(from: usize, steps: isize) -> usize {
    let n = PAGES.len() as isize;
    (((from as isize + steps) % n + n) % n) as usize
}

/// One page: its name on the tab, what it paints, and an optional overlay pass
/// painted **after** the nav strip. Floating surfaces (a tooltip, an open menu)
/// must be composited over the whole window, the tab strip included, so a page
/// that has one registers it here rather than drawing it in `draw` - where the
/// nav, painted last, would cover it.
type PageFn = fn(&dyn Canvas, &Frame);
type Page = (&'static str, PageFn, Option<PageFn>, Option<PageFn>);

/// The pages, in the order the families were built.
const PAGES: &[Page] = &[
    ("buttons", pages::buttons::draw, None, Some(pages::buttons::interactive_column)),
    ("text", pages::text::draw, None, Some(pages::text::interactive_column)),
    ("fields", pages::fields::draw, None, Some(pages::fields::interactive_column)),
    ("lists", pages::lists::draw, None, Some(pages::lists::interactive_column)),
    ("range", pages::range::draw, None, Some(pages::range::interactive_column)),
    ("containers", pages::containers::draw, None, Some(pages::containers::interactive_column)),
    ("navigation", pages::navigation::draw, None, Some(pages::navigation::interactive_column)),
    ("display", pages::display::draw, Some(pages::display::overlay), Some(pages::display::interactive_column)),
    ("views", pages::views::draw, None, Some(pages::views::interactive_column)),
    ("color", pages::color::draw, None, Some(pages::color::interactive_column)),
    ("datetime", pages::datetime::draw, None, Some(pages::datetime::interactive_column)),
    ("dialogs", pages::dialogs::draw, None, Some(pages::dialogs::interactive_column)),
    ("editors", pages::editors::draw, None, Some(pages::editors::interactive_column)),
    ("feedback", pages::feedback::draw, None, Some(pages::feedback::interactive_column)),
    ("tables", pages::tables::draw, None, Some(pages::tables::interactive_column)),
    ("composition", pages::composition::draw, None, Some(pages::composition::interactive_column)),
    ("richtext", pages::richtext::draw, None, Some(pages::richtext::interactive_column)),
    ("ribbon", pages::ribbon::draw, None, Some(pages::ribbon::interactive_column)),
    ("docking", pages::docking::draw, None, Some(pages::docking::interactive_column)),
    ("titlebars", pages::titlebars::draw, None, None),
];

/// The window title (also painted in the Kubuno band of offscreen renders).
const TITLE: &str = "Kubuno UI - galerie";

/// Builds the `Tabs` control the gallery uses as its nav strip, populated with
/// every page. The selected index is set from the caller so the model stays a
/// simple `Cell<usize>` in `main`.
fn build_tabs(selected: usize) -> Tabs {
    let mut tabs = Tabs::new().small();
    for (name, _, _, _) in PAGES {
        tabs = tabs.with(name);
    }
    tabs.selected_index = selected as i32;
    tabs
}

/// The gallery's state across frames: the selected page and the previous button
/// state (the host re-invokes the frame on every move and click, so a click is
/// the edge where the button goes down), the navigation strip's controller and
/// the splitter between the page and the interactive column.
struct Gallery {
    selected: Cell<usize>,
    /// The navigation strip's live state (indicator slide, scroll), kept by the
    /// component's own controller across frames.
    tabs_ctl: std::cell::RefCell<TabsController>,
    prev_down: Cell<bool>,
    /// Pane 1's width (the exposition); the panel's width is derived from it,
    /// published to `interact::PANEL_W` before the page draws, and re-clamped
    /// every frame so a window resize cannot leave the panel out of range.
    /// 0 = "seed on first frame".
    dist: Cell<f32>,
    dragging: Cell<bool>,
    drag_off: Cell<f32>,
    /// For captures at another scale: `KUBUNO_UI_ZOOM=0.5714` renders at 100 % on a 175 % monitor
    /// (`host::set_zoom`, the window's frame and corners included).
    zoom: Option<f32>,
}

impl Gallery {
    fn new(start: usize) -> Self {
        Self {
            selected: Cell::new(start),
            tabs_ctl: std::cell::RefCell::new(TabsController::new()),
            prev_down: Cell::new(false),
            dist: Cell::new(0.0),
            dragging: Cell::new(false),
            drag_off: Cell::new(0.0),
            zoom: std::env::var("KUBUNO_UI_ZOOM").ok().and_then(|z| z.parse::<f32>().ok()).filter(|z| *z > 0.0),
        }
    }

    /// One frame of the gallery window.
    fn frame(&self, c: &dyn ControlCanvas, f: &Frame) {
        if let Some(z) = self.zoom {
            host::set_zoom(z);
        }
        let (w, _h) = f.size;
        let (mx, my) = f.mouse;

        // A click is the rising edge of the left button; a click on a tab is
        // handled below, once the strip is known.
        let clicked = f.mouse_down && !self.prev_down.get();
        self.prev_down.set(f.mouse_down);

        // ── Keyboard: gallery shortcuts first, then the page's focus ring ──
        // Taken from the host queue before the page runs, so a page never
        // sees them. Plain Tab / Shift+Tab are left for the focus ring.
        // The docking page keeps Ctrl+Tab for its dock (cycling the panels,
        // as in Visual Studio): there, Ctrl+PageDown / Ctrl+PageUp switch pages.
        let dock_page = PAGES[self.selected.get()].0 == "docking";
        let ctrl_tab = |mods| if dock_page { 0 } else { host::take_key(vk::TAB, mods) as isize };
        let steps = ctrl_tab(Modifiers::CTRL) + host::take_key(vk::PAGE_DOWN, Modifiers::CTRL) as isize
            - ctrl_tab(Modifiers::CTRL_SHIFT)
            - host::take_key(vk::PAGE_UP, Modifiers::CTRL) as isize;
        if steps != 0 {
            self.selected.set(page_step(self.selected.get(), steps));
            focus_reset();
        }
        focus_begin(f);
        let mut tabs = build_tabs(self.selected.get());

        // ── The splitter between the tab control and the interactive column ──
        // The body sits below the Kubuno caption band (the host reserved
        // `chrome_top` for it) and takes the rest of the window.
        let body = Rect::new(0.0, f.chrome_top, w, f.size.1);
        // Seed on the first frame the closure sees a real width.
        if self.dist.get() <= 0.0 && w > MIN_PANEL_W {
            self.dist.set((w - DEFAULT_PANEL_W).max(MIN_PANEL_W));
        }
        let mut splitter = Splitter::vertical()
            .with_minimums(MIN_PANEL_W, MIN_PANEL_W)
            .with_distance(self.dist.get().min(w - MIN_PANEL_W).max(MIN_PANEL_W));
        // Drag: the grip owns the pointer while the button is held. Recorded on
        // the rising edge so a click on the grip does not jump the split to the
        // pointer's exact x - the offset preserves where the pointer met it.
        if clicked && splitter.hit_test_grip(body, mx, my) {
            self.dragging.set(true);
            self.drag_off.set(mx - splitter.splitter_rect(body).left);
        }
        if !f.mouse_down {
            self.dragging.set(false);
        }
        if self.dragging.get() {
            let wanted = mx - self.drag_off.get();
            splitter.drag_to(body, wanted, my);
            self.dist.set(splitter.panel1_rect(body).right - body.left);
        }
        // Publish the panel's width so every page's `interact::PANEL_W()` reads
        // the current split - the same call that resizes on drag, kept live.
        let panel_w = (body.right - splitter.panel1_rect(body).right).clamp(MIN_PANEL_W, MAX_PANEL_W);
        set_panel_w(panel_w);

        // ── Pane 1 = the Tabs control (strip + page's exposition) ─────────
        // ── Pane 2 = the interactive column ───────────────────────────────
        // Under a clip each: a child that measured itself too wide is cut at
        // the pane's edge, never bleeds into the neighbour.
        let pane1 = splitter.panel1_rect(body);
        let pane2 = splitter.panel2_rect(body);
        let tab_page = tabs.page_rect(c, pane1);
        // The strip is pane 1 above the page area: the tab control's own
        // geometry, handed to the component as its bounds so the wheel and the
        // focus only answer over the strip, never over the page below it.
        let strip = Rect::new(pane1.left, pane1.top, pane1.right, tab_page.top);
        c.push_clip(&pane1);
        // The tab strip is transparent, as on the web: it shows the surface of
        // its parent. Here the parent is this pane, so the pane paints the page
        // ground itself - in the theme's colour, dark included.
        c.fill_rounded(&pane1, 0.0, &c.theme().window_background);
        // The gallery's navigation IS the Tabs component, driven by its own
        // controller - the sliding indicator, scroll arrows, wheel and arrow
        // keys are the component's, not a copy of them kept here, so every
        // change made to the component shows up in the gallery's own chrome.
        let tab_focus = with_focus(|ring| ring.register("gallery-tabs", strip));
        let run = self.tabs_ctl.borrow_mut().frame(c, &mut tabs, strip, f, Some(tab_focus));
        if run.changed {
            // A page switch clears the old page's focus - unless the switch
            // came from the arrow keys on the strip, which keeps the focus.
            if !tab_focus.focused {
                focus_reset();
            }
            self.selected.set(usize::try_from(tabs.selected_index).unwrap_or(0));
        }
        if run.hot.is_some() {
            host::set_cursor(Cursor::Hand);
        }
        let (_, draw, overlay, interactive) = PAGES[self.selected.get()];
        // The page paints into the tab control's page area, through the
        // component's own scrolled panel: anything the page lays out past the
        // area's edges brings up a vertical or horizontal bar. Its layout
        // still speaks in `Frame::size`; the frame it receives is translated.
        // The pages size themselves from `size.0 - PANEL_W` and `size.1`; the
        // size is trimmed so those land on the panel's own (inset) edges, and a
        // page that fits shows no bar.
        let trim = (pane1.right - tab_page.right, f.size.1 - tab_page.bottom);
        self.tabs_ctl.borrow_mut().page(c, &tabs, tab_page, f, |c, pf| {
            let pf = host::Frame { size: (pf.size.0 - trim.0, pf.size.1 - trim.1), ..*pf };
            draw(c, &pf)
        });
        c.pop_clip();
        if let Some(interactive) = interactive {
            // Publish the pane rectangle to `interact::panel_rect`: the pages
            // still call it, and it now returns the splitter's pane 2 rather
            // than a rectangle recomputed from `f.size` and `PANEL_W`.
            set_panel_rect(pane2);
            c.push_clip(&pane2);
            interactive(c, f);
            c.pop_clip();
        }

        // Paint the splitter itself. Kubuno's Splitter widget owns the
        // divider's look - a hairline at rest, growing to the bar's full width
        // in `border_strong` on hover, and turning to the accent while
        // dragged. Painted after the page so the line lands over any card
        // edge that runs up to it.
        {
            let over = splitter.hit_test_grip(body, mx, my) || self.dragging.get();
            if over {
                host::set_cursor(Cursor::ResizeEW);
            }
            let state = WidgetState::REST.hot(over).pressed(self.dragging.get());
            <Splitter as kubuno_desktop_ui::Widget>::paint(&splitter, c, body, state);
        }
        if let Some(overlay) = overlay {
            overlay(c, f);
        }
        focus_end();
    }
}

fn arg_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

fn list(args: &[String], name: &str, default: &str) -> Vec<String> {
    arg_value(args, name).unwrap_or(default).split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let result = if let Some(dir) = arg_value(&args, "--render-to-png") {
        render_all(Path::new(dir), &args)
    } else if let Some(dir) = arg_value(&args, "--compare") {
        compare_all(Path::new(dir), &args)
    } else {
        run_window(&args)
    };
    if let Err(e) = result {
        eprintln!("kubuno-desktop-gallery: {e}");
        std::process::exit(1);
    }
}

/// The interactive gallery window.
#[cfg(windows)]
fn run_window(args: &[String]) -> Result<(), String> {
    let start = arg_value(args, "--page").and_then(|name| PAGES.iter().position(|(n, _, _, _)| *n == name)).unwrap_or(0);
    // Same theme rule the dialogs use: follow the OS. `Theme::detect()` reads
    // `AppsUseLightTheme` from the registry, so the gallery matches whatever the
    // Windows session runs under. `KUBUNO_UI_DARK` / `KUBUNO_UI_LIGHT` force a
    // side, when needed to compare the two palettes.
    let theme = if std::env::var_os("KUBUNO_UI_DARK").is_some() {
        Theme::dark()
    } else if std::env::var_os("KUBUNO_UI_LIGHT").is_some() {
        Theme::light()
    } else {
        Theme::detect()
    };
    let gallery = Gallery::new(start);
    host::run_with_chrome(TITLE, 1280, 960, theme, host::Chrome::Kubuno, move |c, f| gallery.frame(c, f)).map_err(|e| e.to_string())
}

/// Without a window system backend yet (PORTABLE-DESKTOP.md, milestone M4), the gallery only renders
/// offscreen.
#[cfg(not(windows))]
fn run_window(_args: &[String]) -> Result<(), String> {
    Err("no window on this OS yet: use --render-to-png DIR (offscreen renders)".to_string())
}

/// `--render-to-png`: every page asked for, in every theme, scale and backend asked for.
fn render_all(dir: &Path, args: &[String]) -> Result<(), String> {
    let pages: Vec<usize> = match arg_value(args, "--pages") {
        None | Some("all") => (0..PAGES.len()).collect(),
        Some(list) => list.split(',').filter_map(|n| PAGES.iter().position(|(p, _, _, _)| *p == n.trim())).collect(),
    };
    let themes = list(args, "--themes", "light,dark");
    let backends: Vec<offscreen::Backend> = list(args, "--backends", if cfg!(windows) { "raster,d2d" } else { "raster" })
        .iter()
        .filter_map(|b| offscreen::Backend::parse(b))
        .collect();
    let scales: Vec<f32> = list(args, "--scales", "1").iter().filter_map(|s| s.parse().ok()).collect();
    let size = arg_value(args, "--size")
        .and_then(|s| s.split_once(['x', 'X']))
        .and_then(|(a, b)| Some((a.trim().parse().ok()?, b.trim().parse().ok()?)))
        .unwrap_or((1280.0, 900.0));
    let frames: usize = arg_value(args, "--frames").and_then(|s| s.parse().ok()).unwrap_or(4);
    // `--time N`: N more frames on top, timed (the first `frames` warm the caches).
    let timed: usize = arg_value(args, "--time").and_then(|s| s.parse().ok()).unwrap_or(0);
    // `--damage`: the raster frames after the first redraw only the tiles that changed, as a window does.
    let damage = args.iter().any(|a| a == "--damage");
    // The parity comparison sets the interface in the bundled UI font on both backends (decision D1).
    #[cfg(windows)]
    kubuno_drive_desktop_app_controls::renderer::set_bundled_ui_fonts(!args.iter().any(|a| a == "--system-ui-font"));

    let mut report = String::new();
    let _ = writeln!(report, "gallery offscreen renders - {}-{} - {} x {} DIP, {} frames", std::env::consts::OS, std::env::consts::ARCH, size.0, size.1, frames);
    for &page in &pages {
        for theme_name in &themes {
            for &scale in &scales {
                for &backend in &backends {
                    let name = PAGES[page].0;
                    let path = dir.join(backend.name()).join(format!("{name}-{theme_name}-{scale:.1}.png"));
                    let theme = if theme_name == "dark" { Theme::dark() } else { Theme::light() };
                    let mut opts = offscreen::Options::new(size, scale, theme, backend);
                    opts.frames = frames + timed;
                    opts.chrome = host::Chrome::Kubuno;
                    opts.title = TITLE.to_string();
                    opts.damage = damage;
                    // A fresh UI thread per render: the pages keep their state in thread-locals.
                    let rendered = std::thread::spawn(move || -> Result<(offscreen::Rendered, u64), String> {
                        #[cfg(windows)]
                        // SAFETY: COM for this thread (WIC decodes images and icons).
                        unsafe {
                            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
                        }
                        let gallery = Gallery::new(page);
                        let rendered = offscreen::render(&opts, &mut |c, f| gallery.frame(c, f))?;
                        Ok((rendered, kubuno_desktop_raster::clip_masks_built()))
                    })
                    .join()
                    .map_err(|_| format!("{name}: the render thread panicked"))??;
                    let (rendered, masks) = rendered;
                    rendered.write_png(&path)?;
                    let times = &rendered.frame_ms[frames.min(rendered.frame_ms.len().saturating_sub(1))..];
                    let mut sorted = times.to_vec();
                    sorted.sort_by(|a, b| a.total_cmp(b));
                    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
                    let _ = writeln!(
                        report,
                        "{:<8} {name:<12} {theme_name:<5} {scale:.1}: {} x {} px, frame {median:.2} ms (median of {}), first {:.2} ms, png-fnv64 {:016x}",
                        backend.name(),
                        rendered.width,
                        rendered.height,
                        sorted.len(),
                        rendered.frame_ms.first().copied().unwrap_or(0.0),
                        kubuno_desktop_raster::compare::fnv64(&std::fs::read(&path).map_err(|e| e.to_string())?)
                    );
                    if !rendered.raster.is_empty() {
                        let timed_stats = &rendered.raster[frames.min(rendered.raster.len().saturating_sub(1))..];
                        let med = |mut v: Vec<f64>| {
                            v.sort_by(|a, b| a.total_cmp(b));
                            v.get(v.len() / 2).copied().unwrap_or(0.0)
                        };
                        let record = med(timed_stats.iter().map(|s| s.record_ms).collect());
                        let raster = med(timed_stats.iter().map(|s| s.raster_ms).collect());
                        let last = rendered.raster.last().copied().unwrap_or_default();
                        let _ = writeln!(
                            report,
                            "    record {record:.2} ms, raster {raster:.2} ms (medians), last frame {}/{} tiles redrawn on {} thread(s), {} ops",
                            last.dirty_tiles, last.tiles, last.threads, last.ops
                        );
                    }
                    let n = rendered.frame_ms.len().max(1) as f64;
                    if !rendered.profile.is_empty() {
                        let _ = writeln!(report, "    clip masks rasterised: {:.1} per frame", masks as f64 / n);
                    }
                    for (kind, calls, ms) in &rendered.profile {
                        let _ = writeln!(report, "    profile {kind}: {:.0} calls, {:.2} ms per frame", *calls as f64 / n, ms / n);
                    }
                }
            }
        }
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let report_path = dir.join(format!("times-{}-{}.txt", std::env::consts::OS, std::env::consts::ARCH));
    std::fs::write(&report_path, &report).map_err(|e| e.to_string())?;
    print!("{report}");
    Ok(())
}

/// `--compare`: every PNG of the reference backend's folder against the same file of the other.
fn compare_all(dir: &Path, args: &[String]) -> Result<(), String> {
    use kubuno_desktop_raster::compare;
    let reference = arg_value(args, "--reference").unwrap_or("d2d");
    let other = arg_value(args, "--other").unwrap_or("raster");
    let threshold: f64 = arg_value(args, "--threshold").and_then(|s| s.parse().ok()).unwrap_or(0.99);
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir.join(reference))
        .map_err(|e| format!("{}: {e}", dir.join(reference).display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "png"))
        .collect();
    files.sort();
    let mut report = String::new();
    let _ = writeln!(report, "{other} vs {reference} (SSIM threshold {threshold})");
    let _ = writeln!(report, "{:<28} {:>7} {:>9} {:>9}  {:>13} {:>13}  shapes off by > 1 px (largest first)", "render", "SSIM", ">8 px %", "max diff", "edges <=1 px", "edges <=2 px");
    let diff_dir = dir.join("diff");
    std::fs::create_dir_all(&diff_dir).map_err(|e| e.to_string())?;
    let mut below = Vec::new();
    for a in files {
        let Some(file) = a.file_name() else { continue };
        let b = dir.join(other).join(file);
        if !b.exists() {
            continue;
        }
        let (ia, ib) = (compare::load_png(&a)?, compare::load_png(&b)?);
        let d = compare::diff(&ia, &ib)?;
        let ssim = compare::ssim(&ia, &ib, None);
        let geometry = compare::compare_geometry(&ia, &ib);
        let heat = compare::heat_map(&ia, &ib);
        let heat_path = diff_dir.join(file);
        std::fs::write(&heat_path, kubuno_desktop_raster::encode_png(ia.width, ia.height, &heat)?).map_err(|e| e.to_string())?;
        let pct = 100.0 * d.over_8 as f64 / d.pixels.max(1) as f64;
        let name = file.to_string_lossy();
        let worst: Vec<String> = geometry
            .outliers
            .iter()
            // A shape merged with its neighbours in one render only is not a displacement.
            .filter(|(_, o, delta)| o.is_some() && *delta <= 64)
            .take(3)
            .map(|(r, o, delta)| match o {
                Some(o) => format!("({},{})-({},{}) vs ({},{})-({},{}) {delta}px", r.left, r.top, r.right, r.bottom, o.left, o.top, o.right, o.bottom),
                None => format!("({},{})-({},{}) missing", r.left, r.top, r.right, r.bottom),
            })
            .collect();
        let edges = compare::edge_agreement(&ia, &ib);
        let _ = writeln!(
            report,
            "{name:<28} {ssim:>7.4} {pct:>9.3} {:>9}  {:>6.2}/{:<6.2} {:>6.2}/{:<6.2}  {}",
            d.max_channel,
            edges.ref_within_1,
            edges.other_within_1,
            edges.ref_within_2,
            edges.other_within_2,
            worst.join("; ")
        );
        if ssim < threshold {
            below.push(format!("{name} (SSIM {ssim:.4}, diff image {})", heat_path.display()));
        }
    }
    if below.is_empty() {
        let _ = writeln!(report, "every render at or above the threshold");
    } else {
        let _ = writeln!(report, "below the threshold:");
        for b in &below {
            let _ = writeln!(report, "  {b}");
        }
    }
    std::fs::write(dir.join("compare.txt"), &report).map_err(|e| e.to_string())?;
    print!("{report}");
    Ok(())
}
