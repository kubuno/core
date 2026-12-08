//! A reproducible benchmark of the Kubuno mobile renderer (`kubuno-mobile-render`).
//!
//! It renders real `.kbview` screens offscreen, at a device resolution, with the same code path the Android / iOS
//! shells run, and reports for every screen and mode:
//!
//! * the frame time (median, p95, min, mean) over a fixed number of frames after a warm-up;
//! * the allocations per frame (count and bytes) and the heap peak (live bytes) while the screen renders, from a
//!   counting global allocator ([`CountingAlloc`], installed by the binary);
//! * the process memory once the screen is done: RSS / peak RSS / private bytes (Windows), RSS / peak RSS / PSS
//!   (Linux, Android), physical footprint / its peak (macOS, iOS);
//! * the rendered frame as a PNG file and a pixel hash (FNV-1a 64 over the visible RGBA bytes), so two runs - two
//!   commits, two operating systems - can be compared byte for byte ([`compare_dirs`]: identical, or the number of
//!   differing pixels, the largest channel difference and the mean SSIM).
//!
//! Modes ([`Mode`]): `nav` is a screen change (parse, lay out and paint the whole frame), `repaint` is a state change
//! that does not move anything (a map pan, a host control's new state: paint again), `type` types into a text field
//! (one key per frame) on the screens that name one.
//!
//! The renderer is driven through [`kubuno_mobile_render`]'s public API only. The stand-alone binary benches the
//! core's own screens (the shared sign-in); a module's screens are benched by a small driver crate that lists them
//! and calls [`main_with`] (see `README.md` and `make_driver.sh`), so the core never depends on a module.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use kubuno_mobile_render::{tiny_skia as sk, FontHandle};

mod engine;
mod mem;

pub use engine::Engine;

// ── Counting allocator ───────────────────────────────────────────────────────────────────────────────────────────

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// The system allocator, counting the allocations, the bytes allocated, the live bytes and their peak. The bench
/// binary (and any driver) installs it: `#[global_allocator] static A: CountingAlloc = CountingAlloc;`.
pub struct CountingAlloc;

// SAFETY: every call is forwarded unchanged to the system allocator; only counters are updated around it.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            note_alloc(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            note_alloc(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            note_alloc(new_size);
        }
        p
    }
}

fn note_alloc(size: usize) {
    ALLOCS.fetch_add(1, Ordering::Relaxed);
    ALLOC_BYTES.fetch_add(size as u64, Ordering::Relaxed);
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

/// (allocations, bytes allocated) so far.
fn alloc_counters() -> (u64, u64) {
    (ALLOCS.load(Ordering::Relaxed), ALLOC_BYTES.load(Ordering::Relaxed))
}

/// Restart the heap peak at the current live bytes.
fn reset_heap_peak() {
    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
}

fn heap_live() -> usize {
    LIVE.load(Ordering::Relaxed)
}

fn heap_peak() -> usize {
    PEAK.load(Ordering::Relaxed)
}

// ── Screens and options ──────────────────────────────────────────────────────────────────────────────────────────

/// One screen to bench: a `.kbview` source and the app setup that registers its host controls / images / data.
#[derive(Clone, Copy)]
pub struct Screen {
    /// The app the screen belongs to (`"maps"`), used in file names and reports.
    pub app: &'static str,
    /// The screen name (`"home"`).
    pub name: &'static str,
    /// The `.kbview` source.
    pub src: &'static str,
    /// Run before the screen is benched (the app's `setup`, which registers its host controls, images and data).
    pub setup: fn(),
    /// A text field (`x:Name`) the `type` mode types into; `None` skips that mode for this screen.
    pub type_field: Option<&'static str>,
}

impl Screen {
    pub const fn new(app: &'static str, name: &'static str, src: &'static str, setup: fn()) -> Self {
        Self { app, name, src, setup, type_field: None }
    }

    /// Also bench typing into the text field `field`.
    pub const fn typing(mut self, field: &'static str) -> Self {
        self.type_field = Some(field);
        self
    }

    fn id(&self) -> String {
        format!("{}-{}", self.app, self.name)
    }
}

/// What a frame stands for (see the crate doc).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// A screen change: parse, lay out and paint the whole frame.
    Nav,
    /// A state change that moves nothing (a host control's new state): paint again.
    Repaint,
    /// One key typed into a text field.
    Type,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Nav => "nav",
            Mode::Repaint => "repaint",
            Mode::Type => "type",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "nav" => Some(Mode::Nav),
            "repaint" => Some(Mode::Repaint),
            "type" => Some(Mode::Type),
            _ => None,
        }
    }
}

