//! The web's layered `box-shadow`, evaluated per pixel, stored compactly and cached.
//!
//! The Direct2D backend approximates each CSS layer with up to 96 concentric rounded rects whose
//! alphas stack (`themes::shape::shadow_rings`). This backend evaluates the limit those rings
//! converge to instead: a ring at offset `d` from the shape is exactly the level set `sd(p) = d` of
//! the rounded rect's signed distance, and the stacked opacity of every ring enclosing a point is
//! the layer's smooth profile at that point's distance.
//!
//! Memory: a shadow's alpha only varies near the shape's edges. Away from the corners a row's
//! middle columns all hold the same value (the distance there depends on y alone), and so does a
//! column's middle rows; the deep interior is one constant. So only the bands along the four edges
//! are kept - a shadow behind a full-screen dialog takes tens of kilobytes instead of megabytes - and
//! the map is still exact: the values that are not stored are, bit for bit, the ones stored for
//! their row or column. Arithmetic is plain IEEE (`sqrt` is exactly rounded) and blending is
//! integer, so every OS gets the same bytes.

use kubuno_desktop_gfx::RectExt;

use kubuno_drive_desktop_app_controls::themes::shape::ShadowLayer;
use kubuno_drive_desktop_app_controls::Rect;

/// Signed distance from (`qx`, `qy`) - relative to the rect's centre - to a rounded rect of half
/// size (`hw`, `hh`) and corner radius `r`.
fn rounded_rect_sd(qx: f32, qy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = qx.abs() - (hw - r);
    let qy = qy.abs() - (hh - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// One CSS layer, with its ramp precomputed as in `shadow_rings`.
struct Ramp {
    dy: f32,
    inner: f32,
    span: f32,
    lo: f32,
    outer: f32,
    opacity: f32,
}

impl Ramp {
    fn new(layer: &ShadowLayer, w: f32, h: f32) -> Option<Self> {
        let half = (layer.blur / 2.0).max(0.01);
        let inner = if layer.spread < 0.0 { layer.spread - half } else { (layer.spread - half).max(0.0) };
        let outer = layer.spread + half;
        let span = (outer - inner).max(0.01);
        let half_size = (w.min(h) / 2.0).max(0.0);
        let lo = inner.min(0.0).max(-half_size);
        (outer > lo).then_some(Self { dy: layer.dy, inner, span, lo, outer, opacity: layer.opacity })
    }

    /// The layer's opacity at signed distance `d` from the (offset) shape: the smoothstep profile of
    /// the rings, held at its value at `lo` inside (no ring is drawn deeper), 0 beyond `outer`.
    fn alpha(&self, d: f32) -> f32 {
        if d >= self.outer {
            return 0.0;
        }
        let d = d.max(self.lo);
        let x = ((d - self.inner) / self.span).clamp(0.0, 1.0);
        (self.opacity * (1.0 - x * x * (3.0 - 2.0 * x))).min(0.999)
    }
}

/// The cache key: width, height, radius, x and y sub-pixel phases, scale (f32 bits), then each
/// layer's dy, blur, spread, opacity.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Key {
    geometry: [u32; 6],
    layers: Vec<[u32; 4]>,
}

/// A shadow's coverage (see the module docs): the full map is `width` x `height` pixels, its
/// top-left corner at (`dx`, `dy`) device pixels from the floor of the shape's top-left corner.
/// Rows `[mid_t, mid_b)` all equal row `mid_t`, columns `[mid_l, mid_r)` all equal column `mid_l`;
/// `alpha` keeps the others plus one middle row and column.
pub struct ShadowMap {
    pub dx: i32,
    pub dy: i32,
    pub width: i32,
    pub height: i32,
    mid_l: i32,
    mid_r: i32,
    mid_t: i32,
    mid_b: i32,
    /// Stored columns: `mid_l + 1 + (width - mid_r)`.
    cols: i32,
    alpha: Vec<u8>,
    pub hash: u64,
}

impl ShadowMap {
    pub fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.alpha.capacity()
    }

    #[inline]
    fn stored_index(&self, j: i32) -> i32 {
        if j < self.mid_t {
            j
        } else if j < self.mid_b {
            self.mid_t
        } else {
            self.mid_t + 1 + (j - self.mid_b)
        }
    }

    /// The stored values of map row `j`: columns `0..mid_l` as they are, then the middle run's one
    /// value (columns `mid_l..mid_r`), then columns `mid_r..width`.
    pub fn stored_row(&self, j: i32) -> &[u8] {
        let base = (self.stored_index(j) * self.cols) as usize;
        &self.alpha[base..base + self.cols as usize]
    }

    /// The middle run of columns `[mid_l, mid_r)` (empty when the shape is small).
    pub fn middle(&self) -> (i32, i32) {
        (self.mid_l, self.mid_r)
    }

    /// The coverage of map row `j`, columns `i0..i1`, into `out` (`i1 - i0` bytes).
    pub fn row(&self, j: i32, i0: i32, i1: i32, out: &mut [u8]) {
        let base = (self.stored_index(j) * self.cols) as usize;
        let row = &self.alpha[base..base + self.cols as usize];
        let mut k = 0usize;
        let mut i = i0;
        // Left band.
        while i < i1 && i < self.mid_l {
            out[k] = row[i as usize];
            i += 1;
            k += 1;
        }
        // Middle run: one value.
        if i < i1 && i < self.mid_r {
            let n = (i1.min(self.mid_r) - i) as usize;
            out[k..k + n].fill(row[self.mid_l as usize]);
            k += n;
            i += n as i32;
        }
        // Right band.
        while i < i1 {
            out[k] = row[(self.mid_l + 1 + (i - self.mid_r)) as usize];
            i += 1;
            k += 1;
        }
    }
}

