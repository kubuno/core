//! Inline rich text: a `TextBlock` / `Label` whose content is a sequence of styled runs.
//!
//! ```xml
//! <TextBlock Role="Body">
//!   Plain, <Bold>bold</Bold>, <Italic>italic</Italic> and
//!   <Run Text="{Bind name}" FontWeight="Bold" ForeColor="#d93025" TextDecorations="Underline"/>.
//!   <LineBreak/>
//!   <Span FontStyle="Italic" FontSize="12">a span styles every run inside it</Span>
//! </TextBlock>
//! ```
//!
//! The inline elements are `Run` (its `Text`, or its own text content), `Span` (a container, the styles of which its
//! content inherits), the `Bold`, `Italic`, `Underline` and `Strikethrough` shortcuts (a `Span` with that style) and
//! `LineBreak`. Text written directly between the elements is a run of the block's own style; white space collapses
//! the way it does in XAML (a run of blanks, line breaks included, is one space, and indentation between elements is
//! dropped). The style attributes are `FontWeight` (`Bold`, `SemiBold`... or `Normal`), `FontStyle` (`Italic` or
//! `Normal`), `TextDecorations` (`Underline`, `Strikethrough`, `None`), `ForeColor` (alias `Foreground`), `Background`
//! (alias `Highlight`: a colour behind the run) and `FontSize` (logical px). A run's attributes may be `{Bind ...}`.
//!
//! The runs wrap across each other: a word that continues over two runs (`<Bold>un</Bold>break`) is not split, and a
//! line is as tall as its tallest run. Everything here is pure (no canvas), so the wrapping is unit-tested.

use kubuno_desktop_views_syntax::ast::{decode_entities, AstNode, Element};
use kubuno_desktop_views_syntax::syntax::SyntaxKind;

use crate::text::{text_width, vmetrics, LINE};
use crate::view::{attr, parse_color, Rgba};
use crate::FontHandle;

/// The names of the elements a rich `TextBlock` is made of.
const INLINE: [&str; 7] = ["Run", "Span", "Bold", "Italic", "Underline", "Strikethrough", "LineBreak"];

/// The look of a run.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InlineStyle {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub color: Rgba,
    /// A colour painted behind the run.
    pub background: Option<Rgba>,
    /// Font size, logical px while collecting and physical px once laid out.
    pub px: f32,
}

/// One piece of a rich text.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Piece {
    /// Text in one style, its `{Bind}`s resolved.
    Text(String, InlineStyle),
    /// A forced line break (its style gives the height of an empty line).
    Break(InlineStyle),
}

/// Whether `el` has inline children, i.e. is a rich text rather than a plain `Text="..."` block.
pub(crate) fn is_rich(el: &Element) -> bool {
    el.children().any(|c| c.name().is_some_and(|n| INLINE.contains(&n.as_str())))
}

/// Collect the pieces of `el`'s content. `base` is the block's own style (logical px); `resolve` evaluates a `{Bind}`.
pub(crate) fn collect(el: &Element, base: &InlineStyle, resolve: &dyn Fn(&str) -> String) -> Vec<Piece> {
    let mut out = Vec::new();
    if let Some(text) = attr(el, "Text").filter(|t| !t.is_empty()) {
        out.push(Piece::Text(resolve(&text), base.clone()));
    }
    walk(el, base, resolve, &mut out);
    tidy(&mut out);
    out
}

/// Trim the white space at the start of the text and after each line break, and at its end; drop what is left empty.
fn tidy(pieces: &mut Vec<Piece>) {
    let mut line_start = true;
    for p in pieces.iter_mut() {
        match p {
            Piece::Text(t, _) => {
                if line_start {
                    *t = t.trim_start().to_string();
                }
                if !t.is_empty() {
                    line_start = false;
                }
            }
            Piece::Break(_) => line_start = true,
        }
    }
    if let Some(Piece::Text(t, _)) = pieces.iter_mut().rev().find(|p| matches!(p, Piece::Text(t, _) if !t.is_empty())) {
        *t = t.trim_end().to_string();
    }
    pieces.retain(|p| !matches!(p, Piece::Text(t, _) if t.is_empty()));
}