/// The command-line options (see [`USAGE`]).
#[derive(Clone, Debug)]
pub struct Options {
    pub font: PathBuf,
    pub bold: Option<PathBuf>,
    pub out: Option<PathBuf>,
    pub json: Option<PathBuf>,
    pub width: u32,
    pub height: u32,
    pub frames: usize,
    pub warmup: usize,
    pub modes: Vec<Mode>,
    pub filter: Option<String>,
    pub engine: String,
    pub label: String,
}

pub const USAGE: &str = "usage:
  kubuno-mobile-bench run --font <regular.ttf> [--bold <bold.ttf>] [--width 1080] [--height 2340]
                          [--frames 30] [--warmup 3] [--modes nav,repaint,type] [--only <substring>]
                          [--engine <name>] [--out <dir for PNGs>] [--json <file>] [--label <text>]
  kubuno-mobile-bench list
  kubuno-mobile-bench compare <dir A> <dir B>";

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        font: PathBuf::new(),
        bold: None,
        out: None,
        json: None,
        width: 1080,
        height: 2340,
        frames: 30,
        warmup: 3,
        modes: vec![Mode::Nav, Mode::Repaint, Mode::Type],
        filter: None,
        engine: engine::DEFAULT.to_string(),
        label: String::new(),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--font" => o.font = PathBuf::from(val()?),
            "--bold" => o.bold = Some(PathBuf::from(val()?)),
            "--out" => o.out = Some(PathBuf::from(val()?)),
            "--json" => o.json = Some(PathBuf::from(val()?)),
            "--width" => o.width = val()?.parse().map_err(|_| "bad --width")?,
            "--height" => o.height = val()?.parse().map_err(|_| "bad --height")?,
            "--frames" => o.frames = val()?.parse().map_err(|_| "bad --frames")?,
            "--warmup" => o.warmup = val()?.parse().map_err(|_| "bad --warmup")?,
            "--only" => o.filter = Some(val()?),
            "--engine" => o.engine = val()?,
            "--label" => o.label = val()?,
            "--modes" => {
                o.modes = val()?.split(',').map(|m| Mode::parse(m.trim()).ok_or(format!("bad mode {m}"))).collect::<Result<_, _>>()?
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    if o.font.as_os_str().is_empty() {
        return Err("--font is required".into());
    }
    if o.width == 0 || o.height == 0 || o.frames == 0 {
        return Err("width, height and frames must be > 0".into());
    }
    Ok(o)
}

/// The entry point of the bench binary and of the module drivers: parses `std::env::args`, runs the command over
/// `screens`, and returns the process exit code.
pub fn main_with(screens: Vec<Screen>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("run") => parse_options(&args[1..]).and_then(|o| run(&o, &screens)),
        Some("list") => {
            for s in &screens {
                println!("{}{}", s.id(), if s.type_field.is_some() { " (type)" } else { "" });
            }
            Ok(())
        }
        Some("compare") if args.len() == 3 => compare_dirs(Path::new(&args[1]), Path::new(&args[2])).map(|report| {
            print!("{report}");
        }),
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            2
        }
    }
}

// ── Running ──────────────────────────────────────────────────────────────────────────────────────────────────────

/// The measures of one screen in one mode.
#[derive(Clone, Debug)]
pub struct Sample {
    pub screen: String,
    pub mode: &'static str,
    pub frames: usize,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub min_ms: f64,
    pub mean_ms: f64,
    pub allocs_per_frame: f64,
    pub alloc_kib_per_frame: f64,
    pub heap_peak_kib: f64,
    pub heap_live_kib: f64,
    pub mem: mem::Snapshot,
    pub hash: Option<u64>,
}

