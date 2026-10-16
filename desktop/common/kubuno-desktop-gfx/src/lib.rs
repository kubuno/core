//! The portable graphics vocabulary of the Kubuno desktop framework.
//!
//! Every paint signature of the framework used to name Direct2D/DirectWrite types (`D2D1_COLOR_F`,
//! `IDWriteTextFormat`, `DWRITE_TEXT_ALIGNMENT`, `ID2D1Bitmap1`, `ID2D1PathGeometry`). This crate holds
//! their backend-neutral replacements (PORTABLE-DESKTOP.md, section 4.3):
//!
//! * [`Color`] - `{ r, g, b, a }` in `f32`, **the same field names and layout as `D2D1_COLOR_F`**, so a
//!   literal `D2D1_COLOR_F { r, g, b, a }` becomes `Color { r, g, b, a }` by a rename;
//! * [`Point`], [`Size`], [`Rect`] (DIP, `left/top/right/bottom` like the former `geometry::Rect`);
//! * [`Affine`] and [`Path`] (re-exported from `kurbo`), [`FillRule`];
//! * [`TextFormat`] - a VALUE (family, size, weight, style, wrapping, direction, locale) that each backend
//!   resolves through its own cache, and [`TextAlign`];
//! * [`Image`] - shared premultiplied RGBA8 pixels with a process-unique id, uploaded on demand by a GPU
//!   backend and read directly by the raster one;
//! * [`Brush`] and [`Pen`] for Canvas v2 (paths, gradients, dashes).
//!
//! On Windows, `From` conversions to and from the Direct2D/DirectWrite structs live here too (`d2d`
//! module), so the Direct2D backend converts at its boundary and nowhere else.

#![forbid(unsafe_code)]

use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub use kurbo::{Affine, BezPath as Path, PathEl};

#[cfg(windows)]
mod d2d;

// -------------------------------------------------------------------------------------------------
// Colour
// -------------------------------------------------------------------------------------------------

/// A straight-alpha colour, components in `0..=1`. Same fields and `repr(C)` layout as Direct2D's
/// `D2D1_COLOR_F`, so a construction `D2D1_COLOR_F { r, g, b, a }` ports by renaming the type.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const TRANSPARENT: Color = Color { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };
    pub const BLACK: Color = Color { r: 0.0, g: 0.0, b: 0.0, a: 1.0 };
    pub const WHITE: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 1.0 };

    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// From 8-bit channels and a float alpha - the way the palettes are written (`rgba(26, 115, 232, 1.0)`).
    pub const fn rgba8(r: u8, g: u8, b: u8, a: f32) -> Self {
        Self { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a }
    }

    /// The same colour with its alpha multiplied by `factor` (how a disabled control fades).
    pub fn faded(self, factor: f32) -> Self {
        Self { a: self.a * factor, ..self }
    }

    /// The same colour with alpha `a`.
    pub fn with_alpha(self, a: f32) -> Self {
        Self { a, ..self }
    }
}

// -------------------------------------------------------------------------------------------------
// Geometry
// -------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    /// The point moved by `(dx, dy)`.
    pub fn offset(self, dx: f32, dy: f32) -> Self {
        Self::new(self.x + dx, self.y + dy)
    }

    /// The distance to `other`.
    pub fn distance(self, other: Point) -> f32 {
        ((self.x - other.x).powi(2) + (self.y - other.y).powi(2)).sqrt()
    }
}

