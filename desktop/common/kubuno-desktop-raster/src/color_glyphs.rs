//! Colour glyphs (emoji) for the raster canvas: COLR v0 and v1, painted with tiny-skia.
//!
//! A monochrome glyph is a coverage mask the text brush tints; a colour glyph carries its own
//! colours and must NOT be tinted. Its layers (solid fills, linear / radial / sweep gradients,
//! clip glyphs, transforms, composite modes) are replayed by skrifa's `ColorPainter` onto a
//! premultiplied RGBA pixmap, which is cached by (font, glyph, pixel size, subpixel phase,
//! foreground colour) and drawn as a plain image. Everything is computed with the same pure-Rust
//! tiny-skia / skrifa code as the monochrome path, so the pixels are the same on every OS.
//!
//! Fonts with bitmap emoji only (CBDT, sbix) are not handled: they fall back to the monochrome
//! path, as before.

use std::collections::HashMap;

use kubuno_desktop_gfx::Image;
use kubuno_render_core::Lru;
use skrifa::color::{Brush, ColorPainter, CompositeMode, Extend, Transform as FontTransform};
use skrifa::instance::{LocationRef, NormalizedCoord, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::raw::types::BoundingBox;
use skrifa::raw::TableProvider;
use skrifa::{FontRef, GlyphId, MetadataProvider};
use tiny_skia::{BlendMode, Color, FillRule, GradientStop, Mask, Paint, PathBuilder, Pixmap, PixmapPaint, Point, Rect, Shader, SpreadMode, Transform};

use crate::geom::fx_hash;

/// The memory budget of the colour glyph images.
const COLOR_CACHE_BYTES: usize = 4 << 20;
/// The largest side of a colour glyph image, in pixels (a huge size draws monochrome).
const MAX_SIDE: i32 = 1024;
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
    /// Whether the font (id, face index) has a COLR table, decided once.
    has_colr: HashMap<(u64, u32), bool>,
}

impl Default for ColorGlyphCache {
    fn default() -> Self {
        Self { images: Lru::new(COLOR_CACHE_BYTES), has_colr: HashMap::new() }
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
        let has = *self.has_colr.entry((font_id, index)).or_insert_with(|| FontRef::from_index(data, index).is_ok_and(|f| f.colr().is_ok()));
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

/// A skrifa outline as a tiny-skia path, in font units (y up, untouched).
struct UnitPen(PathBuilder);

impl OutlinePen for UnitPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.0.quad_to(cx0, cy0, x, y);
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.0.cubic_to(cx0, cy0, cx1, cy1, x, y);
    }
    fn close(&mut self) {
        self.0.close();
    }
}

fn to_ts(t: &FontTransform) -> Transform {
    Transform::from_row(t.xx, t.yx, t.xy, t.yy, t.dx, t.dy)
}

fn blend_mode(mode: CompositeMode) -> BlendMode {
    match mode {
        CompositeMode::Clear => BlendMode::Clear,
        CompositeMode::Src => BlendMode::Source,
        CompositeMode::Dest => BlendMode::Destination,
        CompositeMode::SrcOver => BlendMode::SourceOver,
        CompositeMode::DestOver => BlendMode::DestinationOver,
        CompositeMode::SrcIn => BlendMode::SourceIn,
        CompositeMode::DestIn => BlendMode::DestinationIn,
        CompositeMode::SrcOut => BlendMode::SourceOut,
        CompositeMode::DestOut => BlendMode::DestinationOut,
        CompositeMode::SrcAtop => BlendMode::SourceAtop,
        CompositeMode::DestAtop => BlendMode::DestinationAtop,
        CompositeMode::Xor => BlendMode::Xor,
        CompositeMode::Plus => BlendMode::Plus,
        CompositeMode::Screen => BlendMode::Screen,
        CompositeMode::Overlay => BlendMode::Overlay,
        CompositeMode::Darken => BlendMode::Darken,
        CompositeMode::Lighten => BlendMode::Lighten,
        CompositeMode::ColorDodge => BlendMode::ColorDodge,
        CompositeMode::ColorBurn => BlendMode::ColorBurn,
        CompositeMode::HardLight => BlendMode::HardLight,
        CompositeMode::SoftLight => BlendMode::SoftLight,
        CompositeMode::Difference => BlendMode::Difference,
        CompositeMode::Exclusion => BlendMode::Exclusion,
        CompositeMode::Multiply => BlendMode::Multiply,
        CompositeMode::HslHue => BlendMode::Hue,
        CompositeMode::HslSaturation => BlendMode::Saturation,
        CompositeMode::HslColor => BlendMode::Color,
        CompositeMode::HslLuminosity => BlendMode::Luminosity,
        _ => BlendMode::SourceOver,
    }
}

