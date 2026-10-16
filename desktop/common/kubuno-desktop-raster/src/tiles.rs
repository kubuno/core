//! Damage tracking and parallel rasterisation by tiles.
//!
//! The surface is cut into square tiles (`TILE` device pixels). Each tile's hash is the ordered
//! hash of the ops that touch it ([`Op::hash`] covers the op's geometry, paint, clip and bounds), so
//! a tile whose hash did not change since the previous frame of the same surface still holds the
//! right pixels and is skipped. Memory: one `u64` per tile, nothing else is kept between frames.
//!
//! The dirty tiles are rasterised by rows of tiles ("bands"): a band is a contiguous slice of the
//! surface, so the bands are split off the buffer and handed to up to four threads with no copy and
//! no shared writes. Each op is rasterised from global coordinates (`scan`, `blend`), so the bytes
//! do not depend on the tile size, on which tiles are redrawn, nor on the number of threads.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::blend::View;
use crate::display::DisplayList;
use crate::render::{render_region, Scratch};
use crate::scan::IRect;

/// Default tile edge, in device pixels.
pub const TILE: i32 = 128;

/// The pixels a pass is rasterised into: `height` rows of `stride` bytes, `width` pixels each,
/// premultiplied, RGBA or BGRA.
pub struct Surface<'a> {
    pub data: &'a mut [u8],
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub bgra: bool,
}

/// What one pass did.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameStats {
    /// From the canvas's creation to the start of the rasterisation (the page's paint code and the
    /// recording), ms.
    pub record_ms: f64,
    /// Binning, hashing and rasterising, ms.
    pub raster_ms: f64,
    pub ops: u32,
    pub tiles: u32,
    pub dirty_tiles: u32,
    pub threads: u32,
}

/// The tile hashes of a surface's last frame, and what the last pass redrew.
pub struct Damage {
    tile: i32,
    size: (u32, u32),
    bgra: bool,
    hashes: Vec<u64>,
    valid: bool,
    /// The rectangles the last pass redrew (merged runs of dirty tiles), for the presenter.
    pub dirty: Vec<IRect>,
}

impl Default for Damage {
    fn default() -> Self {
        Self::new()
    }
}

impl Damage {
    pub fn new() -> Self {
        Self::with_tile(tile_size())
    }

    /// Damage tracking with `tile`-pixel tiles.
    pub fn with_tile(tile: i32) -> Self {
        Self { tile: tile.max(1), size: (0, 0), bgra: false, hashes: Vec::new(), valid: false, dirty: Vec::new() }
    }

    /// Forgets the last frame: the next pass redraws everything (the surface's pixels were changed
    /// behind the renderer's back, or it was resized).
    pub fn invalidate(&mut self) {
        self.valid = false;
    }

    /// Memory held.
    pub fn bytes(&self) -> usize {
        self.hashes.capacity() * 8 + self.dirty.capacity() * std::mem::size_of::<IRect>()
    }
}

/// The tile edge: [`TILE`], or `KUBUNO_RASTER_TILE` (16..=16384; a size larger than the surface renders it as one region) for experiments and tests.
pub fn tile_size() -> i32 {
    static T: OnceLock<i32> = OnceLock::new();
    *T.get_or_init(|| std::env::var("KUBUNO_RASTER_TILE").ok().and_then(|v| v.trim().parse().ok()).map_or(TILE, |t: i32| t.clamp(16, 16384)))
}

/// The threads that rasterise a frame, the calling (UI) thread included: every logical CPU
/// (`std::thread::available_parallelism`), or `KUBUNO_RENDER_THREADS` (1 = everything on the calling
/// thread) for tests and measurements.
pub fn thread_count() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        std::env::var("KUBUNO_RENDER_THREADS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(cpus).clamp(1, 256)
    })
}

/// The process's one pool of helper threads (its size: the largest thread count asked for, minus
/// the calling thread, which works too). Idle helpers sleep (rayon parks them).
fn pool(helpers: usize) -> Option<Arc<rayon::ThreadPool>> {
    static POOL: OnceLock<Mutex<Option<Arc<rayon::ThreadPool>>>> = OnceLock::new();
    let slot = POOL.get_or_init(|| Mutex::new(None));
    let mut slot = slot.lock().ok()?;
    if let Some(p) = slot.as_ref().filter(|p| p.current_num_threads() >= helpers) {
        return Some(p.clone());
    }
    let p = Arc::new(rayon::ThreadPoolBuilder::new().num_threads(helpers.max(1)).thread_name(|i| format!("kubuno-raster-{i}")).build().ok()?);
    *slot = Some(p.clone());
    Some(p)
}

