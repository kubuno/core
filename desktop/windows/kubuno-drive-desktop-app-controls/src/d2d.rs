//! The Direct2D implementation of [`Canvas`] (Windows only): the backend the controls have always
//! painted with, now behind the portable trait.
//!
//! It is the same code as `kubuno-desktop-controls`' host `Painter` (same primitives, same pixel
//! snapping, same layered-shadow recipe), with the portable values converted at this boundary:
//! [`Color`] → `D2D1_COLOR_F`, [`TextFormat`] → the renderer's cached `IDWriteTextFormat`,
//! [`Image`] → the renderer's uploaded `ID2D1Bitmap1`, icon paths → cached `ID2D1PathGeometry`.
//! It serves as the reference the portable raster canvas is compared with (spike S1), and as the
//! starting point of the host painter's migration (M1).

use kubuno_desktop_gfx::RectExt;
use std::cell::{Cell, RefCell};

use kubuno_desktop_gfx::{Color, Image, TextAlign, TextFormat};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Direct2D::{
    ID2D1DeviceContext, ID2D1SolidColorBrush, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_PRIMITIVE_BLEND_COPY,
    D2D1_PRIMITIVE_BLEND_SOURCE_OVER, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER,
};

use crate::geometry::Rect;
use crate::themes::shape::ShadowLayer;
use crate::{Canvas, LayerRole, Renderer, TextFormats, Theme};

/// The width and height of the layout box [`Canvas::measure`] lays text out in: large enough for
/// any single line, finite so DirectWrite's metrics stay exact.
const MEASURE_BOUND: f32 = 65_536.0;

/// One `Canvas::begin_extent` scope: where content coordinates started, how many clips were already
/// in force (those do not limit it), and the furthest right/bottom edge drawn so far, in surface
/// coordinates.
struct ExtentScope {
    origin: (f32, f32),
    clip_depth: usize,
    reach: Option<(f32, f32)>,
}

/// A Direct2D drawing pass: borrow a renderer, `BeginDraw` on its context, paint through this, `EndDraw`.
pub struct D2dCanvas<'a> {
    pub ctx: &'a ID2D1DeviceContext,
    pub renderer: &'a Renderer,
    pub theme: &'a Theme,
    formats: &'a TextFormats,
    brush: ID2D1SolidColorBrush,
    scale: Cell<f32>,
    bg_stack: RefCell<Vec<Color>>,
    ground: Cell<Color>,
    offsets: RefCell<Vec<(windows_numerics::Matrix3x2, (f32, f32))>>,
    transforms: crate::d2d_v2::TransformStack,
    origin: Cell<(f32, f32)>,
    clips: RefCell<Vec<Rect>>,
    extents: RefCell<Vec<ExtentScope>>,
}

impl<'a> D2dCanvas<'a> {
    pub fn new(renderer: &'a Renderer, theme: &'a Theme) -> windows::core::Result<Self> {
        Self::with_formats(renderer, theme, &renderer.formats)
    }

    /// With another set of text formats than the renderer's (a subtree with its own font).
    pub fn with_formats(renderer: &'a Renderer, theme: &'a Theme, formats: &'a TextFormats) -> windows::core::Result<Self> {
        Ok(Self {
            ctx: &renderer.d2d_context,
            renderer,
            theme,
            formats,
            brush: renderer.solid_brush(&theme.text_primary)?,
            scale: Cell::new(1.0),
            bg_stack: RefCell::new(Vec::new()),
            ground: Cell::new(theme.window_background),
            offsets: RefCell::new(Vec::new()),
            transforms: Default::default(),
            origin: Cell::new((0.0, 0.0)),
            clips: RefCell::new(Vec::new()),
            extents: RefCell::new(Vec::new()),
        })
    }

    pub fn set_scale(&self, scale: f32) {
        self.scale.set(scale);
    }

    /// What `current_bg` answers while nothing has been pushed (the colour the surface was cleared to).
    pub fn set_ground(&self, colour: Color) {
        self.ground.set(colour);
    }

