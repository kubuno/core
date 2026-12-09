//! Colour glyphs (emoji), shared by the desktop raster and the mobile renderer.
//!
//! A monochrome glyph is a coverage mask the text brush tints; a colour glyph carries its own colours and must NOT be
//! tinted. Two kinds exist:
//!
//! * **COLR v0 / v1** (outline layers: solid fills, linear / radial / sweep gradients, clip glyphs, transforms,
//!   composite modes): replayed by skrifa's `ColorPainter` onto a premultiplied RGBA pixmap ([`render_colr`]).
//! * **PNG / BGRA bitmaps** of the `CBDT` (Noto Color Emoji before Android 13) and `sbix` (Apple Color Emoji) tables,
//!   decoded and scaled to the requested size ([`render_bitmap`], feature `color-bitmap`). Placement follows the
//!   tables' bearings; it is exercised by unit tests of the placement maths, not by a real font in this repository.
//!
//! Everything is computed with the same pure-Rust tiny-skia / skrifa code as the monochrome path, so the pixels are the
//! same on every OS. The output is a plain premultiplied RGBA8 buffer ([`ColorGlyphImage`]); caching and drawing it
//! belong to the renderer that owns the canvas.

use skrifa::color::{Brush, ColorPainter, CompositeMode, Extend, Transform as FontTransform};
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::raw::types::BoundingBox;
use skrifa::raw::TableProvider;
use skrifa::{FontRef, GlyphId, MetadataProvider};
use tiny_skia::{BlendMode, Color, FillRule, GradientStop, Mask, Paint, PathBuilder, Pixmap, PixmapPaint, Point, Rect, Shader, SpreadMode, Transform};

pub use skrifa::instance::NormalizedCoord;

/// The largest side of a colour glyph image, in pixels (a huge size draws monochrome).
pub const MAX_SIDE: i32 = 1024;

/// A rendered colour glyph: premultiplied RGBA8 at (`left`, `top`) device pixels from the pen origin (y down, the
/// baseline at y = 0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColorGlyphImage {
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
    pub rgba: Vec<u8>,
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


/// Whether the font (face `index` of `data`) has a COLR table.
pub fn has_colr(data: &[u8], index: u32) -> bool {
    FontRef::from_index(data, index).is_ok_and(|f| f.colr().is_ok())
}

/// Whether `glyph` of the font has colour layers (COLR v0 or v1).
pub fn has_color_layers(data: &[u8], index: u32, glyph: u32) -> bool {
    FontRef::from_index(data, index).ok().is_some_and(|f| f.color_glyphs().get(GlyphId::new(glyph)).is_some())
}

/// Renders `glyph` of the font as a colour image from its COLR layers, `None` when it has none (or none visible).
/// `ppem` is the pixel size, `dx` the horizontal sub-pixel phase (0..1), `fg` the premultiplied text colour used by
/// the layers that paint with the foreground.
pub fn render_colr(data: &[u8], index: u32, glyph: u32, ppem: f32, dx: f32, coords: &[NormalizedCoord], fg: [u8; 4]) -> Option<ColorGlyphImage> {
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
    let left = b[0].floor() as i32 - 1;
    let top = b[1].floor() as i32 - 1;
    let right = b[2].ceil() as i32 + 1;
    let bottom = b[3].ceil() as i32 + 1;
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
    // tiny-skia pixmaps are premultiplied RGBA8.
    Some(ColorGlyphImage { width, height, left, top, rgba: pixmap.take() })
}

