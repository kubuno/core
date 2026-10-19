//! The shared text formats and the embedded Files images, as portable values.
//!
//! Formerly built by the Direct2D renderer as 25 `IDWriteTextFormat` COM objects and 5 WIC-decoded
//! `ID2D1Bitmap1`s; now plain values ([`kubuno_desktop_gfx::TextFormat`], [`kubuno_desktop_gfx::Image`])
//! that each backend resolves through its own cache (the Direct2D renderer creates the DirectWrite
//! format of a value once; the raster canvas shapes with the bundled UI font).

use kubuno_desktop_gfx::{weight, FontStyle, Image, ReadingDirection, TextFormat, WordWrap};

/// The family the Windows UI is set in today (resolved from the system by DirectWrite). The portable
/// backend draws every such UI family with the bundled UI font (Selawik, owner decision D1).
pub const UI_FAMILY_TEXT: &str = "Segoe UI Variable Text";
pub const UI_FAMILY_SMALL: &str = "Segoe UI Variable Small";
pub const UI_FAMILY_DISPLAY: &str = "Segoe UI Variable Display";
/// The icon font of the few glyph icons (chevrons, caption buttons). The portable backend has no such
/// font: it draws those code points as vector icons (`kubuno-desktop-raster`, `fluent_glyph_icon`).
pub const ICON_FAMILY: &str = "Segoe Fluent Icons";

/// The shared formats every control paints with. `Clone`: a subtree painted with another font gets
/// its own set ([`create_text_formats_styled`]).
#[derive(Clone, Debug, PartialEq)]
pub struct TextFormats {
    /// Caption with word wrap + centering, for grid tile names.
    pub caption_wrap: TextFormat,
    /// Body with word wrap (Details pane values - paths…).
    pub body_wrap: TextFormat,
    pub body: TextFormat,
    /// Meta size (`--kb-text-meta`) - `AppBarButton` label ("New" in the
    /// command bar), Text family like the control (not the Small variant).
    pub body_small: TextFormat,
    pub body_strong: TextFormat,
    /// `--kb-text-meta`: metadata, captions.
    pub caption: TextFormat,
    /// Meta size, medium - active tab titles.
    pub caption_strong: TextFormat,
    /// `--kb-text-micro`: badges, counters.
    pub micro: TextFormat,
    pub subtitle: TextFormat,
    /// Medium - `--kb-text-heading`: window/dialog titles, section headers.
    pub heading: TextFormat,
    /// Semibold heading - a heading the web marks `font-semibold`.
    pub heading_strong: TextFormat,
    /// `--kb-text-title`: the object name heading a panel.
    pub title: TextFormat,
    /// `--kb-text-page`: a page title (`h1`).
    pub page: TextFormat,
    /// `--kb-text-page` inside the administration console (`.kb-admin`).
    pub page_admin: TextFormat,
    /// `--kb-text-badge` (10): initials and counters in small avatar / count pills.
    pub role_badge: TextFormat,
    /// `--kb-text-caption` (11): small pills and chips.
    pub role_caption: TextFormat,
    /// `--kb-text-subtitle` (16): a group title a step above a heading.
    pub role_subtitle: TextFormat,
    /// `--kb-text-display` (24): a large greeting or display line.
    pub role_display: TextFormat,
    pub icon_tiny: TextFormat,
    /// Caption buttons (min/max/close): 10px like WinUI's `CaptionButton`.
    pub icon_caption: TextFormat,
    pub icon_small: TextFormat,
    /// Navigation buttons: the original NavigationToolbar uses FontSize=14.
    pub icon_nav: TextFormat,
    pub icon: TextFormat,
    pub icon_large: TextFormat,
}

