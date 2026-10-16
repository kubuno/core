//! The web's layered `box-shadow`, evaluated per pixel and cached.
//!
//! The Direct2D backend approximates each CSS layer with up to 96 concentric rounded rects whose
//! alphas stack (`themes::shape::shadow_rings`). Filling those rings on the CPU costs ~55 ms for the
//! parity sheet at 2560 x 1600, so this backend evaluates the limit those rings converge to instead:
//! a ring at offset `d` from the shape is exactly the level set `sd(p) = d` of the rounded rect's
//! signed distance, and the stacked opacity of every ring enclosing a point is the layer's smooth
//! profile at that point's distance.
//!
//! The resulting coverage depends only on the shape's size, radius, layers, scale and sub-pixel
//! phase, so it is cached under that key (PORTABLE-DESKTOP.md 4.4, shadow cache): a repainted frame
//! only blends. Arithmetic is plain IEEE (`sqrt` is exactly rounded) and integer blending: identical
//! on every OS.

use kubuno_desktop_gfx::RectExt;
use std::collections::HashMap;
use std::rc::Rc;

use kubuno_drive_desktop_app_controls::themes::shape::ShadowLayer;
use kubuno_drive_desktop_app_controls::Rect;
use tiny_skia::{Mask, Pixmap};

/// Past this many shadows the cache is cleared.
const SHADOW_CACHE_LIMIT: usize = 512;

/// `v / 255` rounded to nearest, for `v` up to 255 * 255 (exact, integer only).
#[inline]
fn div255(v: u32) -> u32 {
    let t = v + 128;
    (t + (t >> 8)) >> 8
}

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

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    /// Width, height, radius, x and y sub-pixel phases, scale - as f32 bits.
    geometry: [u32; 6],
    /// Each layer's dy, blur, spread, opacity as f32 bits.
    layers: Vec<[u32; 4]>,
}

/// A shadow's coverage (0..=255), `width` x `height`, its top-left corner at (`dx`, `dy`) device
/// pixels from the floor of the shape's top-left corner.
pub struct ShadowMap {
    dx: i32,
    dy: i32,
    width: u32,
    height: u32,
    alpha: Vec<u8>,
    /// Per row, the columns [first, last + 1) holding non-zero coverage.
    spans: Vec<(u32, u32)>,
}

#[derive(Default)]
pub struct ShadowCache {
    maps: HashMap<Key, Rc<ShadowMap>>,
}

fn build(w: f32, h: f32, radius: f32, layers: &[ShadowLayer], fx: f32, fy: f32, scale: f32) -> ShadowMap {
    let ramps: Vec<Ramp> = layers.iter().filter_map(|l| Ramp::new(l, w, h)).collect();
    let reach = ramps.iter().map(|r| r.outer).fold(0.0f32, f32::max);
    let (dy_min, dy_max) = ramps.iter().fold((0.0f32, 0.0f32), |(a, b), r| (a.min(r.dy), b.max(r.dy)));
    let pad_l = (reach * scale).ceil() as i32 + 1;
    let pad_t = ((reach - dy_min) * scale).ceil() as i32 + 1;
    let width = ((w * scale).ceil() as i32 + 2 * pad_l + 1).max(1) as u32;
    let height = (((h + reach * 2.0 + dy_max - dy_min) * scale).ceil() as i32 + pad_t + 2).max(1) as u32;
    let (hw, hh) = (w / 2.0, h / 2.0);
    let r = radius.clamp(0.0, hw.min(hh));
    let mut alpha = vec![0u8; (width * height) as usize];
    for j in 0..height as i32 {
        // DIP offset of this pixel centre from the shape's top edge.
        let ly = (j - pad_t) as f32 + 0.5 - fy;
        for i in 0..width as i32 {
            let lx = (i - pad_l) as f32 + 0.5 - fx;
            let qx = lx / scale - hw;
            let mut through = 1.0f32;
            for ramp in &ramps {
                let qy = ly / scale - ramp.dy - hh;
                through *= 1.0 - ramp.alpha(rounded_rect_sd(qx, qy, hw, hh, r));
            }
            alpha[(j * width as i32 + i) as usize] = ((1.0 - through) * 255.0 + 0.5) as u8;
        }
    }
    let spans = alpha
        .chunks_exact(width as usize)
        .map(|row| match (row.iter().position(|&a| a != 0), row.iter().rposition(|&a| a != 0)) {
            (Some(lo), Some(hi)) => (lo as u32, hi as u32 + 1),
            _ => (0, 0),
        })
        .collect();
    ShadowMap { dx: -pad_l, dy: -pad_t, width, height, alpha, spans }
}

