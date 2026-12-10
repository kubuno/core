//! SVG documents rendered into pixels, in pure Rust (resvg over this crate's tiny-skia).
//!
//! The one SVG renderer of the framework: the icons a control draws from an SVG file or resource,
//! and the SVG pictures of image properties, go through [`render`] on Windows, Linux and macOS,
//! on screen and off screen. Same document + same pixel size + same colour = the same pixels
//! everywhere, whatever the system's own SVG support is.
//!
//! A document is rendered as vectors at the exact pixel size it covers (never resampled from
//! another size): a drawing made on the pixel grid stays on it at 100 %, 150 % and 200 %.
//! `currentColor` is the colour given by the caller (the control's text colour), so a document
//! drawn with it follows the theme; every other colour is kept. Text (`<text>`) and external
//! files (`<image href="file">`) are not rendered: an icon carries neither, and a document never
//! reads the disk.

use kubuno_desktop_gfx::{Color, Image};
use kubuno_drive_desktop_app_controls::icon_source::IconScaling;
use resvg::{tiny_skia, usvg};

/// The largest side, in pixels, a document is rendered at.
pub const MAX_SIDE: u32 = 4096;

/// Up to this side, in pixels, a document is rendered at twice its size and each pixel is the
/// mean of its four samples.
///
/// tiny-skia draws a stroke one device pixel wide or less as a hairline, and a hairline has no
/// join: the corner pixel of a 1 px outline would be three quarters covered. At twice the size the
/// stroke is two pixels wide and goes through the real stroker; the mean of the four samples of a
/// pixel is exactly its coverage, so a drawing on the pixel grid keeps hard edges and full corners.
/// Larger pictures have no one-pixel detail to protect and are rendered directly.
const SUPERSAMPLED_SIDE: u32 = 1024;

/// Why a document could not be rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SvgError {
    /// Not an SVG document, or one the parser rejects: the parser's message.
    Parse(String),
    /// A size of zero pixels, or larger than [`MAX_SIDE`].
    Size,
}

impl std::fmt::Display for SvgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SvgError::Parse(message) => write!(f, "not an SVG document that can be rendered: {message}"),
            SvgError::Size => write!(f, "an SVG document is rendered into 1 to {MAX_SIDE} pixels a side"),
        }
    }
}

impl std::error::Error for SvgError {}

/// A parsed document, ready to be rendered at any size.
pub struct SvgDocument {
    tree: usvg::Tree,
}

impl SvgDocument {
    /// Parses `bytes` (UTF-8 SVG text); `current_color` is what `currentColor` paints with.
    pub fn parse(bytes: &[u8], current_color: Color) -> Result<Self, SvgError> {
        let channel = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        let options = usvg::Options {
            // The root's `color` property, over whatever the document states: `currentColor`
            // resolves to it. Its alpha is not part of the property: the caller fades the pixels.
            style_sheet: Some(format!("svg {{ color: rgb({}, {}, {}) }}", channel(current_color.r), channel(current_color.g), channel(current_color.b))),
            ..usvg::Options::default()
        };
        // No file is ever read on behalf of a document; data URLs are decoded in memory.
        let resolvers = usvg::Resolvers {
            image_href: usvg::ImageHrefResolver { resolve_data: usvg::ImageHrefResolver::default_data_resolver(), resolve_string: Box::new(|_, _, _| None) },
        };
        usvg::Tree::from_data(bytes, &options, &resolvers).map(|tree| Self { tree }).map_err(|e| SvgError::Parse(e.to_string()))
    }

    /// The document's own size (its `width` and `height`, else its `viewBox`), in user units.
    pub fn size(&self) -> (f32, f32) {
        let size = self.tree.size();
        (size.width(), size.height())
    }

