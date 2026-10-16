//! Fill geometry in fixed point: what the scan converter (`scan`) rasterises.
//!
//! A shape is flattened ONCE into straight segments whose end points are 24.8 fixed-point device
//! pixels, relative to an ANCHOR (a fixed-point device position given when the shape is drawn).
//! Everything after that point is integer arithmetic, so the coverage of a pixel depends only on
//! the shape and on the pixel's position on the surface - never on which part of the surface is
//! being rasterised. That is what lets the renderer rasterise any tile, band or strip on its own
//! (and in parallel) and still produce the bytes of a whole-surface render.
//!
//! The anchor also makes the geometry translation-exact: a shape moved by whole device pixels
//! (a scrolled list) is the same geometry with another anchor, hence the same pixels moved.

use std::hash::{Hash, Hasher};

/// Fixed-point fraction bits: 1/256 device pixel.
pub const FRAC_BITS: u32 = 8;
/// One device pixel in fixed point.
pub const ONE: i64 = 1 << FRAC_BITS;

/// Curve flattening tolerance, in device pixels (the largest distance from a curve to its chords).
const FLATTEN_TOLERANCE: f32 = 1.0 / 16.0;
/// At most this many chords per curve (a curve far larger than any screen).
const MAX_CHORDS: u32 = 512;
/// Local coordinates are clamped to this many device pixels (fixed point must stay far from
/// overflow); nothing that large is ever on screen.
const COORD_LIMIT: f32 = 4_000_000.0;

/// A straight edge in fixed point, relative to the anchor. Horizontal edges are dropped (they
/// carry no coverage).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Seg {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

/// A flattened shape (see the module docs).
#[derive(Debug)]
pub struct Geometry {
    pub segs: Vec<Seg>,
    /// Bounding box of every point (fixed point, relative to the anchor): min x, min y, max x, max y.
    pub bbox: [i32; 4],
    pub even_odd: bool,
    /// Content hash (segments, fill rule).
    pub hash: u64,
}

impl Geometry {
    /// Memory held, for the caches' byte budgets.
    pub fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.segs.capacity() * std::mem::size_of::<Seg>()
    }

    /// The device-pixel box (whole pixels) the shape can cover when anchored at `anchor`.
    pub fn pixel_box(&self, anchor: (i64, i64)) -> [i64; 4] {
        let [x0, y0, x1, y1] = self.bbox;
        [
            (x0 as i64 + anchor.0) >> FRAC_BITS,
            (y0 as i64 + anchor.1) >> FRAC_BITS,
            ((x1 as i64 + anchor.0 + ONE - 1) >> FRAC_BITS) + 1,
            ((y1 as i64 + anchor.1 + ONE - 1) >> FRAC_BITS) + 1,
        ]
    }

    pub fn is_empty(&self) -> bool {
        self.segs.is_empty()
    }
}

/// A float device position as fixed point (round half away from zero, NaN as 0).
#[inline]
pub fn to_fixed(v: f64) -> i64 {
    libm::round(v * ONE as f64) as i64
}

#[inline]
fn to_fixed32(v: f32) -> i32 {
    libm::roundf(v.clamp(-COORD_LIMIT, COORD_LIMIT) * ONE as f32) as i32
}

/// The linear part of a device transform: x' = a x + c y, y' = b x + d y (tiny-skia's `sx, ky, kx,
/// sy`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Linear {
    pub a: f32,
    pub b: f32,
    pub c: f32,
    pub d: f32,
}

impl Linear {
    pub fn scale(s: f32) -> Self {
        Self { a: s, b: 0.0, c: 0.0, d: s }
    }

    #[inline]
    pub fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        (self.a * x + self.c * y, self.b * x + self.d * y)
    }

    /// The largest stretch (a stroker's resolution scale).
    pub fn max_scale(&self) -> f32 {
        libm::hypotf(self.a, self.b).max(libm::hypotf(self.c, self.d))
    }

    pub fn bits(&self) -> [u32; 4] {
        [self.a.to_bits(), self.b.to_bits(), self.c.to_bits(), self.d.to_bits()]
    }
}

/// Collects flattened contours as fixed-point segments.
pub struct Builder {
    segs: Vec<Seg>,
    bbox: [i32; 4],
    start: Option<(i32, i32)>,
    last: (i32, i32),
    /// Last point in float device units (curves flatten from it).
    lastf: (f32, f32),
    any: bool,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    pub fn new() -> Self {
        Self { segs: Vec::new(), bbox: [i32::MAX, i32::MAX, i32::MIN, i32::MIN], start: None, last: (0, 0), lastf: (0.0, 0.0), any: false }
    }

    fn note(&mut self, p: (i32, i32)) {
        self.bbox = [self.bbox[0].min(p.0), self.bbox[1].min(p.1), self.bbox[2].max(p.0), self.bbox[3].max(p.1)];
        self.any = true;
    }

    fn edge(&mut self, from: (i32, i32), to: (i32, i32)) {
        if from.1 != to.1 {
            self.segs.push(Seg { x0: from.0, y0: from.1, x1: to.0, y1: to.1 });
        }
    }

    /// Starts a contour at `(x, y)` (device units relative to the anchor), closing the previous one.
    pub fn move_to(&mut self, x: f32, y: f32) {
        self.close();
        let p = (to_fixed32(x), to_fixed32(y));
        self.note(p);
        self.start = Some(p);
        self.last = p;
        self.lastf = (x, y);
    }

    pub fn line_to(&mut self, x: f32, y: f32) {
        if self.start.is_none() {
            self.move_to(self.lastf.0, self.lastf.1);
        }
        let p = (to_fixed32(x), to_fixed32(y));
        self.note(p);
        self.edge(self.last, p);
        self.last = p;
        self.lastf = (x, y);
    }

