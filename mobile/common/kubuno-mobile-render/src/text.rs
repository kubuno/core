//! Text: measuring with the font's advances, line breaking (word wrap, ellipsis) and drawing a line from the glyph
//! outlines (skrifa), in the regular or bold face (bold is synthesised by stroking when no bold face is loaded).
//!
//! Measures are plain sums of the glyph advances, left to right, so measuring a string once and extending the sum
//! character by character gives the very same `f32` as measuring every candidate string from scratch: the wrap and
//! ellipsis searches below do that, in linear time, with the results of the quadratic search they replace.
//!
//! Reading a glyph's outline from the font (skrifa) is the costly part of drawing a line of text; the
//! outline is the same wherever the glyph lands, so [`draw_text`] reads it once into a byte-capped
//! cache (the shared raster's [`kubuno_render_core::Lru`]) and then only translates it into each
//! line's path. The assembled path and its `fill_path` are unchanged, so the pixels are identical -
//! the cache only skips re-parsing the outline. (A coverage-mask cache, as the desktop uses, would
//! skip the fill too but quantise the sub-pixel position; that is left for a dedicated pass.)

use std::sync::{Arc, LazyLock, Mutex};

use skrifa::instance::{LocationRef, Size as FontSize};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::{FontRef, GlyphId, MetadataProvider};
use tiny_skia as sk;

use kubuno_render_core::Lru;

use crate::canvas::{path_builder, recycle, Canvas};
use crate::view::Rgba;
use crate::FontHandle;

/// Bytes of parsed glyph outlines kept (one copy, process-wide; a UI uses a few hundred).
const GLYPH_CACHE_BYTES: usize = 1 << 20;

/// The glyph-outline cache: keyed by (the face's byte identity, glyph id, pixel size as f32 bits),
/// each value the glyph's outline at the origin (or `None` for a glyph with no outline, e.g. a space,
/// so it is not looked up again).
type GlyphCache = Lru<(usize, u32, u32), Option<Arc<sk::Path>>>;

/// The glyph outlines read so far, at origin (baseline at y = 0, y down). One process-wide cache
/// behind a lock, so the band-parallel paint (`crate::frame`) reads each glyph once for the whole
/// process; the shared LRU holds it within the byte cap.
static GLYPHS: LazyLock<Mutex<GlyphCache>> = LazyLock::new(|| Mutex::new(Lru::new(GLYPH_CACHE_BYTES)));

fn glyphs() -> std::sync::MutexGuard<'static, GlyphCache> {
    GLYPHS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Give the glyph outlines back (the window went idle or hidden).
pub(crate) fn clear_cache() {
    glyphs().clear();
    color_glyphs().clear();
}

/// The outline of glyph `gid` of the face `data` at `px` pixels (origin on the baseline, y down),
/// cached. `None` for a glyph with no outline.
fn glyph_outline(data: &[u8], gid: GlyphId, px: f32) -> Option<Arc<sk::Path>> {
    let key = (data.as_ptr() as usize, gid.to_u32(), px.to_bits());
    if let Some(hit) = glyphs().get(&key) {
        return hit.clone();
    }
    let path = build_outline(data, gid, px).map(Arc::new);
    let bytes = path.as_ref().map_or(0, |p| p.points().len() * 8 + p.len() + 32);
    glyphs().insert(key, path.clone(), bytes);
    path
}

/// Reads glyph `gid`'s outline from the font into a path at the origin (dx = dy = 0).
fn build_outline(data: &[u8], gid: GlyphId, px: f32) -> Option<sk::Path> {
    let fr = FontRef::from_index(data, 0).ok()?;
    let glyph = fr.outline_glyphs().get(gid)?;
    let mut pb = sk::PathBuilder::new();
    let mut pen = SkiaPen { pb: &mut pb, dx: 0.0, dy: 0.0 };
    let _ = glyph.draw(DrawSettings::unhinted(FontSize::new(px), LocationRef::default()), &mut pen);
    pb.finish()
}

