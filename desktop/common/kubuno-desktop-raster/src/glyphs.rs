//! Glyph rasterisation for the desktop, over the shared glyph coverage cache.
//!
//! The cache itself - keying, the byte budget and eviction - lives in `kubuno-render-core` and is
//! shared verbatim with the mobile renderer ([`kubuno_render_core::glyphs`]). This module keeps the
//! desktop's own rasterisation (skrifa reads the outline unhinted, tiny-skia fills it anti-aliased
//! into an 8-bit coverage mask) and hands it to the cache as the miss closure, so drawing text is a
//! blend of cached masks - the cost of a frame of text no longer depends on the outline complexity.
//!
//! Baselines are snapped to whole device pixels (as Direct2D snaps text vertically); horizontal
//! positions keep a quarter-pixel phase, so advances accumulate exactly.

use std::sync::Arc;

use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::{FontRef, GlyphId, MetadataProvider};
use tiny_skia::{FillRule, Mask, PathBuilder, Transform};

use crate::geom::fx_hash;

// The cache, the keys, the mask type and the budget constants are the shared ones; re-export what the
// rest of the crate names (`crate::glyphs::GlyphMask`, `SUBPIXEL_STEPS`) so nothing else changes.
pub use kubuno_render_core::glyphs::{GlyphMask, SUBPIXEL_STEPS};
use kubuno_render_core::glyphs::{GlyphCache as CoreCache, GlyphKey, TransformedKey};

/// The desktop's glyph cache: the shared coverage cache plus this crate's skrifa/tiny-skia
/// rasterisation. Its method surface is the one the canvas has always called.
#[derive(Default)]
pub struct GlyphCache {
    inner: CoreCache,
}

impl GlyphCache {
    /// The mask of `glyph` of the font `data`/`index` (`font_id` identifies the data) at `ppem`
    /// pixels, with its origin `phase / SUBPIXEL_STEPS` px right of a pixel boundary. `None` for an
    /// empty glyph (a space).
    #[allow(clippy::too_many_arguments)]
    pub fn get(
        &mut self,
        font_id: u64,
        data: &[u8],
        index: u32,
        glyph: u32,
        ppem: f32,
        phase: u8,
        coords: &[skrifa::instance::NormalizedCoord],
        skew: f32,
    ) -> Option<Arc<GlyphMask>> {
        let key = GlyphKey { font: font_id, index, glyph, ppem: ppem.to_bits(), phase, skew: skew.to_bits() };
        let hash = fx_hash(&key);
        self.inner.get(key, || rasterize(data, index, glyph, ppem, phase as f32 / SUBPIXEL_STEPS, coords, skew, hash))
    }

    /// The mask of `glyph` at `size` units per em under the linear map `matrix` (device pixels per
    /// unit: sx, ky, kx, sy), with its origin at the subpixel `phase` (quarters of a pixel).
    #[allow(clippy::too_many_arguments)]
    pub fn get_transformed(
        &mut self,
        font_id: u64,
        data: &[u8],
        index: u32,
        glyph: u32,
        size: f32,
        coords: &[skrifa::instance::NormalizedCoord],
        skew: f32,
        matrix: [f32; 4],
        phase: (u8, u8),
    ) -> Option<Arc<GlyphMask>> {
        let q = |v: f32| libm::roundf(v * 4096.0) as i32;
        let key = TransformedKey {
            font: font_id,
            index,
            glyph,
            size: size.to_bits(),
            skew: skew.to_bits(),
            matrix: [q(matrix[0]), q(matrix[1]), q(matrix[2]), q(matrix[3])],
            phase,
        };
        let hash = fx_hash(&key);
        self.inner.get_transformed(key, || rasterize_transformed(data, index, glyph, size, coords, skew, matrix, phase, hash))
    }

    /// Memory held by the masks.
    pub fn bytes(&self) -> usize {
        self.inner.bytes()
    }

    /// Cache hits so far (for the parity report).
    pub fn hits(&self) -> u64 {
        self.inner.hits
    }

    /// Cache misses so far (for the parity report).
    pub fn misses(&self) -> u64 {
        self.inner.misses
    }

    /// Drops the masks the recent frames did not use (`ticks` lookups ago).
    pub fn evict_unused(&mut self, ticks: u64) {
        self.inner.evict_unused(ticks);
    }

    /// Gives every mask back.
    pub fn clear(&mut self) {
        self.inner.clear();
    }
}

