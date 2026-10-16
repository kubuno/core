//! canvas-parity: spike S1's proof (docs/PORTABLE-DESKTOP.md 5.2).
//!
//! ```text
//! canvas-parity render  [--out DIR] [--scales 1,1.5,2] [--frames N] [--no-d2d]
//!     The widget sheet (every Files control, every state, light and dark) rendered to PNG by the
//!     portable canvas at each scale; on Windows also by the Direct2D canvas (today's Segoe UI
//!     Variable, and the bundled Selawik), plus the comparison and timing report.
//! canvas-parity compare A.png B.png [--heat OUT.png]
//!     Byte and pixel comparison of two renders (used across OS).
//! canvas-parity montage --out OUT.png [--cols N] [--crop x,y,w,h] [--zoom K] LABEL=FILE...
//!     A labelled side-by-side montage for the owner's review (labels drawn by the portable canvas).
//! ```

// The Direct2D comparison (Windows only) uses the whole module.
#[cfg_attr(not(windows), allow(dead_code))]
#[path = "../common/metrics.rs"]
mod metrics;
#[path = "../common/sheet.rs"]
mod sheet;

#[cfg(windows)]
mod d2d;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use kubuno_desktop_raster::tiny_skia::Pixmap;
use kubuno_desktop_raster::{encode_png, RasterCanvas, RasterContext};
use kubuno_drive_desktop_app_controls::{Canvas, Rect, TextFormats, Theme};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("render") | None => render(args.get(1..).unwrap_or(&[])),
        Some("compare") => compare(&args[1..]),
        Some("montage") => montage(&args[1..]),
        Some(other) => Err(format!("unknown command {other}")),
    };
    if let Err(e) = result {
        eprintln!("canvas-parity: {e}");
        std::process::exit(1);
    }
}

fn os_tag() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn arg_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

fn scale_tag(scale: f32) -> String {
    format!("{scale:.1}")
}

/// One portable render: premultiplied pixels, regions, and per-frame times.
struct Frame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    regions: Vec<sheet::Region>,
    frame_ms: Vec<f64>,
}