// ── Colour emoji ────────────────────────────────────────────────────────────────────────────────────────────────

/// How a character of a text line is drawn.
#[derive(Clone, Copy)]
enum Cls {
    /// A glyph of the text font.
    Main(GlyphId),
    /// A colour glyph of the emoji font (the text font lacks the character).
    Emoji(GlyphId),
    /// Joins and modifiers with no shape of their own here (ZWJ, variation selectors, skin tones): not drawn, no width.
    Invisible,
    /// Neither font has it: skipped, with a narrow gap.
    Missing,
}

/// Whether `c` only modifies or joins emoji (and so is neither drawn nor given a width when an emoji font is loaded).
fn is_emoji_joiner(c: char) -> bool {
    matches!(c, '\u{200D}' | '\u{20E3}' | '\u{FE00}'..='\u{FE0F}' | '\u{1F3FB}'..='\u{1F3FF}')
}

/// The faces of one text style at one size: the text font and, when the shell loaded one, the colour-emoji font.
struct Resolver<'a> {
    main_map: skrifa::charmap::Charmap<'a>,
    main_metrics: skrifa::metrics::GlyphMetrics<'a>,
    emoji: Option<(skrifa::charmap::Charmap<'a>, skrifa::metrics::GlyphMetrics<'a>)>,
}

impl<'a> Resolver<'a> {
    fn new(font: &'a FontHandle, bold: bool, px: f32) -> Option<Self> {
        let main = FontRef::from_index(font.data(bold), 0).ok()?;
        let size = FontSize::new(px);
        let emoji = font
            .emoji_data()
            .and_then(|d| FontRef::from_index(d, 0).ok())
            .map(|e| (e.charmap(), e.glyph_metrics(size, LocationRef::default())));
        Some(Self { main_map: main.charmap(), main_metrics: main.glyph_metrics(size, LocationRef::default()), emoji })
    }

    fn classify(&self, c: char) -> Cls {
        if let Some(g) = self.main_map.map(c).filter(|g| g.to_u32() != 0) {
            return Cls::Main(g);
        }
        if let Some((map, _)) = &self.emoji {
            if is_emoji_joiner(c) {
                return Cls::Invisible;
            }
            if let Some(g) = map.map(c).filter(|g| g.to_u32() != 0) {
                return Cls::Emoji(g);
            }
        }
        Cls::Missing
    }

    /// The advance of `c` at `px` (what [`draw_text`] moves the pen by).
    fn advance(&self, c: char, px: f32) -> f32 {
        match self.classify(c) {
            Cls::Main(g) => self.main_metrics.advance_width(g).unwrap_or(px * 0.5),
            Cls::Emoji(g) => self.emoji.as_ref().and_then(|(_, m)| m.advance_width(g)).unwrap_or(px * 1.2),
            Cls::Invisible => 0.0,
            Cls::Missing => px * 0.3,
        }
    }
}

/// A rendered colour glyph ready to blend: premultiplied pixels and where they sit from the pen origin.
struct ColorImage {
    pixmap: sk::Pixmap,
    left: i32,
    top: i32,
}

/// Bytes of colour glyph images kept.
const COLOR_CACHE_BYTES: usize = 4 << 20;

type ColorKey = (usize, u32, u32, [u8; 4]);

/// The colour glyphs rendered so far (emoji font identity, glyph, pixel size, text colour), `None` for a glyph the font
/// has no colour for.
static COLOR_GLYPHS: LazyLock<Mutex<Lru<ColorKey, Option<Arc<ColorImage>>>>> = LazyLock::new(|| Mutex::new(Lru::new(COLOR_CACHE_BYTES)));

fn color_glyphs() -> std::sync::MutexGuard<'static, Lru<ColorKey, Option<Arc<ColorImage>>>> {
    COLOR_GLYPHS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The colour image of emoji glyph `gid` at `px`, cached.
