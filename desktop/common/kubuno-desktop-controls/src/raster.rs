//! The portable paint surface of the control library: [`RasterPainter`], a [`ControlCanvas`] over
//! the CPU raster canvas of `kubuno-desktop-raster` (PORTABLE-DESKTOP.md, milestone M2).
//!
//! It is the counterpart of the Direct2D [`crate::host::Painter`]: the same primitives, the same
//! pixel snapping, plus what makes a surface usable by a control - the system visuals and, on
//! Windows, the themed parts rendered by `uxtheme.dll` (as CPU pixels instead of Direct2D bitmaps,
//! drawn 1:1). Off Windows there are no themed parts: every control paints its classic branch
//! (the frozen Windows 11 visuals are the next step, PORTABLE-DESKTOP.md 4.7).
//!
//! The host uses it when the window renders with the portable backend (`KUBUNO_RENDERER=raster`)
//! and for offscreen renders ([`crate::host::offscreen`]).

use kubuno_desktop_gfx::{Affine, Brush, Color, FillRule, Image, Path, Pen, Point, TextAlign, TextFormat, TextLayout, TextMetrics};
use kubuno_desktop_raster::{RasterCanvas, RasterContext};
use kubuno_drive_desktop_app_controls::{Canvas, Rect, TextFormats, Theme};

use crate::control::ControlCanvas;
use crate::system::Visuals;

/// A [`ControlCanvas`] that rasterises on the CPU (see the module docs).
pub struct RasterPainter<'a> {
    canvas: RasterCanvas<'a>,
    visuals: &'a Visuals,
    #[cfg(windows)]
    parts: Option<&'a crate::theme::ThemeRenderer>,
}

impl<'a> RasterPainter<'a> {
    /// A paint pass into `pixmap` at `scale` device pixels per DIP. Scroll offsets are reported to
    /// the host's content-offset bookkeeping, as the Direct2D painter does.
    pub fn new(
        ctx: &'a RasterContext,
        pixmap: &'a mut kubuno_desktop_raster::tiny_skia::Pixmap,
        scale: f32,
        theme: &'a Theme,
        formats: &'a TextFormats,
        visuals: &'a Visuals,
    ) -> Self {
        install_icon_hooks();
        let canvas = RasterCanvas::new(ctx, pixmap, scale, theme, formats).with_offset_observer(&crate::host::shift_content_offset);
        Self {
            canvas,
            visuals,
            #[cfg(windows)]
            parts: None,
        }
    }

    /// A paint pass into `surface` (RGBA or BGRA rows: a window's DIB section, for instance).
    pub fn with_surface(
        ctx: &'a RasterContext,
        surface: kubuno_desktop_raster::Surface<'a>,
        scale: f32,
        theme: &'a Theme,
        formats: &'a TextFormats,
        visuals: &'a Visuals,
    ) -> Self {
        install_icon_hooks();
        let canvas = RasterCanvas::with_surface(ctx, surface, scale, theme, formats).with_offset_observer(&crate::host::shift_content_offset);
        Self {
            canvas,
            visuals,
            #[cfg(windows)]
            parts: None,
        }
    }

    /// A paint pass that only records, at `size` device pixels: rasterised by
    /// [`RasterPainter::finish_into`] into a surface lent afterwards (the portable host paints the page
    /// first, then borrows the window system's buffer only to rasterise).
    pub fn recording(ctx: &'a RasterContext, size: (u32, u32), scale: f32, theme: &'a Theme, formats: &'a TextFormats, visuals: &'a Visuals) -> Self {
        install_icon_hooks();
        let canvas = RasterCanvas::recording(ctx, size, scale, theme, formats).with_offset_observer(&crate::host::shift_content_offset);
        Self {
            canvas,
            visuals,
            #[cfg(windows)]
            parts: None,
        }
    }

    /// Rasterises a recording pass into `surface`, only what changed since the last frame `damage`
    /// tracked when one is given.
    pub fn finish_into(&self, surface: kubuno_desktop_raster::Surface<'_>, damage: Option<&mut kubuno_desktop_raster::Damage>) -> kubuno_desktop_raster::FrameStats {
        self.canvas.finish_into(surface, damage)
    }

    /// Rasterises only what changed since the last frame `damage` tracked (the same surface's).
    pub fn with_damage(self, damage: &'a mut kubuno_desktop_raster::Damage) -> Self {
        Self { canvas: self.canvas.with_damage(damage), ..self }
    }