fn load_font(o: &Options) -> Result<FontHandle, String> {
    let regular = std::fs::read(&o.font).map_err(|e| format!("cannot read {}: {e}", o.font.display()))?;
    let mut font = FontHandle::from_bytes(regular);
    if let Some(b) = &o.bold {
        font = font.with_bold(std::fs::read(b).map_err(|e| format!("cannot read {}: {e}", b.display()))?);
    }
    Ok(font)
}

/// Nearest-rank percentile of sorted values.
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

fn run(o: &Options, screens: &[Screen]) -> Result<(), String> {
    let font = load_font(o)?;
    let mut engine = engine::create(&o.engine).ok_or_else(|| format!("unknown engine {} (have: {})", o.engine, engine::NAMES))?;
    if let Some(out) = &o.out {
        std::fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    }
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    println!(
        "kubuno-mobile-bench {} | engine {} | {}x{} | {} frames (+{} warm-up) | {} {} | {} cpus | {}",
        env!("CARGO_PKG_VERSION"),
        engine.name(),
        o.width,
        o.height,
        o.frames,
        o.warmup,
        std::env::consts::OS,
        std::env::consts::ARCH,
        cpus,
        o.label
    );
    println!(
        "{:<26} {:<8} {:>9} {:>9} {:>9} {:>10} {:>11} {:>11} {:>10}  hash",
        "screen", "mode", "median", "p95", "min", "allocs/f", "KiB/frame", "heap peak", "rss"
    );
    let mut samples = Vec::new();
    let start_mem = mem::snapshot();
    for screen in screens.iter().filter(|s| o.filter.as_deref().is_none_or(|f| s.id().contains(f))) {
        (screen.setup)();
        for &mode in &o.modes {
            if mode == Mode::Type && screen.type_field.is_none() {
                continue;
            }
            let s = bench_one(engine.as_mut(), screen, mode, o, &font)?;
            println!(
                "{:<26} {:<8} {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>10.1} {:>11.1} {:>8.1}MiB {:>7.1}MiB  {}",
                s.screen,
                s.mode,
                s.median_ms,
                s.p95_ms,
                s.min_ms,
                s.allocs_per_frame,
                s.alloc_kib_per_frame,
                s.heap_peak_kib / 1024.0,
                s.mem.rss_kib as f64 / 1024.0,
                s.hash.map(|h| format!("{h:016x}")).unwrap_or_default()
            );
            samples.push(s);
        }
    }
    let end_mem = mem::snapshot();
    println!("process memory: start {} | end {}", start_mem.describe(), end_mem.describe());
    if let Some(path) = &o.json {
        std::fs::write(path, to_json(o, engine.name(), cpus, &samples, &start_mem, &end_mem))
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    Ok(())
}

fn bench_one(engine: &mut dyn Engine, screen: &Screen, mode: Mode, o: &Options, font: &FontHandle) -> Result<Sample, String> {
    // The first frame of the screen (a navigation): its pixels are the reference output.
    engine.frame(screen.src, Mode::Nav, o.width, o.height, font)?;
    let mut hash = None;
    if mode == Mode::Nav {
        let (data, w, h, stride) = engine.pixels().ok_or("no frame")?;
        hash = Some(pixel_hash(data, w, h, stride));
        if let Some(out) = &o.out {
            save_png(&out.join(format!("{}.png", screen.id())), data, w, h, stride)?;
        }
    }
    if let (Mode::Type, Some(field)) = (mode, screen.type_field) {
        kubuno_mobile_render::input_focus(field);
    }
    let mut key = 0usize;
    let mut step = |engine: &mut dyn Engine| -> Result<(), String> {
        if mode == Mode::Type {
            // Alternate typing a character and erasing it, so the field's text stays short and the frames comparable.
            let k = if key.is_multiple_of(2) {
                kubuno_mobile_render::InputKey::Text("a".into())
            } else {
                kubuno_mobile_render::InputKey::Backspace
            };
            key += 1;
            let _ = kubuno_mobile_render::input_key(k);
        }
        engine.frame(screen.src, mode, o.width, o.height, font)
    };
    for _ in 0..o.warmup {
        step(engine)?;
    }
    reset_heap_peak();
    let (a0, b0) = alloc_counters();
    let mut times = Vec::with_capacity(o.frames);
    for _ in 0..o.frames {
        let t = Instant::now();
        step(engine)?;
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let (a1, b1) = alloc_counters();
    let peak = heap_peak();
    if mode == Mode::Type {
        kubuno_mobile_render::input_blur();
        kubuno_mobile_render::input_clear();
    }
    let mut sorted = times.clone();
    sorted.sort_by(f64::total_cmp);
    let n = o.frames as f64;
    Ok(Sample {
        screen: screen.id(),
        mode: mode.name(),
        frames: o.frames,
        median_ms: percentile(&sorted, 50.0),
        p95_ms: percentile(&sorted, 95.0),
        min_ms: sorted[0],
        mean_ms: times.iter().sum::<f64>() / n,
        allocs_per_frame: (a1 - a0) as f64 / n,
        alloc_kib_per_frame: (b1 - b0) as f64 / n / 1024.0,
        heap_peak_kib: peak as f64 / 1024.0,
        heap_live_kib: heap_live() as f64 / 1024.0,
        mem: mem::snapshot(),
        hash,
    })
}

// ── Output ───────────────────────────────────────────────────────────────────────────────────────────────────────

/// FNV-1a 64 over the visible RGBA bytes of a frame (`stride` pixels per row, `w` visible).
pub fn pixel_hash(data: &[u8], w: u32, h: u32, stride: u32) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for row in data.chunks(stride as usize * 4).take(h as usize) {
        for &b in &row[..w as usize * 4] {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

fn save_png(path: &Path, data: &[u8], w: u32, h: u32, stride: u32) -> Result<(), String> {
    let mut pm = sk::Pixmap::new(w, h).ok_or("empty frame")?;
    for (dst, src) in pm.data_mut().chunks_mut(w as usize * 4).zip(data.chunks(stride as usize * 4)) {
        dst.copy_from_slice(&src[..w as usize * 4]);
    }
    pm.save_png(path).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn to_json(o: &Options, engine: &str, cpus: usize, samples: &[Sample], start: &mem::Snapshot, end: &mem::Snapshot) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "{{");
    let _ = writeln!(s, "  \"label\": {},", json_str(&o.label));
    let _ = writeln!(s, "  \"engine\": {},", json_str(engine));
    let _ = writeln!(s, "  \"os\": {}, \"arch\": {}, \"cpus\": {cpus},", json_str(std::env::consts::OS), json_str(std::env::consts::ARCH));
    let _ = writeln!(s, "  \"width\": {}, \"height\": {}, \"frames\": {}, \"warmup\": {},", o.width, o.height, o.frames, o.warmup);
    let _ = writeln!(s, "  \"memory_start\": {},", start.to_json());
    let _ = writeln!(s, "  \"memory_end\": {},", end.to_json());
    let _ = writeln!(s, "  \"samples\": [");
    for (i, x) in samples.iter().enumerate() {
        let _ = writeln!(
            s,
            "    {{\"screen\": {}, \"mode\": {}, \"frames\": {}, \"median_ms\": {:.4}, \"p95_ms\": {:.4}, \"min_ms\": {:.4}, \"mean_ms\": {:.4}, \"allocs_per_frame\": {:.2}, \"alloc_kib_per_frame\": {:.2}, \"heap_peak_kib\": {:.1}, \"heap_live_kib\": {:.1}, \"memory\": {}, \"hash\": {}}}{}",
            json_str(&x.screen),
            json_str(x.mode),
            x.frames,
            x.median_ms,
            x.p95_ms,
            x.min_ms,
            x.mean_ms,
            x.allocs_per_frame,
            x.alloc_kib_per_frame,
            x.heap_peak_kib,
            x.heap_live_kib,
            x.mem.to_json(),
            x.hash.map(|h| json_str(&format!("{h:016x}"))).unwrap_or_else(|| "null".into()),
            if i + 1 < samples.len() { "," } else { "" }
        );
    }
    let _ = writeln!(s, "  ]");
    let _ = writeln!(s, "}}");
    s
}

// ── Comparing two runs ───────────────────────────────────────────────────────────────────────────────────────────

/// How two renders of one screen compare.
#[derive(Clone, Debug, PartialEq)]
pub struct Diff {
    /// Pixels whose RGBA differ.
    pub pixels: u64,
    /// The largest difference of one channel.
    pub max_channel: u8,
    /// The mean SSIM of the luma (1.0 = identical).
    pub ssim: f64,
}

/// Compare two premultiplied RGBA images of the same size.
pub fn diff_images(a: &[u8], b: &[u8], w: u32, h: u32) -> Diff {
    let mut pixels = 0;
    let mut max_channel = 0u8;
    for (pa, pb) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
        if pa != pb {
            pixels += 1;
            for (x, y) in pa.iter().zip(pb) {
                max_channel = max_channel.max(x.abs_diff(*y));
            }
        }
    }
    let ssim = if pixels == 0 { 1.0 } else { ssim_luma(a, b, w as usize, h as usize) };
    Diff { pixels, max_channel, ssim }
}

/// The rows where two images differ, as ranges (`120-121, 2040`).
fn diff_rows(a: &[u8], b: &[u8], w: usize) -> String {
    let rows: Vec<usize> = a
        .chunks(w * 4)
        .zip(b.chunks(w * 4))
        .enumerate()
        .filter(|(_, (ra, rb))| ra != rb)
        .map(|(y, _)| y)
        .collect();
    let mut out = String::new();
    let mut i = 0;
    while i < rows.len() {
        let mut j = i;
        while j + 1 < rows.len() && rows[j + 1] == rows[j] + 1 {
            j += 1;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        if i == j {
            let _ = write!(out, "{}", rows[i]);
        } else {
            let _ = write!(out, "{}-{}", rows[i], rows[j]);
        }
        i = j + 1;
    }
    out
}

/// The mean SSIM of the luma of two RGBA images, over 8x8 windows on a 4-pixel grid (the usual constants
/// K1 = 0.01, K2 = 0.03, L = 255).
pub fn ssim_luma(a: &[u8], b: &[u8], w: usize, h: usize) -> f64 {
    let luma = |img: &[u8]| -> Vec<f64> {
        img.as_chunks::<4>().0.iter().map(|p| 0.299 * p[0] as f64 + 0.587 * p[1] as f64 + 0.114 * p[2] as f64).collect()
    };
    let (la, lb) = (luma(a), luma(b));
    const WIN: usize = 8;
    const STEP: usize = 4;
    let (c1, c2) = ((0.01f64 * 255.0).powi(2), (0.03f64 * 255.0).powi(2));
    let mut total = 0.0;
    let mut count = 0usize;
    let mut y = 0;
    while y + WIN <= h {
        let mut x = 0;
        while x + WIN <= w {
            let (mut sa, mut sb, mut saa, mut sbb, mut sab) = (0.0, 0.0, 0.0, 0.0, 0.0);
            for yy in y..y + WIN {
                for xx in x..x + WIN {
                    let (va, vb) = (la[yy * w + xx], lb[yy * w + xx]);
                    sa += va;
                    sb += vb;
                    saa += va * va;
                    sbb += vb * vb;
                    sab += va * vb;
                }
            }
            let n = (WIN * WIN) as f64;
            let (ma, mb) = (sa / n, sb / n);
            let (va, vb, cov) = (saa / n - ma * ma, sbb / n - mb * mb, sab / n - ma * mb);
            total += ((2.0 * ma * mb + c1) * (2.0 * cov + c2)) / ((ma * ma + mb * mb + c1) * (va + vb + c2));
            count += 1;
            x += STEP;
        }
        y += STEP;
    }
    if count == 0 {
        1.0
    } else {
        total / count as f64
    }
}

/// Compare every PNG of `a` with the file of the same name in `b`: a line per screen, `identical` or the differing
/// pixels, the largest channel difference and the mean SSIM.
pub fn compare_dirs(a: &Path, b: &Path) -> Result<String, String> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(a)
        .map_err(|e| format!("cannot list {}: {e}", a.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "png") && !p.to_string_lossy().ends_with(".diff.png"))
        .collect();
    names.sort();
    let mut out = String::new();
    let (mut same, mut total, mut worst) = (0, 0, 1.0f64);
    for pa in names {
        let Some(name) = pa.file_name() else { continue };
        let pb = b.join(name);
        total += 1;
        let (ia, ib) = match (sk::Pixmap::load_png(&pa), sk::Pixmap::load_png(&pb)) {
            (Ok(x), Ok(y)) => (x, y),
            _ => {
                let _ = writeln!(out, "{:<34} missing or unreadable in one run", name.to_string_lossy());
                continue;
            }
        };
        if (ia.width(), ia.height()) != (ib.width(), ib.height()) {
            let _ = writeln!(out, "{:<34} size differs", name.to_string_lossy());
            continue;
        }
        let d = diff_images(ia.data(), ib.data(), ia.width(), ia.height());
        if d.pixels == 0 {
            same += 1;
            let _ = writeln!(out, "{:<34} identical", name.to_string_lossy());
        } else {
            worst = worst.min(d.ssim);
            let _ = writeln!(
                out,
                "{:<34} {} pixels differ ({:.4}%), max channel diff {}, SSIM {:.6}, rows {}",
                name.to_string_lossy(),
                d.pixels,
                100.0 * d.pixels as f64 / (ia.width() as f64 * ia.height() as f64),
                d.max_channel,
                d.ssim,
                diff_rows(ia.data(), ib.data(), ia.width() as usize)
            );
            // A picture of where they differ: the differing pixels in red over a faded copy of the first run.
            let mut map = ia.clone();
            for (m, (pa, pb)) in map.data_mut().as_chunks_mut::<4>().0.iter_mut().zip(ia.data().as_chunks::<4>().0.iter().zip(ib.data().as_chunks::<4>().0)) {
                *m = if pa != pb { [255, 0, 0, 255] } else { [m[0] / 4 + 191, m[1] / 4 + 191, m[2] / 4 + 191, 255] };
            }
            let diff_name = format!("{}.diff.png", Path::new(name).file_stem().map(|s| s.to_string_lossy()).unwrap_or_default());
            let _ = map.save_png(b.join(diff_name));
        }
    }
    let _ = writeln!(out, "{same}/{total} identical; lowest SSIM {worst:.6}");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let v: Vec<f64> = (1..=20).map(f64::from).collect();
        assert_eq!(percentile(&v, 50.0), 10.0);
        assert_eq!(percentile(&v, 95.0), 19.0);
        assert_eq!(percentile(&v, 100.0), 20.0);
    }

    #[test]
    fn identical_images_have_ssim_one_and_a_changed_one_less() {
        let a = vec![200u8; 32 * 32 * 4];
        let mut b = a.clone();
        assert_eq!(diff_images(&a, &b, 32, 32), Diff { pixels: 0, max_channel: 0, ssim: 1.0 });
        b[4 * 100] = 10;
        let d = diff_images(&a, &b, 32, 32);
        assert_eq!((d.pixels, d.max_channel), (1, 190));
        assert!(d.ssim < 1.0 && d.ssim > 0.5);
    }

    #[test]
    fn the_hash_ignores_the_stride_padding() {
        let tight = vec![7u8; 2 * 2 * 4];
        let mut padded = vec![0u8; 3 * 2 * 4];
        for y in 0..2 {
            padded[y * 12..y * 12 + 8].copy_from_slice(&[7u8; 8]);
        }
        assert_eq!(pixel_hash(&tight, 2, 2, 2), pixel_hash(&padded, 2, 2, 3));
    }
}