fn color_image(data: &[u8], gid: GlyphId, px: f32, fg: [u8; 4]) -> Option<Arc<ColorImage>> {
    let key = (data.as_ptr() as usize, gid.to_u32(), px.to_bits(), fg);
    if let Some(hit) = color_glyphs().get(&key) {
        return hit.clone();
    }
    let made = kubuno_render_core::color::render_any(data, 0, gid.to_u32(), px, 0.0, &[], fg).and_then(|g| {
        let size = sk::IntSize::from_wh(g.width, g.height)?;
        Some(Arc::new(ColorImage { pixmap: sk::Pixmap::from_vec(g.rgba, size)?, left: g.left, top: g.top }))
    });
    let bytes = made.as_ref().map_or(0, |m| m.pixmap.data().len()) + 64;
    color_glyphs().insert(key, made.clone(), bytes);
    made
}

/// Appends `src` (a glyph outline at the origin) to `pb`, shifted to the pen position `(dx, dy)`.
/// Float addition is commutative, so a point `p` becomes `p + (dx, dy)` - exactly what drawing the
/// glyph straight at `(dx, dy)` would place, so the assembled line path is byte-for-byte the same.
fn append_shifted(pb: &mut sk::PathBuilder, src: &sk::Path, dx: f32, dy: f32) {
    for seg in src.segments() {
        match seg {
            sk::PathSegment::MoveTo(p) => pb.move_to(p.x + dx, p.y + dy),
            sk::PathSegment::LineTo(p) => pb.line_to(p.x + dx, p.y + dy),
            sk::PathSegment::QuadTo(a, p) => pb.quad_to(a.x + dx, a.y + dy, p.x + dx, p.y + dy),
            sk::PathSegment::CubicTo(a, b, p) => pb.cubic_to(a.x + dx, a.y + dy, b.x + dx, b.y + dy, p.x + dx, p.y + dy),
            sk::PathSegment::Close => pb.close(),
        }
    }
}

/// Line height of a text line, as a multiple of the font size.
pub(crate) const LINE: f32 = 1.4;

/// Collects a glyph's outline into a tiny-skia path, at a pen position (font units are y-up, the pixmap y-down).
struct SkiaPen<'a> {
    pb: &'a mut sk::PathBuilder,
    dx: f32,
    dy: f32,
}

impl OutlinePen for SkiaPen<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.pb.move_to(self.dx + x, self.dy - y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.pb.line_to(self.dx + x, self.dy - y);
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.pb.quad_to(self.dx + cx0, self.dy - cy0, self.dx + x, self.dy - y);
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.pb.cubic_to(self.dx + cx0, self.dy - cy0, self.dx + cx1, self.dy - cy1, self.dx + x, self.dy - y);
    }
    fn close(&mut self) {
        self.pb.close();
    }
}

/// Draw one line of text with its left edge at `x` and its baseline at `baseline`. Characters the text font lacks are
/// drawn in colour from the emoji font when the shell loaded one (see [`FontHandle::with_emoji`]), else skipped rather
/// than drawn as a `.notdef` box.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_text(cv: &mut Canvas, font: Option<&FontHandle>, text: &str, x: f32, baseline: f32, px: f32, color: Rgba, bold: bool) {
    draw_text_styled(cv, font, text, x, baseline, px, color, bold, false);
}