impl From<(f32, f32)> for Point {
    fn from((x, y): (f32, f32)) -> Self {
        Self::new(x, y)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size {
    pub width: f32,
    pub height: f32,
}

impl Size {
    pub const fn new(width: f32, height: f32) -> Self {
        Self { width, height }
    }
}

/// Rectangle in DIP - the geometric primitive shared by every control (counterpart of the `Rect`/`Point`
/// types of WinUI in `Files.App.Controls`). Edges, not origin + size, as Direct2D's `D2D_RECT_F`.
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Rect {
    pub const fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self { left, top, right, bottom }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    /// Same rect, moved horizontally (tab reorder animation).
    pub fn shift_x(&self, dx: f32) -> Self {
        Self::new(self.left + dx, self.top, self.right + dx, self.bottom)
    }

    pub fn inflate(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.left - dx, self.top - dy, self.right + dx, self.bottom + dy)
    }

    /// The overlap of two rects (possibly empty: right <= left or bottom <= top). Named apart from
    /// [`RectExt::intersect`] (which answers `None` when they do not overlap).
    pub fn intersection(&self, other: &Rect) -> Rect {
        Rect::new(
            self.left.max(other.left),
            self.top.max(other.top),
            self.right.min(other.right),
            self.bottom.min(other.bottom),
        )
    }

    /// As a `kurbo` rect (f64), for building paths.
    pub fn to_kurbo(&self) -> kurbo::Rect {
        kurbo::Rect::new(self.left as f64, self.top as f64, self.right as f64, self.bottom as f64)
    }
}

/// The helpers WinForms' `RectangleF` has, on [`Rect`] (left/top/right/bottom). A trait rather
/// than inherent methods so the code that always imported it (as `kubuno_desktop_ui::graphics::
/// RectExt`, a re-export of this one) keeps resolving every call the same way.
pub trait RectExt: Sized {
    /// A rectangle from its origin and size (`new RectangleF(x, y, w, h)`).
    fn from_xywh(x: f32, y: f32, width: f32, height: f32) -> Rect;
    fn width(&self) -> f32;
    fn height(&self) -> f32;
    fn center(&self) -> Point;
    fn location(&self) -> Point;
    fn size(&self) -> Size;
    /// Grown by `dx` on the left and right and `dy` at the top and bottom (negative shrinks).
    fn inflated(&self, dx: f32, dy: f32) -> Rect;
    /// Moved by `(dx, dy)`.
    fn offset(&self, dx: f32, dy: f32) -> Rect;
    /// The overlap of two rectangles, `None` when they do not overlap.
    fn intersect(&self, other: &Rect) -> Option<Rect>;
    /// The smallest rectangle holding both.
    fn union(&self, other: &Rect) -> Rect;
    fn is_empty(&self) -> bool;
    fn contains_point(&self, p: Point) -> bool;
}

impl RectExt for Rect {
    fn from_xywh(x: f32, y: f32, width: f32, height: f32) -> Rect {
        Rect::new(x, y, x + width, y + height)
    }
    fn width(&self) -> f32 {
        self.right - self.left
    }
    fn height(&self) -> f32 {
        self.bottom - self.top
    }
    fn center(&self) -> Point {
        Point::new((self.left + self.right) / 2.0, (self.top + self.bottom) / 2.0)
    }
    fn location(&self) -> Point {
        Point::new(self.left, self.top)
    }
    fn size(&self) -> Size {
        Size::new(self.width(), self.height())
    }
    fn inflated(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.left - dx, self.top - dy, self.right + dx, self.bottom + dy)
    }
    fn offset(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.left + dx, self.top + dy, self.right + dx, self.bottom + dy)
    }
    fn intersect(&self, other: &Rect) -> Option<Rect> {
        let r = Rect::new(self.left.max(other.left), self.top.max(other.top), self.right.min(other.right), self.bottom.min(other.bottom));
        (r.right > r.left && r.bottom > r.top).then_some(r)
    }
    fn union(&self, other: &Rect) -> Rect {
        Rect::new(self.left.min(other.left), self.top.min(other.top), self.right.max(other.right), self.bottom.max(other.bottom))
    }
    fn is_empty(&self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }
    fn contains_point(&self, p: Point) -> bool {
        self.contains(p.x, p.y)
    }
}

/// How a path decides what is inside: XAML's default is even-odd (`F0`), `F1` selects non-zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum FillRule {
    #[default]
    NonZero,
    EvenOdd,
}

// -------------------------------------------------------------------------------------------------
// Text
// -------------------------------------------------------------------------------------------------

