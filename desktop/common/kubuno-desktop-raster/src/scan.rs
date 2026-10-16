//! The scan converter: exact-area anti-aliasing in integer arithmetic, for any rectangle of the
//! surface.
//!
//! The algorithm is the "cell" rasteriser of FreeType's smooth renderer and AGG: every edge adds,
//! to each pixel cell it crosses, its vertical extent there (`cover`, 1/256 px) and twice the area
//! it leaves to its right (`area`); sweeping a row left to right and summing the covers gives each
//! pixel's exact coverage, and long runs between cells come out as constant spans (solid interiors
//! cost a fill, not a per-pixel loop).
//!
//! What makes it suitable for tiles and threads: every quantity is a closed-form integer function
//! of the edge's end points (fixed point, see `geom`) and of the pixel's GLOBAL row and column - the
//! x where an edge meets a row boundary, the y where it meets a column boundary. Rasterising a
//! sub-rectangle only selects rows and columns; the covers of the cells left of it are folded into
//! the row's starting sum with the same closed forms (they telescope). A tile therefore gets the
//! exact bytes a whole-surface pass gives it.

use crate::geom::{Geometry, ONE};

/// A rectangle of whole device pixels: left, top, right, bottom (exclusive).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct IRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl IRect {
    pub const EMPTY: IRect = IRect { x0: 0, y0: 0, x1: 0, y1: 0 };

    pub fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    pub fn intersect(&self, o: &IRect) -> IRect {
        IRect { x0: self.x0.max(o.x0), y0: self.y0.max(o.y0), x1: self.x1.min(o.x1), y1: self.y1.min(o.y1) }
    }

    pub fn union(&self, o: &IRect) -> IRect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        IRect { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }

    pub fn width(&self) -> i32 {
        (self.x1 - self.x0).max(0)
    }

    pub fn height(&self) -> i32 {
        (self.y1 - self.y0).max(0)
    }

    pub fn contains(&self, o: &IRect) -> bool {
        o.x0 >= self.x0 && o.y0 >= self.y0 && o.x1 <= self.x1 && o.y1 <= self.y1
    }

    /// From a box of i64 pixels, clamped into the i32 range.
    pub fn from_i64(b: [i64; 4]) -> IRect {
        let c = |v: i64| v.clamp(i32::MIN as i64 / 2, i32::MAX as i64 / 2) as i32;
        IRect { x0: c(b[0]), y0: c(b[1]), x1: c(b[2]), y1: c(b[3]) }
    }
}

/// Receives the coverage of a row as spans: pixels `x0..x1` of row `y` all have coverage `alpha`
/// (1..=255; nothing is emitted for zero coverage).
pub trait Sink {
    fn span(&mut self, y: i32, x0: i32, x1: i32, alpha: u8);
}

#[derive(Clone, Copy, Default)]
struct Cell {
    x: i32,
    cover: i32,
    area: i32,
}

/// Reusable scratch of the scan converter (one per thread).
#[derive(Default)]
pub struct Scanner {
    rows: Vec<Vec<Cell>>,
    start: Vec<i32>,
}

/// Floor division by a positive divisor.
#[inline]
fn fdiv(a: i64, b: i64) -> i64 {
    a.div_euclid(b)
}

/// Full coverage in the units of `cover << 9 - area` (twice 256 x 256).
const FULL: i64 = 2 * 256 * 256;

#[inline]
fn alpha(v: i64, even_odd: bool) -> u8 {
    let mut a = v.abs();
    if even_odd {
        a &= 2 * FULL - 1;
        if a > FULL {
            a = 2 * FULL - a;
        }
    } else if a > FULL {
        a = FULL;
    }
    ((a * 255 + FULL / 2) / FULL) as u8
}