    /// Renders the document into `width` x `height` pixels (premultiplied RGBA, transparent
    /// around it), placed in that box as `scaling` says.
    pub fn render(&self, width: u32, height: u32, scaling: IconScaling) -> Result<Image, SvgError> {
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return Err(SvgError::Size);
        }
        let samples: u32 = if width.max(height) <= SUPERSAMPLED_SIDE { 2 } else { 1 };
        let mut pixmap = tiny_skia::Pixmap::new(width * samples, height * samples).ok_or(SvgError::Size)?;
        let (iw, ih) = self.size();
        let (x, y, dw, dh) = scaling.place((iw, ih), (width as f32, height as f32));
        // The pixmap clips what a `Fill` or `None` placement lets overflow.
        let k = samples as f32;
        let transform = tiny_skia::Transform::from_row(dw / iw * k, 0.0, 0.0, dh / ih * k, x * k, y * k);
        resvg::render(&self.tree, transform, &mut pixmap.as_mut());
        let pixels = if samples == 1 { pixmap.take() } else { halve(pixmap.data(), width as usize, height as usize) };
        Image::from_premultiplied_rgba(width, height, pixels).ok_or(SvgError::Size)
    }
}

/// `width` x `height` pixels from twice as many in each direction: each one the rounded mean of
/// its four samples (premultiplied RGBA, so the mean is the coverage).
fn halve(samples: &[u8], width: usize, height: usize) -> Vec<u8> {
    let row = width * 2 * 4;
    let mut out = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let (top, bottom) = (&samples[y * 2 * row..][..row], &samples[(y * 2 + 1) * row..][..row]);
        for x in 0..width {
            let i = x * 8;
            for c in 0..4 {
                let sum = u32::from(top[i + c]) + u32::from(top[i + 4 + c]) + u32::from(bottom[i + c]) + u32::from(bottom[i + 4 + c]);
                out.push(((sum + 2) / 4) as u8);
            }
        }
    }
    out
}