/// Collects a skrifa outline as a tiny-skia path in pixel units (y down), shifted by `dx` and
/// sheared by `skew` (a synthetic oblique: x += skew * height above the baseline).
struct Pen {
    builder: PathBuilder,
    dx: f32,
    skew: f32,
}

impl Pen {
    fn map(&self, x: f32, y: f32) -> (f32, f32) {
        // Font units are y up; the canvas is y down.
        (x + self.skew * y + self.dx, -y)
    }
}

impl OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.map(x, y);
        self.builder.move_to(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.map(x, y);
        self.builder.line_to(x, y);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        let (cx0, cy0) = self.map(cx0, cy0);
        let (x, y) = self.map(x, y);
        self.builder.quad_to(cx0, cy0, x, y);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        let (cx0, cy0) = self.map(cx0, cy0);
        let (cx1, cy1) = self.map(cx1, cy1);
        let (x, y) = self.map(x, y);
        self.builder.cubic_to(cx0, cy0, cx1, cy1, x, y);
    }

    fn close(&mut self) {
        self.builder.close();
    }
}

/// The outline of `glyph` at `size` units per em (y down, origin on the baseline, sheared by `skew`)
/// - what text drawn under a rotation or a shear is filled from (no cache: such text is rare).
pub fn outline(data: &[u8], index: u32, glyph: u32, size: f32, coords: &[skrifa::instance::NormalizedCoord], skew: f32) -> Option<tiny_skia::Path> {
    let font = FontRef::from_index(data, index).ok()?;
    let outlines = font.outline_glyphs();
    let outline = outlines.get(GlyphId::new(glyph))?;
    let mut pen = Pen { builder: PathBuilder::new(), dx: 0.0, skew };
    outline.draw(DrawSettings::unhinted(Size::new(size), LocationRef::new(coords)), &mut pen).ok()?;
    pen.builder.finish()
}

#[allow(clippy::too_many_arguments)]
fn rasterize(
    data: &[u8],
    index: u32,
    glyph: u32,
    ppem: f32,
    dx: f32,
    coords: &[skrifa::instance::NormalizedCoord],
    skew: f32,
    hash: u64,
) -> Option<GlyphMask> {
    let font = FontRef::from_index(data, index).ok()?;
    let outlines = font.outline_glyphs();
    let outline = outlines.get(GlyphId::new(glyph))?;
    let mut pen = Pen { builder: PathBuilder::new(), dx, skew };
    let settings = DrawSettings::unhinted(Size::new(ppem), LocationRef::new(coords));
    outline.draw(settings, &mut pen).ok()?;
    let path = pen.builder.finish()?;
    let b = path.bounds();
    // One pixel of margin for the anti-aliased edge.
    let left = libm::floorf(b.left()) as i32 - 1;
    let top = libm::floorf(b.top()) as i32 - 1;
    let right = libm::ceilf(b.right()) as i32 + 1;
    let bottom = libm::ceilf(b.bottom()) as i32 + 1;
    let (width, height) = ((right - left).max(1) as u32, (bottom - top).max(1) as u32);
    let mut mask = Mask::new(width, height)?;
    mask.fill_path(&path, FillRule::Winding, true, Transform::from_translate(-left as f32, -top as f32));
    Some(GlyphMask { left, top, width, height, coverage: mask.data().to_vec(), hash })
}

#[allow(clippy::too_many_arguments)]
fn rasterize_transformed(
    data: &[u8],
    index: u32,
    glyph: u32,
    size: f32,
    coords: &[skrifa::instance::NormalizedCoord],
    skew: f32,
    matrix: [f32; 4],
    phase: (u8, u8),
    hash: u64,
) -> Option<GlyphMask> {
    let path = outline(data, index, glyph, size, coords, skew)?;
    let (px, py) = (phase.0 as f32 / SUBPIXEL_STEPS, phase.1 as f32 / SUBPIXEL_STEPS);
    let t = Transform::from_row(matrix[0], matrix[1], matrix[2], matrix[3], px, py);
    let b = path.bounds().transform(t)?;
    let left = libm::floorf(b.left()) as i32 - 1;
    let top = libm::floorf(b.top()) as i32 - 1;
    let (width, height) = (((libm::ceilf(b.right()) as i32 + 1) - left).max(1) as u32, ((libm::ceilf(b.bottom()) as i32 + 1) - top).max(1) as u32);
    let mut mask = Mask::new(width, height)?;
    mask.fill_path(&path, FillRule::Winding, true, t.post_translate(-left as f32, -top as f32));
    Some(GlyphMask { left, top, width, height, coverage: mask.data().to_vec(), hash })
}