fn spread(extend: Extend) -> SpreadMode {
    match extend {
        Extend::Repeat => SpreadMode::Repeat,
        Extend::Reflect => SpreadMode::Reflect,
        _ => SpreadMode::Pad,
    }
}

/// The ink bounds of a colour glyph (union of its clip glyphs, device pixels, y down).
struct Measure<'a> {
    outlines: &'a skrifa::outline::OutlineGlyphCollection<'a>,
    stack: Vec<Transform>,
    bounds: Option<[f32; 4]>,
}

impl ColorPainter for Measure<'_> {
    fn push_transform(&mut self, t: FontTransform) {
        let top = self.stack.last().copied().unwrap_or_default();
        self.stack.push(top.pre_concat(to_ts(&t)));
    }
    fn pop_transform(&mut self) {
        self.stack.pop();
    }
    fn push_clip_glyph(&mut self, glyph_id: GlyphId) {
        let ts = self.stack.last().copied().unwrap_or_default();
        if let Some(b) = glyph_path(self.outlines, glyph_id).and_then(|p| p.transform(ts)).map(|p| p.bounds()) {
            let cur = self.bounds.get_or_insert([b.left(), b.top(), b.right(), b.bottom()]);
            *cur = [cur[0].min(b.left()), cur[1].min(b.top()), cur[2].max(b.right()), cur[3].max(b.bottom())];
        }
    }
    fn push_clip_box(&mut self, _clip_box: BoundingBox<f32>) {}
    fn pop_clip(&mut self) {}
    fn fill(&mut self, _brush: Brush<'_>) {}
    fn push_layer(&mut self, _mode: CompositeMode) {}
    fn pop_layer(&mut self) {}
}

fn glyph_path(outlines: &skrifa::outline::OutlineGlyphCollection<'_>, glyph: GlyphId) -> Option<tiny_skia::Path> {
    let outline = outlines.get(glyph)?;
    let mut pen = UnitPen(PathBuilder::new());
    outline.draw(DrawSettings::unhinted(Size::unscaled(), LocationRef::default()), &mut pen).ok()?;
    pen.0.finish()
}

/// Replays the layers onto a stack of pixmaps.
struct Paint2d<'a> {
    outlines: &'a skrifa::outline::OutlineGlyphCollection<'a>,
    palette: &'a [skrifa::color::Color],
    fg: [u8; 4],
    width: u32,
    height: u32,
    layers: Vec<(Pixmap, CompositeMode)>,
    transforms: Vec<Transform>,
    clips: Vec<Option<Mask>>,
}

