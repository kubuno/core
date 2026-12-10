//! Text shaping and layout on parley.
//!
//! Two kinds of families (PORTABLE-DESKTOP.md 5.1):
//!
//! * **Interface text** (decision D1): every UI family a [`TextFormat`] names (Segoe UI Variable,
//!   Segoe UI, Selawik, the WinForms message font... see `kubuno_desktop_fonts::is_ui_family`) is
//!   set in the bundled Selawik faces, registered from memory under one family name with their real
//!   weights. fontique is created WITHOUT system fonts, so the layout - and therefore the pixels -
//!   is the same on every OS.
//! * **Document text** (decision D2): any other family (Arial, Times New Roman...) is looked up in
//!   the fonts of the system (`sysfonts`), registered on first use, with the UI font as fallback.
//!
//! [`RunBrush`] carries which colour a glyph run is drawn with: 0 = the brush given to the draw
//! call, `i` = the colour of the `i`-th run of a [`TextLayout`].

use std::collections::HashMap;
use std::sync::Arc;

use kubuno_desktop_gfx::{FontStyle, ReadingDirection, TextFormat, TextLayout, WordWrap};
use parley::fontique::{Blob, Collection, CollectionOptions, FontInfoOverride, GenericFamily, SourceCache};
use parley::{
    Alignment, AlignmentOptions, FontContext, FontFamily, FontFamilyName, FontWeight, Layout, LayoutContext, LineHeight, OverflowWrap,
    StyleProperty, TextWrapMode,
};

use crate::sysfonts::SystemFontIndex;

/// Beyond this many entries the measurement cache is simply cleared (a UI measures the same few
/// hundred strings over and over; an unbounded cache would grow with every distinct path shown).
const MEASURE_CACHE_LIMIT: usize = 8192;

/// Which colour a glyph run is drawn with: 0 = the draw call's brush, `i` = run `i - 1`'s colour.
pub type RunBrush = u16;

pub struct TextEngine {
    font_cx: FontContext,
    layout_cx: LayoutContext<RunBrush>,
    measures: HashMap<(String, TextFormat), f32>,
    vertical: HashMap<(u64, u32), VerticalMetrics>,
    ui_font: Option<parley::FontData>,
    /// A fallback family registered after the UI font (glyphs Selawik lacks: CJK typed through an
    /// IME, symbols). Spike S2 stand-in for the defined fallback chain of PORTABLE-DESKTOP.md 4.6.
    fallback: bool,
    /// The system font directories, indexed the first time a document family is asked for.
    system: Option<SystemFontIndex>,
    /// Document families already looked up (lower case): whether the system had them.
    documents: HashMap<String, bool>,
    /// Whether the UI font has a character (from its character map), memoised.
    ui_chars: HashMap<char, bool>,
    /// The system fallback families registered so far (`None`: not looked up yet), see
    /// [`SYSTEM_FALLBACK`].
    system_fallback: Option<Vec<&'static str>>,
    /// Whether a font (id, face index) draws colour glyphs (emoji), decided once; see [`TextEngine::is_colour_font`].
    colour_fonts: HashMap<(u64, u32), bool>,
}

/// The system families a character the UI font lacks (arrows, symbols) is drawn with, per OS, in
/// order - what DirectWrite's own fallback picks on Windows. Until a fallback set is bundled
/// (PORTABLE-DESKTOP.md 4.6, decision D7), such characters are the one place the interface can
/// differ between operating systems; `KUBUNO_FONT_FALLBACK=none` turns the system fallback off.
#[cfg(windows)]
const SYSTEM_FALLBACK: &[&str] = &["Segoe UI Emoji", "Segoe UI Symbol", "Segoe UI Historic"];
#[cfg(target_os = "macos")]
const SYSTEM_FALLBACK: &[&str] = &["Apple Symbols", "Arial Unicode MS", "Apple Color Emoji"];
#[cfg(all(unix, not(target_os = "macos")))]
const SYSTEM_FALLBACK: &[&str] = &["DejaVu Sans", "Noto Sans Symbols 2", "Noto Sans Symbols", "Noto Sans", "Noto Color Emoji"];
#[cfg(not(any(windows, unix)))]
const SYSTEM_FALLBACK: &[&str] = &[];

