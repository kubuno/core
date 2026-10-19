//! Writing pixels: premultiplied source-over (and its few variants) in integer arithmetic.
//!
//! Every function here works on a [`View`] - a rectangle of a pixel buffer addressed in GLOBAL
//! surface coordinates - and only touches the pixels it is given, so the same op written through
//! different views (tiles, bands, the whole surface) produces the same bytes.
//!
//! The buffer's channel order is a property of the view: RGBA (PNG files, tests) or BGRA (what
//! Windows, X11/Wayland `argb8888` and CoreGraphics' little-endian formats want). Source-over and
//! the other operations used here treat red and blue alike, so writing BGRA is just swapping the
//! source's red and blue on the way in: the result is the RGBA render with its bytes swapped,
//! exactly, and no conversion pass is needed before presenting.

/// `a * b / 255`, rounded to nearest, exact for all `u8` inputs.
#[inline(always)]
pub fn mul255(a: u32, b: u32) -> u32 {
    let t = a * b + 128;
    (t + (t >> 8)) >> 8
}

/// A colour as premultiplied 8-bit RGBA, rounded.
pub fn premul8(c: &kubuno_desktop_gfx::Color) -> [u8; 4] {
    let a = c.a.clamp(0.0, 1.0);
    let q = |v: f32| libm::roundf(v.clamp(0.0, 1.0) * a * 255.0) as u8;
    [q(c.r), q(c.g), q(c.b), libm::roundf(a * 255.0) as u8]
}

/// `rgba` in the view's channel order.
#[inline]
pub fn order(rgba: [u8; 4], bgra: bool) -> [u8; 4] {
    if bgra {
        [rgba[2], rgba[1], rgba[0], rgba[3]]
    } else {
        rgba
    }
}

/// Pixels being written: `data` starts at pixel `origin` (global coordinates), rows `stride`
/// bytes apart.
pub struct View<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
    pub origin: (i32, i32),
    pub bgra: bool,
}

impl View<'_> {
    #[inline]
    pub fn index(&self, x: i32, y: i32) -> usize {
        (y - self.origin.1) as usize * self.stride + (x - self.origin.0) as usize * 4
    }

    /// The bytes of pixels `x0..x1` of row `y`.
    #[inline]
    pub fn row(&mut self, y: i32, x0: i32, x1: i32) -> &mut [u8] {
        let i = self.index(x0, y);
        &mut self.data[i..i + (x1 - x0) as usize * 4]
    }

    /// The pixel rectangle this view actually backs, in global coordinates. Anything drawn outside
    /// it would index past `data`: harmless slack on an over-allocated heap buffer, but a fault on a
    /// page-exact shared-memory mapping (X11 MIT-SHM, Wayland `wl_shm`), so callers clamp to it.
    #[inline]
    pub fn bounds(&self) -> crate::scan::IRect {
        let w = (self.stride / 4) as i32;
        let h = self.data.len().checked_div(self.stride).unwrap_or(0) as i32;
        crate::scan::IRect { x0: self.origin.0, y0: self.origin.1, x1: self.origin.0 + w, y1: self.origin.1 + h }
    }
}

/// A coverage mask over a rectangle (global coordinates), one byte per pixel.
#[derive(Clone, Copy)]
pub struct Coverage<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub origin: (i32, i32),
    /// Per row (when known): where the coverage is not zero and where it is full (see [`MaskRow`]).
    pub rows: &'a [MaskRow],
}

/// What a mask row holds, in global columns: coverage is zero outside `[nz0, nz1)` and 255 on all of
/// `[full0, full1)`. Drawing through the mask skips the first part and needs no mask on the second.
#[derive(Clone, Copy, Debug, Default)]
pub struct MaskRow {
    pub nz0: i32,
    pub nz1: i32,
    pub full0: i32,
    pub full1: i32,
}

impl<'a> Coverage<'a> {
    #[inline]
    pub fn row(&self, y: i32, x0: i32, x1: i32) -> &'a [u8] {
        let i = (y - self.origin.1) as usize * self.stride + (x0 - self.origin.0) as usize;
        &self.data[i..i + (x1 - x0) as usize]
    }
}