/// [`draw_text`] with an optional synthetic italic: the outlines are sheared about the baseline (no italic face is
/// loaded; colour emoji stay upright).
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_text_styled(cv: &mut Canvas, font: Option<&FontHandle>, text: &str, x: f32, baseline: f32, px: f32, color: Rgba, bold: bool, italic: bool) {
    let Some(font) = font else { return };
    // Glyphs stay within about one em above the baseline and half an em below it.
    if text.is_empty() || !cv.touches(baseline - px * 1.5, baseline + px) {
        return;
    }
    let data = font.data(bold);
    let Some(resolver) = Resolver::new(font, bold, px) else { return };
    let mut pb = path_builder();
    let mut pen_x = x;
    // Colour glyphs, drawn after the monochrome run: (glyph, pen position).
    let mut emoji: Vec<(GlyphId, f32)> = Vec::new();
    for c in text.chars() {
        match resolver.classify(c) {
            Cls::Main(gid) => {
                if let Some(glyph) = glyph_outline(data, gid, px) {
                    append_shifted(&mut pb, &glyph, pen_x, baseline);
                }
            }
            Cls::Emoji(gid) => emoji.push((gid, pen_x)),
            Cls::Invisible | Cls::Missing => {}
        }
        pen_x += resolver.advance(c, px);
    }
    if let Some(mut path) = pb.finish() {
        if italic {
            // x' = x + k * (baseline - y): a slant of about 12 degrees, the baseline staying put.
            const SLANT: f32 = 0.21;
            if let Some(slanted) = path.clone().transform(sk::Transform::from_row(1.0, 0.0, -SLANT, 1.0, SLANT * baseline, 0.0)) {
                path = slanted;
            }
        }
        let paint = color.paint();
        cv.fill_path(&path, &paint, sk::FillRule::Winding);
        // Faux bold: with no real bold face, stroke the glyph outlines to thicken them.
        if bold && !font.has_bold() {
            let stroke = sk::Stroke { width: (px * 0.045).max(0.6), ..Default::default() };
            cv.stroke_path(&path, &paint, &stroke, sk::Transform::identity());
        }
        recycle(path);
    }
    if let Some(edata) = font.emoji_data() {
        let a = u32::from(color.3);
        let fg = [(u32::from(color.0) * a / 255) as u8, (u32::from(color.1) * a / 255) as u8, (u32::from(color.2) * a / 255) as u8, color.3];
        for (gid, gx) in emoji {
            if let Some(img) = color_image(edata, gid, px, fg) {
                cv.draw_pixmap(gx.round() as i32 + img.left, baseline.round() as i32 + img.top, img.pixmap.as_ref(), &sk::PixmapPaint::default(), sk::Transform::identity());
            }
        }
    }
}

/// The faces used to measure, or `None` when there is no usable font: [`text_width`] then estimates a width from the
/// number of characters alone.
fn face(font: Option<&FontHandle>, bold: bool, px: f32) -> Option<Resolver<'_>> {
    font.and_then(|f| Resolver::new(f, bold, px))
}

/// The advance of each character of `text` at `px`, in order (what [`text_width`] sums with a usable `face`).
fn advances(face: &Resolver, text: &str, px: f32, out: &mut Vec<f32>) {
    out.clear();
    out.extend(text.chars().map(|c| face.advance(c, px)));
}

/// [`text_width`]'s estimate without a font: `n` characters at half an em each.
fn estimate(n: usize, px: f32) -> f32 {
    n as f32 * px * 0.5
}

/// The advance width of `text` at `px` (physical), in the regular or bold face.
pub(crate) fn text_width(font: Option<&FontHandle>, text: &str, px: f32, bold: bool) -> f32 {
    let fallback = || text.chars().count() as f32 * px * 0.5;
    let Some(resolver) = font.and_then(|f| Resolver::new(f, bold, px)) else { return fallback() };
    text.chars().map(|c| resolver.advance(c, px)).sum()
}

/// Ascent and descent (both positive) at `px` (regular face; the bold face shares the line box).
pub(crate) fn vmetrics(font: Option<&FontHandle>, px: f32) -> (f32, f32) {
    font.and_then(|f| FontRef::from_index(f.data(false), 0).ok())
        .map(|fr| {
            let m = fr.metrics(FontSize::new(px), LocationRef::default());
            (m.ascent, -m.descent)
        })
        .unwrap_or((px * 0.8, px * 0.2))
}