impl Paint2d<'_> {
    fn ts(&self) -> Transform {
        self.transforms.last().copied().unwrap_or_default()
    }

    fn clip(&self) -> Option<&Mask> {
        self.clips.last().and_then(|c| c.as_ref())
    }

    /// A palette entry as a colour with `alpha` applied; 0xFFFF is the text colour.
    fn colour(&self, palette_index: u16, alpha: f32) -> Color {
        let (r, g, b, a) = if palette_index == 0xFFFF {
            // The text colour arrives premultiplied.
            let a = self.fg[3] as f32 / 255.0;
            let un = |c: u8| if self.fg[3] == 0 { 0.0 } else { (c as f32 / self.fg[3] as f32).min(1.0) };
            (un(self.fg[0]), un(self.fg[1]), un(self.fg[2]), a)
        } else {
            match self.palette.get(palette_index as usize) {
                Some(c) => (c.red as f32 / 255.0, c.green as f32 / 255.0, c.blue as f32 / 255.0, c.alpha as f32 / 255.0),
                None => (0.0, 0.0, 0.0, 1.0),
            }
        };
        Color::from_rgba(r, g, b, (a * alpha).clamp(0.0, 1.0)).unwrap_or(Color::TRANSPARENT)
    }

    fn stops(&self, stops: &[skrifa::color::ColorStop]) -> Vec<GradientStop> {
        stops.iter().map(|s| GradientStop::new(s.offset.clamp(0.0, 1.0), self.colour(s.palette_index, s.alpha))).collect()
    }

    fn shader(&self, brush: &Brush<'_>) -> Option<Shader<'static>> {
        let ts = self.ts();
        let pt = |p: skrifa::raw::types::Point<f32>| Point::from_xy(p.x, p.y);
        match brush {
            Brush::Solid { palette_index, alpha } => Some(Shader::SolidColor(self.colour(*palette_index, *alpha))),
            Brush::LinearGradient { p0, p1, color_stops, extend } => {
                tiny_skia::LinearGradient::new(pt(*p0), pt(*p1), self.stops(color_stops), spread(*extend), ts)
            }
            Brush::RadialGradient { c0, r0, c1, r1, color_stops, extend } => {
                tiny_skia::RadialGradient::new(pt(*c0), *r0, pt(*c1), *r1, self.stops(color_stops), spread(*extend), ts)
            }
            Brush::SweepGradient { c0, start_angle, end_angle, color_stops, extend } => {
                // COLR angles are counter-clockwise degrees in a y-up space; the font transform
                // already flips y, so the angle is used as is.
                tiny_skia::SweepGradient::new(pt(*c0), *start_angle, *end_angle, self.stops(color_stops), spread(*extend), ts)
            }
        }
    }
}

impl ColorPainter for Paint2d<'_> {
    fn push_transform(&mut self, t: FontTransform) {
        let top = self.ts();
        self.transforms.push(top.pre_concat(to_ts(&t)));
    }

    fn pop_transform(&mut self) {
        if self.transforms.len() > 1 {
            self.transforms.pop();
        }
    }

    fn push_clip_glyph(&mut self, glyph_id: GlyphId) {
        let mut next = self.clip().cloned();
        let ts = self.ts();
        match glyph_path(self.outlines, glyph_id) {
            Some(path) => match &mut next {
                Some(mask) => mask.intersect_path(&path, FillRule::Winding, true, ts),
                None => {
                    if let Some(mut mask) = Mask::new(self.width, self.height) {
                        mask.fill_path(&path, FillRule::Winding, true, ts);
                        next = Some(mask);
                    }
                }
            },
            // An empty clip glyph clips everything away.
            None => next = Mask::new(self.width, self.height),
        }
        self.clips.push(next);
    }

    fn push_clip_box(&mut self, b: BoundingBox<f32>) {
        let mut next = self.clip().cloned();
        let ts = self.ts();
        if let Some(path) = Rect::from_ltrb(b.x_min, b.y_min, b.x_max, b.y_max).map(PathBuilder::from_rect) {
            match &mut next {
                Some(mask) => mask.intersect_path(&path, FillRule::Winding, true, ts),
                None => {
                    if let Some(mut mask) = Mask::new(self.width, self.height) {
                        mask.fill_path(&path, FillRule::Winding, true, ts);
                        next = Some(mask);
                    }
                }
            }
        }
        self.clips.push(next);
    }

    fn pop_clip(&mut self) {
        self.clips.pop();
    }

    fn fill(&mut self, brush: Brush<'_>) {
        let Some(shader) = self.shader(&brush) else { return };
        let Some(rect) = Rect::from_xywh(0.0, 0.0, self.width as f32, self.height as f32) else { return };
        let paint = Paint { shader, anti_alias: false, ..Paint::default() };
        let mask = self.clips.last().and_then(|c| c.as_ref()).cloned();
        if let Some((layer, _)) = self.layers.last_mut() {
            layer.fill_rect(rect, &paint, Transform::identity(), mask.as_ref());
        }
    }

    fn push_layer(&mut self, mode: CompositeMode) {
        if let Some(layer) = Pixmap::new(self.width, self.height) {
            self.layers.push((layer, mode));
        }
    }

    fn pop_layer(&mut self) {
        if self.layers.len() < 2 {
            return;
        }
        if let Some((layer, mode)) = self.layers.pop() {
            let paint = PixmapPaint { blend_mode: blend_mode(mode), ..PixmapPaint::default() };
            if let Some((below, _)) = self.layers.last_mut() {
                below.draw_pixmap(0, 0, layer.as_ref(), &paint, Transform::identity(), None);
            }
        }
    }
}