/// Below this many dirty pixels a frame is rasterised on the calling thread alone: waking helpers
/// costs more than it saves for a caret, a hover, a typed character.
const INLINE_PIXELS: usize = 4 * 128 * 128;
thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

static MASKS: AtomicU64 = AtomicU64::new(0);

/// Clip masks rasterised so far (diagnostics).
pub fn masks_built() -> u64 {
    MASKS.load(Ordering::Relaxed)
}

pub(crate) fn note_mask() {
    MASKS.fetch_add(1, Ordering::Relaxed);
}

/// Gives back the calling thread's scratch buffers.
pub fn trim_scratch() {
    SCRATCH.with(|s| *s.borrow_mut() = Scratch::default());
}

/// The ops of each tile, in order, and each tile's hash.
struct Bins {
    cols: i32,
    rows: i32,
    start: Vec<u32>,
    items: Vec<u32>,
    hashes: Vec<u64>,
}

fn bin(list: &DisplayList, tile: i32) -> Bins {
    let (w, h) = (list.width as i32, list.height as i32);
    let cols = (w + tile - 1) / tile;
    let rows = (h + tile - 1) / tile;
    let n = (cols * rows).max(0) as usize;
    let range = |b: &IRect| {
        let c0 = (b.x0.max(0) / tile).min(cols);
        let c1 = ((b.x1.min(w) + tile - 1) / tile).min(cols);
        let r0 = (b.y0.max(0) / tile).min(rows);
        let r1 = ((b.y1.min(h) + tile - 1) / tile).min(rows);
        (c0, c1, r0, r1)
    };
    let mut count = vec![0u32; n + 1];
    for op in &list.ops {
        let (c0, c1, r0, r1) = range(&op.bounds);
        for r in r0..r1 {
            for c in c0..c1 {
                count[(r * cols + c) as usize] += 1;
            }
        }
    }
    let mut start = vec![0u32; n + 1];
    for i in 0..n {
        start[i + 1] = start[i] + count[i];
    }
    let mut fill = start.clone();
    let mut items = vec![0u32; start[n] as usize];
    let mut hashes = vec![0x6b75_6275_6e6f_u64; n];
    for (i, op) in list.ops.iter().enumerate() {
        let (c0, c1, r0, r1) = range(&op.bounds);
        for r in r0..r1 {
            for c in c0..c1 {
                let t = (r * cols + c) as usize;
                items[fill[t] as usize] = i as u32;
                fill[t] += 1;
                let hsh = &mut hashes[t];
                *hsh = (hsh.rotate_left(5) ^ op.hash).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
            }
        }
    }
    Bins { cols, rows, start, items, hashes }
}

/// Rasterises `list` into `surface`: every tile, or with `damage` only the tiles that changed
/// since its last frame (then left in `damage.dirty`).
pub fn render(list: &DisplayList, surface: Surface<'_>, damage: Option<&mut Damage>) -> FrameStats {
    render_with(list, surface, damage, thread_count(), tile_size())
}