fn render_portable(ctx: &RasterContext, theme: &Theme, formats: &TextFormats, scale: f32, frames: usize) -> Result<Frame, String> {
    let (w, h) = ((sheet::WIDTH * scale).round() as u32, (sheet::HEIGHT * scale).round() as u32);
    let mut pixmap = Pixmap::new(w, h).ok_or("pixmap")?;
    let mut regions = Vec::new();
    let mut frame_ms = Vec::new();
    for _ in 0..frames.max(1) {
        let start = Instant::now();
        let canvas = RasterCanvas::new(ctx, &mut pixmap, scale, theme, formats);
        canvas.clear(theme.window_background);
        regions = sheet::paint(&canvas, None);
        drop(canvas);
        frame_ms.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    Ok(Frame { width: w, height: h, pixels: pixmap.data().to_vec(), regions, frame_ms })
}

fn stats(ms: &[f64]) -> String {
    if ms.is_empty() {
        return "-".into();
    }
    let first = ms[0];
    let mut warm: Vec<f64> = ms.iter().skip(1).copied().collect();
    if warm.is_empty() {
        return format!("first {first:.2} ms");
    }
    warm.sort_by(|a, b| a.total_cmp(b));
    let median = warm[warm.len() / 2];
    let mean = warm.iter().sum::<f64>() / warm.len() as f64;
    format!(
        "first (cold) {first:.2} ms, warm: median {median:.2} ms, mean {mean:.2} ms, min {:.2} ms, max {:.2} ms (n={})",
        warm[0],
        warm[warm.len() - 1],
        warm.len()
    )
}

fn write_png(path: &Path, w: u32, h: u32, premul: &[u8]) -> Result<Vec<u8>, String> {
    let png = encode_png(w, h, premul)?;
    std::fs::write(path, &png).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(png)
}

fn render(args: &[String]) -> Result<(), String> {
    let out = PathBuf::from(arg_value(args, "--out").unwrap_or("canvas-parity-out"));
    std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let scales: Vec<f32> = arg_value(args, "--scales")
        .unwrap_or("1,1.5,2")
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    let frames: usize = arg_value(args, "--frames").and_then(|s| s.parse().ok()).unwrap_or(20);
    let with_d2d = cfg!(windows) && !args.iter().any(|a| a == "--no-d2d");

    let mut report = String::new();
    let _ = writeln!(report, "canvas-parity report - {} - {}", os_tag(), env!("CARGO_PKG_VERSION"));
    let _ = writeln!(report, "sheet {} x {} DIP; portable = tiny-skia + parley/harfrust/skrifa, font Selawik (bundled)", sheet::WIDTH, sheet::HEIGHT);
    let formats = TextFormats::new(None);
    let ctx = RasterContext::new();
    let mut regions_dump = String::new();

    for (theme_name, theme) in [("light", Theme::light()), ("dark", Theme::dark())] {
        for &scale in &scales {
            let tag = format!("{theme_name}-{}", scale_tag(scale));
            // The 2.0 light sheet is the benchmark (2560 x 1600 device pixels).
            let n = if theme_name == "light" && (scale - 2.0).abs() < 0.01 { frames } else { 1 };
            let frame = render_portable(&ctx, &theme, &formats, scale, n)?;
            let png = write_png(&out.join(format!("portable-{tag}.png")), frame.width, frame.height, &frame.pixels)?;
            let _ = writeln!(
                report,
                "portable {tag}: {}x{} png-fnv64 {:016x} pixels-fnv64 {:016x}",
                frame.width,
                frame.height,
                metrics::fnv64(&png),
                metrics::fnv64(&frame.pixels)
            );
            if n > 1 {
                let _ = writeln!(report, "  frame time portable {tag} ({}x{}): {}", frame.width, frame.height, stats(&frame.frame_ms));
                for (kind, calls, ms) in ctx.take_profile() {
                    let _ = writeln!(report, "    profile {kind}: {calls} calls, {:.2} ms per frame", ms / n as f64);
                }
            }
            let _ = ctx.take_profile();
            if regions_dump.is_empty() {
                for r in &frame.regions {
                    let _ = writeln!(regions_dump, "{} {} {} {} {}", r.name, r.rect.left, r.rect.top, r.rect.right, r.rect.bottom);
                }
            }
            #[cfg(windows)]
            if with_d2d {
                compare_with_d2d(&out, &mut report, &theme, &tag, scale, &frame, n)?;
            }
            let _ = with_d2d;
        }
    }
    let (hits, misses) = ctx.glyph_cache_stats();
    let _ = writeln!(report, "glyph cache: {hits} hits, {misses} misses (masks rasterised)");
    std::fs::write(out.join("regions.txt"), regions_dump).map_err(|e| e.to_string())?;
    let report_path = out.join(format!("report-{}.txt", os_tag()));
    std::fs::write(&report_path, &report).map_err(|e| e.to_string())?;
    print!("{report}");
    println!("written to {}", out.display());
    Ok(())
}

#[cfg(windows)]
fn compare_with_d2d(out: &Path, report: &mut String, theme: &Theme, tag: &str, scale: f32, portable: &Frame, frames: usize) -> Result<(), String> {
    use kubuno_drive_desktop_app_controls::renderer::Device;
    let portable_img = metrics::unpremultiply(portable.width, portable.height, &portable.pixels);
    for (label, font) in [("segoe", None), ("selawik", Some(kubuno_desktop_fonts::UI_FAMILY))] {
        let n = if font.is_none() { frames } else { 1 };
        let d = d2d::render(theme, scale, font, Device::Warp, n)?;
        write_png(&out.join(format!("d2d-{label}-{tag}.png")), d.width, d.height, &d.pixels)?;
        if n > 1 {
            let _ = writeln!(report, "  frame time Direct2D/WARP {label} {tag}: {}", stats(&d.frame_ms));
        }
        let d2d_img = metrics::unpremultiply(d.width, d.height, &d.pixels);
        let diff = metrics::diff(&portable_img, &d2d_img)?;
        let ssim = metrics::ssim(&portable_img, &d2d_img, None);
        let _ = writeln!(report, "  vs Direct2D ({label}) {tag}: SSIM {ssim:.4}; {diff}");
        if label == "selawik" {
            let heat = metrics::heat_map(&portable_img, &d2d_img);
            let heat_png = encode_png(d.width, d.height, &heat)?;
            std::fs::write(out.join(format!("diff-portable-vs-d2d-selawik-{tag}.png")), heat_png).map_err(|e| e.to_string())?;
            // Per-widget ink boxes (threshold 24 over the panel colour).
            let bg = straight(theme.layer_background);
            let (mut same, mut within1, mut total) = (0, 0, 0);
            let mut worst = String::new();
            let mut worst_delta = 0u32;
            for r in &d.regions {
                let pr = to_px(&r.rect.inflate(2.0, 2.0), scale, d.width, d.height);
                let a = metrics::ink_box(&portable_img, pr, bg, 24);
                let b = metrics::ink_box(&d2d_img, pr, bg, 24);
                total += 1;
                match (a, b) {
                    (Some(a), Some(b)) => {
                        let delta = [a.0.abs_diff(b.0), a.1.abs_diff(b.1), a.2.abs_diff(b.2), a.3.abs_diff(b.3)].into_iter().max().unwrap_or(0);
                        if delta == 0 {
                            same += 1;
                        }
                        if delta <= 1 {
                            within1 += 1;
                        } else if delta > worst_delta || worst.lines().count() < 6 {
                            worst_delta = worst_delta.max(delta);
                            let _ = writeln!(worst, "      {}: portable {:?} d2d {:?} (max edge delta {delta} px)", r.name, a, b);
                        }
                    }
                    (None, None) => {
                        same += 1;
                        within1 += 1;
                    }
                    _ => {
                        let _ = writeln!(worst, "      {}: ink on one side only", r.name);
                    }
                }
            }
            let _ = writeln!(report, "  widget ink boxes vs Direct2D (selawik) {tag}: {same}/{total} identical, {within1}/{total} within 1 px");
            if !worst.is_empty() {
                report.push_str(&worst);
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn straight(c: kubuno_drive_desktop_app_controls::Color) -> [u8; 4] {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [q(c.r), q(c.g), q(c.b), q(c.a)]
}

#[cfg(windows)]
fn to_px(r: &Rect, scale: f32, w: u32, h: u32) -> (u32, u32, u32, u32) {
    let c = |v: f32, max: u32| ((v * scale).floor().max(0.0) as u32).min(max);
    (c(r.left, w), c(r.top, h), (((r.right * scale).ceil()) as u32).min(w), (((r.bottom * scale).ceil()) as u32).min(h))
}

fn compare(args: &[String]) -> Result<(), String> {
    let (a, b) = match args {
        [a, b, ..] => (Path::new(a), Path::new(b)),
        _ => return Err("compare A.png B.png [--heat OUT.png]".into()),
    };
    let ba = std::fs::read(a).map_err(|e| e.to_string())?;
    let bb = std::fs::read(b).map_err(|e| e.to_string())?;
    let ia = metrics::load_png(a)?;
    let ib = metrics::load_png(b)?;
    let d = metrics::diff(&ia, &ib)?;
    println!(
        "{} vs {}: bytes {}; pixels {}; SSIM {:.5}; {}",
        a.display(),
        b.display(),
        if ba == bb { "IDENTICAL" } else { "differ" },
        if d.differing == 0 { "IDENTICAL" } else { "differ" },
        metrics::ssim(&ia, &ib, None),
        d
    );
    if let Some(heat) = arg_value(args, "--heat") {
        let pixels = metrics::heat_map(&ia, &ib);
        std::fs::write(heat, encode_png(ia.width, ia.height, &pixels)?).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Builds a labelled grid of images (each optionally cropped and zoomed with nearest-neighbour).
fn montage(args: &[String]) -> Result<(), String> {
    let out = arg_value(args, "--out").ok_or("--out")?;
    let cols: usize = arg_value(args, "--cols").and_then(|s| s.parse().ok()).unwrap_or(2);
    let zoom: u32 = arg_value(args, "--zoom").and_then(|s| s.parse().ok()).unwrap_or(1).max(1);
    let crop: Option<(u32, u32, u32, u32)> = arg_value(args, "--crop").and_then(|s| {
        let v: Vec<u32> = s.split(',').filter_map(|p| p.trim().parse().ok()).collect();
        (v.len() == 4).then(|| (v[0], v[1], v[2], v[3]))
    });
    let title = arg_value(args, "--title").unwrap_or("Kubuno desktop - canvas parity (spike S1)");
    let mut items = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if a.starts_with("--") {
            skip = true;
            continue;
        }
        let (label, file) = a.rsplit_once('=').ok_or(format!("{a}: expected LABEL=FILE"))?;
        let img = metrics::load_png(Path::new(file))?;
        let (cx, cy, cw, ch) = crop.unwrap_or((0, 0, img.width, img.height));
        let (cw, ch) = (cw.min(img.width.saturating_sub(cx)), ch.min(img.height.saturating_sub(cy)));
        items.push((label.to_string(), img, (cx, cy, cw, ch)));
    }
    if items.is_empty() {
        return Err("no LABEL=FILE given".into());
    }
    let cell_w = items.iter().map(|(_, _, c)| c.2 * zoom).max().unwrap_or(1);
    let cell_h = items.iter().map(|(_, _, c)| c.3 * zoom).max().unwrap_or(1);
    let (label_h, gap, title_h) = (28u32, 16u32, 44u32);
    let rows = items.len().div_ceil(cols) as u32;
    let width = gap + cols as u32 * (cell_w + gap);
    let height = title_h + rows * (label_h + cell_h + gap) + gap;
    let mut pixmap = Pixmap::new(width, height).ok_or("pixmap")?;
    let theme = Theme::light();
    let formats = TextFormats::new(None);
    let ctx = RasterContext::new();
    {
        let canvas = RasterCanvas::new(&ctx, &mut pixmap, 1.0, &theme, &formats);
        canvas.clear(kubuno_drive_desktop_app_controls::Color::rgba8(236, 239, 243, 1.0));
        canvas.text(title, &Rect::new(gap as f32, 8.0, width as f32, title_h as f32 - 8.0), &formats.title, &theme.text_primary, false);
        for (i, (label, _, _)) in items.iter().enumerate() {
            let (col, row) = ((i % cols) as u32, (i / cols) as u32);
            let x = gap + col * (cell_w + gap);
            let y = title_h + row * (label_h + cell_h + gap);
            canvas.text(label, &Rect::new(x as f32, y as f32, (x + cell_w) as f32, (y + label_h) as f32), &formats.heading, &theme.text_primary, false);
        }
    }
    // Copy the cells (straight RGBA from the PNGs, opaque renders) into the premultiplied pixmap.
    let pw = width as usize;
    let data = pixmap.data_mut();
    for (i, (_, img, (cx, cy, cw, ch))) in items.iter().enumerate() {
        let (col, row) = ((i % cols) as u32, (i / cols) as u32);
        let x0 = gap + col * (cell_w + gap);
        let y0 = title_h + row * (label_h + cell_h + gap) + label_h;
        for y in 0..ch * zoom {
            for x in 0..cw * zoom {
                let p = img.px(cx + x / zoom, cy + y / zoom);
                let a = p[3] as u32;
                let di = ((y0 + y) as usize * pw + (x0 + x) as usize) * 4;
                data[di] = (p[0] as u32 * a / 255) as u8;
                data[di + 1] = (p[1] as u32 * a / 255) as u8;
                data[di + 2] = (p[2] as u32 * a / 255) as u8;
                data[di + 3] = p[3];
            }
        }
    }
    let png = encode_png(width, height, pixmap.data())?;
    std::fs::write(out, png).map_err(|e| e.to_string())?;
    println!("montage {} x {} written to {out}", width, height);
    let _ = Canvas::scale(&RasterCanvas::new(&ctx, &mut Pixmap::new(1, 1).ok_or("pixmap")?, 1.0, &theme, &formats));
    Ok(())
}
