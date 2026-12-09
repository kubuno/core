//! The shareable CPU-raster engine of Kubuno (see `Cargo.toml`).
//!
//! It holds the pieces the desktop renderer (`kubuno-desktop-raster`) and the mobile renderer
//! (`kubuno-mobile-render`) have in common, with no dependency on either framework and - crucially -
//! no graphics or font library, so it links cleanly into both workspaces even though they pin
//! different `tiny-skia` / `skrifa` versions:
//!
//! * [`lru`] - a byte-capped least-recently-used cache every per-renderer cache is built on.
//! * [`hash`] - the deterministic `Fx` hash (`libm`-free, pure integer) used for cache keys and
//!   frame-to-frame damage comparison.
//! * [`glyphs`] - a *version-neutral* glyph coverage cache: the caller rasterises a glyph's outline
//!   with its own font stack and hands back an 8-bit coverage mask ([`glyphs::GlyphMask`]); this
//!   crate keys it, caches it within a byte budget and evicts it, so the cost of a frame of text no
//!   longer depends on the outline complexity.
//! * [`color`] (feature `color`, optional) - colour glyphs (emoji): COLR v0 / v1 painted onto tiny-skia, and with feature
//!   `color-bitmap` the CBDT / sbix PNG bitmaps; the one piece of this crate that links skrifa and tiny-skia.
//! * [`bands`] - the deterministic band-parallel scheduler: one process-wide pool, the work handed
//!   out to every core (the calling thread included), each band a disjoint slice of the one frame
//!   buffer. The band boundaries do not depend on the thread count, so a frame gets the same bytes
//!   whether one core or all of them paint it.

#[cfg(feature = "color")]
pub mod color;
pub mod bands;
pub mod glyphs;
pub mod hash;
pub mod lru;

pub use hash::{fx_hash, Fx};
pub use lru::Lru;