fn walk(el: &Element, style: &InlineStyle, resolve: &dyn Fn(&str) -> String, out: &mut Vec<Piece>) {
    for node in el.syntax().children_with_tokens() {
        match node.kind() {
            SyntaxKind::TEXT | SyntaxKind::CDATA | SyntaxKind::TEXT_NODE => {
                let raw = match (node.as_token(), node.as_node()) {
                    (Some(t), _) => t.text().to_string(),
                    (_, Some(n)) => n.text().to_string(),
                    _ => continue,
                };
                if let Some(text) = collapse(&decode_entities(&raw)) {
                    out.push(Piece::Text(text, style.clone()));
                }
            }
            SyntaxKind::ELEMENT => {
                let Some(child) = node.into_node().and_then(Element::cast) else { continue };
                let name = child.name().unwrap_or_default();
                match name.as_str() {
                    "LineBreak" => out.push(Piece::Break(style.clone())),
                    "Run" => {
                        let st = styled(&child, style, resolve);
                        let text = match attr(&child, "Text") {
                            Some(t) => resolve(&t),
                            None => collapse(&decode_entities(&child.text())).unwrap_or_default(),
                        };
                        if !text.is_empty() {
                            out.push(Piece::Text(text, st));
                        }
                    }
                    "Span" | "Bold" | "Italic" | "Underline" | "Strikethrough" => {
                        let mut st = styled(&child, style, resolve);
                        match name.as_str() {
                            "Bold" => st.bold = true,
                            "Italic" => st.italic = true,
                            "Underline" => st.underline = true,
                            "Strikethrough" => st.strike = true,
                            _ => {}
                        }
                        walk(&child, &st, resolve, out);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

/// The style of `el` on top of the one it inherits.
fn styled(el: &Element, parent: &InlineStyle, resolve: &dyn Fn(&str) -> String) -> InlineStyle {
    let mut st = parent.clone();
    let get = |name: &str| attr(el, name).map(|v| resolve(&v));
    if let Some(w) = get("FontWeight") {
        st.bold = matches!(w.trim(), "SemiBold" | "Bold" | "ExtraBold" | "Black");
    }
    if let Some(s) = get("FontStyle") {
        st.italic = matches!(s.trim(), "Italic" | "Oblique");
    }
    if let Some(d) = get("TextDecorations") {
        st.underline = d.contains("Underline");
        st.strike = d.contains("Strikethrough") || d.contains("LineThrough");
    }
    if let Some(c) = get("ForeColor").or_else(|| get("Foreground")).and_then(|c| parse_color(&c)) {
        st.color = c;
    }
    if let Some(c) = get("Background").or_else(|| get("Highlight")).and_then(|c| parse_color(&c)) {
        st.background = Some(c);
    }
    if let Some(px) = get("FontSize").and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| *v > 0.0) {
        st.px = px;
    }
    st
}

/// Collapse white space as XAML does: every run of blanks (line breaks included) becomes one space. Text made only of
/// blanks that contain a line break is the indentation between elements and is dropped (`None`), as is empty text.
fn collapse(raw: &str) -> Option<String> {
    if raw.trim().is_empty() && (raw.is_empty() || raw.contains('\n')) {
        return None;
    }
    let mut out = String::with_capacity(raw.len());
    let mut blank = false;
    for c in raw.chars() {
        if c.is_whitespace() {
            if !blank {
                out.push(' ');
            }
            blank = true;
        } else {
            out.push(c);
            blank = false;
        }
    }
    Some(out)
}

/// A styled piece of text placed on a line (x from the line's left edge).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Frag {
    pub text: String,
    pub x: f32,
    pub w: f32,
    /// Physical px.
    pub style: InlineStyle,
    pub space: bool,
}

/// A laid-out line of runs.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RichLine {
    pub frags: Vec<Frag>,
    /// Width of the line without the spaces that hang at its end.
    pub width: f32,
    pub height: f32,
    /// Distance from the line's top to its baseline.
    pub baseline: f32,
}

/// Lay the pieces out in lines no wider than `limit` (physical px; `None` breaks only at line breaks). `dpr` scales
/// the logical sizes.
pub(crate) fn layout(font: Option<&FontHandle>, pieces: &[Piece], dpr: f32, limit: Option<f32>) -> Vec<RichLine> {
    struct State<'a> {
        font: Option<&'a FontHandle>,
        lines: Vec<RichLine>,
        cur: Vec<Frag>,
        cur_w: f32,
        has_word: bool,
        soft_start: bool,
    }
    impl State<'_> {
        fn finish(&mut self, fallback_px: f32) {
            // The width stops at the last word: spaces hanging at the end do not count.
            let width = self.cur.iter().rev().find(|f| !f.space).map_or(0.0, |f| f.x + f.w);
            let px = self.cur.iter().map(|f| f.style.px).fold(0.0f32, f32::max);
            let px = if px > 0.0 { px } else { fallback_px };
            let height = px * LINE;
            let (asc, desc) = vmetrics(self.font, px);
            let baseline = (height - (asc + desc)) / 2.0 + asc;
            self.lines.push(RichLine { frags: std::mem::take(&mut self.cur), width, height, baseline });
            self.cur_w = 0.0;
            self.has_word = false;
        }

        fn push(&mut self, text: String, style: &InlineStyle, space: bool) -> f32 {
            let w = text_width(self.font, &text, style.px, style.bold);
            self.cur.push(Frag { text, x: self.cur_w, w, style: style.clone(), space });
            self.cur_w += w;
            w
        }
    }

    let mut st = State { font, lines: Vec::new(), cur: Vec::new(), cur_w: 0.0, has_word: false, soft_start: false };
    let scaled = |s: &InlineStyle| InlineStyle { px: s.px * dpr, ..s.clone() };
    // The word being collected: its segments may come from several runs.
    let mut word: Vec<(String, InlineStyle)> = Vec::new();
    let mut last_px = 13.5 * dpr;

    let flush = |st: &mut State, word: &mut Vec<(String, InlineStyle)>, last_px: f32| {
        if word.is_empty() {
            return;
        }
        let total: f32 = word.iter().map(|(t, s)| text_width(st.font, t, s.px, s.bold)).sum();
        if let Some(limit) = limit {
            if st.has_word && st.cur_w + total > limit + 0.5 {
                st.finish(last_px);
                st.soft_start = true;
            }
        }
        for (t, s) in word.drain(..) {
            st.push(t, &s, false);
        }
        st.has_word = true;
        st.soft_start = false;
    };

    for piece in pieces {
        match piece {
            Piece::Break(style) => {
                let s = scaled(style);
                last_px = s.px;
                flush(&mut st, &mut word, last_px);
                st.finish(s.px);
                st.soft_start = false;
            }
            Piece::Text(text, style) => {
                let s = scaled(style);
                last_px = s.px;
                let mut buf = String::new();
                let mut in_space = false;
                for c in text.chars() {
                    let space = c.is_whitespace();
                    if space != in_space && !buf.is_empty() {
                        if in_space {
                            // A run of spaces: it ends the word being collected.
                            flush(&mut st, &mut word, last_px);
                            if !(st.cur.is_empty() && st.soft_start) {
                                st.push(std::mem::take(&mut buf), &s, true);
                            }
                            buf.clear();
                        } else {
                            word.push((std::mem::take(&mut buf), s.clone()));
                        }
                    }
                    in_space = space;
                    buf.push(if space { ' ' } else { c });
                }
                if !buf.is_empty() {
                    if in_space {
                        flush(&mut st, &mut word, last_px);
                        if !(st.cur.is_empty() && st.soft_start) {
                            st.push(buf, &s, true);
                        }
                    } else {
                        word.push((buf, s.clone()));
                    }
                }
            }
        }
    }
    flush(&mut st, &mut word, last_px);
    if !st.cur.is_empty() || st.lines.is_empty() {
        st.finish(last_px);
    }
    st.lines
}

/// The width and height of laid-out lines.
pub(crate) fn size(lines: &[RichLine]) -> (f32, f32) {
    (lines.iter().map(|l| l.width).fold(0.0, f32::max), lines.iter().map(|l| l.height).sum())
}

/// A fragment ready to paint: frame coordinates.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Placed {
    pub text: String,
    pub x: f32,
    pub baseline: f32,
    pub w: f32,
    pub style: InlineStyle,
    /// The top and bottom of the line it sits on (for a background).
    pub line: (f32, f32),
}