/// Sum `adv`, left to right, the way `Iterator::sum` does for `f32`.
fn sum(adv: &[f32]) -> f32 {
    adv.iter().copied().sum()
}

/// Greedy word wrap to `limit` (physical px); `None` keeps the explicit line breaks only.
///
/// A candidate line is the current line, a space and the next word; its width is the current line's width extended by
/// the advances of the space and the word, which is exactly the left-to-right sum over the candidate string.
pub(crate) fn wrap_lines(font: Option<&FontHandle>, text: &str, px: f32, limit: Option<f32>, bold: bool) -> Vec<String> {
    let Some(limit) = limit else { return text.split('\n').map(str::to_string).collect() };
    let mut out = Vec::new();
    let Some(face) = face(font, bold, px) else {
        // No font: widths are a character count, measured on the candidate as before.
        for para in text.split('\n') {
            let mut cur = String::new();
            let mut cur_n = 0usize;
            for word in para.split(' ').filter(|w| !w.is_empty()) {
                let n = word.chars().count();
                if cur.is_empty() || estimate(cur_n + 1 + n, px) <= limit + 0.5 {
                    if !cur.is_empty() {
                        cur.push(' ');
                        cur_n += 1;
                    }
                    cur.push_str(word);
                    cur_n += n;
                } else {
                    out.push(std::mem::take(&mut cur));
                    cur.push_str(word);
                    cur_n = n;
                }
            }
            out.push(cur);
        }
        return out;
    };
    let mut word_adv = Vec::new();
    let mut space = Vec::new();
    advances(&face, " ", px, &mut space);
    let space = space.first().copied().unwrap_or(px * 0.5);
    for para in text.split('\n') {
        let mut cur = String::new();
        let mut cur_w = 0.0f32;
        for word in para.split(' ').filter(|w| !w.is_empty()) {
            advances(&face, word, px, &mut word_adv);
            if cur.is_empty() {
                cur.push_str(word);
                cur_w = sum(&word_adv);
                continue;
            }
            let mut candidate_w = cur_w + space;
            for a in &word_adv {
                candidate_w += a;
            }
            if candidate_w <= limit + 0.5 {
                cur.push(' ');
                cur.push_str(word);
                cur_w = candidate_w;
            } else {
                out.push(std::mem::take(&mut cur));
                cur.push_str(word);
                cur_w = sum(&word_adv);
            }
        }
        out.push(cur);
    }
    out
}

/// The advance of each character of `text` at `px` (the font's, or half an em without one).
pub(crate) fn char_advances(font: Option<&FontHandle>, text: &str, px: f32, bold: bool) -> Vec<f32> {
    match face(font, bold, px) {
        Some(f) => text.chars().map(|c| f.advance(c, px)).collect(),
        None => text.chars().map(|_| px * 0.5).collect(),
    }
}

/// One line of an editable multiline text, as a range of character indices `[start, end)` (the line break itself is
/// not part of it). Consecutive lines tile the text: the next line starts at `end` after a soft wrap (the spaces a
/// wrap leaves hang at the end of the line it ends) and at `end + 1` after a hard `\n`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LineSpan {
    pub start: usize,
    pub end: usize,
}