/// Where a bitmap glyph lands: `(left, top, scale)` in device pixels from the pen origin (y down), for a bitmap of
/// `width` x `height` px whose strike is `strike_ppem` pixels per em, shown at `ppem`. `bearing_*` are the table's
/// outer bearings, `inner_*` the inner ones (CBDT's bitmap-to-origin offsets), `bottom_left` the sbix convention
/// (the origin is the bitmap's bottom-left corner, offsets from the pen).
#[allow(clippy::too_many_arguments)]
pub fn bitmap_placement(
    width: u32,
    height: u32,
    strike_ppem: f32,
    ppem: f32,
    bearing_x: f32,
    bearing_y: f32,
    inner_x: f32,
    inner_y: f32,
    bottom_left: bool,
) -> (f32, f32, f32) {
    let s = if strike_ppem > 0.0 { ppem / strike_ppem } else { 1.0 };
    if bottom_left {
        (bearing_x * s, -(bearing_y * s + height as f32 * s), s)
    } else {
        // CBDT: the bearings give the bitmap's left edge and its top above the baseline.
        let _ = width;
        (inner_x * s, -inner_y * s, s)
    }
}

/// Renders `glyph` from the PNG / BGRA bitmap strikes of the CBDT or sbix table, scaled to `ppem`; `None` when the font
/// has no bitmap for it.
#[cfg(feature = "color-bitmap")]
pub fn render_bitmap(data: &[u8], index: u32, glyph: u32, ppem: f32) -> Option<ColorGlyphImage> {
    use skrifa::bitmap::{BitmapData, Origin};
    if !ppem.is_finite() || ppem <= 0.0 {
        return None;
    }
    let font = FontRef::from_index(data, index).ok()?;
    let strikes = font.bitmap_strikes();
    let bitmap = strikes.glyph_for_size(Size::new(ppem), GlyphId::new(glyph))?;
    let source = match &bitmap.data {
        BitmapData::Png(png) => Pixmap::decode_png(png).ok()?,
        BitmapData::Bgra(bytes) => {
            let (w, h) = (bitmap.width, bitmap.height);
            if w == 0 || h == 0 || bytes.len() < (w as usize * h as usize * 4) {
                return None;
            }
            // Premultiplied BGRA -> premultiplied RGBA.
            let mut rgba = bytes[..w as usize * h as usize * 4].to_vec();
            for px in rgba.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
            Pixmap::from_vec(rgba, tiny_skia::IntSize::from_wh(w, h)?)?
        }
        BitmapData::Mask(_) => return None,
    };
    let strike_ppem = if bitmap.ppem_y > 0.0 { bitmap.ppem_y } else { bitmap.ppem_x };
    let (left, top, s) = bitmap_placement(
        source.width(),
        source.height(),
        strike_ppem,
        ppem,
        bitmap.bearing_x,
        bitmap.bearing_y,
        bitmap.inner_bearing_x,
        bitmap.inner_bearing_y,
        bitmap.placement_origin == Origin::BottomLeft,
    );
    let (out_w, out_h) = ((source.width() as f32 * s).ceil() as i32, (source.height() as f32 * s).ceil() as i32);
    if out_w <= 0 || out_h <= 0 || out_w > MAX_SIDE || out_h > MAX_SIDE {
        return None;
    }
    let mut out = Pixmap::new(out_w as u32, out_h as u32)?;
    let paint = PixmapPaint { quality: tiny_skia::FilterQuality::Bilinear, ..PixmapPaint::default() };
    out.draw_pixmap(0, 0, source.as_ref(), &paint, Transform::from_scale(s, s), None);
    Some(ColorGlyphImage { width: out_w as u32, height: out_h as u32, left: left.round() as i32, top: top.round() as i32, rgba: out.take() })
}

