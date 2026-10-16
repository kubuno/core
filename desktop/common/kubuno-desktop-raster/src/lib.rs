//! The portable `Canvas` of the Kubuno desktop (spike S1, docs/PORTABLE-DESKTOP.md 4.4-4.6).
//!
//! * **Raster**: tiny-skia (CPU), the rasteriser the mobile renderer already ships.
//! * **Text**: parley (layout, bidi, line breaking) over fontique (font matching) and harfrust
//!   (shaping), fed ONLY with the bundled UI font (Selawik); glyph outlines from skrifa filled into
//!   a coverage cache.
//! * **Determinism**: every float function goes through libm, glyph blending is integer arithmetic,
//!   no system font or library is consulted - so the same input renders the same bytes on Windows,
//!   Linux and macOS (bit-exact on one CPU architecture).
//!
//! [`RasterContext`] holds what survives between frames (fonts, glyph masks, icon paths);
//! [`RasterCanvas`] is one paint pass into a `tiny_skia::Pixmap` and implements
//! [`kubuno_drive_desktop_app_controls::Canvas`].

mod canvas;
mod glyphs;
mod shadow;
mod text;

pub use canvas::{fluent_glyph_icon, RasterCanvas, RasterContext};
pub use text::TextEngine;
pub use tiny_skia;

/// Encodes a premultiplied RGBA8 buffer as a PNG (straight alpha, as PNG requires), with the same
/// integer un-premultiplication on every OS. No metadata (time, gamma) is written, so equal pixels
/// give equal files.
pub fn encode_png(width: u32, height: u32, premultiplied_rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut straight = premultiplied_rgba.to_vec();
    for px in straight.as_chunks_mut::<4>().0 {
        let a = px[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut px[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Balanced);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(&straight).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bundled faces must register under the one UI family with their real weights, and the
    /// medium weight (no such face) must still resolve.
    #[test]
    fn the_ui_family_shapes_every_weight() {
        let mut engine = TextEngine::new();
        for w in [300u16, 400, 500, 600, 700] {
            let format = kubuno_desktop_gfx::TextFormat::new("Segoe UI Variable Text", 13.5, w);
            assert!(engine.measure("Kubuno Documents", &format) > 50.0, "weight {w}");
        }
        let regular = kubuno_desktop_gfx::TextFormat::new("x", 13.5, 400);
        let bold = kubuno_desktop_gfx::TextFormat::new("x", 13.5, 700);
        assert!(engine.measure("Kubuno Documents", &bold) > engine.measure("Kubuno Documents", &regular));
    }

    /// Prints the family names declared by the bundled files (they key the DirectWrite lookup).
    #[test]
    fn bundled_face_names() {
        use skrifa::MetadataProvider;
        for face in kubuno_desktop_fonts::UI_FACES {
            let font = skrifa::FontRef::new(face.data).expect("font");
            let family: String = font
                .localized_strings(skrifa::string::StringId::FAMILY_NAME)
                .english_or_first()
                .map(|s| s.chars().collect())
                .unwrap_or_default();
            assert_eq!(family, face.family, "{}", face.file);
        }
    }

}