/// [`SvgDocument::parse`] then [`SvgDocument::render`]: `bytes` into `width` x `height` pixels.
pub fn render(bytes: &[u8], width: u32, height: u32, scaling: IconScaling, current_color: Color) -> Result<Image, SvgError> {
    SvgDocument::parse(bytes, current_color)?.render(width, height, scaling)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Color = Color { r: 1.0, g: 0.0, b: 0.0, a: 1.0 };

    /// The pixel at (x, y), premultiplied RGBA.
    fn px(image: &Image, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * image.width() + x) * 4) as usize;
        let p = image.pixels();
        [p[i], p[i + 1], p[i + 2], p[i + 3]]
    }

    fn draw(svg: &str, size: u32) -> Image {
        render(svg.as_bytes(), size, size, IconScaling::Fit, RED).expect("renders")
    }

    #[test]
    fn a_drawing_on_the_pixel_grid_has_no_soft_edge_at_100_150_and_200_percent() {
        // A filled rectangle on whole pixels and a 1 px outline on half pixels.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" fill="none"><rect x="2" y="2" width="4" height="12" fill="#2b579a"/><rect x="8.5" y="2.5" width="5" height="11" stroke="#107c41" stroke-width="1"/></svg>"##;
        for size in [16, 32] {
            let image = draw(svg, size);
            let soft: Vec<(usize, u8)> = image.pixels().as_chunks::<4>().0.iter().enumerate().filter(|(_, p)| p[3] != 0 && p[3] != 255).map(|(i, p)| (i, p[3])).collect();
            assert!(soft.is_empty(), "half-covered pixels at {size} px: {soft:?}");
        }
        // The corner of the 1 px outline is whole: the stroke is joined, not drawn as a hairline.
        assert_eq!(px(&draw(svg, 16), 8, 2), [0x10, 0x7c, 0x41, 255]);
        assert_eq!(px(&draw(svg, 16), 13, 13), [0x10, 0x7c, 0x41, 255]);
        // 150 %: the fill (x from 3 to 9) is on whole pixels; the outline's edges are not all.
        let image = draw(svg, 24);
        assert_eq!(px(&image, 3, 12), [0x2b, 0x57, 0x9a, 255]);
        assert_eq!(px(&image, 2, 12), [0, 0, 0, 0]);
        assert_eq!(px(&draw(svg, 16), 2, 2), [0x2b, 0x57, 0x9a, 255]);
        assert_eq!(px(&draw(svg, 16), 8, 8), [0x10, 0x7c, 0x41, 255]);
        assert_eq!(px(&draw(svg, 16), 9, 8), [0, 0, 0, 0], "the inside of the outline is empty");
    }

    #[test]
    fn current_color_is_the_colour_asked_for_and_other_colours_are_kept() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 2 1" color="#00ff00"><rect width="1" height="1" fill="currentColor"/><rect x="1" width="1" height="1" fill="#0000ff"/></svg>"##;
        let image = render(svg.as_bytes(), 2, 1, IconScaling::Fit, RED).expect("renders");
        assert_eq!(px(&image, 0, 0), [255, 0, 0, 255], "the caller's colour, over the document's own");
        assert_eq!(px(&image, 1, 0), [0, 0, 255, 255]);
        // The alpha of the colour is the caller's to apply.
        let faded = render(svg.as_bytes(), 2, 1, IconScaling::Fit, Color { a: 0.4, ..RED }).expect("renders");
        assert_eq!(px(&faded, 0, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn a_mask_knocks_out_what_is_under_it() {
        // The knock-out of the Office icons: a black disc in a white mask erases the sheet under a badge.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" fill="none"><mask id="cut" maskUnits="userSpaceOnUse" x="0" y="0" width="16" height="16"><rect width="16" height="16" fill="#fff"/><circle cx="12" cy="12" r="4" fill="#000"/></mask><g mask="url(#cut)"><rect width="16" height="16" fill="#2b579a"/></g></svg>"##;
        let image = draw(svg, 16);
        assert_eq!(px(&image, 2, 2), [0x2b, 0x57, 0x9a, 255]);
        assert_eq!(px(&image, 12, 12)[3], 0, "the knocked-out disc shows the surface under the icon");
    }

    #[test]
    fn a_document_that_is_not_square_is_placed_in_its_box() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 2 1"><rect width="2" height="1" fill="#00ff00"/></svg>"##;
        let fit = render(svg.as_bytes(), 4, 4, IconScaling::Fit, RED).expect("renders");
        assert_eq!((px(&fit, 0, 0)[3], px(&fit, 0, 1)[3], px(&fit, 3, 2)[3], px(&fit, 0, 3)[3]), (0, 255, 255, 0));
        let stretched = render(svg.as_bytes(), 4, 4, IconScaling::Stretch, RED).expect("renders");
        assert_eq!((px(&stretched, 0, 0)[3], px(&stretched, 3, 3)[3]), (255, 255));
        assert_eq!(SvgDocument::parse(svg.as_bytes(), RED).expect("parses").size(), (2.0, 1.0));
    }

    #[test]
    fn what_is_not_a_document_or_has_no_size_is_an_error() {
        assert!(matches!(render(b"not svg", 16, 16, IconScaling::Fit, RED), Err(SvgError::Parse(_))));
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"/>"##;
        assert_eq!(render(svg, 0, 16, IconScaling::Fit, RED).err(), Some(SvgError::Size));
        assert_eq!(render(svg, MAX_SIDE + 1, 16, IconScaling::Fit, RED).err(), Some(SvgError::Size));
    }

    #[test]
    fn a_document_never_reads_a_file() {
        let path = std::env::temp_dir().join(format!("kb-svg-{}.png", std::process::id()));
        std::fs::write(&path, b"x").expect("write");
        let svg = format!(r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"><image href="{}" width="1" height="1"/></svg>"##, path.display());
        let image = render(svg.as_bytes(), 1, 1, IconScaling::Fit, RED).expect("renders");
        let _ = std::fs::remove_file(&path);
        assert_eq!(px(&image, 0, 0), [0, 0, 0, 0]);
    }
}