/// The family name the fallback faces are registered under.
pub const FALLBACK_FAMILY: &str = "Kubuno Fallback";

/// Vertical font metrics per unit of font size (multiply by the size in DIP).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VerticalMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub line_gap: f32,
}

/// The vertical metrics DirectWrite reports for a font: the OS/2 typographic metrics when the font
/// sets `USE_TYPO_METRICS`, else the win ascent/descent with a line gap only for what the hhea line
/// spacing exceeds them by.
fn read_vertical_metrics(data: &[u8], index: u32) -> Option<VerticalMetrics> {
    use skrifa::raw::TableProvider;
    let font = skrifa::FontRef::from_index(data, index).ok()?;
    let upem = font.head().ok()?.units_per_em() as f32;
    let hhea = font.hhea().ok()?;
    let os2 = font.os2().ok()?;
    const USE_TYPO_METRICS: u16 = 1 << 7;
    if os2.fs_selection().bits() & USE_TYPO_METRICS != 0 {
        let asc = os2.s_typo_ascender() as f32;
        let desc = -(os2.s_typo_descender() as f32);
        let gap = (os2.s_typo_line_gap() as f32).max(0.0);
        return Some(VerticalMetrics { ascent: asc / upem, descent: desc / upem, line_gap: gap / upem });
    }
    let (asc, desc) = (os2.us_win_ascent() as f32, os2.us_win_descent() as f32);
    let hhea_height = hhea.ascender().to_i16() as f32 - hhea.descender().to_i16() as f32 + hhea.line_gap().to_i16() as f32;
    let gap = (hhea_height - (asc + desc)).max(0.0);
    Some(VerticalMetrics { ascent: asc / upem, descent: desc / upem, line_gap: gap / upem })
}

impl Default for TextEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// A run of a rich layout: its byte range, its font override, its brush index, whether it has a
/// colour of its own, an underline, a strikethrough.
type RunStyle = (std::ops::Range<usize>, Option<Props>, u16, bool, bool, bool);

/// The resolved font of a format or a run: family stack, size, weight, style.
struct Props {
    family: Vec<FontFamilyName<'static>>,
    size: f32,
    weight: f32,
    style: parley::FontStyle,
}

impl TextEngine {
    pub fn new() -> Self {
        let mut collection = Collection::new(CollectionOptions { shared: false, system_fonts: false });
        for face in kubuno_desktop_fonts::UI_FACES {
            let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(face.data);
            collection.register_fonts(
                Blob::new(data),
                Some(FontInfoOverride {
                    family_name: Some(kubuno_desktop_fonts::UI_FAMILY),
                    weight: Some(FontWeight::new(face.weight as f32)),
                    ..Default::default()
                }),
            );
        }
        if let Some(id) = collection.family_id(kubuno_desktop_fonts::UI_FAMILY) {
            for generic in [GenericFamily::SansSerif, GenericFamily::SystemUi, GenericFamily::UiSansSerif] {
                collection.set_generic_families(generic, std::iter::once(id));
            }
        } else {
            tracing::error!("the bundled UI font did not register");
        }
        Self {
            font_cx: FontContext { collection, source_cache: SourceCache::default() },
            layout_cx: LayoutContext::new(),
            measures: HashMap::new(),
            vertical: HashMap::new(),
            ui_font: None,
            fallback: false,
            system: None,
            documents: HashMap::new(),
            ui_chars: HashMap::new(),
            system_fallback: None,
            colour_fonts: HashMap::new(),
        }
    }