/// Place lines in the box `x, y, w, h` by a 9-position `align` (`TopLeft`...`BottomRight`; default top left).
pub(crate) fn place(lines: &[RichLine], align: &str, x: f32, y: f32, w: f32, h: f32) -> Vec<Placed> {
    let total: f32 = lines.iter().map(|l| l.height).sum();
    let mut top = if align.starts_with("Middle") {
        y + (h - total) / 2.0
    } else if align.starts_with("Bottom") {
        y + h - total
    } else {
        y
    };
    let mut out = Vec::new();
    for line in lines {
        let lx = if align.ends_with("Center") {
            x + (w - line.width) / 2.0
        } else if align.ends_with("Right") {
            x + w - line.width
        } else {
            x
        };
        for f in &line.frags {
            out.push(Placed {
                text: f.text.clone(),
                x: lx + f.x,
                baseline: top + line.baseline,
                w: f.w,
                style: f.style.clone(),
                line: (top, top + line.height),
            });
        }
        top += line.height;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubuno_desktop_views_syntax::ast::Document;
    use kubuno_desktop_views_syntax::syntax::parse;

    fn base() -> InlineStyle {
        InlineStyle { bold: false, italic: false, underline: false, strike: false, color: Rgba::rgb(0, 0, 0), background: None, px: 10.0 }
    }

    fn pieces(src: &str, bound: &[(&str, &str)]) -> Vec<Piece> {
        let root = Document::cast(parse(src).syntax()).and_then(|d| d.root_element()).expect("root");
        let resolve = |raw: &str| -> String {
            match raw.trim().strip_prefix("{Bind ").and_then(|r| r.strip_suffix('}')) {
                Some(key) => bound.iter().find(|(k, _)| *k == key.trim()).map(|(_, v)| v.to_string()).unwrap_or_default(),
                None => raw.to_string(),
            }
        };
        collect(&root, &base(), &resolve)
    }

    fn texts(p: &[Piece]) -> Vec<(&str, bool, bool)> {
        p.iter()
            .filter_map(|p| match p {
                Piece::Text(t, s) => Some((t.as_str(), s.bold, s.italic)),
                Piece::Break(_) => None,
            })
            .collect()
    }

    #[test]
    fn runs_spans_and_shortcuts_collect_with_their_styles() {
        let p = pieces(
            r##"<TextBlock>
                Plain <Bold>bold <Italic>both</Italic></Bold>
                <Run Text="r" FontWeight="Bold" FontStyle="Italic" ForeColor="#ff0000" TextDecorations="Underline" FontSize="20"/>
                <Span FontStyle="Italic"><Run Text="s"/></Span><LineBreak/>after
            </TextBlock>"##,
            &[],
        );
        let t = texts(&p);
        assert_eq!(t[0], ("Plain ", false, false));
        assert_eq!(t[1], ("bold ", true, false));
        assert_eq!(t[2], ("both", true, true));
        assert_eq!(t[3], ("r", true, true));
        assert_eq!(t[4], ("s", false, true));
        assert_eq!(t[5].0, "after");
        assert!(p.iter().any(|p| matches!(p, Piece::Break(_))));
        let Piece::Text(_, run) = &p[3] else { panic!("run") };
        assert!(run.underline && !run.strike);
        assert_eq!((run.color, run.px), (Rgba::rgb(255, 0, 0), 20.0));
    }

    #[test]
    fn run_text_binds_and_decodes_entities() {
        let p = pieces(r#"<TextBlock><Run Text="{Bind who}"/><Run>a &amp; b</Run></TextBlock>"#, &[("who", "Zoe")]);
        assert_eq!(texts(&p), vec![("Zoe", false, false), ("a & b", false, false)]);
    }

    #[test]
    fn a_text_block_with_only_text_is_not_rich() {
        let root = |src: &str| Document::cast(parse(src).syntax()).and_then(|d| d.root_element()).expect("root");
        assert!(!is_rich(&root(r#"<TextBlock Text="plain"/>"#)));
        assert!(!is_rich(&root("<TextBlock>plain</TextBlock>")));
        assert!(is_rich(&root("<TextBlock>a <Bold>b</Bold></TextBlock>")));
    }

    fn line_texts(lines: &[RichLine]) -> Vec<String> {
        lines.iter().map(|l| l.frags.iter().map(|f| f.text.as_str()).collect::<String>().trim_end().to_string()).collect()
    }

    #[test]
    fn runs_wrap_across_each_other() {
        // 10 px text is 5 px a character without a font: 50 px holds 10 characters.
        let bold = InlineStyle { bold: true, ..base() };
        let p = vec![
            Piece::Text("aaaa ".into(), base()),
            Piece::Text("bbbb ".into(), bold),
            Piece::Text("cccc dd".into(), base()),
        ];
        let lines = layout(None, &p, 1.0, Some(50.0));
        assert_eq!(line_texts(&lines), vec!["aaaa bbbb", "cccc dd"]);
        // Without a limit only breaks split lines.
        assert_eq!(line_texts(&layout(None, &p, 1.0, None)), vec!["aaaa bbbb cccc dd"]);
        let (w, h) = size(&lines);
        assert_eq!((w, h), (45.0, 2.0 * 10.0 * LINE));
    }

    #[test]
    fn a_word_split_over_two_runs_is_not_broken() {
        let bold = InlineStyle { bold: true, ..base() };
        let p = vec![Piece::Text("ab ".into(), base()), Piece::Text("cde".into(), bold), Piece::Text("fghij".into(), base())];
        // "abcdefghij" glued is 40 px: after "ab " (15 px) it does not fit in 50 px, so the whole word goes down.
        let lines = layout(None, &p, 1.0, Some(50.0));
        assert_eq!(line_texts(&lines), vec!["ab", "cdefghij"]);
    }

    #[test]
    fn a_line_break_ends_the_line_and_an_empty_line_keeps_its_height() {
        let p = vec![Piece::Text("one".into(), base()), Piece::Break(base()), Piece::Break(base()), Piece::Text("two".into(), base())];
        let lines = layout(None, &p, 1.0, Some(500.0));
        assert_eq!(line_texts(&lines), vec!["one", "", "two"]);
        assert!(lines.iter().all(|l| l.height == 10.0 * LINE));
    }

    #[test]
    fn a_line_is_as_tall_as_its_tallest_run_and_sizes_scale_with_the_density() {
        let big = InlineStyle { px: 20.0, ..base() };
        let p = vec![Piece::Text("a ".into(), base()), Piece::Text("B".into(), big)];
        let lines = layout(None, &p, 2.0, None);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].height, 40.0 * LINE);
        // The baseline is shared: both fragments are drawn on it.
        let placed = place(&lines, "TopLeft", 0.0, 0.0, 300.0, 100.0);
        assert!(placed.iter().all(|f| f.baseline == placed[0].baseline));
    }

    #[test]
    fn spaces_do_not_start_a_wrapped_line_and_alignment_uses_the_line_width() {
        let p = vec![Piece::Text("aaaaaaaa bbbb".into(), base())];
        let lines = layout(None, &p, 1.0, Some(50.0));
        assert_eq!(line_texts(&lines), vec!["aaaaaaaa", "bbbb"]);
        assert_eq!(lines[1].frags[0].text, "bbbb", "the space that wrapped is dropped");
        let words = |align: &str| -> Vec<f32> {
            place(&lines, align, 0.0, 0.0, 100.0, 50.0).iter().filter(|f| !f.text.trim().is_empty()).map(|f| f.x).collect()
        };
        assert_eq!(words("TopCenter"), vec![(100.0 - 40.0) / 2.0, (100.0 - 20.0) / 2.0]);
        assert_eq!(words("TopRight"), vec![60.0, 80.0]);
    }

    #[test]
    fn white_space_collapses_like_xaml() {
        assert_eq!(collapse("  a \n  b  "), Some(" a b ".to_string()));
        assert_eq!(collapse("\n    "), None);
        assert_eq!(collapse(" "), Some(" ".to_string()));
        assert_eq!(collapse(""), None);
    }
}