/// How the text of a part of a window differs from the application's own - a control's `Font`
/// (family, size, bold, italic) and `RightToLeft`. The default changes nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct TextStyle {
    /// Replaces the UI family (not the icon font).
    pub family: Option<String>,
    /// Multiplies every text size (not the icon sizes); `1.0` keeps them.
    pub scale: f32,
    pub bold: bool,
    pub italic: bool,
    /// Lays the text out right to left (Arabic, Hebrew), leading edge on the right.
    pub right_to_left: bool,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self { family: None, scale: 1.0, bold: false, italic: false, right_to_left: false }
    }
}

impl TextFormats {
    /// The application's formats: `font_override` is its own family choice (`AppThemeFontFamily`).
    pub fn new(font_override: Option<&str>) -> Self {
        create_text_formats_styled(font_override, &TextStyle::default())
    }
}

/// The shared text formats restyled by `style` - what a subtree with its own font paints with.
/// `font_override` is the application's own family choice, as for the application's formats.
pub fn create_text_formats_styled(font_override: Option<&str>, style: &TextStyle) -> TextFormats {
    // AppThemeFontFamily: a custom family replaces every Segoe UI Variable
    // optical variant (the original swaps ContentControlThemeFontFamily). The
    // font choice comes from the app (settings) and is injected here - the
    // controls crate doesn't know about `services::settings`.
    let custom: Option<String> = style
        .family
        .as_deref()
        .or(font_override)
        .filter(|f| !f.trim().is_empty())
        .map(str::to_owned);
    let make = |family: &str, w: u16, size: f32| -> TextFormat {
        // A user's chosen font replaces the UI family; otherwise the family
        // passed here - the OS's own "Segoe UI Variable" optical variants -
        // resolves from the SYSTEM collection under DirectWrite, and to the
        // bundled UI font under the portable backend. Icon fonts are never
        // replaced.
        let text_font = family.starts_with("Segoe UI Variable");
        let family = match (&custom, text_font) {
            (Some(f), true) => f.as_str(),
            _ => family,
        };
        let mut format = if text_font {
            let w = if style.bold && w < weight::BOLD { weight::BOLD } else { w };
            let mut f = TextFormat::new(family, (size * style.scale).max(1.0), w);
            if style.italic {
                f = f.with_style(FontStyle::Italic);
            }
            if style.right_to_left {
                f = f.with_direction(ReadingDirection::RightToLeft);
            }
            f
        } else {
            TextFormat::new(family, size, w)
        };
        format.wrap = WordWrap::NoWrap;
        format
    };

    // The web allows SIX text sizes and no others (`--kb-text-*`): micro 10.5,
    // meta 11.5, body 13.5, heading 15.5, title 21.5, page 22.5.
    // `MEDIUM` is this system's heaviest step - there is no bold.
    use crate::themes::shape::text as ts;
    const MEDIUM: u16 = weight::MEDIUM;
    const NORMAL: u16 = weight::NORMAL;
    TextFormats {
        caption_wrap: make(UI_FAMILY_SMALL, NORMAL, ts::META).with_wrap(WordWrap::EmergencyBreak),
        body_wrap: make(UI_FAMILY_TEXT, NORMAL, ts::BODY).with_wrap(WordWrap::EmergencyBreak),
        body: make(UI_FAMILY_TEXT, NORMAL, ts::BODY),
        body_small: make(UI_FAMILY_TEXT, NORMAL, ts::META),
        body_strong: make(UI_FAMILY_TEXT, MEDIUM, ts::BODY),
        caption: make(UI_FAMILY_SMALL, NORMAL, ts::META),
        caption_strong: make(UI_FAMILY_SMALL, MEDIUM, ts::META),
        micro: make(UI_FAMILY_SMALL, NORMAL, ts::MICRO),
        subtitle: make(UI_FAMILY_TEXT, MEDIUM, ts::BODY),
        heading: make(UI_FAMILY_TEXT, MEDIUM, ts::HEADING),
        // `text-base font-semibold`: the semi-bold (600) weight of the UI
        // font. Used for the waffle's « Vos favoris ».
        heading_strong: make(UI_FAMILY_TEXT, weight::SEMI_BOLD, ts::HEADING),
        // Titles and page titles are NOT bold in this system; the size carries
        // the hierarchy, not the weight.
        title: make(UI_FAMILY_DISPLAY, NORMAL, ts::TITLE),
        page: make(UI_FAMILY_DISPLAY, NORMAL, ts::PAGE),
        page_admin: make(UI_FAMILY_DISPLAY, NORMAL, ts::PAGE_ADMIN),
        role_badge: make(UI_FAMILY_SMALL, NORMAL, ts::BADGE),
        role_caption: make(UI_FAMILY_SMALL, NORMAL, ts::CAPTION),
        role_subtitle: make(UI_FAMILY_TEXT, NORMAL, ts::SUBTITLE),
        role_display: make(UI_FAMILY_DISPLAY, NORMAL, ts::DISPLAY),
        // The chevrons of a ScrollBar's `RepeatButton`: 8 px.
        icon_tiny: make(ICON_FAMILY, NORMAL, 8.0),
        icon_caption: make(ICON_FAMILY, NORMAL, 10.0),
        icon_small: make(ICON_FAMILY, NORMAL, 12.0),
        icon_nav: make(ICON_FAMILY, NORMAL, 14.0),
        icon: make(ICON_FAMILY, NORMAL, 16.0),
        icon_large: make(ICON_FAMILY, NORMAL, 28.0),
    }
}