/// Renders `glyph` of the font as a colour image, `None` when it has no COLR layers (or none
/// visible).
fn render(data: &[u8], index: u32, glyph: u32, ppem: f32, dx: f32, coords: &[NormalizedCoord], fg: [u8; 4]) -> Option<ColorGlyph> {
    let font = FontRef::from_index(data, index).ok()?;
    let id = GlyphId::new(glyph);
    let colour = font.color_glyphs().get(id)?;
    let outlines = font.outline_glyphs();
    let upem = font.head().ok()?.units_per_em() as f32;
    if upem <= 0.0 || !ppem.is_finite() || ppem <= 0.0 {
        return None;
    }
    let scale = ppem / upem;
    // Font units (y up) -> device pixels relative to the glyph origin (y down), with the phase.
    let base = Transform::from_row(scale, 0.0, 0.0, -scale, dx, 0.0);
    let location = LocationRef::new(coords);

    let mut measure = Measure { outlines: &outlines, stack: vec![base], bounds: None };
    colour.paint(location, &mut measure).ok()?;
    let b = measure.bounds?;
    // One pixel of margin for the anti-aliased edge.
    let left = libm::floorf(b[0]) as i32 - 1;
    let top = libm::floorf(b[1]) as i32 - 1;
    let right = libm::ceilf(b[2]) as i32 + 1;
    let bottom = libm::ceilf(b[3]) as i32 + 1;
    let (width, height) = (right - left, bottom - top);
    if width <= 0 || height <= 0 || width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    let (width, height) = (width as u32, height as u32);

    let palettes = font.color_palettes();
    let palette = palettes.get(0);
    let origin = base.post_translate(-left as f32, -top as f32);
    let mut painter = Paint2d {
        outlines: &outlines,
        palette: palette.as_ref().map_or(&[], |p| p.colors()),
        fg,
        width,
        height,
        layers: vec![(Pixmap::new(width, height)?, CompositeMode::SrcOver)],
        transforms: vec![origin],
        clips: vec![None],
    };
    colour.paint(location, &mut painter).ok()?;
    // Unbalanced layers (a malformed glyph) are folded down.
    while painter.layers.len() > 1 {
        painter.pop_layer();
    }
    let (pixmap, _) = painter.layers.pop()?;
    // tiny-skia pixmaps are premultiplied RGBA8, the image format of the canvas.
    let image = Image::from_premultiplied_rgba(width, height, pixmap.take())?;
    Some(ColorGlyph { image, left, top })
}

/// Whether `glyph` of the font has colour layers (COLR v0 or v1).
#[cfg(test)]
pub fn has_color_layers(data: &[u8], index: u32, glyph: u32) -> bool {
    FontRef::from_index(data, index).ok().is_some_and(|f| f.color_glyphs().get(GlyphId::new(glyph)).is_some())
}

#[allow(dead_code)]
fn _hash_is_available(k: &ColorKey) -> u64 {
    fx_hash(k)
}

#[cfg(test)]
mod tests {
    use super::*;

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
