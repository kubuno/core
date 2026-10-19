//! The Direct2D implementation of the Canvas v2 primitives (Windows only), shared by every Direct2D
//! canvas (`D2dCanvas` here, the host `Painter` of `kubuno-desktop-controls`): paths with brushes and
//! pens, opacity/clip layers, transformed images, multi-run text layouts and text metrics. The
//! portable values ([`Brush`], [`Pen`], [`Path`], [`TextLayout`]...) are converted here, at the
//! backend's boundary.
//!
//! [`TransformStack`] is the transform state such a canvas keeps: the scroll offsets it always had
//! (a pure translation, rebuilt exactly as before so nothing moves by a bit) and, on top, the
//! transforms pushed through `Canvas::push_transform`.

use std::cell::{Cell, RefCell};

use kubuno_desktop_gfx::{
    Affine, Brush, Color, FillRule, FontStyle, GradientStop, Image, LineCap, LineJoin, Path, Pen, Point, Rect,
    TextFormat, TextLayout, TextMetrics,
};
use windows::core::{Interface, HSTRING};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D1_GRADIENT_STOP, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::Renderer;

/// `a` then `b` (row vectors, Direct2D's convention: `p' = p * a * b`).
pub fn mul(a: &Matrix3x2, b: &Matrix3x2) -> Matrix3x2 {
    Matrix3x2 {
        M11: a.M11 * b.M11 + a.M12 * b.M21,
        M12: a.M11 * b.M12 + a.M12 * b.M22,
        M21: a.M21 * b.M11 + a.M22 * b.M21,
        M22: a.M21 * b.M12 + a.M22 * b.M22,
        M31: a.M31 * b.M11 + a.M32 * b.M21 + b.M31,
        M32: a.M31 * b.M12 + a.M32 * b.M22 + b.M32,
    }
}

/// A portable affine transform as Direct2D's matrix.
pub fn matrix(t: &Affine) -> Matrix3x2 {
    let [a, b, c, d, e, f] = t.as_coeffs();
    Matrix3x2 { M11: a as f32, M12: b as f32, M21: c as f32, M22: d as f32, M31: e as f32, M32: f as f32 }
}

fn translation(x: f32, y: f32) -> Matrix3x2 {
    Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: x, M32: y }
}

enum Frame {
    Offset(f32, f32),
    Transform(Matrix3x2),
}

/// The transform state of a Direct2D canvas: scroll offsets (`push_offset`) and pushed transforms
/// (`push_transform`), innermost last.
///
/// While no transform is pushed, [`TransformStack::current`] is the pure translation by the summed
/// offsets, built exactly as the canvases always built it (so no pixel moves); with one pushed, the
/// frames are composed innermost first.
#[derive(Default)]
pub struct TransformStack {
    frames: RefCell<Vec<Frame>>,
    transforms: Cell<usize>,
}

impl TransformStack {
    /// The device context's transform for the frames in force, `origin` being the summed offsets.
    pub fn current(&self, origin: (f32, f32)) -> Matrix3x2 {
        if self.transforms.get() == 0 {
            return translation(origin.0, origin.1);
        }
        let mut m = Matrix3x2::identity();
        for frame in self.frames.borrow().iter().rev() {
            let f = match frame {
                Frame::Offset(dx, dy) => translation(*dx, *dy),
                Frame::Transform(t) => *t,
            };
            m = mul(&m, &f);
        }
        m
    }

    pub fn push_offset(&self, dx: f32, dy: f32) {
        self.frames.borrow_mut().push(Frame::Offset(dx, dy));
    }

    pub fn pop_offset(&self) {
        let mut frames = self.frames.borrow_mut();
        if let Some(i) = frames.iter().rposition(|f| matches!(f, Frame::Offset(..))) {
            frames.remove(i);
        }
    }

    pub fn push_transform(&self, t: &Affine) {
        self.frames.borrow_mut().push(Frame::Transform(matrix(t)));
        self.transforms.set(self.transforms.get() + 1);
    }