/// Bitmaps decoded from the original Files image assets.
#[derive(Clone, Debug)]
pub struct Images {
    pub folder: Image,
    pub home: Image,
    pub star: Image,
    pub cloud: Image,
    pub tags: Image,
}

impl Images {
    /// The embedded assets, decoded once per process (so their ids, and every backend cache keyed on
    /// them, stay stable).
    pub fn embedded() -> &'static Images {
        static IMAGES: std::sync::OnceLock<Images> = std::sync::OnceLock::new();
        IMAGES.get_or_init(|| {
            let load = |bytes: &'static [u8]| {
                decode_png(bytes).unwrap_or_else(|| {
                    tracing::error!("an embedded Files image failed to decode");
                    // A transparent pixel keeps every caller drawing (nothing visible) rather than failing.
                    Image::from_premultiplied_rgba(1, 1, vec![0; 4]).expect("1x1 image")
                })
            };
            Images {
                folder: load(include_bytes!("../assets/FolderIcon.png")),
                home: load(include_bytes!("../assets/fluent-icons/Home.png")),
                star: load(include_bytes!("../assets/fluent-icons/Star.png")),
                cloud: load(include_bytes!("../assets/fluent-icons/CloudDrive.png")),
                tags: load(include_bytes!("../assets/fluent-icons/FileTags.png")),
            }
        })
    }
}

/// Decodes a PNG into a premultiplied [`Image`] - pure Rust, identical on every OS.
pub fn decode_png(bytes: &[u8]) -> Option<Image> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    let src = &buf[..info.buffer_size()];
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => src.to_vec(),
        png::ColorType::Rgb => src.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => src.as_chunks::<2>().0.iter().flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => src.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        // `normalize_to_color8` expands palettes.
        png::ColorType::Indexed => return None,
    };
    Image::from_straight_rgba(w, h, rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_images_decode() {
        let images = Images::embedded();
        for img in [&images.folder, &images.home, &images.star, &images.cloud, &images.tags] {
            assert!(img.width() > 0 && img.height() > 0);
        }
    }

    #[test]
    fn a_family_override_replaces_the_ui_family_only() {
        let f = TextFormats::new(Some("Selawik"));
        assert_eq!(&*f.body.family, "Selawik");
        assert_eq!(&*f.icon.family, ICON_FAMILY);
        let default = TextFormats::new(None);
        assert_eq!(&*default.body.family, UI_FAMILY_TEXT);
        assert_eq!(default.caption_wrap.wrap, WordWrap::EmergencyBreak);
    }
}