    /// Draws themed parts with `parts` (uxtheme), Windows only.
    #[cfg(windows)]
    pub fn with_parts(mut self, parts: &'a crate::theme::ThemeRenderer) -> Self {
        self.parts = Some(parts);
        self
    }

    /// The colour `current_bg` answers while nothing has been pushed (see `Painter::set_ground`).
    pub fn set_ground(&self, colour: Color) {
        self.canvas.set_ground(colour);
    }

    /// Fills the whole surface with `colour`.
    pub fn clear(&self, colour: Color) {
        self.canvas.clear(colour);
    }

    /// The raster canvas underneath.
    pub fn canvas(&self) -> &RasterCanvas<'a> {
        &self.canvas
    }
}

/// Installs, once, how the raster canvas renders icons drawn from image files: with the same code
/// the Direct2D painter uses (`icon_image::rasterize`, Windows), so both backends show the same
/// icon pixels.
pub fn install_icon_hooks() {
    #[cfg(windows)]
    fn rasterize(value: &str, w: u32, h: u32, color: Color, theme: &Theme) -> Option<Image> {
        crate::icon_image::rasterize(value, w, h, color, Some(theme)).and_then(|r| r.to_image())
    }
    #[cfg(not(windows))]
    fn rasterize(_value: &str, _w: u32, _h: u32, _color: Color, _theme: &Theme) -> Option<Image> {
        None
    }
    fn tint(name: &str, theme: &Theme) -> Option<Color> {
        crate::icon_image::tint_color(name, Some(theme))
    }
    kubuno_desktop_raster::set_icon_hooks(kubuno_desktop_raster::IconHooks { rasterize, tint });
}

