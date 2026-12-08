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

/// Draw one line of text with its left edge at `x` and its baseline at `baseline`. Characters the font lacks (e.g.
/// emoji) are skipped rather than drawn as a `.notdef` box.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_text(cv: &mut Canvas, font: Option<&FontHandle>, text: &str, x: f32, baseline: f32, px: f32, color: Rgba, bold: bool) {
    let Some(font) = font else { return };
    // Glyphs stay within about one em above the baseline and half an em below it.
    if text.is_empty() || !cv.touches(baseline - px * 1.5, baseline + px) {
        return;
    }
    let data = font.data(bold);
    let Ok(fr) = FontRef::from_index(data, 0) else { return };
    let size = FontSize::new(px);
    let loc = LocationRef::default();
    let charmap = fr.charmap();
    let metrics = fr.glyph_metrics(size, loc);
    let mut pb = path_builder();
    let mut pen_x = x;
    for c in text.chars() {
        let Some(gid) = charmap.map(c).filter(|g| g.to_u32() != 0) else {
            pen_x += px * 0.3;
            continue;
        };
        if let Some(glyph) = glyph_outline(data, gid, px) {
            append_shifted(&mut pb, &glyph, pen_x, baseline);
        }
        pen_x += metrics.advance_width(gid).unwrap_or(px * 0.5);
    }
    if let Some(path) = pb.finish() {
        let paint = color.paint();
        cv.fill_path(&path, &paint, sk::FillRule::Winding);
        // Faux bold: with no real bold face, stroke the glyph outlines to thicken them.
        if bold && !font.has_bold() {
            let stroke = sk::Stroke { width: (px * 0.045).max(0.6), ..Default::default() };
            cv.stroke_path(&path, &paint, &stroke, sk::Transform::identity());
        }
        recycle(path);
    }
}

/// The face used to measure, or `None` when there is no usable font: [`text_width`] then estimates a width from the
/// number of characters alone.
fn face<'a>(font: Option<&'a FontHandle>, bold: bool) -> Option<FontRef<'a>> {
    font.and_then(|f| FontRef::from_index(f.data(bold), 0).ok())
}

/// The advance of each character of `text` at `px`, in order (what [`text_width`] sums with a usable `face`).
fn advances(face: &FontRef, text: &str, px: f32, out: &mut Vec<f32>) {
    out.clear();
    let charmap = face.charmap();
    let metrics = face.glyph_metrics(FontSize::new(px), LocationRef::default());
    out.extend(text.chars().map(|c| match charmap.map(c).filter(|g| g.to_u32() != 0) {
        Some(gid) => metrics.advance_width(gid).unwrap_or(px * 0.5),
        None => px * 0.3,
    }));
}

/// [`text_width`]'s estimate without a font: `n` characters at half an em each.
fn estimate(n: usize, px: f32) -> f32 {
    n as f32 * px * 0.5
}

/// The advance width of `text` at `px` (physical), in the regular or bold face.
pub(crate) fn text_width(font: Option<&FontHandle>, text: &str, px: f32, bold: bool) -> f32 {
    let fallback = || text.chars().count() as f32 * px * 0.5;
    let Some(font) = font else { return fallback() };
    let Ok(fr) = FontRef::from_index(font.data(bold), 0) else { return fallback() };
    let charmap = fr.charmap();
    let metrics = fr.glyph_metrics(FontSize::new(px), LocationRef::default());
    text.chars()
        .map(|c| match charmap.map(c).filter(|g| g.to_u32() != 0) {
            Some(gid) => metrics.advance_width(gid).unwrap_or(px * 0.5),
            None => px * 0.3,
        })
        .sum()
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
    let Some(face) = face(font, bold) else {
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

/// `text` shortened with a trailing ellipsis so it fits in `max_w` (unchanged when it already fits).
///
/// The search drops one character at a time from the end (trailing spaces trimmed) until the prefix plus `…` fits; the
/// prefix widths are the running sums of the advances, so each candidate is measured in constant time.
pub(crate) fn ellipsize(font: Option<&FontHandle>, text: &str, px: f32, max_w: f32, bold: bool) -> String {
    let chars: Vec<char> = text.chars().collect();
    // prefix[k] = width of the first k characters, summed left to right; `ell` = the width `…` adds.
    let (prefix, ell): (Vec<f32>, f32) = match face(font, bold) {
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
}