    fn set_color(&self, color: &Color) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&D2D1_COLOR_F::from(*color)) };
        &self.brush
    }

    /// Snaps a DIP value onto the physical pixel grid.
    fn px(&self, v: f32) -> f32 {
        let s = self.scale.get().max(0.01);
        (v * s).round() / s
    }

    /// Snaps onto pixel CENTRES, which is where a 1 px stroke must sit.
    fn px_center(&self, v: f32) -> f32 {
        let s = self.scale.get().max(0.01);
        ((v * s).round() + 0.5) / s
    }

    fn snap(&self, rect: &Rect) -> Rect {
        Rect::new(self.px(rect.left), self.px(rect.top), self.px(rect.right), self.px(rect.bottom))
    }

    fn base_transform(&self) -> windows_numerics::Matrix3x2 {
        self.transforms.current(self.origin.get())
    }

    fn touch(&self, rect: &Rect) {
        let mut scopes = self.extents.borrow_mut();
        if scopes.is_empty() {
            return;
        }
        let (ox, oy) = self.origin.get();
        let r = Rect::new(rect.left + ox, rect.top + oy, rect.right + ox, rect.bottom + oy);
        let clips = self.clips.borrow();
        for scope in scopes.iter_mut() {
            let mut v = r;
            for c in clips.iter().skip(scope.clip_depth) {
                v = v.intersection(c);
            }
            if v.is_empty() {
                continue;
            }
            scope.reach = Some(match scope.reach {
                Some((x, y)) => (x.max(v.right), y.max(v.bottom)),
                None => (v.right, v.bottom),
            });
        }
    }

    fn note_clip(&self, rect: &Rect) {
        let (ox, oy) = self.origin.get();
        self.clips.borrow_mut().push(rect.offset(ox, oy));
    }

    fn draw_layout(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color, alignment: DWRITE_TEXT_ALIGNMENT, ellipsis: bool) {
        let Some(format) = self.renderer.dwrite_format(format) else { return };
        let wide: Vec<u16> = text.encode_utf16().collect();
        let r = self.snap(rect);
        unsafe {
            let Ok(layout) = self.renderer.dwrite.CreateTextLayout(&wide, &format, r.width().max(0.0), r.height().max(0.0)) else {
                return;
            };
            let _ = layout.SetTextAlignment(alignment);
            let _ = layout.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            if ellipsis {
                if let Ok(sign) = self.renderer.dwrite.CreateEllipsisTrimmingSign(&format) {
                    let trimming = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    let _ = layout.SetTrimming(&trimming, &sign);
                }
            }
            let mut m = Default::default();
            if !text.is_empty() && layout.GetMetrics(&mut m).is_ok() {
                let (x, y) = (r.left + m.left, r.top + m.top);
                self.touch(&Rect::new(x, y, x + m.width, y + m.height));
            }
            self.ctx.DrawTextLayout(
                windows_numerics::Vector2 { X: r.left, Y: r.top },
                &layout,
                self.set_color(color),
                D2D1_DRAW_TEXT_OPTIONS_NONE,
            );
        }
    }

    /// Draws icon `name` `size` DIP square centred in `rect`, each layer in the colour `pick` gives it.
    fn vector(&self, name: &'static str, rect: &Rect, size: f32, pick: &dyn Fn(&crate::IconLayer) -> Color) {
        let spec = crate::icon_source::parse(name);
        if spec.is_image() {
            // Image files are drawn by the host painter (`kubuno_desktop_controls::icon_image`), not here.
            return;
        }
        let (name, size) = (spec.source, spec.size.map_or(size, |(w, h)| w.min(h)));
        let tint = spec.tint.and_then(crate::icon_source::parse_hex_color).map(|[r, g, b, a]| Color { r, g, b, a });
        let stroke_style = self.renderer.round_stroke_style();
        let mut icons = self.renderer.vector_icons.borrow_mut();
        let Some((layers, viewbox)) = icons.get_layers(name) else { return };
        let k = size / viewbox;
        let left = self.px((rect.left + rect.right) / 2.0 - size / 2.0);
        let top = self.px((rect.top + rect.bottom) / 2.0 - size / 2.0);
        self.touch(&Rect::new(left, top, left + size, top + size));
        let (flip, shift) = if spec.mirror { (-1.0, size) } else { (1.0, 0.0) };
        let (ox, oy) = self.origin.get();
        unsafe {
            for (index, layer) in layers.iter().enumerate() {
                let Some(geometry) = self.renderer.icon_geometry(name, index, layer) else { continue };
                let [a, b, cc, d, e, f2] = layer.transform;
                let transform = windows_numerics::Matrix3x2 {
                    M11: flip * a * k,
                    M12: b * k,
                    M21: flip * cc * k,
                    M22: d * k,
                    M31: flip * e * k + shift + left + ox,
                    M32: f2 * k + top + oy,
                };
                // Under a pushed transform, the icon's own placement composes onto it.
                let transform = if self.transforms.transformed() {
                    let local = windows_numerics::Matrix3x2 { M31: transform.M31 - ox, M32: transform.M32 - oy, ..transform };
                    crate::d2d_v2::mul(&local, &self.base_transform())
                } else {
                    transform
                };
                self.ctx.SetTransform(&transform);
                let c = match tint {
                    Some(t) => Color { a: t.a * layer.opacity, ..t },
                    None => layer.color.unwrap_or_else(|| pick(layer)),
                };
                let brush = self.set_color(&c);
                match layer.stroke {
                    Some(width) => self.ctx.DrawGeometry(&geometry, brush, width, stroke_style.as_ref()),
                    None => self.ctx.FillGeometry(&geometry, brush, None),
                }
            }
            self.ctx.SetTransform(&self.base_transform());
        }
    }

    /// The web's layered `box-shadow`, rebuilt as concentric rounded rects whose alphas add up
    /// (Direct2D has no `box-shadow`) - the host painter's recipe, unchanged.
    pub fn draw_layered_shadow(&self, rect: &Rect, radius: f32, layers: &[ShadowLayer], colour: (f32, f32, f32)) {
        for ring in crate::themes::shape::shadow_rings(rect, radius, layers, colour, self.scale.get()) {
            let rr = D2D1_ROUNDED_RECT { rect: ring.rect.d2d(), radiusX: ring.radius, radiusY: ring.radius };
            unsafe { self.ctx.FillRoundedRectangle(&rr, self.set_color(&ring.color)) };
        }
    }

    fn factory(&self) -> Option<windows::Win32::Graphics::Direct2D::ID2D1Factory> {
        use windows::core::Interface;
        self.renderer.d2d_factory.cast().ok()
    }
}