    pub fn pop_transform(&self) {
        let mut frames = self.frames.borrow_mut();
        if let Some(i) = frames.iter().rposition(|f| matches!(f, Frame::Transform(..))) {
            frames.remove(i);
            self.transforms.set(self.transforms.get().saturating_sub(1));
        }
    }

    /// Whether a transform (not just offsets) is in force.
    pub fn transformed(&self) -> bool {
        self.transforms.get() > 0
    }
}

fn d2d_color(c: &Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F::from(*c)
}

fn v2(p: Point) -> Vector2 {
    Vector2 { X: p.x, Y: p.y }
}

/// The Direct2D brush of `brush`.
pub fn brush(ctx: &ID2D1DeviceContext, brush: &Brush) -> Option<ID2D1Brush> {
    unsafe {
        match brush {
            Brush::Solid(c) => ctx.CreateSolidColorBrush(&d2d_color(c), None).ok().and_then(|b| b.cast().ok()),
            Brush::Linear { start, end, stops } => {
                let collection = gradient_stops(ctx, stops)?;
                let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: v2(*start), endPoint: v2(*end) };
                ctx.CreateLinearGradientBrush(&props, None, &collection).ok().and_then(|b| b.cast().ok())
            }
            Brush::Radial { center, radius_x, radius_y, stops } => {
                let collection = gradient_stops(ctx, stops)?;
                let props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                    center: v2(*center),
                    gradientOriginOffset: Vector2 { X: 0.0, Y: 0.0 },
                    radiusX: radius_x.max(0.0),
                    radiusY: radius_y.max(0.0),
                };
                ctx.CreateRadialGradientBrush(&props, None, &collection).ok().and_then(|b| b.cast().ok())
            }
        }
    }
}

fn gradient_stops(ctx: &ID2D1DeviceContext, stops: &[GradientStop]) -> Option<ID2D1GradientStopCollection1> {
    let list: Vec<D2D1_GRADIENT_STOP> =
        stops.iter().map(|s| D2D1_GRADIENT_STOP { position: s.offset, color: d2d_color(&s.color) }).collect();
    unsafe {
        ctx.CreateGradientStopCollection(
            &list,
            D2D1_COLOR_SPACE_SRGB,
            D2D1_COLOR_SPACE_SRGB,
            D2D1_BUFFER_PRECISION_8BPC_UNORM,
            D2D1_EXTEND_MODE_CLAMP,
            D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
        )
        .ok()
    }
}

fn cap(c: LineCap) -> D2D1_CAP_STYLE {
    match c {
        LineCap::Butt => D2D1_CAP_STYLE_FLAT,
        LineCap::Round => D2D1_CAP_STYLE_ROUND,
        LineCap::Square => D2D1_CAP_STYLE_SQUARE,
    }
}

/// The stroke style of `pen`; `None` for Direct2D's default (solid, flat caps, mitred joins).
pub fn stroke_style(renderer: &Renderer, pen: &Pen) -> Option<ID2D1StrokeStyle> {
    let dashes = pen.dash.as_deref().filter(|d| !d.is_empty());
    let plain = dashes.is_none()
        && pen.start_cap == LineCap::Butt
        && pen.end_cap == LineCap::Butt
        && pen.join == LineJoin::Miter
        && pen.miter_limit == 10.0;
    if plain {
        return None;
    }
    let props = D2D1_STROKE_STYLE_PROPERTIES {
        startCap: cap(pen.start_cap),
        endCap: cap(pen.end_cap),
        dashCap: cap(pen.end_cap),
        lineJoin: match pen.join {
            LineJoin::Miter => D2D1_LINE_JOIN_MITER,
            LineJoin::Round => D2D1_LINE_JOIN_ROUND,
            LineJoin::Bevel => D2D1_LINE_JOIN_BEVEL,
        },
        miterLimit: pen.miter_limit.max(1.0),
        dashStyle: if dashes.is_some() { D2D1_DASH_STYLE_CUSTOM } else { D2D1_DASH_STYLE_SOLID },
        dashOffset: pen.dash_offset,
    };
    let factory: ID2D1Factory = renderer.d2d_factory.cast().ok()?;
    unsafe { factory.CreateStrokeStyle(&props, dashes).ok() }
}