/// Lossless word wrap of an editable text: every character belongs to exactly one line, so a caret index maps to a
/// line and a column. Breaks at `\n`, then (with a `limit`, physical px) after a space when the next word does not
/// fit, and inside a word wider than the limit. `limit == None` only breaks at `\n`. Always at least one line.
pub(crate) fn edit_lines(font: Option<&FontHandle>, text: &str, px: f32, limit: Option<f32>) -> Vec<LineSpan> {
    let chars: Vec<char> = text.chars().collect();
    let adv = char_advances(font, text, px, false);
    let n = chars.len();
    let mut lines = Vec::new();
    let mut start = 0usize;
    loop {
        let mut j = start;
        let mut w = 0.0f32;
        let mut last_break: Option<usize> = None;
        loop {
            if j >= n {
                lines.push(LineSpan { start, end: n });
                return lines;
            }
            let c = chars[j];
            if c == '\n' {
                lines.push(LineSpan { start, end: j });
                start = j + 1;
                break;
            }
            if let Some(limit) = limit {
                // Spaces hang past the limit rather than wrapping on their own.
                if c != ' ' && j > start && w + adv[j] > limit + 0.5 {
                    let cut = last_break.filter(|b| *b > start).unwrap_or(j);
                    lines.push(LineSpan { start, end: cut });
                    start = cut;
                    break;
                }
            }
            w += adv[j];
            j += 1;
            if c == ' ' {
                last_break = Some(j);
            }
        }
    }
}