    /// Whether the UI font draws every character of `text` (control characters aside).
    fn ui_covers(&mut self, text: &str) -> bool {
        use skrifa::MetadataProvider;
        let mut font = None;
        for ch in text.chars() {
            if ch.is_control() || ch.is_whitespace() {
                continue;
            }
            let known = match self.ui_chars.get(&ch) {
                Some(k) => *k,
                None => {
                    let face = font.get_or_insert_with(|| skrifa::FontRef::new(kubuno_desktop_fonts::ui_face_for_weight(400).data).ok());
                    let has = face.as_ref().is_some_and(|f| f.charmap().map(ch).is_some());
                    self.ui_chars.insert(ch, has);
                    has
                }
            };
            if !known {
                return false;
            }
        }
        true
    }

    /// Registers the system fallback families (once), when the system fallback is on.
    fn ensure_system_fallback(&mut self) {
        if self.system_fallback.is_some() {
            return;
        }
        let off = std::env::var("KUBUNO_FONT_FALLBACK").is_ok_and(|v| v.trim().eq_ignore_ascii_case("none"));
        let mut found = Vec::new();
        if !off {
            for family in SYSTEM_FALLBACK {
                if self.ensure_document_family(family) {
                    found.push(*family);
                }
            }
        }
        self.measures.clear();
        self.system_fallback = Some(found);
    }

    /// Registers a font file (TTF/OTF/TTC) as the fallback family, used for characters the UI font
    /// does not have. Returns false when the data holds no usable face.
    pub fn add_fallback_font(&mut self, data: Vec<u8>) -> bool {
        let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(data);
        let added = self
            .font_cx
            .collection
            .register_fonts(Blob::new(data), Some(FontInfoOverride { family_name: Some(FALLBACK_FAMILY), ..Default::default() }));
        if added.is_empty() {
            return false;
        }
        self.fallback = true;
        self.measures.clear();
        true
    }

    /// Whether the system has document family `family` (registering its files on first use).
    fn ensure_document_family(&mut self, family: &str) -> bool {
        let key = family.trim().to_lowercase();
        if let Some(found) = self.documents.get(&key) {
            return *found;
        }
        let index = self.system.get_or_insert_with(SystemFontIndex::scan);
        let files: Vec<_> = index.files(&key).to_vec();
        let mut found = false;
        for path in files {
            let Ok(bytes) = std::fs::read(&path) else { continue };
            let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(bytes);
            let added = self
                .font_cx
                .collection
                .register_fonts(Blob::new(data), Some(FontInfoOverride { family_name: Some(family.trim()), ..Default::default() }));
            found |= !added.is_empty();
        }
        if !found {
            tracing::debug!("document font {family} not found on this system: set in the UI font");
        }
        self.documents.insert(key, found);
        found
    }

    /// The family stack, weight and style `format`-like values resolve to.
    fn props(&mut self, family: &str, size: f32, weight: u16, style: FontStyle) -> Props {
        let ui = kubuno_desktop_fonts::is_ui_family(family) || !self.ensure_document_family(family);
        let mut stack = Vec::with_capacity(3);
        if !ui {
            stack.push(FontFamilyName::Named(std::borrow::Cow::Owned(family.trim().to_string())));
        }
        stack.push(FontFamilyName::named(kubuno_desktop_fonts::UI_FAMILY));
        if self.fallback {
            stack.push(FontFamilyName::named(FALLBACK_FAMILY));
        }
        for family in self.system_fallback.iter().flatten() {
            stack.push(FontFamilyName::named(family));
        }
        let (weight, style) = if ui {
            // Medium is drawn with Semibold (owner decision, `kubuno_desktop_fonts::ui_weight`), and
            // no italic face is bundled: an italic or oblique is the upright face slanted (fontique
            // reports the skew, the canvas shears the outlines).
            let style = match style {
                FontStyle::Normal => parley::FontStyle::Normal,
                FontStyle::Italic | FontStyle::Oblique => parley::FontStyle::Oblique(Some(kubuno_desktop_fonts::SYNTHETIC_OBLIQUE_DEGREES)),
            };
            (kubuno_desktop_fonts::ui_weight(weight) as f32, style)
        } else {
            let style = match style {
                FontStyle::Normal => parley::FontStyle::Normal,
                FontStyle::Italic => parley::FontStyle::Italic,
                FontStyle::Oblique => parley::FontStyle::Oblique(None),
            };
            (weight as f32, style)
        };
        Props { family: stack, size, weight, style }
    }