/// [`render`] with an explicit thread count and tile edge (tests, tuning).
pub fn render_with(list: &DisplayList, surface: Surface<'_>, damage: Option<&mut Damage>, threads: usize, tile: i32) -> FrameStats {
    let start = std::time::Instant::now();
    let tile = match &damage {
        Some(d) => d.tile,
        None => tile,
    }
    .max(1);
    let bins = bin(list, tile);
    let n = (bins.cols * bins.rows) as usize;
    let mut dirty = vec![true; n];
    let mut damage = damage;
    if let Some(d) = damage.as_deref_mut() {
        let same = d.valid && d.size == (surface.width, surface.height) && d.bgra == surface.bgra && d.hashes.len() == n && d.tile == tile;
        if same {
            for (t, flag) in dirty.iter_mut().enumerate() {
                *flag = d.hashes[t] != bins.hashes[t];
            }
        }
    }
    let dirty_count = dirty.iter().filter(|d| **d).count();
    let stride = surface.stride;
    let (w, h) = (surface.width as i32, surface.height as i32);
    let bgra = surface.bgra;
    let threads = threads.max(1);
    let dirty_pixels = dirty_count * (tile as usize * tile as usize);
    let parallel = threads > 1 && dirty_pixels > INLINE_PIXELS;
    // Work units: horizontal strips of the surface (contiguous rows, so each is a disjoint slice of
    // the buffer) that hold dirty tiles. A row of tiles is cut into thinner strips when there are
    // many threads, so that every thread gets about two units or more; units are handed out one at
    // a time, so a slow strip does not hold the others back.
    let dirty_rows: Vec<i32> = (0..bins.rows).filter(|&r| (0..bins.cols).any(|c| dirty[(r * bins.cols + c) as usize])).collect();
    let mut strip = tile;
    if parallel {
        while strip > 16 && (dirty_rows.len() * (tile / strip) as usize) < 2 * threads {
            strip /= 2;
        }
    }
    let mut units: Vec<Mutex<(i32, i32, &mut [u8])>> = Vec::new();
    {
        let mut rest: &mut [u8] = surface.data;
        let mut y = 0;
        for &r in &dirty_rows {
            let (y0, y1) = (r * tile, ((r + 1) * tile).min(h));
            // Skip the rows before this one.
            let skip = (y0 - y) as usize * stride;
            let tail = std::mem::take(&mut rest);
            let (_, from) = tail.split_at_mut(skip.min(tail.len()));
            rest = from;
            y = y0;
            let mut sy = y0;
            while sy < y1 {
                let ey = (sy + strip).min(y1);
                let bytes = ((ey - sy) as usize * stride).min(rest.len());
                let tail = std::mem::take(&mut rest);
                let (head, after) = tail.split_at_mut(bytes);
                units.push(Mutex::new((r, sy, head)));
                rest = after;
                sy = ey;
                y = ey;
            }
        }
    }
    let draw_unit = |unit: &mut (i32, i32, &mut [u8]), scratch: &mut Scratch| {
        let (row, y0) = (unit.0, unit.1);
        let rows = (unit.2.len() / stride) as i32;
        let mut view = View { data: &mut *unit.2, stride, origin: (0, y0), bgra };
        for c in 0..bins.cols {
            let t = (row * bins.cols + c) as usize;
            if !dirty[t] {
                continue;
            }
            let region = IRect::new(c * tile, y0, ((c + 1) * tile).min(w), y0 + rows);
            let ops = &bins.items[bins.start[t] as usize..bins.start[t + 1] as usize];
            render_region(list, ops, region, &mut view, scratch);
        }
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let drain = || {
        SCRATCH.with(|s| {
            let mut scratch = s.borrow_mut();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(unit) = units.get(i) else { break };
                if let Ok(mut u) = unit.lock() {
                    draw_unit(&mut u, &mut scratch);
                }
            }
        })
    };
    let used = match (parallel, parallel.then(|| pool(threads - 1)).flatten()) {
        (true, Some(p)) => {
            let helpers = (threads - 1).min(units.len().saturating_sub(1));
            // The calling thread works too: it drains the same queue as the helpers.
            p.in_place_scope(|s| {
                for _ in 0..helpers {
                    s.spawn(|_| drain());
                }
                drain();
            });
            helpers + 1
        }
        _ => {
            drain();
            1
        }
    };    if let Some(d) = damage {
        d.dirty.clear();
        for r in 0..bins.rows {
            let mut c = 0;
            while c < bins.cols {
                if !dirty[(r * bins.cols + c) as usize] {
                    c += 1;
                    continue;
                }
                let c0 = c;
                while c < bins.cols && dirty[(r * bins.cols + c) as usize] {
                    c += 1;
                }
                let rect = IRect::new(c0 * tile, r * tile, (c * tile).min(w), ((r + 1) * tile).min(h));
                // Merge with the rectangle above when it spans the same columns.
                match d.dirty.last_mut() {
                    Some(prev) if prev.x0 == rect.x0 && prev.x1 == rect.x1 && prev.y1 == rect.y0 => prev.y1 = rect.y1,
                    _ => d.dirty.push(rect),
                }
            }
        }
        d.hashes = bins.hashes;
        d.size = (surface.width, surface.height);
        d.bgra = bgra;
        d.tile = tile;
        d.valid = true;
    }
    FrameStats {
        record_ms: 0.0,
        raster_ms: start.elapsed().as_secs_f64() * 1000.0,
        ops: list.ops.len() as u32,
        tiles: n as u32,
        dirty_tiles: dirty_count as u32,
        threads: used as u32,
    }
}