/// Horizontal alignment of text in its box (`DWRITE_TEXT_ALIGNMENT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum TextAlign {
    #[default]
    Leading,
    Center,
    Trailing,
    Justified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum FontStyle {
    #[default]
    Normal,
    Italic,
    Oblique,
}

/// Line breaking of a text format (`DWRITE_WORD_WRAPPING`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum WordWrap {
    /// One line, whatever its length (the default of every UI format).
    #[default]
    NoWrap,
    /// Break between words.
    Wrap,
    /// Break between words, and inside a word too long for a line.
    EmergencyBreak,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum ReadingDirection {
    #[default]
    LeftToRight,
    RightToLeft,
}

/// The CSS / OpenType weight scale.
pub mod weight {
    pub const THIN: u16 = 100;
    pub const LIGHT: u16 = 300;
    pub const SEMI_LIGHT: u16 = 350;
    pub const NORMAL: u16 = 400;
    pub const MEDIUM: u16 = 500;
    pub const SEMI_BOLD: u16 = 600;
    pub const BOLD: u16 = 700;
    pub const BLACK: u16 = 900;
}

/// A text format as a VALUE: what `IDWriteTextFormat` described, without a device. Backends resolve it
/// through their own cache (a DirectWrite format per distinct value, a font query for the raster one);
/// it hashes and compares by value so it can key those caches.
#[derive(Clone, Debug)]
pub struct TextFormat {
    /// The family name. A backend that bundles its fonts maps it (the portable backend draws every UI
    /// family with the bundled UI font, see `kubuno-desktop-fonts`).
    pub family: Arc<str>,
    /// Size in DIP (a CSS px).
    pub size: f32,
    /// CSS weight (`weight::NORMAL` = 400).
    pub weight: u16,
    pub style: FontStyle,
    /// `DWRITE_FONT_STRETCH` scale, 1..=9, 5 = normal.
    pub stretch: u8,
    pub wrap: WordWrap,
    pub direction: ReadingDirection,
    /// BCP 47 locale (`fr-FR`), used for shaping and line breaking.
    pub locale: Arc<str>,
}

impl TextFormat {
    pub fn new(family: &str, size: f32, weight: u16) -> Self {
        Self {
            family: Arc::from(family),
            size,
            weight,
            style: FontStyle::Normal,
            stretch: 5,
            wrap: WordWrap::NoWrap,
            direction: ReadingDirection::LeftToRight,
            locale: Arc::from("fr-FR"),
        }
    }

    pub fn with_wrap(mut self, wrap: WordWrap) -> Self {
        self.wrap = wrap;
        self
    }

    pub fn with_style(mut self, style: FontStyle) -> Self {
        self.style = style;
        self
    }

    pub fn with_direction(mut self, direction: ReadingDirection) -> Self {
        self.direction = direction;
        self
    }
}

impl PartialEq for TextFormat {
    fn eq(&self, other: &Self) -> bool {
        self.family == other.family
            && self.size.to_bits() == other.size.to_bits()
            && self.weight == other.weight
            && self.style == other.style
            && self.stretch == other.stretch
            && self.wrap == other.wrap
            && self.direction == other.direction
            && self.locale == other.locale
    }
}

impl Eq for TextFormat {}

impl Hash for TextFormat {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.family.hash(state);
        self.size.to_bits().hash(state);
        self.weight.hash(state);
        self.style.hash(state);
        self.stretch.hash(state);
        self.wrap.hash(state);
        self.direction.hash(state);
        self.locale.hash(state);
    }
}

/// What [`TextFormat`] text measures on one line (Canvas v2 `measure_text`), in DIP.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TextMetrics {
    /// The advance of the text, trailing whitespace included (DirectWrite's
    /// `widthIncludingTrailingWhitespace`).
    pub width: f32,
    /// The height of the laid-out line box.
    pub height: f32,
    /// The font's ascent, descent and line gap at the format's size.
    pub ascent: f32,
    pub descent: f32,
    pub line_gap: f32,
}