/// Calls `f(a, b, mask)` for the parts of pixels `x0..x1` of row `y` that a clip lets through:
/// `mask` is `None` where the clip's coverage is full (or there is no clip) and the coverage of
/// pixels `a..b` elsewhere; parts with zero coverage are skipped. The result of drawing every part
/// is the result of drawing the whole span through the mask (coverage 255 multiplies exactly).
#[inline]
pub fn clip_parts(clip: Option<Coverage<'_>>, y: i32, x0: i32, x1: i32, mut f: impl FnMut(i32, i32, Option<&[u8]>)) {
    let Some(c) = clip else {
        f(x0, x1, None);
        return;
    };
    let Some(m) = c.rows.get((y - c.origin.1) as usize).copied() else {
        f(x0, x1, Some(c.row(y, x0, x1)));
        return;
    };
    let (a, b) = (x0.max(m.nz0), x1.min(m.nz1));
    if a >= b {
        return;
    }
    let (fa, fb) = (a.max(m.full0), b.min(m.full1));
    if fa >= fb {
        f(a, b, Some(c.row(y, a, b)));
        return;
    }
    if a < fa {
        f(a, fa, Some(c.row(y, a, fa)));
    }
    f(fa, fb, None);
    if fb < b {
        f(fb, b, Some(c.row(y, fb, b)));
    }
}

/// Fills a row of pixels with one value.
#[inline]
pub fn fill_row(row: &mut [u8], px: [u8; 4]) {
    let v = u32::from_ne_bytes(px);
    // SAFETY: `align_to_mut` only reinterprets the aligned middle of the slice as `u32` (any bit
    // pattern is a valid `u32`); the unaligned ends are written byte-wise below.
    let (head, mid, tail) = unsafe { row.align_to_mut::<u32>() };
    if head.is_empty() && tail.is_empty() {
        mid.fill(v);
        return;
    }
    // Unaligned buffer (never the case for the allocations used here): plain per-pixel writes.
    for p in row.as_chunks_mut::<4>().0 {
        *p = px;
    }
}

/// `a * b / 255` rounded, on 16-bit lanes (exact for `a, b <= 255`; written so the compiler can
/// vectorise the loops below with plain SSE2 / NEON 16-bit multiplies).
#[inline(always)]
fn mul16(a: u16, b: u16) -> u16 {
    let t = a * b + 128;
    (t + (t >> 8)) >> 8
}

/// Source-over of a constant premultiplied source `s` onto every pixel of `row`.
#[inline]
pub fn over_row(row: &mut [u8], s: [u8; 4]) {
    if s[3] == 255 {
        fill_row(row, s);
        return;
    }
    if s == [0; 4] {
        return;
    }
    let inv = 255 - s[3] as u16;
    let mut pat = [0u16; 16];
    for (j, p) in pat.iter_mut().enumerate() {
        *p = s[j & 3] as u16;
    }
    let (chunks, rest) = row.as_chunks_mut::<16>();
    for ch in chunks {
        for j in 0..16 {
            ch[j] = (pat[j] + mul16(ch[j] as u16, inv)) as u8;
        }
    }
    for (j, v) in rest.iter_mut().enumerate() {
        *v = (pat[j & 3] + mul16(*v as u16, inv)) as u8;
    }
}

/// `c` scaled by coverage `a`.
#[inline(always)]
pub fn scale4(c: [u8; 4], a: u32) -> [u8; 4] {
    if a == 255 {
        return c;
    }
    [mul255(c[0] as u32, a) as u8, mul255(c[1] as u32, a) as u8, mul255(c[2] as u32, a) as u8, mul255(c[3] as u32, a) as u8]
}

/// Source-over of one premultiplied pixel.
#[inline(always)]
pub fn over_px(p: &mut [u8; 4], s: [u8; 4]) {
    let inv = 255 - s[3] as u32;
    if inv == 0 {
        *p = s;
        return;
    }
    for k in 0..4 {
        p[k] = (s[k] as u32 + mul255(p[k] as u32, inv)) as u8;
    }
}

/// Source-over of colour `c` (premultiplied, view order) through per-pixel coverage `cov` times
/// `alpha`.
#[inline]
pub fn over_row_masked(row: &mut [u8], c: [u8; 4], alpha: u8, cov: &[u8]) {
    over_scaled_coverage_row(row, c, cov, None, alpha);
}

/// `dst *= 1 - coverage` (erasing to transparent).
#[inline]
pub fn erase_row(row: &mut [u8], alpha: u8, cov: Option<&[u8]>) {
    match cov {
        None => {
            if alpha == 255 {
                row.fill(0);
                return;
            }
            let inv = 255 - alpha as u32;
            for v in row.iter_mut() {
                *v = mul255(*v as u32, inv) as u8;
            }
        }
        Some(cov) => {
            for (p, &m) in row.as_chunks_mut::<4>().0.iter_mut().zip(cov) {
                let inv = 255 - mul255(alpha as u32, m as u32);
                for v in p.iter_mut() {
                    *v = mul255(*v as u32, inv) as u8;
                }
            }
        }
    }
}

