//! Image comparison for the parity report: byte hashes, per-pixel differences, SSIM, per-widget
//! ink bounding boxes, and a heat map of the differences.

use std::path::Path;

/// A straight-alpha RGBA8 image.
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl Rgba {
    pub fn px(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        [self.data[i], self.data[i + 1], self.data[i + 2], self.data[i + 3]]
    }
}

pub fn load_png(path: &Path) -> Result<Rgba, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or("png size")?];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    let src = &buf[..info.buffer_size()];
    let data = match info.color_type {
        png::ColorType::Rgba => src.to_vec(),
        png::ColorType::Rgb => src.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        other => return Err(format!("unsupported PNG colour type {other:?}")),
    };
    Ok(Rgba { width: info.width, height: info.height, data })
}

/// From premultiplied RGBA8 (what both renderers produce) to straight RGBA8, integer rounding.
pub fn unpremultiply(width: u32, height: u32, premul: &[u8]) -> Rgba {
    let mut data = premul.to_vec();
    for p in data.as_chunks_mut::<4>().0 {
        let a = p[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    Rgba { width, height, data }
}

/// FNV-1a 64 - a stable fingerprint of a byte buffer (equal hashes = equal bytes, for the report).
pub fn fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[derive(Debug, Default, Clone)]
pub struct Diff {
    pub pixels: u64,
    /// Pixels with any channel different.
    pub differing: u64,
    /// Pixels whose largest channel difference exceeds 1, 8 and 32.
    pub over_1: u64,
    pub over_8: u64,
    pub over_32: u64,
    pub max_channel: u8,
    /// Mean absolute difference per channel (RGB), 0..255.
    pub mean_abs: f64,
}

impl std::fmt::Display for Diff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pct = |n: u64| 100.0 * n as f64 / self.pixels.max(1) as f64;
        write!(
            f,
            "differing {:.3}% (>1: {:.3}%, >8: {:.3}%, >32: {:.3}%), max channel delta {}, mean |delta| {:.3}",
            pct(self.differing),
            pct(self.over_1),
            pct(self.over_8),
            pct(self.over_32),
            self.max_channel,
            self.mean_abs
        )
    }
}

pub fn diff(a: &Rgba, b: &Rgba) -> Result<Diff, String> {
    if a.width != b.width || a.height != b.height {
        return Err(format!("sizes differ: {}x{} vs {}x{}", a.width, a.height, b.width, b.height));
    }
    let mut d = Diff { pixels: (a.width * a.height) as u64, ..Diff::default() };
    let mut sum = 0u64;
    for (pa, pb) in a.data.as_chunks::<4>().0.iter().zip(b.data.as_chunks::<4>().0) {
        let m = (0..4).map(|k| pa[k].abs_diff(pb[k])).max().unwrap_or(0);
        sum += (0..3).map(|k| pa[k].abs_diff(pb[k]) as u64).sum::<u64>();
        if m > 0 {
            d.differing += 1;
        }
        if m > 1 {
            d.over_1 += 1;
        }
        if m > 8 {
            d.over_8 += 1;
        }
        if m > 32 {
            d.over_32 += 1;
        }
        d.max_channel = d.max_channel.max(m);
    }
    d.mean_abs = sum as f64 / (d.pixels as f64 * 3.0);
    Ok(d)
}

fn luma(p: [u8; 4]) -> f64 {
    0.299 * p[0] as f64 + 0.587 * p[1] as f64 + 0.114 * p[2] as f64
}

/// Mean SSIM on luma over 8x8 windows (stride 4), the usual constants. Restricted to `rect` (device
/// pixels) when given.
pub fn ssim(a: &Rgba, b: &Rgba, rect: Option<(u32, u32, u32, u32)>) -> f64 {
    let (x0, y0, x1, y1) = rect.unwrap_or((0, 0, a.width, a.height));
    let (c1, c2) = ((0.01f64 * 255.0).powi(2), (0.03f64 * 255.0).powi(2));
    let (mut total, mut n) = (0.0, 0u64);
    let mut y = y0;
    while y + 8 <= y1.min(a.height) {
        let mut x = x0;
        while x + 8 <= x1.min(a.width) {
            let (mut ma, mut mb) = (0.0, 0.0);
            let mut va = [0.0f64; 64];
            let mut vb = [0.0f64; 64];
            for j in 0..8 {
                for i in 0..8 {
                    va[j * 8 + i] = luma(a.px(x + i as u32, y + j as u32));
                    vb[j * 8 + i] = luma(b.px(x + i as u32, y + j as u32));
                    ma += va[j * 8 + i];
                    mb += vb[j * 8 + i];
                }
            }
            ma /= 64.0;
            mb /= 64.0;
            let (mut sa, mut sb, mut sab) = (0.0, 0.0, 0.0);
            for k in 0..64 {
                sa += (va[k] - ma).powi(2);
                sb += (vb[k] - mb).powi(2);
                sab += (va[k] - ma) * (vb[k] - mb);
            }
            sa /= 63.0;
            sb /= 63.0;
            sab /= 63.0;
            total += ((2.0 * ma * mb + c1) * (2.0 * sab + c2)) / ((ma * ma + mb * mb + c1) * (sa + sb + c2));
            n += 1;
            x += 4;
        }
        y += 4;
    }
    if n == 0 {
        1.0
    } else {
        total / n as f64
    }
}

/// The bounding box (device pixels, right/bottom exclusive) of the pixels of `rect` that differ
/// from `background` by more than `threshold` on some channel - a widget's "ink".
pub fn ink_box(img: &Rgba, rect: (u32, u32, u32, u32), background: [u8; 4], threshold: u8) -> Option<(u32, u32, u32, u32)> {
    let (x0, y0, x1, y1) = rect;
    let (mut l, mut t, mut r, mut b) = (u32::MAX, u32::MAX, 0, 0);
    for y in y0..y1.min(img.height) {
        for x in x0..x1.min(img.width) {
            let p = img.px(x, y);
            if (0..3).any(|k| p[k].abs_diff(background[k]) > threshold) {
                l = l.min(x);
                t = t.min(y);
                r = r.max(x + 1);
                b = b.max(y + 1);
            }
        }
    }
    (r > l && b > t).then_some((l, t, r, b))
}

/// A heat map of the differences: unchanged pixels at 25 % grey of `a`, changed ones in red,
/// brighter for larger differences.
pub fn heat_map(a: &Rgba, b: &Rgba) -> Vec<u8> {
    let mut out = Vec::with_capacity(a.data.len());
    for (pa, pb) in a.data.as_chunks::<4>().0.iter().zip(b.data.as_chunks::<4>().0) {
        let m = (0..3).map(|k| pa[k].abs_diff(pb[k])).max().unwrap_or(0);
        if m == 0 {
            let g = (luma([pa[0], pa[1], pa[2], 255]) * 0.25 + 150.0) as u8;
            out.extend_from_slice(&[g, g, g, 255]);
        } else {
            let v = (m as u32 * 4).min(255) as u8;
            out.extend_from_slice(&[255, 200 - (v as u32 * 200 / 255) as u8, 0, 255]);
        }
    }
    out
}
