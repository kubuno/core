//! Images as a paint: each device pixel samples the image through the inverse of the draw's
//! transform, with tiny-skia's filters (nearest, bilinear, its Mitchell-style bicubic) and pad
//! edges.
//!
//! Sampling happens while a region is rasterised, from the pixel's global position: there is no
//! scaled copy of the image to keep (no memory), only the dirty pixels are sampled, and every
//! region computes the same value for the same pixel.

use std::hash::{Hash, Hasher};

use kubuno_desktop_gfx::Image;

use crate::geom::Fx;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Quality {
    Nearest,
    Bilinear,
    Bicubic,
}

pub struct ImagePaint {
    pub image: Image,
    /// Device pixel -> image pixel (x' = a x + c y + e, y' = b x + d y + f).
    pub inv: [f64; 6],
    pub quality: Quality,
    pub opacity: u8,
    pub hash: u64,
}

#[inline]
fn bicubic_near(t: f32) -> f32 {
    t * (t * ((-21.0 / 18.0) * t + 27.0 / 18.0) + 9.0 / 18.0) + 1.0 / 18.0
}

#[inline]
fn bicubic_far(t: f32) -> f32 {
    (t * t) * ((7.0 / 18.0) * t - 6.0 / 18.0)
}

/// The taps of one axis: first index and weights (unused weights are 0).
#[derive(Clone, Copy)]
struct Taps {
    first: i64,
    w: [f32; 4],
    n: usize,
}

fn taps(u: f64, quality: Quality) -> Taps {
    match quality {
        Quality::Nearest => Taps { first: u.floor() as i64, w: [1.0, 0.0, 0.0, 0.0], n: 1 },
        Quality::Bilinear => {
            let k = (u + 0.5).floor();
            let f = (u + 0.5 - k) as f32;
            Taps { first: k as i64 - 1, w: [1.0 - f, f, 0.0, 0.0], n: 2 }
        }
        Quality::Bicubic => {
            let k = (u + 0.5).floor();
            let f = (u + 0.5 - k) as f32;
            Taps { first: k as i64 - 2, w: [bicubic_far(1.0 - f), bicubic_near(1.0 - f), bicubic_near(f), bicubic_far(f)], n: 4 }
        }
    }
}

impl ImagePaint {
    pub fn new(image: Image, inv: [f64; 6], quality: Quality, opacity: u8) -> Self {
        let mut h = Fx::default();
        image.id().hash(&mut h);
        for v in inv {
            v.to_bits().hash(&mut h);
        }
        quality.hash(&mut h);
        opacity.hash(&mut h);
        Self { image, inv, quality, opacity, hash: h.finish() }
    }

    /// The premultiplied RGBA samples of pixels `x0..x1` of row `y` (global device pixels), before
    /// opacity. `scratch` keeps the column taps of the last span (the rows of a fill share them)
    /// and the vertical pass.
    pub fn row(&self, y: i32, x0: i32, x1: i32, out: &mut Vec<[u8; 4]>, scratch: &mut SampleScratch) {
        out.clear();
        let (w, h) = (self.image.width() as i64, self.image.height() as i64);
        if w == 0 || h == 0 {
            out.resize((x1 - x0) as usize, [0; 4]);
            return;
        }
        let px = self.image.pixels();
        let at = |ix: i64, iy: i64| -> [f32; 4] {
            let (ix, iy) = (ix.clamp(0, w - 1), iy.clamp(0, h - 1));
            let o = ((iy * w + ix) * 4) as usize;
            [px[o] as f32, px[o + 1] as f32, px[o + 2] as f32, px[o + 3] as f32]
        };
        let quantise = |acc: [f32; 4]| {
            let alpha = acc[3].clamp(0.0, 255.0);
            let q = |v: f32| (v.clamp(0.0, alpha) + 0.5) as u8;
            [q(acc[0]), q(acc[1]), q(acc[2]), (alpha + 0.5) as u8]
        };
        let [a, b, c, d, e, f] = self.inv;
        let py = y as f64 + 0.5;
        if b == 0.0 && c == 0.0 {
            // Axis-aligned: separable. The column taps depend on x only (kept for the span), the
            // vertical pass on (y, column) only - so every pixel gets the same value whatever span
            // or region it is computed in.
            let ty = taps(d * py + f, self.quality);
            // Keyed by content (never by address: a later paint may live at the same address).
            let key = (self.hash, x0, x1);
            if scratch.key != key {
                scratch.key = key;
                scratch.xtaps.clear();
                scratch.xtaps.extend((x0..x1).map(|x| taps(a * (x as f64 + 0.5) + e, self.quality)));
            }
            let (Some(first), Some(last)) = (scratch.xtaps.first(), scratch.xtaps.last()) else { return };
            let lo = first.first.min(last.first);
            let hi = first.first.max(last.first) + 4;
            scratch.column.clear();
            for col in lo..hi {
                let mut v = [0.0f32; 4];
                for j in 0..ty.n {
                    let s = at(col, ty.first + j as i64);
                    for k in 0..4 {
                        v[k] += ty.w[j] * s[k];
                    }
                }
                scratch.column.push(v);
            }
            for tx in &scratch.xtaps {
                let mut acc = [0.0f32; 4];
                for i in 0..tx.n {
                    let v = scratch.column[(tx.first + i as i64 - lo) as usize];
                    for k in 0..4 {
                        acc[k] += tx.w[i] * v[k];
                    }
                }
                out.push(quantise(acc));
            }
            return;
        }
        for x in x0..x1 {
            let pxc = x as f64 + 0.5;
            let (tx, ty) = (taps(a * pxc + c * py + e, self.quality), taps(b * pxc + d * py + f, self.quality));
            let mut acc = [0.0f32; 4];
            for j in 0..ty.n {
                let mut rowacc = [0.0f32; 4];
                for i in 0..tx.n {
                    let s = at(tx.first + i as i64, ty.first + j as i64);
                    let wx = tx.w[i];
                    for k in 0..4 {
                        rowacc[k] += wx * s[k];
                    }
                }
                let wy = ty.w[j];
                for k in 0..4 {
                    acc[k] += wy * rowacc[k];
                }
            }
            out.push(quantise(acc));
        }
    }
}

/// Per-thread scratch of [`ImagePaint::row`].
#[derive(Default)]
pub struct SampleScratch {
    key: (u64, i32, i32),
    xtaps: Vec<Taps>,
    column: Vec<[f32; 4]>,
}