/// Fills `path` on `ctx` (in its current transform).
pub fn fill_path(renderer: &Renderer, ctx: &ID2D1DeviceContext, path: &Path, fill_rule: FillRule, fill: &Brush) {
    let Some(geometry) = crate::renderer::geometry_from_path(&renderer.d2d_factory, path, fill_rule) else { return };
    let Some(b) = brush(ctx, fill) else { return };
    unsafe { ctx.FillGeometry(&geometry, &b, None) };
}

/// Strokes `path` on `ctx` (in its current transform).
pub fn stroke_path(renderer: &Renderer, ctx: &ID2D1DeviceContext, path: &Path, pen: &Pen, stroke: &Brush) {
    let Some(geometry) = crate::renderer::geometry_from_path(&renderer.d2d_factory, path, FillRule::NonZero) else {
        return;
    };
    let Some(b) = brush(ctx, stroke) else { return };
    let style = stroke_style(renderer, pen);
    unsafe { ctx.DrawGeometry(&geometry, &b, pen.width, style.as_ref()) };
}

/// Pushes an opacity layer, clipped to `clip` when given.
pub fn push_layer(renderer: &Renderer, ctx: &ID2D1DeviceContext, opacity: f32, clip: Option<&Path>) {
    let mask: Option<ID2D1Geometry> = clip
        .and_then(|p| crate::renderer::geometry_from_path(&renderer.d2d_factory, p, FillRule::NonZero))
        .and_then(|g| g.cast().ok());
    let params = D2D1_LAYER_PARAMETERS1 {
        contentBounds: D2D_RECT_F {
            left: f32::NEG_INFINITY,
            top: f32::NEG_INFINITY,
            right: f32::INFINITY,
            bottom: f32::INFINITY,
        },
        geometricMask: std::mem::ManuallyDrop::new(mask),
        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
        maskTransform: Matrix3x2::identity(),
        opacity: opacity.clamp(0.0, 1.0),
        opacityBrush: std::mem::ManuallyDrop::new(None),
        layerOptions: D2D1_LAYER_OPTIONS1_NONE,
    };
    unsafe { ctx.PushLayer(&params, None) };
    drop(std::mem::ManuallyDrop::into_inner(params.geometricMask));
}

/// Draws `image` (its `src` part, in image pixels) into `dest`, after `transform` composed onto the
/// context's `current` transform. Restores `current`.
#[allow(clippy::too_many_arguments)]
pub fn draw_image(
    renderer: &Renderer,
    ctx: &ID2D1DeviceContext,
    current: &Matrix3x2,
    image: &Image,
    dest: &Rect,
    src: Option<&Rect>,
    opacity: f32,
    transform: Option<&Affine>,
) {
    let Some(bitmap) = renderer.bitmap(image) else { return };
    let src = src.map(|r| r.d2d());
    unsafe {
        if let Some(t) = transform {
            ctx.SetTransform(&mul(&matrix(t), current));
        }
        ctx.DrawBitmap(
            &bitmap,
            Some(&dest.d2d()),
            opacity.clamp(0.0, 1.0),
            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
            src.as_ref().map(|r| r as *const D2D_RECT_F),
            None,
        );
        if transform.is_some() {
            ctx.SetTransform(current);
        }
    }
}

/// UTF-16 position of byte offset `byte` in `text` (clamped to the text, rounded down to a char).
fn utf16_at(text: &str, byte: usize) -> u32 {
    let mut b = byte.min(text.len());
    while !text.is_char_boundary(b) {
        b -= 1;
    }
    text[..b].encode_utf16().count() as u32
}

