//! Text shaping and layout on parley, from the bundled UI font only.
//!
//! fontique is created WITHOUT system fonts: the only faces it knows are the bundled Selawik ones,
//! registered from memory under one family name with their real weights (Selawik 1.01 declares one
//! family per weight; the override groups them so CSS weight matching works). Every UI family a
//! [`TextFormat`] names (Segoe UI Variable today, Selawik tomorrow) resolves to that family, so the
//! layout - and therefore the pixels - is the same on every OS.

use std::collections::HashMap;
use std::sync::Arc;

use kubuno_desktop_gfx::{FontStyle, ReadingDirection, TextFormat, WordWrap};
use parley::fontique::{Blob, Collection, CollectionOptions, FontInfoOverride, GenericFamily, SourceCache};
use parley::{
    Alignment, AlignmentOptions, FontContext, FontFamily, FontFamilyName, FontWeight, Layout, LayoutContext, LineHeight, OverflowWrap,
    StyleProperty, TextWrapMode,
};

/// Beyond this many entries the measurement cache is simply cleared (a UI measures the same few
/// hundred strings over and over; an unbounded cache would grow with every distinct path shown).
const MEASURE_CACHE_LIMIT: usize = 8192;

pub struct TextEngine {
    font_cx: FontContext,
    layout_cx: LayoutContext<()>,
    measures: HashMap<(String, TextFormat), f32>,
    vertical: HashMap<(u64, u32), VerticalMetrics>,
    ui_font: Option<parley::FontData>,
    /// A fallback family registered after the UI font (glyphs Selawik lacks: CJK typed through an
    /// IME, symbols). Spike S2 stand-in for the defined fallback chain of PORTABLE-DESKTOP.md 4.6.
    fallback: bool,
}

/// The family name the fallback faces are registered under.
pub const FALLBACK_FAMILY: &str = "Kubuno Fallback";

/// Vertical font metrics per unit of font size (multiply by the size in DIP).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VerticalMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub line_gap: f32,
}

fn read_vertical_metrics(data: &[u8], index: u32) -> Option<VerticalMetrics> {
    use skrifa::raw::TableProvider;
    let font = skrifa::FontRef::from_index(data, index).ok()?;
    let upem = font.head().ok()?.units_per_em() as f32;
    let hhea = font.hhea().ok()?;
    let os2 = font.os2().ok()?;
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
        }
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

    /// Lays `text` out with `format`, in DIP. `max_width` breaks lines when the format wraps.
    pub fn layout(&mut self, text: &str, format: &TextFormat, max_width: Option<f32>) -> Layout<()> {
        let mut builder = self.layout_cx.ranged_builder(&mut self.font_cx, text, 1.0, false);
        // Whatever family the format names, the portable backend sets UI text in the bundled UI
        // family (owner decision D1); documents are not drawn through this path.
        const STACK: &[FontFamilyName<'static>] =
            &[FontFamilyName::named(kubuno_desktop_fonts::UI_FAMILY), FontFamilyName::named(FALLBACK_FAMILY)];
        if self.fallback {
            builder.push_default(StyleProperty::FontFamily(FontFamily::List(std::borrow::Cow::Borrowed(STACK))));
        } else {
            builder.push_default(StyleProperty::FontFamily(FontFamily::named(kubuno_desktop_fonts::UI_FAMILY)));
        }
        builder.push_default(StyleProperty::FontSize(format.size));
        // Medium is drawn with Semibold (owner decision, `kubuno_desktop_fonts::ui_weight`): the
        // bundled family then has an exact face for it, matched without synthesis.
        builder.push_default(StyleProperty::FontWeight(FontWeight::new(kubuno_desktop_fonts::ui_weight(format.weight) as f32)));
        // No italic face is bundled: an italic or oblique is synthesised by slanting the upright face
        // (fontique reports the skew, the canvas shears the outlines).
        builder.push_default(StyleProperty::FontStyle(match format.style {
            FontStyle::Normal => parley::FontStyle::Normal,
            FontStyle::Italic | FontStyle::Oblique => {
                parley::FontStyle::Oblique(Some(kubuno_desktop_fonts::SYNTHETIC_OBLIQUE_DEGREES))
            }
        }));
        builder.push_default(StyleProperty::LineHeight(LineHeight::MetricsRelative(1.0)));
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
        let mut layout = builder.build(text);
        let width = match format.wrap {
            WordWrap::NoWrap => None,
            _ => max_width,
        };
        layout.break_all_lines(width);
        let alignment = match format.direction {
            ReadingDirection::LeftToRight => Alignment::Start,
            ReadingDirection::RightToLeft => Alignment::End,
        };
        layout.align(alignment, AlignmentOptions::default());
        layout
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

    /// The vertical metrics of `font` per unit of font size, as DirectWrite reports them for a
    /// TrueType font without `USE_TYPO_METRICS`: ascent and descent from the OS/2 win metrics, and
    /// a line gap only for what the hhea line spacing exceeds them by. Cached per font.
    pub fn vertical_metrics(&mut self, font: &parley::FontData) -> VerticalMetrics {
        let key = (font.data.id(), font.index);
        if let Some(m) = self.vertical.get(&key) {
            return *m;
        }
        let m = read_vertical_metrics(font.data.data(), font.index).unwrap_or(VerticalMetrics { ascent: 0.8, descent: 0.2, line_gap: 0.0 });
        self.vertical.insert(key, m);
        m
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
