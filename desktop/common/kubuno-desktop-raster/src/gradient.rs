//! Gradient brushes evaluated per pixel through a 256-entry lookup table.
//!
//! Direct2D's conventions (see `paint`): stops interpolated in straight sRGB, the result
//! premultiplied, clamped past both ends; a radial gradient is a circle squeezed into an ellipse
//! about its centre. A pixel's colour depends only on its global position and the brush, so tiles
//! agree.

use std::hash::Hash;

use kubuno_desktop_gfx::{Brush, Color, GradientStop};

use crate::geom::Fx;

#[derive(Debug)]
enum Kind {
    Linear { x0: f64, y0: f64, dx: f64, dy: f64, inv_len2: f64 },
    Radial { cx: f64, cy: f64, inv_rx: f64, squeeze: f64 },
}

/// A gradient ready to evaluate at device pixels.
#[derive(Debug)]
pub struct Gradient {
    kind: Kind,
    /// Device pixel -> brush space (the inverse of the draw's device transform).
    inv: [f64; 6],
    /// Premultiplied RGBA at t = i / 255.
    lut: Box<[[u8; 4]; 256]>,
    pub hash: u64,
}

/// What a brush becomes: one colour, or a gradient.
pub enum Resolved {
    Solid(Color),
    Gradient(Gradient),
}

fn straight_at(stops: &[&GradientStop], t: f32) -> [f32; 4] {
    let c = |s: &GradientStop| [s.color.r.clamp(0.0, 1.0), s.color.g.clamp(0.0, 1.0), s.color.b.clamp(0.0, 1.0), s.color.a.clamp(0.0, 1.0)];
    let first = stops[0];
    if t <= first.offset {
        return c(first);
    }
    for w in stops.windows(2) {
        let (a, b) = (w[0], w[1]);
        if t <= b.offset {
            let span = b.offset - a.offset;
            let k = if span > 0.0 { (t - a.offset) / span } else { 1.0 };
            let (ca, cb) = (c(a), c(b));
            return [ca[0] + (cb[0] - ca[0]) * k, ca[1] + (cb[1] - ca[1]) * k, ca[2] + (cb[2] - ca[2]) * k, ca[3] + (cb[3] - ca[3]) * k];
        }
    }
    c(stops[stops.len() - 1])
}

/// `brush` drawn through the device transform `(a, b, c, d, e, f)` (x' = a x + c y + e,
/// y' = b x + d y + f); `None` for a gradient without stops.
pub fn resolve(brush: &Brush, device: [f64; 6]) -> Option<Resolved> {
    let (stops, kind) = match brush {
        Brush::Solid(c) => return Some(Resolved::Solid(*c)),
        Brush::Linear { start, end, stops } => {
            let (dx, dy) = ((end.x - start.x) as f64, (end.y - start.y) as f64);
            let len2 = dx * dx + dy * dy;
            let kind = (len2 > 0.0).then_some(Kind::Linear { x0: start.x as f64, y0: start.y as f64, dx, dy, inv_len2: 1.0 / len2 });
            (stops, kind)
        }
        Brush::Radial { center, radius_x, radius_y, stops } => {
            let (rx, ry) = (radius_x.max(0.0) as f64, radius_y.max(0.0) as f64);
            let kind = (rx > 0.0 && ry > 0.0).then_some(Kind::Radial { cx: center.x as f64, cy: center.y as f64, inv_rx: 1.0 / rx, squeeze: rx / ry });
            (stops, kind)
        }
    };
    let mut sorted: Vec<&GradientStop> = stops.iter().collect();
    sorted.sort_by(|a, b| a.offset.total_cmp(&b.offset));
    let last = *sorted.last()?;
    let Some(kind) = kind else {
        // A degenerate gradient shows its last colour, as Direct2D does.
        return Some(Resolved::Solid(last.color));
    };
    let [a, b, c, d, e, f] = device;
    let det = a * d - b * c;
    if det == 0.0 || !det.is_finite() {
        return Some(Resolved::Solid(last.color));
    }
    let inv = [d / det, -b / det, -c / det, a / det, (c * f - d * e) / det, (b * e - a * f) / det];
    let mut lut = Box::new([[0u8; 4]; 256]);
    for (i, slot) in lut.iter_mut().enumerate() {
        let [r, g, bl, al] = straight_at(&sorted, i as f32 / 255.0);
        let q = |v: f32| libm::roundf(v * al * 255.0) as u8;
        *slot = [q(r), q(g), q(bl), libm::roundf(al * 255.0) as u8];
    }
    let mut h = Fx::default();
    for v in inv {
        v.to_bits().hash(&mut h);
    }
    match &kind {
        Kind::Linear { x0, y0, dx, dy, .. } => [0u64, x0.to_bits(), y0.to_bits(), dx.to_bits(), dy.to_bits()].hash(&mut h),
        Kind::Radial { cx, cy, inv_rx, squeeze } => [1u64, cx.to_bits(), cy.to_bits(), inv_rx.to_bits(), squeeze.to_bits()].hash(&mut h),
    }
    lut.hash(&mut h);
    Some(Resolved::Gradient(Gradient { kind, inv, lut, hash: std::hash::Hasher::finish(&h) }))
}

impl Gradient {
    /// The premultiplied RGBA colour at the centre of device pixel (`x`, `y`).
    #[inline]
    pub fn at(&self, x: i32, y: i32) -> [u8; 4] {
        let (px, py) = (x as f64 + 0.5, y as f64 + 0.5);
        let [a, b, c, d, e, f] = self.inv;
        let (lx, ly) = (a * px + c * py + e, b * px + d * py + f);
        let t = match self.kind {
            Kind::Linear { x0, y0, dx, dy, inv_len2 } => ((lx - x0) * dx + (ly - y0) * dy) * inv_len2,
            Kind::Radial { cx, cy, inv_rx, squeeze } => {
                let (qx, qy) = (lx - cx, (ly - cy) * squeeze);
                (qx * qx + qy * qy).sqrt() * inv_rx
            }
        };
        let i = (t.clamp(0.0, 1.0) * 255.0 + 0.5) as usize;
        self.lut[i.min(255)]
    }

    /// Memory held.
    pub fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + 256 * 4
    }
}