impl ShadowCache {
    /// Blends the shadow of `rect` (DIP, already offset) with corner `radius` into `pixmap`, through
    /// the clip `mask`. `scale` maps DIP to device pixels.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        pixmap: &mut Pixmap,
        mask: Option<&Mask>,
        rect: &Rect,
        radius: f32,
        layers: &[ShadowLayer],
        colour: (f32, f32, f32),
        scale: f32,
    ) {
        let (w, h) = (rect.width(), rect.height());
        if w <= 0.0 || h <= 0.0 || layers.is_empty() {
            return;
        }
        let (ox, oy) = (rect.left * scale, rect.top * scale);
        let (bx, by) = (ox.floor(), oy.floor());
        let (fx, fy) = (ox - bx, oy - by);
        let key = Key {
            geometry: [w.to_bits(), h.to_bits(), radius.to_bits(), fx.to_bits(), fy.to_bits(), scale.to_bits()],
            layers: layers.iter().map(|l| [l.dy.to_bits(), l.blur.to_bits(), l.spread.to_bits(), l.opacity.to_bits()]).collect(),
        };
        if !self.maps.contains_key(&key) && self.maps.len() >= SHADOW_CACHE_LIMIT {
            self.maps.clear();
        }
        let map = self.maps.entry(key).or_insert_with(|| Rc::new(build(w, h, radius, layers, fx, fy, scale))).clone();

        let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        let (sr, sg, sb) = (q(colour.0), q(colour.1), q(colour.2));
        let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
        let clip = mask.map(|m| m.data());
        let data = pixmap.data_mut();
        let (x0, y0) = (bx as i32 + map.dx, by as i32 + map.dy);
        // The part of the map that lands on the pixmap.
        let (i0, i1) = ((-x0).max(0), (pw - x0).min(map.width as i32));
        if i0 >= i1 {
            return;
        }
        for j in 0..map.height as i32 {
            let y = y0 + j;
            if y < 0 || y >= ph {
                continue;
            }
            let row = &map.alpha[(j * map.width as i32) as usize..((j + 1) * map.width as i32) as usize];
            let (lo, hi) = map.spans[j as usize];
            let (from, to) = ((lo as i32).max(i0), (hi as i32).min(i1));
            if from >= to {
                continue;
            }
            let base = (y * pw + x0) as usize;
            for i in from..to {
                let mut a = row[i as usize] as u32;
                if a == 0 {
                    continue;
                }
                let idx = base + i as usize;
                if let Some(c) = clip {
                    a = div255(a * c[idx] as u32);
                    if a == 0 {
                        continue;
                    }
                }
                let inv = 255 - a;
                let p = &mut data[idx * 4..idx * 4 + 4];
                p[0] = (div255(sr * a) + div255(p[0] as u32 * inv)).min(255) as u8;
                p[1] = (div255(sg * a) + div255(p[1] as u32 * inv)).min(255) as u8;
                p[2] = (div255(sb * a) + div255(p[2] as u32 * inv)).min(255) as u8;
                p[3] = (a + div255(p[3] as u32 * inv)).min(255) as u8;
            }
        }    }
}