    /// A quadratic Bézier, flattened into chords within the tolerance.
    pub fn quad_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32) {
        let (x0, y0) = self.lastf;
        let ddx = x0 - 2.0 * x1 + x2;
        let ddy = y0 - 2.0 * y1 + y2;
        let dd = libm::sqrtf(ddx * ddx + ddy * ddy);
        let n = chords(0.25 * dd);
        for i in 1..n {
            let t = i as f32 / n as f32;
            let mt = 1.0 - t;
            let x = mt * mt * x0 + 2.0 * mt * t * x1 + t * t * x2;
            let y = mt * mt * y0 + 2.0 * mt * t * y1 + t * t * y2;
            self.line_to(x, y);
        }
        self.line_to(x2, y2);
    }

    /// A cubic Bézier, flattened into chords within the tolerance (Wang's bound).
    pub fn cubic_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x3: f32, y3: f32) {
        let (x0, y0) = self.lastf;
        let (ax, ay) = (x0 - 2.0 * x1 + x2, y0 - 2.0 * y1 + y2);
        let (bx, by) = (x1 - 2.0 * x2 + x3, y1 - 2.0 * y2 + y3);
        let dd = libm::sqrtf(ax * ax + ay * ay).max(libm::sqrtf(bx * bx + by * by));
        let n = chords(0.75 * dd);
        for i in 1..n {
            let t = i as f32 / n as f32;
            let mt = 1.0 - t;
            let (w0, w1, w2, w3) = (mt * mt * mt, 3.0 * mt * mt * t, 3.0 * mt * t * t, t * t * t);
            self.line_to(w0 * x0 + w1 * x1 + w2 * x2 + w3 * x3, w0 * y0 + w1 * y1 + w2 * y2 + w3 * y3);
        }
        self.line_to(x3, y3);
    }

    /// Closes the open contour (fills are always closed).
    pub fn close(&mut self) {
        if let Some(s) = self.start.take() {
            self.edge(self.last, s);
            self.last = s;
        }
    }

    pub fn finish(mut self, even_odd: bool) -> Geometry {
        self.close();
        let bbox = if self.any { self.bbox } else { [0; 4] };
        let mut h = Fx::default();
        for s in &self.segs {
            s.hash(&mut h);
        }
        even_odd.hash(&mut h);
        bbox.hash(&mut h);
        Geometry { segs: self.segs, bbox, even_odd, hash: h.finish() }
    }
}

/// How many chords keep a curve with second-difference measure `m` within the tolerance.
fn chords(m: f32) -> u32 {
    if m.is_nan() || m <= 0.0 {
        return 1;
    }
    let n = libm::ceilf(libm::sqrtf(m / FLATTEN_TOLERANCE));
    (n as u32).clamp(1, MAX_CHORDS)
}

/// `path` (local units) through the linear map `l`, flattened.
pub fn from_path(path: &tiny_skia::Path, l: Linear, even_odd: bool) -> Geometry {
    let mut b = Builder::new();
    for seg in path.segments() {
        match seg {
            tiny_skia::PathSegment::MoveTo(p) => {
                let (x, y) = l.apply(p.x, p.y);
                b.move_to(x, y);
            }
            tiny_skia::PathSegment::LineTo(p) => {
                let (x, y) = l.apply(p.x, p.y);
                b.line_to(x, y);
            }
            tiny_skia::PathSegment::QuadTo(p1, p2) => {
                let (x1, y1) = l.apply(p1.x, p1.y);
                let (x2, y2) = l.apply(p2.x, p2.y);
                b.quad_to(x1, y1, x2, y2);
            }
            tiny_skia::PathSegment::CubicTo(p1, p2, p3) => {
                let (x1, y1) = l.apply(p1.x, p1.y);
                let (x2, y2) = l.apply(p2.x, p2.y);
                let (x3, y3) = l.apply(p3.x, p3.y);
                b.cubic_to(x1, y1, x2, y2, x3, y3);
            }
            tiny_skia::PathSegment::Close => b.close(),
        }
    }
    b.finish(even_odd)
}

/// A rectangle `w` x `h` (local units) from the anchor, through `l`.
pub fn rect(w: f32, h: f32, l: Linear) -> Geometry {
    let mut b = Builder::new();
    let p = [l.apply(0.0, 0.0), l.apply(w, 0.0), l.apply(w, h), l.apply(0.0, h)];
    b.move_to(p[0].0, p[0].1);
    for q in &p[1..] {
        b.line_to(q.0, q.1);
    }
    b.finish(false)
}

/// A fast, non-cryptographic 64-bit hasher (FxHash's multiply-rotate, with a final avalanche).
/// Display-list and tile hashes use it: they compare one frame with the next, nothing more.
#[derive(Clone, Copy)]
pub struct Fx(u64);

impl Default for Fx {
    fn default() -> Self {
        Self(0x9E37_79B9_7F4A_7C15)
    }
}

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl Fx {
    #[inline]
    pub fn add(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(SEED);
    }
}

impl Hasher for Fx {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for c in chunks {
            self.add(u64::from_le_bytes(*c));
        }
        if !rest.is_empty() {
            let mut v = [0u8; 8];
            v[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(v) ^ ((rest.len() as u64) << 56));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(i as u64);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64);
    }

    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.add(i as u32 as u64);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.add(i as u64);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        // murmur3's fmix64.
        let mut k = self.0;
        k ^= k >> 33;
        k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
        k ^= k >> 33;
        k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        k ^ (k >> 33)
    }
}

/// Hash of anything hashable with [`Fx`].
pub fn fx_hash<T: Hash + ?Sized>(v: &T) -> u64 {
    let mut h = Fx::default();
    v.hash(&mut h);
    h.finish()
}