    /// Lays `text` out with `format`, in DIP. `max_width` breaks lines when the format wraps.
    pub fn layout(&mut self, text: &str, format: &TextFormat, max_width: Option<f32>) -> Layout<RunBrush> {
        let rich = TextLayout::new(text, format.clone(), max_width.unwrap_or(f32::MAX), f32::MAX);
        self.layout_rich(&rich, max_width)
    }

    /// Lays a multi-run paragraph out (runs applied over the base format), lines broken at
    /// `max_width` when the format wraps.
    pub fn layout_rich(&mut self, layout: &TextLayout, max_width: Option<f32>) -> Layout<RunBrush> {
        if self.system_fallback.is_none() && !self.ui_covers(&layout.text) {
            self.ensure_system_fallback();
        }
        let format = &layout.format;
        let base = self.props(&format.family, format.size, format.weight, format.style);
        let runs: Vec<RunStyle> = layout
            .runs
            .iter()
            .enumerate()
            .filter_map(|(i, run)| {
                let range = clamp_range(&layout.text, &run.range)?;
                let restyled = run.family.is_some() || run.size.is_some() || run.weight.is_some() || run.style.is_some();
                let props = restyled.then(|| {
                    let family = run.family.as_deref().unwrap_or(&format.family).to_string();
                    self.props(&family, run.size.unwrap_or(format.size), run.weight.unwrap_or(format.weight), run.style.unwrap_or(format.style))
                });
                Some((range, props, (i + 1) as u16, run.color.is_some(), run.underline, run.strikethrough))
            })
            .collect();

        let mut builder = self.layout_cx.ranged_builder(&mut self.font_cx, &layout.text, 1.0, false);
        builder.push_default(StyleProperty::FontFamily(FontFamily::List(std::borrow::Cow::Owned(base.family))));
        builder.push_default(StyleProperty::FontSize(base.size));
        builder.push_default(StyleProperty::FontWeight(FontWeight::new(base.weight)));
        builder.push_default(StyleProperty::FontStyle(base.style));
        builder.push_default(StyleProperty::LineHeight(LineHeight::MetricsRelative(1.0)));
        builder.push_default(StyleProperty::Brush(0));
        if let Ok(lang) = parley::fontique::Language::parse(&format.locale) {
            builder.push_default(StyleProperty::Locale(Some(lang)));
        }
        match format.wrap {
            WordWrap::NoWrap => builder.push_default(StyleProperty::TextWrapMode(TextWrapMode::NoWrap)),
            WordWrap::Wrap => builder.push_default(StyleProperty::TextWrapMode(TextWrapMode::Wrap)),
            WordWrap::EmergencyBreak => {
                builder.push_default(StyleProperty::TextWrapMode(TextWrapMode::Wrap));
                builder.push_default(StyleProperty::OverflowWrap(OverflowWrap::Anywhere));
            }
        }
        for (range, props, brush, coloured, underline, strike) in runs {
            if let Some(p) = props {
                builder.push(StyleProperty::FontFamily(FontFamily::List(std::borrow::Cow::Owned(p.family))), range.clone());
                builder.push(StyleProperty::FontSize(p.size), range.clone());
                builder.push(StyleProperty::FontWeight(FontWeight::new(p.weight)), range.clone());
                builder.push(StyleProperty::FontStyle(p.style), range.clone());
            }
            if coloured {
                builder.push(StyleProperty::Brush(brush), range.clone());
            }
            if underline {
                builder.push(StyleProperty::Underline(true), range.clone());
            }
            if strike {
                builder.push(StyleProperty::Strikethrough(true), range.clone());
            }
        }
        let mut out = builder.build(&layout.text);
        let width = match format.wrap {
            WordWrap::NoWrap => None,
            _ => max_width,
        };
        out.break_all_lines(width);
        // Alignment is applied by the canvas per line (DirectWrite's rules); parley only justifies.
        let alignment = match (layout.align, format.direction) {
            (kubuno_desktop_gfx::TextAlign::Justified, _) if width.is_some() => Alignment::Justify,
            _ => Alignment::Left,
        };
        out.align(alignment, AlignmentOptions::default());
        out
    }