impl Scanner {
    /// Rasterises `geom` anchored at `anchor` (fixed point) over `region`, emitting spans.
    pub fn fill<S: Sink>(&mut self, geom: &Geometry, anchor: (i64, i64), region: IRect, sink: &mut S) {
        if region.is_empty() || geom.segs.is_empty() {
            return;
        }
        // The geometry's own box limits the rows and columns worth visiting.
        let pb = geom.pixel_box(anchor);
        let region = region.intersect(&IRect::from_i64([i64::MIN / 4, pb[1], pb[2], pb[3]]));
        if region.is_empty() {
            return;
        }
        let h = region.height() as usize;
        if self.rows.len() < h {
            self.rows.resize_with(h, Vec::new);
        }
        for r in &mut self.rows[..h] {
            r.clear();
        }
        self.start.clear();
        self.start.resize(h, 0);
        let (rx0, rx1) = (region.x0 as i64, region.x1 as i64);
        let (ry0, ry1) = (region.y0 as i64, region.y1 as i64);
        for s in &geom.segs {
            let (mut x0, mut y0, mut x1, mut y1) = (s.x0 as i64 + anchor.0, s.y0 as i64 + anchor.1, s.x1 as i64 + anchor.0, s.y1 as i64 + anchor.1);
            let sign: i32 = if y1 > y0 {
                1
            } else {
                std::mem::swap(&mut x0, &mut x1);
                std::mem::swap(&mut y0, &mut y1);
                -1
            };
            let (row0, row1) = ((y0 >> 8).max(ry0), ((y1 - 1) >> 8).min(ry1 - 1));
            if row0 > row1 {
                continue;
            }
            // Entirely right of the region: no effect on it.
            if x0.min(x1) >= rx1 * ONE {
                continue;
            }
            let (dx, dy) = (x1 - x0, y1 - y0);
            let left_only = x0.max(x1) < rx0 * ONE;
            for r in row0..=row1 {
                let ya = y0.max(r * ONE);
                let yb = y1.min((r + 1) * ONE);
                let ri = (r - ry0) as usize;
                if left_only {
                    self.start[ri] += sign * (yb - ya) as i32;
                    continue;
                }
                let xa = if ya == y0 { x0 } else { x0 + fdiv((ya - y0) * dx, dy) };
                let xb = if yb == y1 { x1 } else { x0 + fdiv((yb - y0) * dx, dy) };
                self.piece(ri, xa, ya - r * ONE, xb, yb - r * ONE, sign, rx0, rx1);
            }
        }
        let even_odd = geom.even_odd;
        for (ri, row) in self.rows[..h].iter_mut().enumerate() {
            let y = region.y0 + ri as i32;
            let mut acc = self.start[ri] as i64;
            if row.is_empty() {
                let a = alpha(acc << 9, even_odd);
                if a != 0 {
                    sink.span(y, region.x0, region.x1, a);
                }
                continue;
            }
            if row.len() > 1 {
                row.sort_unstable_by_key(|c| c.x);
            }
            let mut x = region.x0;
            let mut i = 0;
            while i < row.len() {
                let cx = row[i].x;
                let (mut cover, mut area) = (0i64, 0i64);
                while i < row.len() && row[i].x == cx {
                    cover += row[i].cover as i64;
                    area += row[i].area as i64;
                    i += 1;
                }
                if cx > x {
                    let a = alpha(acc << 9, even_odd);
                    if a != 0 {
                        sink.span(y, x, cx, a);
                    }
                }
                acc += cover;
                let a = alpha((acc << 9) - area, even_odd);
                if a != 0 {
                    sink.span(y, cx, cx + 1, a);
                }
                x = cx + 1;
            }
            if x < region.x1 {
                let a = alpha(acc << 9, even_odd);
                if a != 0 {
                    sink.span(y, x, region.x1, a);
                }
            }
        }
    }

    /// One edge piece inside one pixel row (`fya < fyb`, both in 0..=256 from the row's top),
    /// distributed over the cells it crosses; cells left of the region fold into the row's start.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn piece(&mut self, ri: usize, xa: i64, fya: i64, xb: i64, fyb: i64, sign: i32, rx0: i64, rx1: i64) {
        let delta = fyb - fya;
        if delta == 0 {
            return;
        }
        let (ca, cb) = (xa >> 8, xb >> 8);
        if ca.max(cb) < rx0 {
            self.start[ri] += sign * delta as i32;
            return;
        }
        if ca.min(cb) >= rx1 {
            return;
        }
        if ca == cb {
            let fx = (xa - ca * ONE) + (xb - ca * ONE);
            self.rows[ri].push(Cell { x: ca as i32, cover: sign * delta as i32, area: sign * (delta * fx) as i32 });
            return;
        }
        // Walk the columns left to right; y follows the edge's own line through the piece's ends.
        let (xl, yl, xr, yr) = if xa < xb { (xa, fya, xb, fyb) } else { (xb, fyb, xa, fya) };
        let (sx, sy) = (xr - xl, yr - yl);
        let y_at = |x: i64| if x >= xr { yr } else { yl + fdiv((x - xl) * sy, sx) };
        let (mut cx, mut px, mut py) = (xl >> 8, xl, yl);
        if cx < rx0 {
            let x = rx0 * ONE;
            let y = y_at(x);
            self.start[ri] += sign * (y - yl).abs() as i32;
            cx = rx0;
            px = x;
            py = y;
        }
        let cr = (xr >> 8).min(rx1 - 1);
        let row = &mut self.rows[ri];
        while cx <= cr {
            let nx = ((cx + 1) * ONE).min(xr);
            let ny = y_at(nx);
            let d = (ny - py).abs();
            if d != 0 {
                let fx = (px - cx * ONE) + (nx - cx * ONE);
                row.push(Cell { x: cx as i32, cover: sign * d as i32, area: sign * (d * fx) as i32 });
            }
            px = nx;
            py = ny;
            cx += 1;
        }
    }
}

/// Collects coverage into a row-major `u8` buffer covering `rect` (a clip mask, a test image).
pub struct MaskSink<'a> {
    pub data: &'a mut [u8],
    pub rect: IRect,
}

