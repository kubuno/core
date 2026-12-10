//! Colour glyphs (emoji) for the raster canvas: COLR v0 and v1 (Segoe UI Emoji, Noto Color Emoji with outlines), painted
//! with tiny-skia, and the PNG / BGRA bitmap strikes of `sbix` (Apple Color Emoji) and `CBDT` (older Noto Color Emoji),
//! the strike nearest to the pixel size decoded and scaled into the glyph box.
//!
//! A monochrome glyph is a coverage mask the text brush tints; a colour glyph carries its own
//! colours and must NOT be tinted. The painter itself (layers, gradients, clip glyphs, transforms,
//! composite modes, replayed through skrifa's `ColorPainter`) lives in `kubuno_render_core::color`,
//! shared with the mobile renderer; this module only caches the resulting pixmaps by (font, glyph,
//! pixel size, subpixel phase, foreground colour) and hands them to the canvas as plain images.
//!
//! A font with neither kind of colour draws monochrome, as before.

use std::collections::HashMap;

use kubuno_desktop_gfx::Image;
use kubuno_render_core::color::{self, NormalizedCoord};
use kubuno_render_core::Lru;

/// The memory budget of the colour glyph images.
const COLOR_CACHE_BYTES: usize = 4 << 20;
/// Horizontal subpixel phases per pixel, as for the coverage masks.
use crate::glyphs::SUBPIXEL_STEPS;

/// What a rendered colour glyph is keyed by.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ColorKey {
    font: u64,
    index: u32,
    glyph: u32,
    ppem: u32,
    phase: u8,
    /// The text colour, for the layers that use the foreground (palette entry 0xFFFF).
    fg: [u8; 4],
}

/// A rendered colour glyph: premultiplied RGBA at (`left`, `top`) device pixels from the origin.
#[derive(Clone)]
pub struct ColorGlyph {
    pub image: Image,
    pub left: i32,
    pub top: i32,
}

/// The cache of colour glyphs, and which fonts have any.
pub struct ColorGlyphCache {
    images: Lru<ColorKey, Option<ColorGlyph>>,
    /// Whether the font (id, face index) has colour glyphs (a COLR table or sbix / CBDT strikes), decided once.
    has_colour: HashMap<(u64, u32), bool>,
}

impl Default for ColorGlyphCache {
    fn default() -> Self {
        Self { images: Lru::new(COLOR_CACHE_BYTES), has_colour: HashMap::new() }
    }
}

impl ColorGlyphCache {
    /// The colour rendering of `glyph`, or `None` when the font has no colour layers for it (the
    /// caller then draws the monochrome mask). `fg` is the premultiplied text colour.
    #[allow(clippy::too_many_arguments)]
    pub fn get(
        &mut self,
        font_id: u64,
        data: &[u8],
        index: u32,
        glyph: u32,
        ppem: f32,
        phase: u8,
        coords: &[NormalizedCoord],
        fg: [u8; 4],
    ) -> Option<ColorGlyph> {
        let has = *self.has_colour.entry((font_id, index)).or_insert_with(|| font_has_colour(data, index));
        if !has {
            return None;
        }
        let key = ColorKey { font: font_id, index, glyph, ppem: ppem.to_bits(), phase, fg };
        if let Some(found) = self.images.get(&key) {
            return found.clone();
        }
        let made = render(data, index, glyph, ppem, phase as f32 / SUBPIXEL_STEPS, coords, fg);
        let bytes = made.as_ref().map_or(0, |g| g.image.pixels().len()) + std::mem::size_of::<ColorKey>();
        self.images.insert(key, made.clone(), bytes);
        made
    }

    /// Memory held by the images.
    pub fn bytes(&self) -> usize {
        self.images.bytes()
    }

    /// Drops the images the recent frames did not use.
    pub fn evict_unused(&mut self, ticks: u64) {
        self.images.evict_unused(ticks);
    }

    /// Gives every image back.
    pub fn clear(&mut self) {
        self.images.clear();
    }
}