/// `text` shortened with a trailing ellipsis so it fits in `max_w` (unchanged when it already fits).
///
/// The search drops one character at a time from the end (trailing spaces trimmed) until the prefix plus `…` fits; the
/// prefix widths are the running sums of the advances, so each candidate is measured in constant time.
pub(crate) fn ellipsize(font: Option<&FontHandle>, text: &str, px: f32, max_w: f32, bold: bool) -> String {
    let chars: Vec<char> = text.chars().collect();
    // prefix[k] = width of the first k characters, summed left to right; `ell` = the width `…` adds.
    let (prefix, ell): (Vec<f32>, f32) = match face(font, bold, px) {
        Some(face) => {
            let mut adv = Vec::new();
            advances(&face, text, px, &mut adv);
            let mut prefix = Vec::with_capacity(adv.len() + 1);
            let mut acc = -0.0f32;
            prefix.push(acc);
            for a in &adv {
                acc += a;
                prefix.push(acc);
            }
            let mut e = Vec::new();
            advances(&face, "…", px, &mut e);
            (prefix, e.first().copied().unwrap_or(px * 0.5))
        }
        None => {
            if estimate(chars.len(), px) <= max_w + 1.0 {
                return text.to_string();
            }
            let mut len = chars.len();
            while len > 0 {
                len -= 1;
                let mut keep = len;
                while keep > 0 && chars[keep - 1].is_whitespace() {
                    keep -= 1;
                }
                if estimate(keep + 1, px) <= max_w + 0.5 {
                    let mut s: String = chars[..keep].iter().collect();
                    s.push('…');
                    return s;
                }
            }
            return "…".to_string();
        }
    };
    if prefix[chars.len()] <= max_w + 1.0 {
        return text.to_string();
    }
    let mut len = chars.len();
    while len > 0 {
        len -= 1;
        // The candidate is the first `len` characters with their trailing white space trimmed, then `…`.
        let mut keep = len;
        while keep > 0 && chars[keep - 1].is_whitespace() {
            keep -= 1;
        }
        if prefix[keep] + ell <= max_w + 0.5 {
            let mut s: String = chars[..keep].iter().collect();
            s.push('…');
            return s;
        }
    }
    "…".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The original quadratic searches, for comparison.
    fn wrap_reference(font: Option<&FontHandle>, text: &str, px: f32, limit: f32, bold: bool) -> Vec<String> {
        let mut out = Vec::new();
        for para in text.split('\n') {
            let mut cur = String::new();
            for word in para.split(' ').filter(|w| !w.is_empty()) {
                let candidate = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
                if cur.is_empty() || text_width(font, &candidate, px, bold) <= limit + 0.5 {
                    cur = candidate;
                } else {
                    out.push(std::mem::take(&mut cur));
                    cur = word.to_string();
                }
            }
            out.push(cur);
        }
        out
    }

    fn ellipsize_reference(font: Option<&FontHandle>, text: &str, px: f32, max_w: f32, bold: bool) -> String {
        if text_width(font, text, px, bold) <= max_w + 1.0 {
            return text.to_string();
        }
        let mut chars: Vec<char> = text.chars().collect();
        while chars.pop().is_some() {
            let candidate = format!("{}…", chars.iter().collect::<String>().trim_end());
            if text_width(font, &candidate, px, bold) <= max_w + 0.5 {
                return candidate;
            }
        }
        "…".to_string()
    }

    #[test]
    fn linear_wrap_and_ellipsis_match_the_quadratic_searches() {
        let texts = [
            "Bonjour à tous, voici un texte assez long pour être coupé en plusieurs lignes ici",
            "Rapport trimestriel   final  (version 3).pdf",
            "a b c d e f g h i j k l m n o p",
            "",
            "Supercalifragilisticexpialidocious",
            "ligne une\nligne deux plus longue que la première",
        ];
        for text in texts {
            for px in [10.5f32, 13.5, 37.4] {
                for w in [0.0f32, 3.0, 40.0, 97.3, 150.0, 400.0, 2000.0] {
                    assert_eq!(wrap_lines(None, text, px, Some(w), false), wrap_reference(None, text, px, w, false), "{text:?} {px} {w}");
                    assert_eq!(ellipsize(None, text, px, w, true), ellipsize_reference(None, text, px, w, true), "{text:?} {px} {w}");
                }
            }
        }
    }

    /// The text font and the colour-emoji font of the machine, when it has them (Windows ships both).
    fn fonts() -> Option<(Vec<u8>, Vec<u8>)> {
        Some((std::fs::read("C:/Windows/Fonts/arial.ttf").ok()?, std::fs::read("C:/Windows/Fonts/seguiemj.ttf").ok()?))
    }

    /// The pixels of `text` drawn at 48 px on a white 200x80 canvas.
    fn paint_line(font: &FontHandle, text: &str) -> Vec<u8> {
        let (w, h) = (200u32, 80u32);
        let mut buf = vec![255u8; (w * h * 4) as usize];
        let mut cv = Canvas::new(&mut buf, w, h, 0, w, h).expect("canvas");
        draw_text(&mut cv, Some(font), text, 4.0, 56.0, 48.0, Rgba::rgb(0, 0, 0), false);
        buf
    }

    #[test]
    fn an_emoji_is_drawn_in_colour_only_with_an_emoji_font() {
        let Some((text_font, emoji_font)) = fonts() else { return };
        let plain = FontHandle::from_bytes(text_font.clone());
        let colour = FontHandle::from_bytes(text_font).with_emoji(emoji_font);
        // Without the emoji font the character is skipped (a narrow gap), with it it has a real advance.
        assert_eq!(text_width(Some(&plain), "\u{1F600}", 48.0, false), 48.0 * 0.3);
        assert!(text_width(Some(&colour), "\u{1F600}", 48.0, false) > 40.0);
        // Joiners and variation selectors take no room; ordinary text is measured as before.
        assert_eq!(text_width(Some(&colour), "A\u{FE0F}\u{200D}", 48.0, false), text_width(Some(&colour), "A", 48.0, false));
        assert_eq!(text_width(Some(&plain), "Ab", 48.0, false), text_width(Some(&colour), "Ab", 48.0, false));
        let hues = |buf: &[u8]| -> std::collections::HashSet<[u8; 3]> {
            buf.as_chunks::<4>().0.iter().filter(|p| p[3] == 255 && (p[0] != p[1] || p[1] != p[2])).map(|p| [p[0] >> 5, p[1] >> 5, p[2] >> 5]).collect()
        };
        assert!(hues(&paint_line(&plain, "\u{1F600}")).is_empty(), "no emoji font: nothing coloured");
        let drawn = paint_line(&colour, "\u{1F600}");
        assert!(hues(&drawn).len() > 3, "{} colours", hues(&drawn).len());
        // Painting is deterministic (the glyph comes from the cache the second time).
        assert_eq!(drawn, paint_line(&colour, "\u{1F600}"));
    }
}