impl Canvas for D2dCanvas<'_> {
    fn theme(&self) -> &Theme {
        self.theme
    }

    fn formats(&self) -> &TextFormats {
        self.formats
    }

    fn scale(&self) -> f32 {
        self.scale.get().max(0.01)
    }

    fn fill_rounded(&self, rect: &Rect, radius: f32, color: &Color) {
        self.touch(rect);
        let rr = D2D1_ROUNDED_RECT { rect: self.snap(rect).d2d(), radiusX: radius, radiusY: radius };
        unsafe { self.ctx.FillRoundedRectangle(&rr, self.set_color(color)) };
    }

    fn fill_top_rounded(&self, rect: &Rect, radius: f32, color: &Color) {
        self.touch(rect);
        let r = self.snap(rect);
        let radius = radius.min(r.width() / 2.0).min(r.height() / 2.0);
        if radius <= 0.5 {
            self.fill_rounded(rect, 0.0, color);
            return;
        }
        let Some(factory) = self.factory() else {
            self.fill_rounded(rect, radius, color);
            return;
        };
        let pt = |x: f32, y: f32| windows_numerics::Vector2 { X: x, Y: y };
        let arc = |x: f32, y: f32| windows::Win32::Graphics::Direct2D::D2D1_ARC_SEGMENT {
            point: pt(x, y),
            size: windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_F { width: radius, height: radius },
            rotationAngle: 0.0,
            sweepDirection: windows::Win32::Graphics::Direct2D::D2D1_SWEEP_DIRECTION_CLOCKWISE,
            arcSize: windows::Win32::Graphics::Direct2D::D2D1_ARC_SIZE_SMALL,
        };
        unsafe {
            let Ok(path) = factory.CreatePathGeometry() else { return };
            let Ok(sink) = path.Open() else { return };
            sink.BeginFigure(pt(r.left + radius, r.top), windows::Win32::Graphics::Direct2D::Common::D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(pt(r.right - radius, r.top));
            sink.AddArc(&arc(r.right, r.top + radius));
            sink.AddLine(pt(r.right, r.bottom));
            sink.AddLine(pt(r.left, r.bottom));
            sink.AddLine(pt(r.left, r.top + radius));
            sink.AddArc(&arc(r.left + radius, r.top));
            sink.EndFigure(windows::Win32::Graphics::Direct2D::Common::D2D1_FIGURE_END_CLOSED);
            let _ = sink.Close();
            self.ctx.FillGeometry(&path, self.set_color(color), None);
        }
    }

    fn fill_triangle(&self, a: (f32, f32), b: (f32, f32), c: (f32, f32), color: &Color) {
        let Some(factory) = self.factory() else { return };
        self.touch(&Rect::new(a.0.min(b.0).min(c.0), a.1.min(b.1).min(c.1), a.0.max(b.0).max(c.0), a.1.max(b.1).max(c.1)));
        let pt = |p: (f32, f32)| windows_numerics::Vector2 { X: self.px(p.0), Y: self.px(p.1) };
        unsafe {
            let Ok(path) = factory.CreatePathGeometry() else { return };
            let Ok(sink) = path.Open() else { return };
            sink.BeginFigure(pt(a), windows::Win32::Graphics::Direct2D::Common::D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(pt(b));
            sink.AddLine(pt(c));
            sink.EndFigure(windows::Win32::Graphics::Direct2D::Common::D2D1_FIGURE_END_CLOSED);
            let _ = sink.Close();
            self.ctx.FillGeometry(&path, self.set_color(color), None);
        }
    }

    fn stroke_arc(&self, centre: (f32, f32), radius: f32, start: f32, sweep: f32, width: f32, color: &Color) {
        use windows::Win32::Graphics::Direct2D::Common::{D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_OPEN, D2D_SIZE_F};
        use windows::Win32::Graphics::Direct2D::{
            D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_SMALL, D2D1_SWEEP_DIRECTION_CLOCKWISE, D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
        };
        if radius <= 0.0 || width <= 0.0 || sweep == 0.0 {
            return;
        }
        let pad = radius + width / 2.0;
        self.touch(&Rect::new(centre.0 - pad, centre.1 - pad, centre.0 + pad, centre.1 + pad));
        let Some(factory) = self.factory() else { return };
        let at = |a: f32| windows_numerics::Vector2 { X: centre.0 + radius * a.cos(), Y: centre.1 + radius * a.sin() };
        let sweep = sweep.clamp(-std::f32::consts::TAU, std::f32::consts::TAU);
        let ends: &[f32] = if sweep.abs() > std::f32::consts::PI { &[0.5, 1.0] } else { &[1.0] };
        let direction = if sweep > 0.0 { D2D1_SWEEP_DIRECTION_CLOCKWISE } else { D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE };
        unsafe {
            let Ok(path) = factory.CreatePathGeometry() else { return };
            let Ok(sink) = path.Open() else { return };
            sink.BeginFigure(at(start), D2D1_FIGURE_BEGIN_HOLLOW);
            for &to in ends {
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: at(start + sweep * to),
                    size: D2D_SIZE_F { width: radius, height: radius },
                    rotationAngle: 0.0,
                    sweepDirection: direction,
                    arcSize: D2D1_ARC_SIZE_SMALL,
                });
            }
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            let _ = sink.Close();
            let style = self.renderer.round_stroke_style();
            self.ctx.DrawGeometry(&path, self.set_color(color), width, style.as_ref());
        }
    }

    fn stroke_rounded(&self, rect: &Rect, radius: f32, color: &Color) {
        self.touch(rect);
        let s = self.scale.get().max(0.01);
        let snapped = Rect::new(
            self.px_center(rect.left),
            self.px_center(rect.top),
            self.px_center(rect.right - 1.0 / s),
            self.px_center(rect.bottom - 1.0 / s),
        );
        let rr = D2D1_ROUNDED_RECT { rect: snapped.d2d(), radiusX: radius, radiusY: radius };
        unsafe { self.ctx.DrawRoundedRectangle(&rr, self.set_color(color), 1.0 / s, None) };
    }

    fn stroke_rounded_w(&self, rect: &Rect, radius: f32, color: &Color, width: f32) {
        self.touch(rect);
        let half = width / 2.0;
        let inner = Rect::new(rect.left + half, rect.top + half, rect.right - half, rect.bottom - half);
        let rr = D2D1_ROUNDED_RECT {
            rect: inner.d2d(),
            radiusX: (radius - half).max(0.0),
            radiusY: (radius - half).max(0.0),
        };
        unsafe { self.ctx.DrawRoundedRectangle(&rr, self.set_color(color), width, None) };
    }

    fn text(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color, centered: bool) {
        let alignment = if centered { TextAlign::Center } else { TextAlign::Leading };
        self.draw_layout(text, rect, format, color, alignment.into(), false);
    }

    fn text_aligned(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color, alignment: TextAlign) {
        self.draw_layout(text, rect, format, color, alignment.into(), false);
    }

    fn text_ellipsis(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color) {
        self.draw_layout(text, rect, format, color, TextAlign::Leading.into(), true);
    }

    fn text_ellipsis_center(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color) {
        self.draw_layout(text, rect, format, color, TextAlign::Center.into(), true);
    }

    fn image(&self, bitmap: &Image, rect: &Rect, size: f32) {
        self.image_alpha(bitmap, rect, size, 1.0);
    }

    fn image_alpha(&self, image: &Image, rect: &Rect, size: f32, alpha: f32) {
        let Some(bitmap) = self.renderer.bitmap(image) else { return };
        let s = self.scale.get().max(0.01);
        let size_px = (size * s).round();
        let cx = (rect.left + rect.right) / 2.0;
        let cy = (rect.top + rect.bottom) / 2.0;
        let left = ((cx * s) - size_px / 2.0).round() / s;
        let top = ((cy * s) - size_px / 2.0).round() / s;
        let dest = Rect::new(left, top, left + size_px / s, top + size_px / s);
        self.touch(&dest);
        unsafe {
            self.ctx.DrawBitmap(&bitmap, Some(&dest.d2d()), alpha, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
        }
    }

    fn vector_icon(&self, name: &'static str, rect: &Rect, size: f32, color: &Color) {
        let color = *color;
        self.vector(name, rect, size, &move |layer| Color { a: color.a * layer.opacity, ..color });
    }

    fn vector_icon_layered(&self, name: &'static str, rect: &Rect, size: f32, fg: &Color, accent: &Color) {
        let (fg, accent) = (*fg, *accent);
        self.vector(name, rect, size, &move |layer| {
            let base = match layer.role {
                LayerRole::Accent => accent,
                LayerRole::AccentContrast => Color::WHITE,
                _ => fg,
            };
            Color { a: base.a * layer.opacity, ..base }
        });
    }

    fn measure(&self, text: &str, format: &TextFormat) -> f32 {
        let Some(format) = self.renderer.dwrite_format(format) else { return 0.0 };
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let Ok(layout) = self.renderer.dwrite.CreateTextLayout(&wide, &format, MEASURE_BOUND, MEASURE_BOUND) else {
                return 0.0;
            };
            let mut metrics = Default::default();
            if layout.GetMetrics(&mut metrics).is_err() {
                return 0.0;
            }
            metrics.widthIncludingTrailingWhitespace
        }
    }

    fn draw_card_shadow(&self, rect: &Rect, radius: f32) {
        self.draw_layered_shadow(rect, radius, &crate::themes::shape::SHADOW_MENU, crate::themes::shape::SHADOW_GREY);
    }

    fn draw_shadow(&self, rect: &Rect, radius: f32, layers: &[ShadowLayer], colour: (f32, f32, f32)) {
        self.draw_layered_shadow(rect, radius, layers, colour);
    }

    fn erase_rounded(&self, rect: &Rect, radius: f32) {
        let rr = D2D1_ROUNDED_RECT { rect: self.snap(rect).d2d(), radiusX: radius, radiusY: radius };
        unsafe {
            self.ctx.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
            self.ctx.FillRoundedRectangle(&rr, self.set_color(&Color::TRANSPARENT));
            self.ctx.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
        }
    }

    fn push_clip(&self, rect: &Rect) {
        self.note_clip(rect);
        unsafe { self.ctx.PushAxisAlignedClip(&rect.d2d(), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
    }

    fn pop_clip(&self) {
        let _ = self.clips.borrow_mut().pop();
        unsafe { self.ctx.PopAxisAlignedClip() };
    }

    fn push_clip_rounded(&self, rect: &Rect, radius: f32) {
        let Some(factory) = self.factory() else {
            self.push_clip(rect);
            return;
        };
        unsafe {
            let rr = D2D1_ROUNDED_RECT { rect: self.snap(rect).d2d(), radiusX: radius, radiusY: radius };
            let Ok(mask) = factory.CreateRoundedRectangleGeometry(&rr) else {
                self.push_clip(rect);
                return;
            };
            let params = windows::Win32::Graphics::Direct2D::D2D1_LAYER_PARAMETERS1 {
                contentBounds: windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                    left: f32::NEG_INFINITY,
                    top: f32::NEG_INFINITY,
                    right: f32::INFINITY,
                    bottom: f32::INFINITY,
                },
                geometricMask: std::mem::ManuallyDrop::new(Some(mask.into())),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: windows_numerics::Matrix3x2::identity(),
                opacity: 1.0,
                opacityBrush: std::mem::ManuallyDrop::new(None),
                layerOptions: windows::Win32::Graphics::Direct2D::D2D1_LAYER_OPTIONS1_NONE,
            };
            self.note_clip(rect);
            self.ctx.PushLayer(&params, None);
        }
    }

    fn pop_clip_rounded(&self) {
        let _ = self.clips.borrow_mut().pop();
        unsafe { self.ctx.PopLayer() };
    }

    fn current_bg(&self) -> Color {
        self.bg_stack.borrow().last().copied().unwrap_or(self.ground.get())
    }

    fn push_bg(&self, colour: Color) {
        self.bg_stack.borrow_mut().push(colour);
    }

    fn pop_bg(&self) {
        let _ = self.bg_stack.borrow_mut().pop();
    }

    fn push_offset(&self, dx: f32, dy: f32) {
        let (dx, dy) = (self.px(dx), self.px(dy));
        let prev = self.origin.get();
        self.offsets.borrow_mut().push((self.base_transform(), prev));
        self.transforms.push_offset(dx, dy);
        self.origin.set((prev.0 + dx, prev.1 + dy));
        unsafe { self.ctx.SetTransform(&self.base_transform()) };
    }

    fn pop_offset(&self) {
        let Some((transform, origin)) = self.offsets.borrow_mut().pop() else { return };
        self.transforms.pop_offset();
        self.origin.set(origin);
        unsafe { self.ctx.SetTransform(&transform) };
    }

    fn begin_extent(&self) {
        let clip_depth = self.clips.borrow().len();
        self.extents.borrow_mut().push(ExtentScope { origin: self.origin.get(), clip_depth, reach: None });
    }

    fn end_extent(&self) -> Option<(f32, f32)> {
        let scope = self.extents.borrow_mut().pop()?;
        scope.reach.map(|(x, y)| (x - scope.origin.0, y - scope.origin.1))
    }

    // ── Canvas v2 (PORTABLE-DESKTOP.md 4.3), through the shared Direct2D implementation ──

    fn push_transform(&self, transform: &kubuno_desktop_gfx::Affine) {
        self.transforms.push_transform(transform);
        unsafe { self.ctx.SetTransform(&self.base_transform()) };
    }

    fn pop_transform(&self) {
        self.transforms.pop_transform();
        unsafe { self.ctx.SetTransform(&self.base_transform()) };
    }

    fn push_layer(&self, opacity: f32, clip: Option<&kubuno_desktop_gfx::Path>) {
        crate::d2d_v2::push_layer(self.renderer, self.ctx, opacity, clip);
    }

    fn pop_layer(&self) {
        unsafe { self.ctx.PopLayer() };
    }

    fn fill_path(&self, path: &kubuno_desktop_gfx::Path, fill_rule: kubuno_desktop_gfx::FillRule, brush: &kubuno_desktop_gfx::Brush) {
        self.touch(&path_bounds(path));
        crate::d2d_v2::fill_path(self.renderer, self.ctx, path, fill_rule, brush);
    }

    fn stroke_path(&self, path: &kubuno_desktop_gfx::Path, pen: &kubuno_desktop_gfx::Pen, brush: &kubuno_desktop_gfx::Brush) {
        self.touch(&path_bounds(path).inflate(pen.width / 2.0, pen.width / 2.0));
        crate::d2d_v2::stroke_path(self.renderer, self.ctx, path, pen, brush);
    }

    fn draw_image(
        &self,
        image: &kubuno_desktop_gfx::Image,
        dest: &Rect,
        src: Option<&Rect>,
        opacity: f32,
        transform: Option<&kubuno_desktop_gfx::Affine>,
    ) {
        self.touch(dest);
        crate::d2d_v2::draw_image(self.renderer, self.ctx, &self.base_transform(), image, dest, src, opacity, transform);
    }

    fn draw_text_layout(&self, layout: &kubuno_desktop_gfx::TextLayout, origin: kubuno_desktop_gfx::Point, brush: &kubuno_desktop_gfx::Brush) {
        if let Some(drawn) = crate::d2d_v2::draw_text_layout(self.renderer, self.ctx, layout, origin, brush) {
            self.touch(&drawn);
        }
    }

    fn measure_text(&self, text: &str, format: &kubuno_desktop_gfx::TextFormat) -> kubuno_desktop_gfx::TextMetrics {
        crate::d2d_v2::measure_text(self.renderer, text, format)
    }

    fn measure_text_layout(&self, layout: &kubuno_desktop_gfx::TextLayout) -> (f32, f32, f32) {
        crate::d2d_v2::measure_text_layout(self.renderer, layout)
    }

    fn has_canvas_v2(&self) -> bool {
        true
    }

    fn graphics_renderer(&self) -> Option<&Renderer> {
        Some(self.renderer)
    }

    fn note_drawn(&self, rect: &Rect) {
        self.touch(rect);
    }
}

/// The bounding box of a path's control points (a conservative extent).
pub fn path_bounds(path: &kubuno_desktop_gfx::Path) -> Rect {
    use kurbo::Shape;
    let b = path.bounding_box();
    Rect::new(b.x0 as f32, b.y0 as f32, b.x1 as f32, b.y1 as f32)
}
