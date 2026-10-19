//! The deterministic band-parallel scheduler.
//!
//! A frame's rows are cut into fixed-height bands whose boundaries fall on multiples of
//! [`band_rows`] - never on positions derived from the thread count - and each band is a disjoint,
//! contiguous slice of the one frame buffer. The threads (every core, the calling thread included)
//! take bands off a queue and paint them straight into their own rows: they never copy pixels and
//! never write the same byte, so there is no per-thread frame memory. Because a band's bytes are
//! computed from global frame coordinates and depend only on the band, the frame gets the same bytes
//! whether one core or all of them paint it (byte-identical regardless of the thread count).
//!
//! This module is the *mechanism* shared with the desktop renderer: [`thread_count`], the one
//! process-wide [`pool`] and the work driver [`in_pool`]. The desktop keeps its own display-list
//! binning and drives it through [`in_pool`]; the mobile renderer uses [`paint_fixed_bands`], which
//! also does the fixed-band slicing.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Default band height, in device rows. Boundaries fall on its multiples, so they never depend on
/// the thread count. It is kept large enough that an immediate-mode painter (the mobile renderer
/// re-walks the view per band) repeats little work and a shadow spans few bands, yet small enough to
/// keep every core busy on a phone-tall frame.
pub const BAND_ROWS: i32 = 512;

/// The band height: [`BAND_ROWS`], or `KUBUNO_RENDER_BAND` (16..=16384) for tuning and tests.
pub fn band_rows() -> i32 {
    static B: OnceLock<i32> = OnceLock::new();
    *B.get_or_init(|| std::env::var("KUBUNO_RENDER_BAND").ok().and_then(|v| v.trim().parse().ok()).map_or(BAND_ROWS, |b: i32| b.clamp(16, 16384)))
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

/// The process's one pool of helper threads (its size: the largest thread count asked for, minus the
/// calling thread, which works too). Idle helpers sleep (rayon parks them), so the pool holds no
/// pixel memory between frames.
pub fn pool(helpers: usize) -> Option<Arc<rayon::ThreadPool>> {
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
pub const INLINE_PIXELS: usize = 96 * 1024;

/// Runs `drain` on up to `threads` threads at once (the calling thread included) when `parallel`,
/// else once on the calling thread. `drain` must loop a shared work queue until it is empty; it is
/// called on each worker, so it can set up and tear down that worker's scratch around the loop.
/// Returns how many threads were used.
pub fn in_pool(threads: usize, parallel: bool, units_len: usize, drain: &(dyn Fn() + Sync)) -> usize {
    match (parallel, parallel.then(|| pool(threads.saturating_sub(1))).flatten()) {
        (true, Some(p)) => {
            // The calling thread works too, so it needs at most `units - 1` helpers.
            let helpers = threads.saturating_sub(1).min(units_len.saturating_sub(1));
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
    }
}

/// One band to paint: a contiguous run of frame rows and the buffer bytes backing exactly them.
pub struct Band<'a> {
    /// The band's first frame row (global coordinates).
    pub y0: i32,
    /// The number of rows.
    pub rows: i32,
    /// The `rows * stride` bytes of those rows.
    pub data: &'a mut [u8],
}

/// The global band boundaries over frame rows `[y0, y1)`: `y0`, then every multiple of
/// [`band_rows`] inside the range, then `y1`. The seams fall on the same rows for any region and
/// any thread count.
fn boundaries(y0: i32, y1: i32) -> Vec<i32> {
    let b = band_rows();
    let mut out = vec![y0];
    let mut y = (y0 / b + 1) * b; // the first multiple of b strictly greater than y0
    while y < y1 {
        out.push(y);
        y += b;
    }
    out.push(y1);
    out
}

/// Paints rows `[y0, y1)` of a frame by fixed-height bands, across up to `threads` cores (the
/// calling thread included). `buf` holds exactly those rows (`stride` bytes each); `width_px` is how
/// many pixels of each row carry ink (for the inline-threshold estimate). `draw` paints one band
/// into its own slice, from global frame coordinates, and MUST compute every pixel from those
/// coordinates so the result does not depend on the band count. Returns the thread count used.
pub fn paint_fixed_bands<F>(buf: &mut [u8], stride: usize, y0: i32, y1: i32, width_px: usize, threads: usize, draw: F) -> usize
where
    F: Fn(&mut Band<'_>) + Sync,
{
    if y1 <= y0 || stride == 0 {
        return 0;
    }
    let bounds = boundaries(y0, y1);
    // Slice `buf` into one disjoint piece per band, in order.
    let mut units: Vec<Mutex<Band<'_>>> = Vec::with_capacity(bounds.len().saturating_sub(1));
    let mut rest: &mut [u8] = buf;
    for w in bounds.windows(2) {
        let (a, b) = (w[0], w[1]);
        let bytes = ((b - a) as usize * stride).min(rest.len());
        let tail = std::mem::take(&mut rest);
        let (head, after) = tail.split_at_mut(bytes);
        units.push(Mutex::new(Band { y0: a, rows: b - a, data: head }));
        rest = after;
    }
    let dirty_pixels = (y1 - y0) as usize * width_px;
    let parallel = threads > 1 && dirty_pixels > INLINE_PIXELS && units.len() > 1;
    let next = AtomicUsize::new(0);
    let drain = || loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        let Some(unit) = units.get(i) else { break };
        if let Ok(mut band) = unit.lock() {
            draw(&mut band);
        }
    };
    in_pool(threads, parallel, units.len(), &drain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_boundaries_fall_on_fixed_multiples() {
        // KUBUNO_RENDER_BAND is unset in tests -> BAND_ROWS.
        let b = band_rows();
        let bounds = boundaries(10, 3 * b + 5);
        assert_eq!(bounds.first(), Some(&10));
        assert_eq!(bounds.last(), Some(&(3 * b + 5)));
        // Every interior boundary is a multiple of the band height.
        for &y in &bounds[1..bounds.len() - 1] {
            assert_eq!(y % b, 0, "{y} is not a multiple of {b}");
        }
    }

    #[test]
    fn every_byte_is_covered_once_and_in_order() {
        let (stride, y0, y1) = (40usize, 7i32, 7 + band_rows() * 2 + 3);
        let mut buf = vec![0u8; stride * (y1 - y0) as usize];
        let seen = std::sync::Mutex::new(Vec::<(i32, i32)>::new());
        paint_fixed_bands(&mut buf, stride, y0, y1, stride / 4, 1, |band| {
            // The band's own rows: fill them with their global row number (mod 256) to prove disjointness.
            for r in 0..band.rows {
                let row = &mut band.data[r as usize * stride..(r as usize + 1) * stride];
                row.fill(((band.y0 + r) & 0xff) as u8);
            }
            seen.lock().unwrap().push((band.y0, band.rows));
        });
        // Each frame row holds its own number.
        for r in 0..(y1 - y0) {
            assert!(buf[r as usize * stride..(r as usize + 1) * stride].iter().all(|&v| v == ((y0 + r) & 0xff) as u8));
        }
        // The bands tile [y0, y1) exactly, in order, no gap, no overlap.
        let mut bands = seen.into_inner().unwrap();
        bands.sort_by_key(|&(y, _)| y);
        let mut y = y0;
        for (by0, rows) in bands {
            assert_eq!(by0, y);
            y += rows;
        }
        assert_eq!(y, y1);
    }
}