/// Renders `glyph` of the font as a colour image (COLR layers, else the bitmap strikes), `None` when it has none.
fn render(data: &[u8], index: u32, glyph: u32, ppem: f32, dx: f32, coords: &[NormalizedCoord], fg: [u8; 4]) -> Option<ColorGlyph> {
    let g = color::render_any(data, index, glyph, ppem, dx, coords, fg)?;
    let image = Image::from_premultiplied_rgba(g.width, g.height, g.rgba)?;
    Some(ColorGlyph { image, left: g.left, top: g.top })
}

/// Whether the font draws any glyph in colour: a COLR table, or colour bitmap strikes (`sbix`, `CBDT`; the
/// monochrome `EBDT` strikes do not count).
pub fn font_has_colour(data: &[u8], index: u32) -> bool {
    if color::has_colr(data, index) {
        return true;
    }
    let Ok(font) = skrifa::FontRef::from_index(data, index) else { return false };
    matches!(skrifa::MetadataProvider::bitmap_strikes(&font).format(), Some(skrifa::bitmap::BitmapFormat::Sbix | skrifa::bitmap::BitmapFormat::Cbdt))
}

/// Whether `glyph` of the font has colour layers (COLR v0 or v1).
#[cfg(test)]
pub fn has_color_layers(data: &[u8], index: u32, glyph: u32) -> bool {
    color::has_color_layers(data, index, glyph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use skrifa::{FontRef, MetadataProvider};

    /// The glyph index of `ch` in the system emoji font, with its data.
    fn emoji_font(ch: char) -> Option<(Vec<u8>, u32)> {
        let data = std::fs::read("C:/Windows/Fonts/seguiemj.ttf").ok()?;
        let id = FontRef::new(&data).ok()?.charmap().map(ch)?;
        Some((data, id.to_u32()))
    }

    #[test]
    fn a_colr_glyph_renders_with_several_hues_and_sits_around_its_origin() {
        let Some((data, glyph)) = emoji_font('\u{1F44B}') else { return };
        assert!(has_color_layers(&data, 0, glyph));
        let mut cache = ColorGlyphCache::default();
        let g = cache.get(1, &data, 0, glyph, 32.0, 0, &[], [0, 0, 0, 255]).expect("colour glyph");
        assert!(g.image.width() > 16 && g.image.height() > 16);
        // Above the baseline: the top is negative, the bottom reaches about the baseline.
        assert!(g.top < 0 && g.top + g.image.height() as i32 <= 12, "top {} h {}", g.top, g.image.height());
        let hues: std::collections::HashSet<[u8; 3]> = g.image.pixels().as_chunks::<4>().0.iter().filter(|p| p[3] == 255).map(|p| [p[0] >> 5, p[1] >> 5, p[2] >> 5]).collect();
        assert!(hues.len() > 3, "{} distinct colours", hues.len());
        // The text colour does not enter (this glyph uses no foreground layer): same pixels, and the
        // second lookup is the cached image.
        let again = cache.get(1, &data, 0, glyph, 32.0, 0, &[], [0, 0, 0, 255]).expect("cached");
        assert_eq!(again.image.id(), g.image.id());
        let other = cache.get(1, &data, 0, glyph, 32.0, 0, &[], [255, 0, 0, 255]).expect("other colour");
        assert_eq!(other.image.pixels(), g.image.pixels());
        assert!(cache.bytes() > 0);
    }

    #[test]
    fn a_glyph_without_colour_layers_and_a_font_without_colr_are_left_to_the_mask_path() {
        let ui = kubuno_desktop_fonts::ui_face_for_weight(400).data;
        let mut cache = ColorGlyphCache::default();
        assert!(cache.get(2, ui, 0, 5, 16.0, 0, &[], [0, 0, 0, 255]).is_none());
        let Some((data, _)) = emoji_font('A') else { return };
        // Glyph id 0 (.notdef) has no colour layers.
        assert!(cache.get(3, &data, 0, 0, 16.0, 0, &[], [0, 0, 0, 255]).is_none());
    }

    #[test]
    fn rendering_is_deterministic() {
        let Some((data, glyph)) = emoji_font('\u{1F600}') else { return };
        let a = render(&data, 0, glyph, 40.0, 0.25, &[], [0, 0, 0, 255]).expect("a");
        let b = render(&data, 0, glyph, 40.0, 0.25, &[], [0, 0, 0, 255]).expect("b");
        assert_eq!(a.image.pixels(), b.image.pixels());
        assert_eq!((a.left, a.top), (b.left, b.top));
    }
}

#[cfg(test)]
mod bitmap_tests {
    #[allow(unused_imports)]
    use skrifa::MetadataProvider;

    use super::*;

    #[test]
    fn the_bundled_ui_font_has_no_colour_glyphs() {
        let ui = kubuno_desktop_fonts::ui_face_for_weight(400).data;
        assert!(!font_has_colour(ui, 0));
        assert!(!font_has_colour(&[], 0), "unreadable data is not a colour font");
    }

    /// Apple Color Emoji (sbix, a TrueType collection): the strike nearest to the size is chosen, the image is
    /// scaled into the em box, drawn in colour, and cached.
    #[cfg(target_os = "macos")]
    #[test]
    fn apple_color_emoji_picks_a_strike_and_scales_into_the_em_box() {
        let Ok(data) = std::fs::read("/System/Library/Fonts/Apple Color Emoji.ttc") else { return };
        let font = skrifa::FontRef::from_index(&data, 0).expect("font");
        let glyph = font.charmap().map('\u{1F44D}').expect("thumbs up").to_u32();
        assert!(font_has_colour(&data, 0));
        let mut cache = ColorGlyphCache::default();
        let small = cache.get(7, &data, 0, glyph, 20.0, 0, &[], [0, 0, 0, 255]).expect("20 ppem");
        let large = cache.get(7, &data, 0, glyph, 40.0, 0, &[], [0, 0, 0, 255]).expect("40 ppem");
        // The glyph box follows the em: twice the size, about twice the image.
        let ratio = large.image.height() as f32 / small.image.height() as f32;
        assert!((1.8..2.2).contains(&ratio), "ratio {ratio}");
        // It fits the em box (a little taller than the em at most) and sits on the baseline side.
        assert!(small.image.height() <= 26 && small.image.width() <= 26, "{}x{}", small.image.width(), small.image.height());
        assert!(small.top < 0, "above the baseline: top {}", small.top);
        let coloured = small.image.pixels().as_chunks::<4>().0.iter().any(|p| p[3] == 255 && p[0].max(p[1]).max(p[2]) - p[0].min(p[1]).min(p[2]) > 60);
        assert!(coloured, "drawn in colour");
        let again = cache.get(7, &data, 0, glyph, 20.0, 0, &[], [0, 0, 0, 255]).expect("cached");
        assert_eq!(again.image.id(), small.image.id());
        // Deterministic.
        let a = render(&data, 0, glyph, 20.0, 0.0, &[], [0, 0, 0, 255]).expect("a");
        let b = render(&data, 0, glyph, 20.0, 0.0, &[], [0, 0, 0, 255]).expect("b");
        assert_eq!(a.image.pixels(), b.image.pixels());
    }

    /// Noto Color Emoji (CBDT, or COLR in recent releases), when installed.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn noto_color_emoji_renders_in_colour_when_installed() {
        let Some(data) = ["/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf", "/usr/share/fonts/noto/NotoColorEmoji.ttf", "/usr/share/fonts/google-noto-color-emoji-fonts/Noto-COLRv1.ttf"]
            .iter()
            .find_map(|p| std::fs::read(p).ok())
        else {
            return;
        };
        let font = skrifa::FontRef::new(&data).expect("font");
        let glyph = font.charmap().map('\u{1F44D}').expect("thumbs up").to_u32();
        let g = ColorGlyphCache::default().get(9, &data, 0, glyph, 24.0, 0, &[], [0, 0, 0, 255]).expect("colour glyph");
        assert!(g.image.width() > 8 && g.top < 0);
    }
}