impl Sink for MaskSink<'_> {
    #[inline]
    fn span(&mut self, y: i32, x0: i32, x1: i32, alpha: u8) {
        let w = self.rect.width() as usize;
        let row = (y - self.rect.y0) as usize * w;
        let (a, b) = ((x0 - self.rect.x0) as usize, (x1 - self.rect.x0) as usize);
        self.data[row + a..row + b].fill(alpha);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::{self, Linear};

    fn coverage(g: &Geometry, anchor: (i64, i64), r: IRect) -> Vec<u8> {
        let mut data = vec![0u8; (r.width() * r.height()) as usize];
        let mut sc = Scanner::default();
        sc.fill(g, anchor, r, &mut MaskSink { data: &mut data, rect: r });
        data
    }

    fn circle(cx: f32, cy: f32, rad: f32) -> tiny_skia::Path {
        tiny_skia::PathBuilder::from_circle(cx, cy, rad).expect("circle")
    }

    /// A pixel-aligned square covers its pixels fully and nothing else.
    #[test]
    fn an_aligned_square_is_crisp() {
        let g = geom::rect(4.0, 3.0, Linear::scale(1.0));
        let r = IRect::new(0, 0, 8, 6);
        let c = coverage(&g, (2 * ONE, ONE), r);
        for y in 0..6 {
            for x in 0..8 {
                let inside = (2..6).contains(&x) && (1..4).contains(&y);
                assert_eq!(c[y * 8 + x], if inside { 255 } else { 0 }, "{x},{y}");
            }
        }
    }

    /// Half-pixel edges give half coverage; a quarter-pixel corner gives a quarter.
    #[test]
    fn fractional_edges_cover_their_area() {
        let g = geom::rect(2.0, 2.0, Linear::scale(1.0));
        let r = IRect::new(0, 0, 4, 4);
        let c = coverage(&g, (ONE / 2, ONE / 2), r);
        assert_eq!(c[0], 64); // (0,0): a quarter
        assert_eq!(c[1], 128); // (1,0): half
        assert_eq!(c[5], 255); // (1,1): full
        assert_eq!(c[2], 64); // (2,0): a quarter
    }

    /// The point of the design: any split of the surface into rectangles gives the bytes of the
    /// whole-surface pass, for curves, slants, even-odd and shapes far outside.
    #[test]
    fn any_region_gives_the_whole_surface_bytes() {
        let mut pb = tiny_skia::PathBuilder::new();
        pb.move_to(3.3, 70.1);
        pb.line_to(150.7, 2.2);
        pb.cubic_to(160.0, 90.0, -40.0, 120.0, 90.0, 140.6);
        pb.close();
        pb.push_circle(60.0, 60.0, 33.3);
        let star = pb.finish().expect("path");
        let shapes = [
            geom::from_path(&circle(40.5, 37.25, 29.9), Linear::scale(1.0), false),
            geom::from_path(&star, Linear { a: 0.9, b: 0.3, c: -0.2, d: 1.1 }, false),
            geom::from_path(&star, Linear::scale(1.0), true),
            geom::from_path(&circle(-500.0, 40.0, 530.0), Linear::scale(1.0), false),
        ];
        let whole = IRect::new(0, 0, 160, 150);
        for g in &shapes {
            let anchor = (17 * ONE + 77, 5 * ONE + 3);
            let full = coverage(g, anchor, whole);
            assert!(full.iter().any(|&a| a > 0 && a < 255), "anti-aliased");
            for tile in [7, 13, 16, 64] {
                let mut stitched = vec![0u8; full.len()];
                let mut ty = 0;
                while ty < whole.y1 {
                    let mut tx = 0;
                    while tx < whole.x1 {
                        let r = IRect::new(tx, ty, (tx + tile).min(whole.x1), (ty + tile).min(whole.y1));
                        let part = coverage(g, anchor, r);
                        for y in r.y0..r.y1 {
                            for x in r.x0..r.x1 {
                                stitched[(y * whole.x1 + x) as usize] = part[((y - r.y0) * r.width() + x - r.x0) as usize];
                            }
                        }
                        tx += tile;
                    }
                    ty += tile;
                }
                assert!(stitched == full, "tile {tile}");
            }
        }
    }

    /// Moving a shape by whole pixels moves its coverage, unchanged.
    #[test]
    fn whole_pixel_moves_are_exact() {
        let g = geom::from_path(&circle(20.3, 20.7, 15.1), Linear::scale(1.37), false);
        let a = coverage(&g, (0, 0), IRect::new(0, 0, 60, 60));
        let b = coverage(&g, (5 * ONE, 9 * ONE), IRect::new(5, 9, 65, 69));
        assert!(a == b);
    }

    /// The coverage of a circle matches its area within a fraction of a percent.
    #[test]
    fn coverage_integrates_to_the_area() {
        let g = geom::from_path(&circle(32.0, 32.0, 20.0), Linear::scale(1.0), false);
        let c = coverage(&g, (0, 0), IRect::new(0, 0, 64, 64));
        let sum: f64 = c.iter().map(|&a| a as f64 / 255.0).sum();
        let area = std::f64::consts::PI * 400.0;
        assert!((sum - area).abs() / area < 0.003, "{sum} vs {area}");
    }
}
