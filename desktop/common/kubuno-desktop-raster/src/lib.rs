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
pub mod compare;
mod glyphs;
mod images;
mod paint;
mod shadow;
mod sysfonts;
mod text;

pub use canvas::{clip_masks_built, fluent_glyph_icon, RasterCanvas, RasterContext};
pub use images::{set_icon_hooks, IconHooks};
pub use sysfonts::SystemFontIndex;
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

    /// The faces and synthesis the runs of `text` in `format` are shaped with: (font weight from the
    /// face's OS/2 table, synthetic skew in degrees).
    fn shaped_with(format: &kubuno_desktop_gfx::TextFormat) -> Vec<(u16, Option<f32>)> {
        use skrifa::raw::TableProvider;
        let mut engine = TextEngine::new();
        let layout = engine.layout("Kubuno Documents", format, None);
        let mut out = Vec::new();
        for line in layout.lines() {
            for item in line.items() {
                let parley::PositionedLayoutItem::GlyphRun(run) = item else { continue };
                let font = run.run().font();
                let face = skrifa::FontRef::from_index(font.data.data(), font.index).expect("font");
                let weight = face.os2().expect("OS/2").us_weight_class();
                out.push((weight, run.run().synthesis().skew()));
            }
        }
        out
    }

    /// Owner decision (2026-10-16): Selawik has no medium face, so a medium weight is set in the
    /// Semibold face - never synthesised, never the Regular one.
    #[test]
    fn medium_is_set_in_the_semibold_face() {
        use kubuno_desktop_gfx::{weight, TextFormat};
        for w in [weight::MEDIUM, 550] {
            let runs = shaped_with(&TextFormat::new("Segoe UI Variable Text", 13.5, w));
            assert!(!runs.is_empty() && runs.iter().all(|(face, skew)| *face == 600 && skew.is_none()), "{w}: {runs:?}");
        }
        let regular = shaped_with(&TextFormat::new("Segoe UI Variable Text", 13.5, weight::NORMAL));
        assert!(regular.iter().all(|(face, _)| *face == 400), "{regular:?}");
        let mut engine = TextEngine::new();
        let medium = engine.measure("Kubuno Documents", &TextFormat::new("x", 13.5, weight::MEDIUM));
        let semibold = engine.measure("Kubuno Documents", &TextFormat::new("x", 13.5, weight::SEMI_BOLD));
        assert_eq!(medium, semibold);
    }

    /// Selawik has no italic face either: an italic is the upright face slanted by
    /// `SYNTHETIC_OBLIQUE_DEGREES`, and the canvas shears its outlines.
    #[test]
    fn italics_are_a_synthesised_oblique() {
        use kubuno_desktop_gfx::{weight, FontStyle, TextFormat};
        for style in [FontStyle::Italic, FontStyle::Oblique] {
            for w in [weight::NORMAL, weight::MEDIUM, weight::BOLD] {
                let format = TextFormat::new("Segoe UI Variable Text", 13.5, w).with_style(style);
                let runs = shaped_with(&format);
                let face = kubuno_desktop_fonts::ui_face_for_weight(w).weight;
                assert!(!runs.is_empty(), "{style:?} {w}");
                for (shaped_face, skew) in runs {
                    assert_eq!(shaped_face, face, "{style:?} {w}");
                    assert_eq!(skew, Some(kubuno_desktop_fonts::SYNTHETIC_OBLIQUE_DEGREES), "{style:?} {w}");
                }
            }
        }
        let upright = shaped_with(&TextFormat::new("Segoe UI Variable Text", 13.5, weight::NORMAL));
        assert!(upright.iter().all(|(_, skew)| skew.is_none()));
    }

    /// A synthesised oblique only shears the outlines: the advances, hence the layout, stay those of
    /// the upright face.
    #[test]
    fn an_oblique_keeps_the_upright_advances() {
        use kubuno_desktop_gfx::{weight, FontStyle, TextFormat};
        let mut engine = TextEngine::new();
        let upright = TextFormat::new("Segoe UI Variable Text", 13.5, weight::NORMAL);
        let italic = upright.clone().with_style(FontStyle::Italic);
        assert_eq!(engine.measure("Kubuno", &upright), engine.measure("Kubuno", &italic));
    }

    /// A fallback family (spike S2: the face Japanese is shaped with) registers from file data, and
    /// junk data is refused; text in the UI font is laid out the same with or without it.
    #[test]
    fn a_fallback_font_registers_without_changing_ui_text() {
        let format = kubuno_desktop_gfx::TextFormat::new("Segoe UI Variable Text", 13.5, 400);
        let mut engine = TextEngine::new();
        let before = engine.measure("Kubuno Documents", &format);
        assert!(!engine.add_fallback_font(vec![0; 64]));
        assert!(engine.add_fallback_font(kubuno_desktop_fonts::UI_FACES[0].data.to_vec()));
        assert_eq!(engine.measure("Kubuno Documents", &format), before);
    }

    /// A canvas over a `w` x `h` pixmap at scale 1, cleared to white, handed to `f`; the pixmap after.
    fn paint(w: u32, h: u32, f: impl FnOnce(&RasterCanvas<'_>)) -> tiny_skia::Pixmap {
        use kubuno_drive_desktop_app_controls::{TextFormats, Theme};
        let ctx = RasterContext::new();
        let (theme, formats) = (Theme::light(), TextFormats::new(None));
        let mut pixmap = tiny_skia::Pixmap::new(w, h).expect("pixmap");
        {
            let canvas = RasterCanvas::new(&ctx, &mut pixmap, 1.0, &theme, &formats);
            canvas.clear(kubuno_desktop_gfx::Color::WHITE);
            f(&canvas);
        }
        pixmap
    }

    fn px(p: &tiny_skia::Pixmap, x: u32, y: u32) -> [u8; 4] {
        let c = p.pixel(x, y).expect("pixel");
        [c.red(), c.green(), c.blue(), c.alpha()]
    }

    fn square(l: f64, t: f64, r: f64, b: f64) -> kubuno_desktop_gfx::Path {
        use kurbo::Shape;
        kurbo::Rect::new(l, t, r, b).to_path(0.01)
    }

    const RED: kubuno_desktop_gfx::Color = kubuno_desktop_gfx::Color { r: 1.0, g: 0.0, b: 0.0, a: 1.0 };

    /// Canvas v2: a pushed transform moves what follows, popping it restores the offsets.
    #[test]
    fn transforms_compose_and_pop() {
        use kubuno_desktop_gfx::{Affine, Brush, FillRule};
        use kubuno_drive_desktop_app_controls::Canvas;
        let p = paint(40, 40, |c| {
            c.push_offset(5.0, 0.0);
            c.push_transform(&Affine::translate((10.0, 10.0)));
            c.fill_path(&square(0.0, 0.0, 4.0, 4.0), FillRule::NonZero, &Brush::Solid(RED));
            c.pop_transform();
            c.fill_path(&square(0.0, 30.0, 4.0, 34.0), FillRule::NonZero, &Brush::Solid(RED));
            c.pop_offset();
        });
        assert_eq!(px(&p, 16, 12), [255, 0, 0, 255]);
        assert_eq!(px(&p, 2, 12), [255, 255, 255, 255]);
        assert_eq!(px(&p, 7, 32), [255, 0, 0, 255]);
    }

    /// An opacity layer composites what it holds once, at its opacity, inside its clip.
    #[test]
    fn layers_composite_with_opacity_and_clip() {
        use kubuno_desktop_gfx::{Brush, FillRule};
        use kubuno_drive_desktop_app_controls::Canvas;
        let p = paint(40, 40, |c| {
            c.push_layer(0.5, Some(&square(0.0, 0.0, 20.0, 40.0)));
            c.fill_path(&square(0.0, 0.0, 40.0, 40.0), FillRule::NonZero, &Brush::Solid(RED));
            c.fill_path(&square(0.0, 0.0, 40.0, 40.0), FillRule::NonZero, &Brush::Solid(RED));
            c.pop_layer();
        });
        let inside = px(&p, 10, 10);
        assert_eq!(inside[0], 255);
        assert!((126..=129).contains(&inside[1]), "{inside:?}");
        assert_eq!(px(&p, 30, 10), [255, 255, 255, 255]);
    }

    /// Nested clips intersect: a rounded clip inside a rectangle one cuts at both.
    #[test]
    fn nested_clips_intersect() {
        use kubuno_drive_desktop_app_controls::{Canvas, Rect};
        let p = paint(60, 60, |c| {
            c.push_clip(&Rect::new(0.0, 0.0, 30.0, 60.0));
            c.push_clip_rounded(&Rect::new(10.0, 10.0, 50.0, 50.0), 4.0);
            // Crosses both clips: drawn through their combined mask.
            c.fill_rounded(&Rect::new(0.5, 0.5, 59.5, 59.5), 0.0, &RED);
            c.pop_clip_rounded();
            c.pop_clip();
        });
        assert_eq!(px(&p, 20, 20), [255, 0, 0, 255]);
        assert_eq!(px(&p, 40, 20), [255, 255, 255, 255], "outside the rectangle clip");
        assert_eq!(px(&p, 5, 20), [255, 255, 255, 255], "outside the rounded clip");
    }

    /// A rich text layout is drawn and measured; its runs take their own colour.
    #[test]
    fn text_layouts_draw_and_measure() {
        use kubuno_desktop_gfx::{Brush, Color, Point, TextFormat, TextLayout, TextRun};
        use kubuno_drive_desktop_app_controls::Canvas;
        let format = TextFormat::new("Segoe UI", 16.0, 400);
        let layout = TextLayout::new("Kubuno Kubuno", format, 200.0, 40.0)
            .with_run(TextRun { range: 7..13, color: Some(RED), underline: true, ..Default::default() });
        let mut size = (0.0, 0.0, 0.0);
        let p = paint(220, 40, |c| {
            size = c.measure_text_layout(&layout);
            c.draw_text_layout(&layout, Point::new(0.0, 0.0), &Brush::Solid(Color::BLACK));
        });
        assert!(size.0 > 60.0 && size.2 > 15.0, "{size:?}");
        let (mut dark, mut red) = (0, 0);
        for y in 0..40 {
            for x in 0..220 {
                let c = px(&p, x, y);
                if c[0] < 80 && c[1] < 80 {
                    dark += 1;
                }
                if c[0] > 200 && c[1] < 80 {
                    red += 1;
                }
            }
        }
        assert!(dark > 30 && red > 30, "dark {dark}, red {red}");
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