    /// Whether `font` draws colour glyphs (an emoji font: COLR layers or sbix / CBDT bitmaps). Such a run does not
    /// take part in the line box (see `canvas::line_box`): an emoji is drawn into the em box of the text around it.
    pub fn is_colour_font(&mut self, font: &parley::FontData) -> bool {
        let key = (font.data.id(), font.index);
        *self.colour_fonts.entry(key).or_insert_with(|| crate::color_glyphs::font_has_colour(font.data.data(), font.index))
    }

    /// The regular UI face, as parley hands fonts out (what an empty line is measured with).
    pub fn ui_font(&mut self) -> parley::FontData {
        if self.ui_font.is_none() {
            let face = kubuno_desktop_fonts::ui_face_for_weight(400);
            let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(face.data);
            self.ui_font = Some(parley::FontData::new(Blob::new(data), 0));
        }
        self.ui_font.clone().unwrap_or_else(|| parley::FontData::new(Blob::new(Arc::new(Vec::<u8>::new())), 0))
    }

    /// The vertical metrics of `font` per unit of font size, as DirectWrite reports them (see
    /// `read_vertical_metrics`). Cached per font.
    pub fn vertical_metrics(&mut self, font: &parley::FontData) -> VerticalMetrics {
        let key = (font.data.id(), font.index);
        if let Some(m) = self.vertical.get(&key) {
            return *m;
        }
        let m = read_vertical_metrics(font.data.data(), font.index).unwrap_or(VerticalMetrics { ascent: 0.8, descent: 0.2, line_gap: 0.0 });
        self.vertical.insert(key, m);
        m
    }

    /// The vertical metrics of the face `format` resolves to (for an empty text, a caret).
    pub fn format_metrics(&mut self, format: &TextFormat) -> VerticalMetrics {
        let layout = self.layout("x", format, None);
        let font = layout
            .lines()
            .flat_map(|l| l.items().collect::<Vec<_>>())
            .find_map(|item| match item {
                parley::PositionedLayoutItem::GlyphRun(run) => Some(run.run().font().clone()),
                _ => None,
            });
        let font = font.unwrap_or_else(|| self.ui_font());
        self.vertical_metrics(&font)
    }

    /// The advance of `text` in `format`, trailing whitespace included (DirectWrite's
    /// `widthIncludingTrailingWhitespace`), cached.
    pub fn measure(&mut self, text: &str, format: &TextFormat) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let key = (text.to_string(), format.clone());
        if let Some(w) = self.measures.get(&key) {
            return *w;
        }
        let w = self.layout(text, format, None).full_width();
        if self.measures.len() >= MEASURE_CACHE_LIMIT {
            self.measures.clear();
        }
        self.measures.insert(key, w);
        w
    }
}

/// `range` clamped to `text` and rounded down to character boundaries; `None` when empty.
fn clamp_range(text: &str, range: &std::ops::Range<usize>) -> Option<std::ops::Range<usize>> {
    let fix = |mut b: usize| {
        b = b.min(text.len());
        while !text.is_char_boundary(b) {
            b -= 1;
        }
        b
    };
    let (s, e) = (fix(range.start), fix(range.end));
    (e > s).then_some(s..e)
}

/// Whether a format's reading direction is right to left.
pub fn is_rtl(format: &TextFormat) -> bool {
    format.direction == ReadingDirection::RightToLeft
}