/// The DirectWrite layout of `layout`, runs applied (colours are applied when drawing).
pub fn text_layout(renderer: &Renderer, layout: &TextLayout) -> Option<IDWriteTextLayout> {
    let format = renderer.dwrite_format(&layout.format)?;
    let wide: Vec<u16> = layout.text.encode_utf16().collect();
    unsafe {
        let l = renderer
            .dwrite
            .CreateTextLayout(&wide, &format, layout.max_width.max(0.0), layout.max_height.max(0.0))
            .ok()?;
        let _ = l.SetTextAlignment(layout.align.into());
        let _ = l.SetParagraphAlignment(layout.paragraph_align.into());
        if layout.ellipsis {
            if let Ok(sign) = renderer.dwrite.CreateEllipsisTrimmingSign(&format) {
                let trimming =
                    DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
                let _ = l.SetTrimming(&trimming, &sign);
            }
        }
        for run in &layout.runs {
            let start = utf16_at(&layout.text, run.range.start);
            let end = utf16_at(&layout.text, run.range.end);
            if end <= start {
                continue;
            }
            let range = DWRITE_TEXT_RANGE { startPosition: start, length: end - start };
            if let Some(family) = &run.family {
                if crate::renderer::uses_bundled_font(family) {
                    let _ = l.SetFontFamilyName(&HSTRING::from(kubuno_desktop_fonts::UI_FAMILY), range);
                    if let Some(collection) = renderer.bundled_font_collection() {
                        let _ = l.SetFontCollection(&collection, range);
                    }
                } else {
                    let _ = l.SetFontFamilyName(&HSTRING::from(&**family), range);
                }
            }
            if let Some(size) = run.size {
                let _ = l.SetFontSize(size, range);
            }
            if let Some(weight) = run.weight {
                let _ = l.SetFontWeight(DWRITE_FONT_WEIGHT(weight as i32), range);
            }
            if let Some(style) = run.style {
                let _ = l.SetFontStyle(dwrite_style(style), range);
            }
            if run.underline {
                let _ = l.SetUnderline(true, range);
            }
            if run.strikethrough {
                let _ = l.SetStrikethrough(true, range);
            }
        }
        Some(l)
    }
}

pub fn dwrite_style(style: FontStyle) -> DWRITE_FONT_STYLE {
    match style {
        FontStyle::Normal => DWRITE_FONT_STYLE_NORMAL,
        FontStyle::Italic => DWRITE_FONT_STYLE_ITALIC,
        FontStyle::Oblique => DWRITE_FONT_STYLE_OBLIQUE,
    }
}

/// Draws `layout` with its box's top-left at `origin`. Returns the drawn box (for extents).
pub fn draw_text_layout(
    renderer: &Renderer,
    ctx: &ID2D1DeviceContext,
    layout: &TextLayout,
    origin: Point,
    default: &Brush,
) -> Option<Rect> {
    let l = text_layout(renderer, layout)?;
    let default = brush(ctx, default)?;
    unsafe {
        for run in &layout.runs {
            let Some(color) = run.color else { continue };
            let start = utf16_at(&layout.text, run.range.start);
            let end = utf16_at(&layout.text, run.range.end);
            if end <= start {
                continue;
            }
            if let Ok(b) = ctx.CreateSolidColorBrush(&d2d_color(&color), None) {
                let _ = l.SetDrawingEffect(&b, DWRITE_TEXT_RANGE { startPosition: start, length: end - start });
            }
        }
        let mut m = DWRITE_TEXT_METRICS::default();
        let drawn = l
            .GetMetrics(&mut m)
            .ok()
            .map(|_| Rect::new(origin.x + m.left, origin.y + m.top, origin.x + m.left + m.width, origin.y + m.top + m.height));
        ctx.DrawTextLayout(v2(origin), &l, &default, D2D1_DRAW_TEXT_OPTIONS_NONE);
        drawn
    }
}