/// The key and the anchor (the floor of the shape's device top-left corner) of a shadow of `rect`
/// (surface DIP) at `scale`.
pub fn key(rect: &Rect, radius: f32, layers: &[ShadowLayer], scale: f32) -> Option<(Key, (i32, i32))> {
    let (w, h) = (rect.width(), rect.height());
    if w <= 0.0 || h <= 0.0 || layers.is_empty() {
        return None;
    }
    let (ox, oy) = (rect.left * scale, rect.top * scale);
    let (bx, by) = (libm::floorf(ox), libm::floorf(oy));
    let (fx, fy) = (ox - bx, oy - by);
    let key = Key {
        geometry: [w.to_bits(), h.to_bits(), radius.to_bits(), fx.to_bits(), fy.to_bits(), scale.to_bits()],
        layers: layers.iter().map(|l| [l.dy.to_bits(), l.blur.to_bits(), l.spread.to_bits(), l.opacity.to_bits()]).collect(),
    };
    Some((key, (bx as i32, by as i32)))
}

/// Builds the map for `key` (see [`key`]).
pub fn build(key: &Key) -> ShadowMap {
    let f = |i: usize| f32::from_bits(key.geometry[i]);
    let (w, h, radius, fx, fy, scale) = (f(0), f(1), f(2), f(3), f(4), f(5));
    let layers: Vec<ShadowLayer> = key
        .layers
        .iter()
        .map(|l| ShadowLayer { dy: f32::from_bits(l[0]), blur: f32::from_bits(l[1]), spread: f32::from_bits(l[2]), opacity: f32::from_bits(l[3]) })
        .collect();
    let ramps: Vec<Ramp> = layers.iter().filter_map(|l| Ramp::new(l, w, h)).collect();
    let reach = ramps.iter().map(|r| r.outer).fold(0.0f32, f32::max);
    let (dy_min, dy_max) = ramps.iter().fold((0.0f32, 0.0f32), |(a, b), r| (a.min(r.dy), b.max(r.dy)));
    let pad_l = (reach * scale).ceil() as i32 + 1;
    let pad_t = ((reach - dy_min) * scale).ceil() as i32 + 1;
    let width = ((w * scale).ceil() as i32 + 2 * pad_l + 1).max(1);
    let height = (((h + reach * 2.0 + dy_max - dy_min) * scale).ceil() as i32 + pad_t + 2).max(1);
    let (hw, hh) = (w / 2.0, h / 2.0);
    let r = radius.clamp(0.0, hw.min(hh));
    // Beyond `margin` inside both edges, a row's (column's) values no longer depend on x (y).
    let margin = ramps.iter().map(|ramp| r.max(-ramp.lo)).fold(r, f32::max) + 2.0 / scale;
    let qx_of = |i: i32| ((i - pad_l) as f32 + 0.5 - fx) / scale - hw;
    let ly_of = |j: i32| (j - pad_t) as f32 + 0.5 - fy;
    let mid_col = |i: i32| qx_of(i).abs() + margin <= hw;
    let mid_row = |j: i32| ramps.iter().all(|ramp| (ly_of(j) / scale - ramp.dy - hh).abs() + margin <= hh);
    let (mut mid_l, mut mid_r) = (0, 0);
    if let Some(first) = (0..width).find(|&i| mid_col(i)) {
        let last = (first..width).take_while(|&i| mid_col(i)).last().unwrap_or(first);
        (mid_l, mid_r) = (first, last + 1);
    }
    let (mut mid_t, mut mid_b) = (0, 0);
    if let Some(first) = (0..height).find(|&j| mid_row(j)) {
        let last = (first..height).take_while(|&j| mid_row(j)).last().unwrap_or(first);
        (mid_t, mid_b) = (first, last + 1);
    }
    // With no middle run (a small shape), every column (row) is stored.
    if mid_r <= mid_l {
        (mid_l, mid_r) = (width, width);
    }
    if mid_b <= mid_t {
        (mid_t, mid_b) = (height, height);
    }
    let stored = |n: i32, lo: i32, hi: i32| if hi > lo { lo + 1 + (n - hi) } else { n };
    let cols = stored(width, mid_l, mid_r);
    let rows = stored(height, mid_t, mid_b);
    let col_of = |c: i32| if c < mid_l || mid_r <= mid_l { c } else if c == mid_l { mid_l } else { mid_r + (c - mid_l - 1) };
    let row_of = |s: i32| if s < mid_t || mid_b <= mid_t { s } else if s == mid_t { mid_t } else { mid_b + (s - mid_t - 1) };
    let mut alpha = vec![0u8; (cols * rows) as usize];
    for s in 0..rows {
        let j = row_of(s);
        let ly = ly_of(j);
        for c in 0..cols {
            let qx = qx_of(col_of(c));
            let mut through = 1.0f32;
            for ramp in &ramps {
                let qy = ly / scale - ramp.dy - hh;
                through *= 1.0 - ramp.alpha(rounded_rect_sd(qx, qy, hw, hh, r));
            }
            alpha[(s * cols + c) as usize] = ((1.0 - through) * 255.0 + 0.5) as u8;
        }
    }
    let hash = crate::geom::fx_hash(key);
    ShadowMap { dx: -pad_l, dy: -pad_t, width, height, mid_l, mid_r, mid_t, mid_b, cols, alpha, hash }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The compact map gives every pixel the value the full evaluation gives it.
    #[test]
    fn the_compact_map_is_exact() {
        let layers = [
            ShadowLayer { dy: 4.0, blur: 12.0, spread: 0.0, opacity: 0.12 },
            ShadowLayer { dy: 16.0, blur: 40.0, spread: -4.0, opacity: 0.2 },
        ];
        for (w, h, r, scale) in [(300.0, 200.0, 8.0, 2.0), (40.0, 20.0, 4.0, 1.5), (500.3, 90.7, 12.0, 1.0)] {
            let rect = Rect::new(10.3, 20.6, 10.3 + w, 20.6 + h);
            let (k, _) = key(&rect, r, &layers, scale).expect("key");
            let map = build(&k);
            // The full map, evaluated directly.
            let f = |i: usize| f32::from_bits(k.geometry[i]);
            let (fx, fy) = (f(3), f(4));
            let ramps: Vec<Ramp> = layers.iter().filter_map(|l| Ramp::new(l, w, h)).collect();
            let (hw, hh) = (w / 2.0, h / 2.0);
            let rr = r.clamp(0.0, hw.min(hh));
            let mut row = vec![0u8; map.width as usize];
            for j in 0..map.height {
                map.row(j, 0, map.width, &mut row);
                for i in 0..map.width {
                    let lx = (i + map.dx) as f32 + 0.5 - fx;
                    let ly = (j + map.dy) as f32 + 0.5 - fy;
                    let qx = lx / scale - hw;
                    let mut through = 1.0f32;
                    for ramp in &ramps {
                        let qy = ly / scale - ramp.dy - hh;
                        through *= 1.0 - ramp.alpha(rounded_rect_sd(qx, qy, hw, hh, rr));
                    }
                    let want = ((1.0 - through) * 255.0 + 0.5) as u8;
                    assert_eq!(row[i as usize], want, "{w}x{h} at {i},{j}");
                }
            }
            assert!(map.bytes() < (map.width * map.height) as usize / 2 || map.width < 200, "compact");
        }
    }
}