/// The colour image of `glyph` by whichever table the font has: COLR layers first, then (feature `color-bitmap`) the
/// bitmap strikes. `None` when the font has no colour for the glyph (the caller draws it monochrome).
#[allow(clippy::too_many_arguments)]
pub fn render_any(data: &[u8], index: u32, glyph: u32, ppem: f32, dx: f32, coords: &[NormalizedCoord], fg: [u8; 4]) -> Option<ColorGlyphImage> {
    if let Some(img) = render_colr(data, index, glyph, ppem, dx, coords, fg) {
        return Some(img);
    }
    #[cfg(feature = "color-bitmap")]
    {
        render_bitmap(data, index, glyph, ppem)
    }
    #[cfg(not(feature = "color-bitmap"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A system emoji font, when the machine has one (Windows ships a COLR one).
    fn emoji_font(ch: char) -> Option<(Vec<u8>, u32)> {
        let data = std::fs::read("C:/Windows/Fonts/seguiemj.ttf").ok()?;
        let id = FontRef::new(&data).ok()?.charmap().map(ch)?;
        Some((data, id.to_u32()))
    }

    #[test]
    fn a_colr_glyph_renders_with_several_hues_around_its_origin() {
        let Some((data, glyph)) = emoji_font('\u{1F44B}') else { return };
        assert!(has_colr(&data, 0) && has_color_layers(&data, 0, glyph));
        let g = render_colr(&data, 0, glyph, 32.0, 0.0, &[], [0, 0, 0, 255]).expect("colour glyph");
        assert!(g.width > 16 && g.height > 16);
        assert_eq!(g.rgba.len(), (g.width * g.height * 4) as usize);
        // Above the baseline: the top is negative, the bottom reaches about the baseline.
        assert!(g.top < 0 && g.top + g.height as i32 <= 12, "top {} h {}", g.top, g.height);
        let hues: std::collections::HashSet<[u8; 3]> = g.rgba.as_chunks::<4>().0.iter().filter(|p| p[3] == 255).map(|p| [p[0] >> 5, p[1] >> 5, p[2] >> 5]).collect();
        assert!(hues.len() > 3, "{} distinct colours", hues.len());
        // This glyph uses no foreground layer: the text colour does not enter.
        let other = render_colr(&data, 0, glyph, 32.0, 0.0, &[], [255, 0, 0, 255]).expect("other colour");
        assert_eq!(other.rgba, g.rgba);
    }

    #[test]
    fn rendering_is_deterministic_and_a_glyph_without_layers_is_none() {
        let Some((data, glyph)) = emoji_font('\u{1F600}') else { return };
        let a = render_colr(&data, 0, glyph, 40.0, 0.25, &[], [0, 0, 0, 255]).expect("a");
        let b = render_colr(&data, 0, glyph, 40.0, 0.25, &[], [0, 0, 0, 255]).expect("b");
        assert_eq!(a, b);
        // Glyph id 0 (.notdef) has no colour layers; neither has a missing font.
        assert!(render_colr(&data, 0, 0, 16.0, 0.0, &[], [0, 0, 0, 255]).is_none());
        assert!(render_colr(b"not a font", 0, 1, 16.0, 0.0, &[], [0, 0, 0, 255]).is_none());
        assert!(!has_colr(b"not a font", 0));
        assert!(render_colr(&data, 0, glyph, 0.0, 0.0, &[], [0, 0, 0, 255]).is_none());
    }

    #[test]
    fn bitmap_placement_follows_the_cbdt_and_sbix_conventions() {
        // CBDT: a 136x128 bitmap of a 109 ppem strike shown at 54.5 ppem: half size, bearings halved.
        let (l, t, s) = bitmap_placement(136, 128, 109.0, 54.5, 0.0, 0.0, 4.0, 101.0, false);
        assert_eq!((l, t, s), (2.0, -50.5, 0.5));
        // sbix: bottom-left origin, offsets from the pen: the bitmap's bottom sits `bearing_y` above the baseline.
        let (l, t, s) = bitmap_placement(160, 160, 160.0, 160.0, 3.0, 20.0, 0.0, 0.0, true);
        assert_eq!((l, t, s), (3.0, -180.0, 1.0));
        // A strike without a size is shown unscaled.
        assert_eq!(bitmap_placement(10, 10, 0.0, 12.0, 0.0, 0.0, 0.0, 0.0, false).2, 1.0);
    }
}