/// Vertical placement of a paragraph in its box (`DWRITE_PARAGRAPH_ALIGNMENT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum ParagraphAlign {
    #[default]
    Near,
    Center,
    Far,
}

/// A style override over a byte range of a [`TextLayout`]'s text. `None` keeps the base format's value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextRun {
    /// Byte range into [`TextLayout::text`] (must fall on UTF-8 character boundaries).
    pub range: std::ops::Range<usize>,
    pub family: Option<Arc<str>>,
    pub size: Option<f32>,
    pub weight: Option<u16>,
    pub style: Option<FontStyle>,
    /// The run's colour; `None` draws it with the brush given to `draw_text_layout`.
    pub color: Option<Color>,
    pub underline: bool,
    pub strikethrough: bool,
}

/// A multi-run paragraph as a VALUE (Canvas v2 `draw_text_layout`): what an `IDWriteTextLayout` with
/// range formatting described, without a device. Each backend lays it out with its own text engine.
#[derive(Clone, Debug, PartialEq)]
pub struct TextLayout {
    pub text: String,
    /// The base format every run starts from.
    pub format: TextFormat,
    /// The layout box (lines wrap at `max_width` when the format wraps).
    pub max_width: f32,
    pub max_height: f32,
    pub align: TextAlign,
    pub paragraph_align: ParagraphAlign,
    /// Trims the text with an ellipsis at the box's edge.
    pub ellipsis: bool,
    pub runs: Vec<TextRun>,
}

impl TextLayout {
    pub fn new(text: impl Into<String>, format: TextFormat, max_width: f32, max_height: f32) -> Self {
        Self {
            text: text.into(),
            format,
            max_width,
            max_height,
            align: TextAlign::Leading,
            paragraph_align: ParagraphAlign::Near,
            ellipsis: false,
            runs: Vec::new(),
        }
    }

    pub fn with_run(mut self, run: TextRun) -> Self {
        self.runs.push(run);
        self
    }
}

// -------------------------------------------------------------------------------------------------
// Images
// -------------------------------------------------------------------------------------------------

static NEXT_IMAGE_ID: AtomicU64 = AtomicU64::new(1);

/// A bitmap: premultiplied RGBA8 pixels, row-major, no padding, shared (`Arc`) so cloning is free.
/// `id` is unique for the life of the process; a GPU backend keys its uploaded copy on it.
#[derive(Clone)]
pub struct Image {
    id: u64,
    width: u32,
    height: u32,
    pixels: Arc<[u8]>,
    /// Resolution (pixels per inch, x and y): one pixel is `96 / dpi` DIP. 96 unless the file said
    /// otherwise (a PNG `pHYs`, a JPEG density), as WIC and WinForms report it.
    dpi: (f32, f32),
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Image").field("id", &self.id).field("width", &self.width).field("height", &self.height).finish()
    }
}

impl Image {
    /// From pixels that are ALREADY premultiplied RGBA8. `None` when the length does not match.
    pub fn from_premultiplied_rgba(width: u32, height: u32, pixels: Vec<u8>) -> Option<Self> {
        (pixels.len() == width as usize * height as usize * 4).then(|| Self {
            id: NEXT_IMAGE_ID.fetch_add(1, Ordering::Relaxed),
            width,
            height,
            pixels: pixels.into(),
            dpi: (96.0, 96.0),
        })
    }