/// Source-over of premultiplied RGBA `src` pixels (a row of an image), times `opacity` and the
/// optional coverage, onto `row`; `bgra` swaps the source's red and blue. Written on 16-bit lanes,
/// four pixels at a time, so the compiler vectorises it.
#[inline]
pub fn over_image_row(row: &mut [u8], src: &[u8], opacity: u8, cov: Option<&[u8]>, bgra: bool) {
    let perm: [usize; 4] = if bgra { [2, 1, 0, 3] } else { [0, 1, 2, 3] };
    let op = opacity as u16;
    let n = (row.len() / 4).min(src.len() / 4);
    let full = n / 4 * 4;
    let factor = |i: usize| -> u16 {
        match cov {
            None => op,
            Some(c) => mul16(op, c[i] as u16),
        }
    };
    {
        let (dst, _) = row[..full * 4].as_chunks_mut::<16>();
        let (srcs, _) = src[..full * 4].as_chunks::<16>();
        for (q, (d, s)) in dst.iter_mut().zip(srcs).enumerate() {
            let i = q * 4;
            let m = [factor(i), factor(i + 1), factor(i + 2), factor(i + 3)];
            if m == [0; 4] {
                continue;
            }
            let mut sv = [0u16; 16];
            for j in 0..16 {
                sv[j] = mul16(s[(j & !3) + perm[j & 3]] as u16, m[j >> 2]);
            }
            for j in 0..16 {
                let inv = 255 - sv[(j & !3) + 3];
                d[j] = (sv[j] + mul16(d[j] as u16, inv)) as u8;
            }
        }
    }
    for i in full..n {
        let m = factor(i);
        if m == 0 {
            continue;
        }
        let o = i * 4;
        let mut sv = [0u16; 4];
        for k in 0..4 {
            sv[k] = mul16(src[o + perm[k]] as u16, m);
        }
        let inv = 255 - sv[3];
        for k in 0..4 {
            row[o + k] = (sv[k] + mul16(row[o + k] as u16, inv)) as u8;
        }
    }
}
/// Source-over of colour `c` (premultiplied, view order) through a coverage row (a glyph, a
/// shadow) and the optional clip coverage.
#[inline]
pub fn over_coverage_row(row: &mut [u8], c: [u8; 4], cov: &[u8], clip: Option<&[u8]>) {
    over_scaled_coverage_row(row, c, cov, clip, 255);
}

/// [`over_coverage_row`] with every coverage scaled by `alpha` first.
#[inline]
pub fn over_scaled_coverage_row(row: &mut [u8], c: [u8; 4], cov: &[u8], clip: Option<&[u8]>, alpha: u8) {
    let alpha = alpha as u16;
    let mut cc = [0u16; 16];
    for (j, v) in cc.iter_mut().enumerate() {
        *v = c[j & 3] as u16;
    }
    let ca = c[3] as u16;
    let n = row.len() / 4;
    let full = n / 4 * 4;
    let (chunks, _) = row[..full * 4].as_chunks_mut::<16>();
    for (q, ch) in chunks.iter_mut().enumerate() {
        let i = q * 4;
        let mut m = [cov[i] as u16, cov[i + 1] as u16, cov[i + 2] as u16, cov[i + 3] as u16];
        if alpha != 255 {
            for v in m.iter_mut() {
                *v = mul16(alpha, *v);
            }
        }
        if let Some(k) = clip {
            for (t, v) in m.iter_mut().enumerate() {
                *v = mul16(*v, k[i + t] as u16);
            }
        }
        if m == [0; 4] {
            continue;
        }
        let mut a = [0u16; 16];
        for j in 0..16 {
            a[j] = m[j >> 2];
        }
        for j in 0..16 {
            let s = mul16(cc[j], a[j]);
            let sa = mul16(ca, a[j]);
            ch[j] = (s + mul16(ch[j] as u16, 255 - sa)) as u8;
        }
    }
    for i in full..n {
        let mut m = cov[i] as u16;
        if alpha != 255 {
            m = mul16(alpha, m);
        }
        if let Some(k) = clip {
            m = mul16(m, k[i] as u16);
        }
        if m == 0 {
            continue;
        }
        let sa = mul16(ca, m);
        for j in 0..4 {
            let v = &mut row[i * 4 + j];
            *v = (mul16(cc[j], m) + mul16(*v as u16, 255 - sa)) as u8;
        }
    }
}

/// Source-over of a layer's pixels (already in the view's order) at `opacity` and coverage.
#[inline]
pub fn composite_row(row: &mut [u8], src: &[u8], opacity: u8, cov: Option<&[u8]>) {
    over_image_row(row, src, opacity, cov, false);
}
