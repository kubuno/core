//! A version-neutral glyph coverage cache.
//!
//! A glyph is rasterised once per (font, glyph id, pixel size, horizontal subpixel phase): the
//! CALLER reads the outline with its own font stack and fills it anti-aliased into an 8-bit coverage
//! mask ([`GlyphMask`]); this module keys that mask, keeps it within a byte budget and evicts the
//! least-recently-used ones, so the cost of a frame of text no longer depends on the outline
//! complexity. It depends on no graphics or font library on purpose, so the desktop and the mobile
//! renderer - which pin different `tiny-skia` / `skrifa` versions - share the one cache.
//!
//! Baselines are snapped to whole device pixels (as Direct2D snaps text vertically); horizontal
//! positions keep a quarter-pixel phase, so advances accumulate exactly.

use std::sync::Arc;

use crate::lru::Lru;

/// Horizontal subpixel phases per pixel.
pub const SUBPIXEL_STEPS: f32 = 4.0;

/// The glyph masks' memory budget (a UI uses a few hundred masks of a few hundred bytes).
pub const GLYPH_CACHE_BYTES: usize = 2 << 20;

/// What a glyph mask is keyed by. The caller fills `ppem`/`skew` from the `f32` bit patterns so the
/// key stays a plain hashable value (and so [`crate::fx_hash`] of it is the same on every OS).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub font: u64,
    pub index: u32,
    pub glyph: u32,
    /// Pixel size, as `f32` bits.
    pub ppem: u32,
    /// Horizontal subpixel phase, `0..SUBPIXEL_STEPS`.
    pub phase: u8,
    /// Synthetic skew for a missing italic, as `f32` bits (0 when none).
    pub skew: u32,
}

/// A glyph under any linear transform (rotated, sheared, unequally scaled text): its 2x2 matrix in
/// 1/4096 steps and its subpixel phase in both directions.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TransformedKey {
    pub font: u64,
    pub index: u32,
    pub glyph: u32,
    pub size: u32,
    pub skew: u32,
    pub matrix: [i32; 4],
    pub phase: (u8, u8),
}

/// A rasterised glyph: coverage (0..=255) in a `width` x `height` box whose top-left corner sits at
/// (`left`, `top`) device pixels from the glyph origin on the baseline. `hash` identifies the
/// mask's content (the key it was rasterised from).
pub struct GlyphMask {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub coverage: Vec<u8>,
    pub hash: u64,
}

impl GlyphMask {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.coverage.capacity()
    }
}

/// The glyph masks, shared (`Arc`) with the frame, within [`GLYPH_CACHE_BYTES`].
pub struct GlyphCache {
    masks: Lru<GlyphKey, Option<Arc<GlyphMask>>>,
    transformed: Lru<TransformedKey, Option<Arc<GlyphMask>>>,
    /// Statistics for the parity report.
    pub hits: u64,
    pub misses: u64,
}

impl Default for GlyphCache {
    fn default() -> Self {
        Self { masks: Lru::new(GLYPH_CACHE_BYTES), transformed: Lru::new(GLYPH_CACHE_BYTES / 4), hits: 0, misses: 0 }
    }
}

fn size_of(mask: &Option<Arc<GlyphMask>>) -> usize {
    mask.as_ref().map_or(0, |m| m.bytes())
}

impl GlyphCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The mask for `key`, rasterised by `rasterise` on a miss (`None` for an empty glyph, e.g. a
    /// space). `rasterise` sees nothing of this crate: it uses the caller's own font stack and
    /// returns the coverage mask, which is then kept until evicted.
    pub fn get(&mut self, key: GlyphKey, rasterise: impl FnOnce() -> Option<GlyphMask>) -> Option<Arc<GlyphMask>> {
        if let Some(found) = self.masks.get(&key) {
            self.hits += 1;
            return found.clone();
        }
        self.misses += 1;
        let mask = rasterise().map(Arc::new);
        self.masks.insert(key, mask.clone(), size_of(&mask));
        mask
    }

    /// The mask for a transformed `key`, rasterised by `rasterise` on a miss.
    pub fn get_transformed(&mut self, key: TransformedKey, rasterise: impl FnOnce() -> Option<GlyphMask>) -> Option<Arc<GlyphMask>> {
        if let Some(found) = self.transformed.get(&key) {
            self.hits += 1;
            return found.clone();
        }
        self.misses += 1;
        let mask = rasterise().map(Arc::new);
        self.transformed.insert(key, mask.clone(), size_of(&mask));
        mask
    }

    /// Memory held by the masks.
    pub fn bytes(&self) -> usize {
        self.masks.bytes() + self.transformed.bytes()
    }

    /// Drops the masks the recent frames did not use (`ticks` lookups ago).
    pub fn evict_unused(&mut self, ticks: u64) {
        self.masks.evict_unused(ticks);
        self.transformed.evict_unused(ticks);
    }

    /// Gives every mask back.
    pub fn clear(&mut self) {
        self.masks.clear();
        self.transformed.clear();
    }
}