    /// From straight (non-premultiplied) RGBA8, premultiplied here with exact integer rounding
    /// (`c * a / 255`, rounded), the same on every OS.
    pub fn from_straight_rgba(width: u32, height: u32, mut pixels: Vec<u8>) -> Option<Self> {
        for px in pixels.as_chunks_mut::<4>().0 {
            let a = px[3] as u32;
            for c in &mut px[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
        Self::from_premultiplied_rgba(width, height, pixels)
    }

    /// The same image with resolution `dpi` (x, y); non-positive values keep 96.
    pub fn with_dpi(mut self, dpi: (f32, f32)) -> Self {
        let ok = |v: f32| if v.is_finite() && v > 0.0 { v } else { 96.0 };
        self.dpi = (ok(dpi.0), ok(dpi.1));
        self
    }

    /// The resolution (x, y) in pixels per inch.
    pub fn dpi(&self) -> (f32, f32) {
        self.dpi
    }

    /// The size in DIP: the pixel size at the image's resolution.
    pub fn size_dip(&self) -> (f32, f32) {
        (self.width as f32 * 96.0 / self.dpi.0, self.height as f32 * 96.0 / self.dpi.1)
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// A handle that does not keep the pixels alive: a backend cache keyed on [`Image::id`] uses it
    /// to drop its copy once every clone of the image is gone.
    pub fn downgrade(&self) -> WeakImage {
        WeakImage(Arc::downgrade(&self.pixels))
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Premultiplied RGBA8.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }
}

/// See [`Image::downgrade`].
#[derive(Clone, Debug)]
pub struct WeakImage(std::sync::Weak<[u8]>);

impl WeakImage {
    /// Whether some clone of the image still exists.
    pub fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}

impl PartialEq for Image {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

// -------------------------------------------------------------------------------------------------
// Brushes and pens (Canvas v2)
// -------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GradientStop {
    pub offset: f32,
    pub color: Color,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Brush {
    Solid(Color),
    Linear { start: Point, end: Point, stops: Vec<GradientStop> },
    Radial { center: Point, radius_x: f32, radius_y: f32, stops: Vec<GradientStop> },
}

impl From<Color> for Brush {
    fn from(c: Color) -> Self {
        Brush::Solid(c)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum LineCap {
    #[default]
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum LineJoin {
    #[default]
    Miter,
    Round,
    Bevel,
}

/// How a path is stroked.
#[derive(Clone, Debug, PartialEq)]
pub struct Pen {
    pub width: f32,
    /// Dash pattern in multiples of the width (Direct2D's convention); `None` = solid.
    pub dash: Option<Vec<f32>>,
    pub dash_offset: f32,
    pub start_cap: LineCap,
    pub end_cap: LineCap,
    pub join: LineJoin,
    pub miter_limit: f32,
}

impl Pen {
    pub fn solid(width: f32) -> Self {
        Self {
            width,
            dash: None,
            dash_offset: 0.0,
            start_cap: LineCap::Butt,
            end_cap: LineCap::Butt,
            join: LineJoin::Miter,
            miter_limit: 10.0,
        }
    }

    /// Round caps and joins - how Lucide draws every icon.
    pub fn round(width: f32) -> Self {
        Self { start_cap: LineCap::Round, end_cap: LineCap::Round, join: LineJoin::Round, ..Self::solid(width) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_has_the_layout_of_d2d1_color_f() {
        assert_eq!(std::mem::size_of::<Color>(), 16);
        assert_eq!(std::mem::align_of::<Color>(), 4);
        assert_eq!(Color::rgba8(255, 0, 0, 1.0), Color::new(1.0, 0.0, 0.0, 1.0));
    }

    #[test]
    fn text_formats_key_by_value() {
        use std::collections::HashSet;
        let a = TextFormat::new("Selawik", 13.5, weight::NORMAL);
        let b = TextFormat::new("Selawik", 13.5, weight::NORMAL);
        let c = TextFormat::new("Selawik", 13.5, weight::MEDIUM);
        let set: HashSet<_> = [a.clone(), b, c].into_iter().collect();
        assert_eq!(set.len(), 2);
        assert!(set.contains(&a));
    }

    #[test]
    fn premultiplication_rounds_exactly() {
        let img = Image::from_straight_rgba(1, 1, vec![255, 128, 0, 128]).expect("1x1");
        assert_eq!(img.pixels(), &[128, 64, 0, 128]);
        assert!(Image::from_straight_rgba(2, 1, vec![0; 4]).is_none());
    }
}