impl Canvas for RasterPainter<'_> {
    fn theme(&self) -> &Theme {
        self.canvas.theme()
    }

    fn formats(&self) -> &TextFormats {
        self.canvas.formats()
    }

    fn scale(&self) -> f32 {
        self.canvas.scale()
    }

    fn fill_rounded(&self, rect: &Rect, radius: f32, color: &Color) {
        self.canvas.fill_rounded(rect, radius, color);
    }

    fn fill_top_rounded(&self, rect: &Rect, radius: f32, color: &Color) {
        self.canvas.fill_top_rounded(rect, radius, color);
    }

    fn fill_triangle(&self, a: (f32, f32), b: (f32, f32), c: (f32, f32), color: &Color) {
        self.canvas.fill_triangle(a, b, c, color);
    }

    fn stroke_arc(&self, centre: (f32, f32), radius: f32, start: f32, sweep: f32, width: f32, color: &Color) {
        self.canvas.stroke_arc(centre, radius, start, sweep, width, color);
    }

    fn stroke_rounded(&self, rect: &Rect, radius: f32, color: &Color) {
        self.canvas.stroke_rounded(rect, radius, color);
    }

    fn stroke_rounded_w(&self, rect: &Rect, radius: f32, color: &Color, width: f32) {
        self.canvas.stroke_rounded_w(rect, radius, color, width);
    }

    fn text(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color, centered: bool) {
        self.canvas.text(text, rect, format, color, centered);
    }

    fn text_aligned(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color, alignment: TextAlign) {
        self.canvas.text_aligned(text, rect, format, color, alignment);
    }

    fn text_ellipsis(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color) {
        self.canvas.text_ellipsis(text, rect, format, color);
    }

    fn text_ellipsis_center(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color) {
        self.canvas.text_ellipsis_center(text, rect, format, color);
    }

    fn image(&self, bitmap: &Image, rect: &Rect, size: f32) {
        self.canvas.image(bitmap, rect, size);
    }

    fn image_alpha(&self, bitmap: &Image, rect: &Rect, size: f32, alpha: f32) {
        self.canvas.image_alpha(bitmap, rect, size, alpha);
    }

    fn vector_icon(&self, name: &'static str, rect: &Rect, size: f32, color: &Color) {
        self.canvas.vector_icon(name, rect, size, color);
    }

    fn vector_icon_layered(&self, name: &'static str, rect: &Rect, size: f32, fg: &Color, accent: &Color) {
        self.canvas.vector_icon_layered(name, rect, size, fg, accent);
    }

    fn measure(&self, text: &str, format: &TextFormat) -> f32 {
        self.canvas.measure(text, format)
    }

    fn draw_card_shadow(&self, rect: &Rect, radius: f32) {
        self.canvas.draw_card_shadow(rect, radius);
    }

    fn draw_shadow(&self, rect: &Rect, radius: f32, layers: &[kubuno_drive_desktop_app_controls::themes::shape::ShadowLayer], colour: (f32, f32, f32)) {
        self.canvas.draw_shadow(rect, radius, layers, colour);
    }

    fn erase_rounded(&self, rect: &Rect, radius: f32) {
        self.canvas.erase_rounded(rect, radius);
    }

    fn push_clip(&self, rect: &Rect) {
        self.canvas.push_clip(rect);
    }

    fn push_clip_rounded(&self, rect: &Rect, radius: f32) {
        self.canvas.push_clip_rounded(rect, radius);
    }

    fn pop_clip_rounded(&self) {
        self.canvas.pop_clip_rounded();
    }

    fn pop_clip(&self) {
        self.canvas.pop_clip();
    }

    fn push_offset(&self, dx: f32, dy: f32) {
        self.canvas.push_offset(dx, dy);
    }

    fn pop_offset(&self) {
        self.canvas.pop_offset();
    }

    fn begin_extent(&self) {
        self.canvas.begin_extent();
    }

    fn end_extent(&self) -> Option<(f32, f32)> {
        self.canvas.end_extent()
    }

    fn current_bg(&self) -> Color {
        self.canvas.current_bg()
    }

    fn push_bg(&self, colour: Color) {
        self.canvas.push_bg(colour);
    }

    fn pop_bg(&self) {
        self.canvas.pop_bg();
    }

    fn push_transform(&self, transform: &Affine) {
        self.canvas.push_transform(transform);
    }

    fn pop_transform(&self) {
        self.canvas.pop_transform();
    }

    fn push_layer(&self, opacity: f32, clip: Option<&Path>) {
        self.canvas.push_layer(opacity, clip);
    }

    fn pop_layer(&self) {
        self.canvas.pop_layer();
    }

    fn fill_path(&self, path: &Path, fill_rule: FillRule, brush: &Brush) {
        self.canvas.fill_path(path, fill_rule, brush);
    }

    fn stroke_path(&self, path: &Path, pen: &Pen, brush: &Brush) {
        self.canvas.stroke_path(path, pen, brush);
    }

    fn draw_image(&self, image: &Image, dest: &Rect, src: Option<&Rect>, opacity: f32, transform: Option<&Affine>) {
        self.canvas.draw_image(image, dest, src, opacity, transform);
    }

    fn draw_text_layout(&self, layout: &TextLayout, origin: Point, brush: &Brush) {
        self.canvas.draw_text_layout(layout, origin, brush);
    }

    fn measure_text(&self, text: &str, format: &TextFormat) -> TextMetrics {
        self.canvas.measure_text(text, format)
    }

    fn measure_text_layout(&self, layout: &TextLayout) -> (f32, f32, f32) {
        self.canvas.measure_text_layout(layout)
    }

    fn has_canvas_v2(&self) -> bool {
        true
    }

    fn note_drawn(&self, rect: &Rect) {
        self.canvas.note_drawn(rect);
    }
}

impl ControlCanvas for RasterPainter<'_> {
    fn visuals(&self) -> &Visuals {
        self.visuals
    }

    fn draw_bitmap(&self, image: &Image, dest: &Rect, alpha: f32) {
        // Direct2D's DrawBitmap without a source rectangle: the whole bitmap stretched into `dest`.
        self.canvas.draw_image(image, dest, None, alpha.clamp(0.0, 1.0), None);
    }

    /// The real `uxtheme.dll` part (Windows), rasterised by the system at the exact device size
    /// and drawn 1:1 - the same pixels the Direct2D painter blits.
    #[cfg(windows)]
    fn draw_theme_part(&self, class: &str, part: i32, state: i32, rect: Rect, background: Color) -> bool {
        let Some(parts) = self.parts else { return false };
        // Under a Canvas v2 transform there is no 1:1 device placement: the classic branch.
        if self.canvas.has_transform() {
            return false;
        }
        let Some(class) = crate::theme::ThemeClass::from_name(class) else { return false };
        let Some((image, (x, y))) = parts.draw_part_pixels(class, part, state, rect, background) else { return false };
        let s = self.canvas.scale();
        let (ox, oy) = self.canvas.device_origin();
        // The scroll origin is snapped to device pixels, so the part stays on the pixel grid.
        let (dx, dy) = ((ox * s).round() as i32, (oy * s).round() as i32);
        self.canvas.note_drawn(&rect);
        self.canvas.draw_device_pixels(&image, x + dx, y + dy);
        true
    }
}