/// The extent of `layout` in its box: (width, width including trailing whitespace, height).
pub fn measure_text_layout(renderer: &Renderer, layout: &TextLayout) -> (f32, f32, f32) {
    let Some(l) = text_layout(renderer, layout) else { return (0.0, 0.0, 0.0) };
    let mut m = DWRITE_TEXT_METRICS::default();
    // SAFETY: a getter on the layout created above.
    match unsafe { l.GetMetrics(&mut m) } {
        Ok(()) => (m.width, m.widthIncludingTrailingWhitespace, m.height),
        Err(_) => (0.0, 0.0, 0.0),
    }
}

/// The metrics of `text` on one line in `format`: the advance (trailing whitespace included) and line
/// height from a DirectWrite layout, ascent/descent/line gap from the matched font.
pub fn measure_text(renderer: &Renderer, text: &str, format: &TextFormat) -> TextMetrics {
    let mut out = TextMetrics::default();
    let Some(f) = renderer.dwrite_format(format) else { return out };
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        if let Ok(layout) = renderer.dwrite.CreateTextLayout(&wide, &f, 65_536.0, 65_536.0) {
            let mut m = DWRITE_TEXT_METRICS::default();
            if layout.GetMetrics(&mut m).is_ok() {
                out.width = m.widthIncludingTrailingWhitespace;
                out.height = m.height;
            }
        }
        if let Some(fm) = font_metrics(renderer, &f) {
            let k = f.GetFontSize() / fm.designUnitsPerEm.max(1) as f32;
            out.ascent = fm.ascent as f32 * k;
            out.descent = fm.descent as f32 * k;
            out.line_gap = fm.lineGap as f32 * k;
        }
    }
    out
}

unsafe fn font_metrics(renderer: &Renderer, f: &IDWriteTextFormat) -> Option<DWRITE_FONT_METRICS> {
    let collection = match f.GetFontCollection() {
        Ok(c) => c,
        Err(_) => {
            let mut c = None;
            renderer.dwrite.GetSystemFontCollection(&mut c, false).ok()?;
            c?
        }
    };
    let len = f.GetFontFamilyNameLength() as usize;
    let mut name = vec![0u16; len + 1];
    f.GetFontFamilyName(&mut name).ok()?;
    let mut index = 0u32;
    let mut exists = windows::core::BOOL::default();
    collection.FindFamilyName(windows::core::PCWSTR(name.as_ptr()), &mut index, &mut exists).ok()?;
    if !exists.as_bool() {
        return None;
    }
    let family = collection.GetFontFamily(index).ok()?;
    let font = family.GetFirstMatchingFont(f.GetFontWeight(), f.GetFontStretch(), f.GetFontStyle()).ok()?;
    let mut m = DWRITE_FONT_METRICS::default();
    font.GetMetrics(&mut m);
    Some(m)
}

/// The Direct2D geometry of a vector icon layer, built with `factory` from the layer's source data
/// (the parser the icons were always drawn with, arcs as `AddArc`): for a canvas that keeps its own
/// factory (the icon rasterizer of `kubuno-desktop-controls`). [`Renderer::icon_geometry`] caches it.
pub fn icon_layer_geometry(factory: &ID2D1Factory, layer: &crate::IconLayer) -> Option<ID2D1PathGeometry> {
    crate::d2d_path::build_geometry(factory, layer.source)
}

/// Round caps and joins (how Lucide draws every icon), created with `factory`.
pub fn round_stroke_style(factory: &ID2D1Factory) -> Option<ID2D1StrokeStyle> {
    let props = D2D1_STROKE_STYLE_PROPERTIES {
        startCap: D2D1_CAP_STYLE_ROUND,
        endCap: D2D1_CAP_STYLE_ROUND,
        dashCap: D2D1_CAP_STYLE_ROUND,
        lineJoin: D2D1_LINE_JOIN_ROUND,
        miterLimit: 10.0,
        ..Default::default()
    };
    unsafe { factory.CreateStrokeStyle(&props, None).ok() }
}
