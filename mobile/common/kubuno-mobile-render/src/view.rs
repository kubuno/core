//! Lay out a parsed `.kbview`/`.kbcontrol` and paint it.
//!
//! The view is parsed by the *shared* Kubuno grammar ([`kubuno_desktop_views_syntax`]) - the same parser the web
//! compiler and the desktop runtime use - and rendered in the *shared* control vocabulary (the registry
//! `web/src/ui/kbview-registry.web.json`): a screen's root is a `Panel`/`Stack`, boxes carry
//! `BackColor`/`Surface`/`CornerRadius`/`Elevation`, text is a `Label` sized by its typographic `Role`, a `Button` is
//! styled by its `Variant`. So a mobile view renders the same here as in the web/desktop designer.
//!
//! Layout is delegated to [`taffy`], a CSS flexbox engine - the same model the web design surface uses - so the
//! device and the designer agree: a `Stack` is a flex container (`Direction`, `Gap`, `CrossAlign` → `align-items`,
//! `Justify` → `justify-content`, `Stack.Fill` → `flex: 1 1 0`), a `Panel` docks its children like a DockPanel
//! (nested flex boxes, in document order, the undocked children filling what remains) or places them absolutely
//! (`Layout="Absolute"` + `X`/`Y`), and a `ScrollArea` clips its content.
//!
//! Laying out is done once per view state ([`lay_out`]): the result is a [`View`], a tree of laid-out nodes whose
//! drawing is already resolved from the attributes - colours, radii, wrapped and placed text lines, icon names - so
//! painting it again (a map moved, a key typed) reads no attribute, measures no text and allocates nothing. Painting
//! ([`Layout::paint`]) draws that tree into a [`Canvas`] (a band of the frame buffer), skipping every subtree whose
//! ink misses the band; a scroll viewport clips its content to its own band of rows instead of a frame-sized mask.
//!
//! Views are authored in **logical** pixels (≈ a 390-pt-wide phone, like the web); everything is scaled to the
//! physical surface by the device pixel ratio.

use std::collections::HashMap;
use std::sync::Arc;

use kubuno_desktop_views_syntax::ast::{AstNode, Document, Element};
use kubuno_desktop_views_syntax::syntax::parse;
use taffy::prelude::*;
use taffy::Overflow;
use tiny_skia as sk;

use crate::canvas::{draw_icon, Canvas};
use crate::host::{HostCanvas, HostElement, HostRect};
use crate::rich::{self, InlineStyle, Piece};
use crate::text::{draw_text, draw_text_styled, edit_lines, ellipsize, text_width, vmetrics, wrap_lines, LINE};
use crate::text_input::{FieldGeometry, FieldSpec};
use crate::FontHandle;

/// The logical width a Kubuno view is authored in (a phone's CSS width), scaled to the real surface.
const DESIGN_WIDTH: f32 = 390.0;

/// Safe-area insets (status bar on top, gesture / navigation bar at the bottom), in design px (≈ dp). The shells
/// draw edge to edge: the screen background fills the whole surface, the content is laid out inside these bands.
const SAFE_TOP: f32 = 28.0;
const SAFE_BOTTOM: f32 = 34.0;

/// An RGBA colour (straight alpha).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba(pub u8, pub u8, pub u8, pub u8);

impl Rgba {
    pub const WHITE: Rgba = Rgba(0xff, 0xff, 0xff, 0xff);
    /// An opaque colour.
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Rgba(r, g, b, 0xff)
    }
    pub(crate) fn paint(self) -> sk::Paint<'static> {
        let mut p = sk::Paint::default();
        p.set_color_rgba8(self.0, self.1, self.2, self.3);
        p.anti_alias = true;
        p
    }
    fn is_visible(self) -> bool {
        self.3 > 0
    }
}

/// What a text leaf needs to be measured by the layout engine.
#[derive(Clone)]
struct TextSpec {
    text: String,
    px: f32,
    wrap: bool,
    bold: bool,
    /// Inline runs of a rich text block (its plain text is then unused).
    rich: Option<Arc<Vec<Piece>>>,
    /// A multiline field: its height follows its text.
    edit: Option<EditSpec>,
}

/// What measuring a multiline field needs besides its text: the insets around the lines and how many it shows.
#[derive(Clone, Copy)]
struct EditSpec {
    /// Horizontal inset on each side (plus the left icon).
    pad_x: f32,
    /// Vertical inset above and below the lines.
    pad_y: f32,
    /// The label above the box.
    label_h: f32,
    min_lines: usize,
    /// 0: no limit.
    max_lines: usize,
    wrap: bool,
}

/// How an element sits in its parent, which shapes its flex style.
#[derive(Clone, Copy, PartialEq)]
enum Slot {
    /// A flow child of a `Stack` (or a lone child).
    Flow,
    /// A child of a `ScrollArea`: keeps its natural size (does not shrink to the viewport).
    ScrollChild,
    /// Docked to an edge of a `Panel` (Top / Bottom / Left / Right): keeps its natural size along the dock axis.
    DockEdge,
    /// An undocked child of a `Panel`: fills the area the docked children leave.
    DockFill,
    /// A child of a `Panel Layout="Absolute"`, at `X`/`Y` (physical px).
    Absolute(f32, f32),
}

/// Parse `src` as a `.kbview`/`.kbcontrol`, lay it out and paint it into a new `width`×`height` pixmap.
///
/// Never panics: the shared parser is error-tolerant; an unparseable or empty view yields a white surface. Unknown
/// controls and attributes are ignored. `None` only when the pixmap itself cannot be allocated (zero size) or the
/// layout cannot be built. A shell keeps a [`crate::ViewRenderer`] instead, which lays out only when the view changes
/// and paints into the platform's buffer.
pub fn render_view(
    src: &str,
    width: u32,
    height: u32,
    font: Option<&FontHandle>,
    safe_area: Option<(f32, f32)>,
) -> Option<sk::Pixmap> {
    let mut pm = sk::Pixmap::new(width, height)?;
    let layout = lay_out(src, width, height, font, safe_area)?;
    crate::images::prefetch(layout.images());
    let mut cv = Canvas::new(pm.data_mut(), width, height, 0, width, height)?;
    layout.paint(&mut cv, font);
    Some(pm)
}

/// A tappable target of a view: an element that carries an `x:Name` and/or one or more event attributes
/// (`OnClick`, `OnTextChanged`…), with its laid-out box (physical px). The app hit-tests a tap against these to
/// learn which handler to run - the engine itself stays free of app logic.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    /// The element's `x:Name`, if it has one.
    pub name: Option<String>,
    /// Its event handlers, as `(event, handler)` - e.g. `("Click", "search_submit")` for `OnClick="search_submit"`.
    pub events: Vec<(String, String)>,
    /// The laid-out box, physical px.
    pub rect: HostRect,
    /// For an editable text field (`SearchField` / `TextField`, not `ReadOnly`), what kind of field it is: a tap on it
    /// takes the keyboard focus instead of firing a click.
    pub field: Option<FieldSpec>,
    /// For an editable field, its static `Text` (resolved): its value until something is typed.
    pub text: Option<String>,
    /// For a multiline field, where its text sits (see [`FieldGeometry`]): a tap puts the caret there.
    pub geometry: Option<FieldGeometry>,
    /// The index of the `Repeater` item this element was expanded for, if any (the innermost repeater when nested):
    /// what tells an app which row of a bound list was tapped. `None` for an element outside any repeater.
    pub item: Option<usize>,
}

/// The editable-field declaration of an input control, from the shared vocabulary's attributes: `InputType="Password"`
/// (web / mobile) or `UseSystemPasswordChar` / `PasswordChar` (desktop) mask it, `MaxLength` caps it, `TabIndex` orders
/// it, `ReadOnly="true"` makes it not editable. `None` for any other element.
pub(crate) fn field_spec(el: &Element) -> Option<FieldSpec> {
    let control = el.name()?;
    if !matches!(control.as_str(), "SearchField" | "TextField" | "TextArea") || attr(el, "ReadOnly").as_deref() == Some("true") {
        return None;
    }
    let multiline = is_multiline(el);
    let password_char = attr(el, "PasswordChar").and_then(|p| p.chars().next());
    let masked = attr(el, "InputType").is_some_and(|t| t.eq_ignore_ascii_case("Password"))
        || attr(el, "UseSystemPasswordChar").as_deref() == Some("true")
        || password_char.is_some();
    Some(FieldSpec {
        control,
        masked,
        mask: password_char.unwrap_or('•'),
        max_len: attr(el, "MaxLength").and_then(|m| m.trim().parse::<usize>().ok()).filter(|m| *m > 0),
        tab_index: attr(el, "TabIndex").and_then(|t| t.trim().parse::<i32>().ok()),
        multiline,
        accepts_return: multiline && attr_bool(el, "AcceptsReturn").unwrap_or(true),
    })
}

/// The event handlers an element declares: `(event name without `On`, handler)`. An event attribute is the shared
/// grammar's rule - `On` followed by an upper-case letter (`OnClick`, `OnTextChanged`).
fn event_handlers(el: &Element) -> Vec<(String, String)> {
    el.attributes()
        .filter_map(|a| {
            let name = a.name()?;
            let rest = name.strip_prefix("On").filter(|r| r.chars().next().is_some_and(|c| c.is_ascii_uppercase()))?;
            let handler = a.value().filter(|v| !v.is_empty())?;
            Some((rest.to_string(), handler))
        })
        .collect()
}

/// The tappable targets of a view: for every element carrying an `x:Name` or an event attribute, its laid-out box
/// (physical px) and its handlers, in paint order (ancestors before descendants) - so [`hit_test`] can take the last
/// (topmost) match. Same layout as [`render_view`]; an unparseable or zero-size view has none.
pub fn view_hits(src: &str, width: u32, height: u32, font: Option<&FontHandle>, safe_area: Option<(f32, f32)>) -> Vec<Hit> {
    view_targets(src, width, height, font, safe_area).0
}

/// The tappable targets of a view ([`view_hits`]) together with its scrollable `ScrollArea`s ([`ScrollTarget`]), in
/// one layout pass. The hit boxes already reflect each `ScrollArea`'s current scroll offset, so a tap on a scrolled
/// row resolves to the right element and `item`; the scroll targets let the shell route a drag to the right area.
pub fn view_targets(
    src: &str,
    width: u32,
    height: u32,
    font: Option<&FontHandle>,
    safe_area: Option<(f32, f32)>,
) -> (Vec<Hit>, Vec<ScrollTarget>) {
    if width == 0 || height == 0 {
        return (Vec::new(), Vec::new());
    }
    lay_out(src, width, height, font, safe_area)
        .map(|l| (l.hits().to_vec(), l.scrolls().to_vec()))
        .unwrap_or_default()
}

/// The topmost tappable target containing `(x, y)` (physical px), or `None`. Iterates the paint-ordered list in
/// reverse so a child wins over the ancestor it sits in.
pub fn hit_test(hits: &[Hit], x: f32, y: f32) -> Option<&Hit> {
    hits.iter().rev().find(|h| h.rect.contains(x, y))
}

/// A scrollable `ScrollArea` of a view: its stable id (so its offset survives a re-layout) and its laid-out box
/// (physical px). The shell hit-tests a drag's start point against these to learn which area a one-finger drag
/// scrolls (see [`crate::scroll`]); a drag over none of them pans the host controls (a map) as before.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollTarget {
    /// The area's stable scroll id, passed to [`crate::scroll_by`].
    pub id: u64,
    /// Its laid-out box (the viewport), physical px.
    pub rect: HostRect,
}

/// A stable per-screen namespace for `ScrollArea` ids (FNV-1a of the view source), so two screens' areas never share
/// an offset even when they sit at the same position.
pub(crate) fn view_hash(src: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in src.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The stable scroll id of the `ScrollArea x:Name="…"` of `src`, matching the id the renderer uses internally. An app
/// passes it to [`crate::scroll_to_end`] (or [`crate::scroll_by`]) to drive that area imperatively - e.g. to
/// jump a chat to its newest message after sending one. The area must carry an `x:Name` (an unnamed area's id is
/// position-based and not addressable this way).
pub fn scroll_area_id(src: &str, x_name: &str) -> u64 {
    view_hash(src) ^ view_hash(x_name)
}

// ── The laid-out view ───────────────────────────────────────────────────────────────────────────────────────────

/// A laid-out view (see the module doc): what [`lay_out`] produces and [`Layout::paint`] draws.
pub(crate) enum Layout {
    /// Nothing to lay out (an unparseable or empty source): a white surface.
    Blank,
    View(Box<View>),
}

impl Layout {
    /// Paint the view into the canvas's band (the screen background, the tree, then the host controls' overlays).
    pub(crate) fn paint(&self, cv: &mut Canvas, font: Option<&FontHandle>) {
        match self {
            Layout::Blank => cv.fill_all(Rgba::WHITE),
            Layout::View(v) => v.paint(cv, font),
        }
    }

    pub(crate) fn hits(&self) -> &[Hit] {
        match self {
            Layout::Blank => &[],
            Layout::View(v) => &v.hits,
        }
    }

    /// The scrollable areas of the view.
    pub(crate) fn scrolls(&self) -> &[ScrollTarget] {
        match self {
            Layout::Blank => &[],
            Layout::View(v) => &v.scrolls,
        }
    }

    /// The frame rows the editable fields cover (what a typed key repaints), if the view has any.
    pub(crate) fn field_rows(&self) -> Option<(f32, f32)> {
        match self {
            Layout::Blank => None,
            Layout::View(v) => v.field_rows,
        }
    }

    /// The image keys the view shows.
    pub(crate) fn images(&self) -> &[String] {
        match self {
            Layout::Blank => &[],
            Layout::View(v) => &v.images,
        }
    }

    /// The host controls the view uses (a non-empty list keeps the paint on the UI thread, where the controls'
    /// `Rc<dyn HostControl>` live - see [`crate::frame::ViewRenderer::paint`]).
    pub(crate) fn hosts(&self) -> &[String] {
        match self {
            Layout::Blank => &[],
            Layout::View(v) => &v.hosts,
        }
    }
}

pub(crate) struct View {
    bg: Rgba,
    dpr: f32,
    /// The bottom safe-area inset (physical px), handed to host controls.
    bottom: f32,
    root: Node,
    hits: Vec<Hit>,
    scrolls: Vec<ScrollTarget>,
    /// The host controls in the tree, in paint order, each once: their overlays are drawn last.
    hosts: Vec<String>,
    field_rows: Option<(f32, f32)>,
    images: Vec<String>,
}

/// A laid-out node: its box (physical px, frame coordinates), what it draws, its children, the clip it puts on them
/// (a scroll viewport) and the ink of the whole subtree (for culling).
struct Node {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    draw: Draw,
    clip: Option<Clip>,
    children: Vec<Node>,
    ink: Ink,
}

/// A conservative bounding box of the pixels a subtree can change (anti-aliasing, strokes, shadows, glyph overhang).
#[derive(Clone, Copy, Debug)]
struct Ink {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl Ink {
    const EMPTY: Ink = Ink { x0: f32::MAX, y0: f32::MAX, x1: f32::MIN, y1: f32::MIN };

    fn of(x: f32, y: f32, w: f32, h: f32, margin: f32) -> Self {
        Ink { x0: x - margin, y0: y - margin, x1: x + w + margin, y1: y + h + margin }
    }

    fn union(self, o: Ink) -> Ink {
        Ink { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }

    fn is_empty(&self) -> bool {
        self.x0 > self.x1 || self.y0 > self.y1
    }
}

/// A scroll viewport's clip: the whole pixel rows and columns its content shows in (the pixels whose centre is inside
/// the viewport, as a non-anti-aliased mask of it covers), and what the content needs of it.
#[derive(Clone, Copy, Debug)]
struct Clip {
    rows: (i32, i32),
    cols: (i32, i32),
    /// The content's ink reaches above or below the viewport.
    vertical: bool,
    /// The content's ink reaches past its sides (inside the frame): only then a mask is needed.
    sideways: bool,
}

/// What a node draws itself, resolved at layout.
enum Draw {
    /// A synthetic dock box.
    None,
    /// A container's box (`Panel`, `Stack`, `ScrollArea`, `Repeater`, an unknown element).
    Box(Option<BoxStyle>),
    /// A `Label` / `TextBlock`: its box, then its text lines.
    Label(Option<BoxStyle>, Option<TextBlock>),
    /// A `TextBlock` / `Label` of inline runs: its box, then its runs.
    Rich(Option<BoxStyle>, RichBlock),
    Icon { name: String, size: f32, color: Rgba },
    IconButton { bg: Option<Rgba>, icon: String, size: f32, color: Rgba },
    Avatar { bg: Rgba, text: TextBlock },
    Separator(Rgba),
    SearchField(Field),
    TextField(Field, Option<TextBlock>),
    Switch(bool),
    ProgressBar(f32),
    Badge(Option<TextBlock>),
    Button { bg: Rgba, radius: f32, text: Option<TextBlock> },
    /// A control the app supplies ([`crate::HostControl`]).
    /// `hidden`: the frame rows opaque boxes painted after it cover entirely (see [`occlusion`]).
    Host { name: String, el: Element, hidden: Vec<(i32, i32)> },
}

/// A box's look: its elevation shadow, its background (`BackColor` / `Surface`) rounded to `CornerRadius`, an image
/// (`Image="key"`) and its border.
pub(crate) struct BoxStyle {
    radius: f32,
    bg: Option<Rgba>,
    shadow: Option<f32>,
    image: Option<String>,
    border: Option<(Rgba, f32)>,
}

/// Text lines placed in frame coordinates (left edge and baseline of each).
struct TextBlock {
    px: f32,
    color: Rgba,
    bold: bool,
    lines: Vec<(String, f32, f32)>,
}

impl TextBlock {
    /// Lines inside a box, aligned by a 9-position `TextAlign` (TopLeft … BottomRight; default TopLeft).
    #[allow(clippy::too_many_arguments)]
    fn place(lines: Vec<String>, font: Option<&FontHandle>, px: f32, color: Rgba, align: &str, bold: bool, x: f32, y: f32, w: f32, h: f32) -> Self {
        let lh = px * LINE;
        let (asc, desc) = vmetrics(font, px);
        let total = lines.len() as f32 * lh;
        let top = if align.starts_with("Middle") {
            y + (h - total) / 2.0
        } else if align.starts_with("Bottom") {
            y + h - total
        } else {
            y
        };
        let placed = lines
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                let lw = text_width(font, &line, px, bold);
                let lx = if align.ends_with("Center") {
                    x + (w - lw) / 2.0
                } else if align.ends_with("Right") {
                    x + w - lw
                } else {
                    x
                };
                let baseline = top + i as f32 * lh + (lh - (asc + desc)) / 2.0 + asc;
                (line, lx, baseline)
            })
            .collect();
        TextBlock { px, color, bold, lines: placed }
    }

    fn draw(&self, cv: &mut Canvas, font: Option<&FontHandle>) {
        for (line, x, baseline) in &self.lines {
            draw_text(cv, font, line, *x, *baseline, self.px, self.color, self.bold);
        }
    }

    /// The vertical span of the lines' glyphs.
    fn ink(&self) -> Option<(f32, f32)> {
        let lo = self.lines.iter().map(|l| l.2).fold(f32::MAX, f32::min);
        let hi = self.lines.iter().map(|l| l.2).fold(f32::MIN, f32::max);
        (lo <= hi).then_some((lo - self.px * 1.5, hi + self.px))
    }
}

/// An input control's static part; its value and focus are read when it is painted.
struct Field {
    /// `x:Name`: the key of its typed value and focus.
    name: Option<String>,
    spec: Option<FieldSpec>,
    /// Its static `Text`, resolved: shown until something is typed.
    text: Option<String>,
    placeholder: String,
    left_icon: Option<String>,
    /// Where the text of a multiline field sits (None for a single-line field).
    geo: Option<FieldGeometry>,
}

impl Field {
    /// What the field shows, and whether it holds the keyboard focus: the value typed into it (else its static
    /// `Text`), masked for a password field; `None` when empty (the placeholder then shows). Shared by every input
    /// control, so they all edit, mask and show their caret the same way.
    fn shown(&self) -> (Option<String>, bool) {
        let focused = self.name.as_deref().is_some_and(crate::text_input::is_focused);
        let raw = self
            .name
            .as_deref()
            .and_then(crate::text_input::value)
            .or_else(|| self.text.clone())
            .filter(|t| !t.is_empty());
        let shown = match (raw, &self.spec) {
            (Some(t), Some(spec)) if spec.masked => Some(spec.mask.to_string().repeat(t.chars().count())),
            (raw, _) => raw,
        };
        (shown, focused)
    }
}

impl View {
    fn paint(&self, cv: &mut Canvas, font: Option<&FontHandle>) {
        // The screen background fills the whole surface (it shows behind the system bars).
        cv.fill_all(self.bg);
        self.paint_node(&self.root, cv, font);
        // Host controls on screen paint their overlay last, on top of the floating content (e.g. a map's data
        // attribution, which must always stay visible).
        for name in &self.hosts {
            if let (Some(control), Some(sub)) = (crate::host::get(name), cv.reborrow()) {
                let mut canvas = HostCanvas { cv: sub, font, dpr: self.dpr, bottom_inset: self.bottom, hidden_rows: &[] };
                control.paint_overlay(&mut canvas);
            }
        }
    }

    fn paint_node(&self, n: &Node, cv: &mut Canvas, font: Option<&FontHandle>) {
        if n.ink.is_empty() || !cv.touches(n.ink.y0, n.ink.y1) {
            return;
        }
        self.paint_draw(n, cv, font);
        match n.clip {
            // The content reaches past the viewport (or the band is already clipped sideways): paint it in the
            // viewport's own band of rows, with a band-sized mask only when it must be cut sideways.
            Some(clip) if clip.vertical || clip.sideways || cv.has_mask() => {
                let masked = clip.sideways || cv.has_mask();
                let cols = if clip.sideways { clip.cols } else { (i32::MIN, i32::MAX) };
                let mask = if masked { cv.band_mask(clip.rows.0, clip.rows.1, cols.0, cols.1) } else { None };
                if masked && mask.is_none() {
                    return;
                }
                if let Some(mut sub) = cv.sub(clip.rows.0, clip.rows.1, mask.as_ref()) {
                    for c in &n.children {
                        self.paint_node(c, &mut sub, font);
                    }
                }
            }
            _ => {
                for c in &n.children {
                    self.paint_node(c, cv, font);
                }
            }
        }
    }

    /// Paint one node's own visuals (its box, or its control drawing) into its layout rect.
    fn paint_draw(&self, n: &Node, cv: &mut Canvas, font: Option<&FontHandle>) {
        let d = self.dpr;
        let (x, y, w, h) = (n.x, n.y, n.w, n.h);
        let grey = Rgba::rgb(0x5f, 0x63, 0x68);
        match &n.draw {
            Draw::None => {}
            Draw::Box(bx) => paint_box(cv, bx.as_ref(), x, y, w, h, d),
            Draw::Label(bx, text) => {
                paint_box(cv, bx.as_ref(), x, y, w, h, d);
                if let Some(t) = text {
                    t.draw(cv, font);
                }
            }
            Draw::Rich(bx, block) => {
                paint_box(cv, bx.as_ref(), x, y, w, h, d);
                block.draw(cv, font);
            }
            Draw::Icon { name, size, color } => draw_icon(cv, name, x, y, w, h, *size, *color),
            Draw::IconButton { bg, icon, size, color } => {
                if let Some(bg) = bg {
                    let r = w.min(h) / 2.0;
                    cv.fill_circle(x + w / 2.0, y + h / 2.0, r, *bg);
                }
                draw_icon(cv, icon, x, y, w, h, *size, *color);
            }
            Draw::Avatar { bg, text } => {
                let (cx, cy, r) = (x + w / 2.0, y + h / 2.0, w.min(h) / 2.0);
                cv.fill_circle(cx, cy, r, *bg);
                text.draw(cv, font);
            }
            Draw::Separator(color) => cv.fill_rrect(x, y, x + w, y + h, 0.0, *color),
            Draw::SearchField(f) => {
                let r = h / 2.0;
                cv.fill_rrect(x, y, x + w, y + h, r, Rgba::rgb(0xf1, 0xf3, 0xf4));
                let isize = 18.0 * d;
                let gx = x + 12.0 * d;
                draw_icon(cv, "Search", gx, y, isize, h, isize, grey);
                let (value, focused) = f.shown();
                let (txt, col) = match &value {
                    Some(t) => (t.clone(), Rgba::rgb(0x20, 0x21, 0x24)),
                    None => (f.placeholder.clone(), Rgba::rgb(0x80, 0x86, 0x8b)),
                };
                let px = 13.5 * d;
                let tx = gx + isize + 8.0 * d;
                let clear = if value.is_some() && !focused { 18.0 * d + 12.0 * d } else { 12.0 * d };
                let avail = (x + w - clear - tx).max(0.0);
                let line = ellipsize(font, &txt, px, avail, false);
                let cx = (tx + text_width(font, &line, px, false)).min(tx + avail);
                TextBlock::place(vec![line], font, px, col, "MiddleLeft", false, tx, y, w, h).draw(cv, font);
                if focused {
                    caret(cv, cx, y, h, px, d);
                } else if value.is_some() {
                    let s = 18.0 * d;
                    draw_icon(cv, "X", x + w - s - 12.0 * d, y, s, h, s, grey);
                }
            }
            Draw::TextField(f, label) => {
                let mut top = y;
                if let Some(label) = label {
                    label.draw(cv, font);
                    top = y + 20.0 * d;
                }
                let fh = y + h - top;
                cv.fill_rrect(x, top, x + w, y + h, 8.0 * d, Rgba::WHITE);
                cv.stroke_rrect(x, top, x + w, y + h, 8.0 * d, 1.0 * d, Rgba::rgb(0xe0, 0xe0, 0xe0));
                let mut tx = x + 12.0 * d;
                if let Some(g) = &f.geo {
                    if let Some(icon) = &f.left_icon {
                        let s = 18.0 * d;
                        draw_icon(cv, icon, tx, g.text_y, s, g.line_height(), s, grey);
                    }
                    paint_multiline(cv, font, f, g, d);
                    return;
                }
                if let Some(icon) = &f.left_icon {
                    let s = 18.0 * d;
                    draw_icon(cv, icon, tx, top, s, fh, s, grey);
                    tx += s + 8.0 * d;
                }
                let (value, focused) = f.shown();
                let (txt, col) = match &value {
                    Some(t) => (t.clone(), Rgba::rgb(0x20, 0x21, 0x24)),
                    None => (f.placeholder.clone(), Rgba::rgb(0x80, 0x86, 0x8b)),
                };
                let px = 13.5 * d;
                let avail = (x + w - 12.0 * d - tx).max(0.0);
                let line = ellipsize(font, &txt, px, avail, false);
                let cx = (tx + text_width(font, &line, px, false)).min(tx + avail);
                TextBlock::place(vec![line], font, px, col, "MiddleLeft", false, tx, top, w, fh).draw(cv, font);
                if focused {
                    caret(cv, cx, top, fh, px, d);
                }
            }
            Draw::Switch(on) => {
                let track = if *on { Rgba::rgb(0x1a, 0x73, 0xe8) } else { Rgba::rgb(0xbd, 0xc1, 0xc6) };
                cv.fill_rrect(x, y, x + w, y + h, h / 2.0, track);
                let kr = h / 2.0 - 3.0 * d;
                let kx = if *on { x + w - kr - 3.0 * d } else { x + kr + 3.0 * d };
                cv.fill_circle(kx, y + h / 2.0, kr, Rgba::WHITE);
            }
            Draw::ProgressBar(frac) => {
                cv.fill_rrect(x, y, x + w, y + h, h / 2.0, Rgba::rgb(0xe8, 0xea, 0xed));
                if *frac > 0.0 {
                    cv.fill_rrect(x, y, x + w * frac, y + h, h / 2.0, Rgba::rgb(0x1a, 0x73, 0xe8));
                }
            }
            Draw::Badge(text) => {
                cv.fill_rrect(x, y, x + w, y + h, h / 2.0, Rgba::rgb(0xd3, 0xe3, 0xfd));
                if let Some(t) = text {
                    t.draw(cv, font);
                }
            }
            Draw::Button { bg, radius, text } => {
                if bg.is_visible() {
                    cv.fill_rrect(x, y, x + w, y + h, *radius, *bg);
                }
                if let Some(t) = text {
                    t.draw(cv, font);
                }
            }
            Draw::Host { name, el, hidden } => {
                // A control supplied by the app (see `crate::host`): it paints itself; its overlay is drawn at the end.
                if let (Some(control), Some(sub)) = (crate::host::get(name), cv.reborrow()) {
                    let mut canvas = HostCanvas { cv: sub, font, dpr: d, bottom_inset: self.bottom, hidden_rows: hidden };
                    control.paint(&mut canvas, &HostElement(el), HostRect { x, y, w, h });
                }
            }
        }
    }
}

/// An element's box: its elevation shadow, its background rounded to its corner radius, its image, its border.
fn paint_box(cv: &mut Canvas, bx: Option<&BoxStyle>, x: f32, y: f32, w: f32, h: f32, d: f32) {
    let Some(bx) = bx else { return };
    if let Some(level) = bx.shadow {
        // An opaque background is filled right after the shadow: the part of the shadow it fully covers (whole
        // pixels inside its straight edges) is never composited.
        let hidden = bx.bg.filter(|bg| bg.3 == 0xff).and_then(|_| {
            let r = bx.radius;
            sk::IntRect::from_ltrb(
                x.ceil() as i32 + 1,
                (y + r).ceil() as i32 + 1,
                (x + w).floor() as i32 - 1,
                (y + h - r).floor() as i32 - 1,
            )
        });
        cv.draw_shadow(x, y, w, h, bx.radius, level, d, hidden);
    }
    if let Some(bg) = bx.bg {
        cv.fill_rrect(x, y, x + w, y + h, bx.radius, bg);
    }
    // A photo background (`Image="key"`): the decoded image, cover-fit and clipped to the box.
    if let Some(key) = &bx.image {
        if let Some(img) = crate::images::image(key) {
            cv.draw_image_cover(x, y, w, h, bx.radius, &img);
        }
    }
    if let Some((border, bt)) = bx.border {
        cv.stroke_rrect(x, y, x + w, y + h, bx.radius, bt, border);
    }
}

/// The runs of a rich text block, placed in frame coordinates.
struct RichBlock {
    frags: Vec<rich::Placed>,
}

impl RichBlock {
    fn draw(&self, cv: &mut Canvas, font: Option<&FontHandle>) {
        for f in &self.frags {
            let st = &f.style;
            if let Some(bg) = st.background {
                cv.fill_rrect(f.x, f.line.0, f.x + f.w, f.line.1, 0.0, bg);
            }
            if f.text.trim().is_empty() && st.background.is_none() && !st.underline && !st.strike {
                continue;
            }
            draw_text_styled(cv, font, &f.text, f.x, f.baseline, st.px, st.color, st.bold, st.italic);
            let t = (st.px * 0.07).max(1.0);
            if st.underline {
                let uy = f.baseline + st.px * 0.12;
                cv.fill_rrect(f.x, uy, f.x + f.w, uy + t, 0.0, st.color);
            }
            if st.strike {
                let sy = f.baseline - st.px * 0.3;
                cv.fill_rrect(f.x, sy, f.x + f.w, sy + t, 0.0, st.color);
            }
        }
    }
}

/// The ink of a rich block (glyphs reach about an em above the baseline and half an em below).
fn rich_ink(b: &RichBlock, x: f32, w: f32) -> Ink {
    if b.frags.is_empty() {
        return Ink::EMPTY;
    }
    let mut ink = Ink { x0: x, y0: f32::MAX, x1: x + w, y1: f32::MIN };
    for f in &b.frags {
        ink.y0 = ink.y0.min(f.line.0.min(f.baseline - f.style.px * 1.5));
        ink.y1 = ink.y1.max(f.line.1.max(f.baseline + f.style.px));
        ink.x0 = ink.x0.min(f.x - f.style.px);
        ink.x1 = ink.x1.max(f.x + f.w + f.style.px);
    }
    ink
}

/// Whether `el` is a multiline text field: a `TextArea`, or a `TextField` with `Multiline="true"` or
/// `AcceptsReturn="true"`.
fn is_multiline(el: &Element) -> bool {
    match el.name().as_deref() {
        Some("TextArea") => true,
        Some("TextField") => attr_bool(el, "Multiline").unwrap_or(false) || attr_bool(el, "AcceptsReturn").unwrap_or(false),
        _ => false,
    }
}

/// How a multiline field is measured (see [`EditSpec`]): `MinLines` (default 3) and `MaxLines` (default unlimited),
/// `WordWrap="false"` or `TextWrapping="NoWrap"` to stop wrapping.
fn edit_spec(el: &Element, d: f32) -> EditSpec {
    let icon = if attr(el, "LeftIcon").is_some_and(|i| !i.is_empty()) { 26.0 } else { 0.0 };
    let lines = |name: &str| attr_f32(el, name).filter(|v| *v >= 0.0).map(|v| v.round() as usize);
    EditSpec {
        pad_x: (12.0 + icon / 2.0) * d,
        pad_y: 10.0 * d,
        label_h: if attr(el, "Label").is_some_and(|l| !l.is_empty()) { 20.0 * d } else { 0.0 },
        min_lines: lines("MinLines").unwrap_or(3),
        max_lines: lines("MaxLines").unwrap_or(0),
        wrap: attr_bool(el, "WordWrap").unwrap_or(true) && !attr(el, "TextWrapping").is_some_and(|w| w.eq_ignore_ascii_case("NoWrap")),
    }
}

/// Where the text of the multiline field `el` (laid out at `x, y, w, h`) sits; `None` for any other element.
fn multiline_geometry(el: &Element, x: f32, y: f32, w: f32, h: f32, d: f32) -> Option<FieldGeometry> {
    if !matches!(el.name().as_deref(), Some("TextField" | "TextArea")) || !is_multiline(el) {
        return None;
    }
    let e = edit_spec(el, d);
    let px = 13.5 * d;
    let icon = if attr(el, "LeftIcon").is_some_and(|i| !i.is_empty()) { 26.0 * d } else { 0.0 };
    let lh = px * LINE;
    Some(FieldGeometry {
        px,
        text_x: x + 12.0 * d + icon,
        text_y: y + e.label_h + e.pad_y,
        width: (w - 24.0 * d - icon).max(0.0),
        wrap: e.wrap,
        visible_lines: (((h - e.label_h - 2.0 * e.pad_y) / lh + 0.001).floor() as usize).max(1),
    })
}

/// The longest prefix of `text` no wider than `max_w`.
fn fit_prefix(font: Option<&FontHandle>, text: &str, px: f32, max_w: f32) -> String {
    let mut acc = 0.0;
    let mut out = String::new();
    for (c, a) in text.chars().zip(crate::text::char_advances(font, text, px, false)) {
        if acc + a > max_w + 0.5 {
            break;
        }
        acc += a;
        out.push(c);
    }
    out
}

/// Paint the lines of a multiline field: the value (else the placeholder) wrapped in the field, from the first visible
/// line (the field scrolls by whole lines to keep the caret in view), and the caret while it has the focus.
fn paint_multiline(cv: &mut Canvas, font: Option<&FontHandle>, f: &Field, g: &FieldGeometry, d: f32) {
    let (value, focused) = f.shown();
    let (txt, col) = match &value {
        Some(t) => (t.clone(), Rgba::rgb(0x20, 0x21, 0x24)),
        None => (f.placeholder.clone(), Rgba::rgb(0x80, 0x86, 0x8b)),
    };
    let chars: Vec<char> = txt.chars().collect();
    let lines = edit_lines(font, &txt, g.px, g.wrap.then_some(g.width));
    let (stored_caret, stored_first) = f.name.as_deref().map_or((None, 0), crate::text_input::view_state);
    let caret_at = if value.is_some() { stored_caret.unwrap_or(chars.len()).min(chars.len()) } else { 0 };
    let caret_line = lines.iter().rposition(|l| l.start <= caret_at).unwrap_or(0);
    let visible = g.visible_lines.max(1);
    let mut first = stored_first.min(lines.len().saturating_sub(visible));
    if caret_line < first {
        first = caret_line;
    } else if caret_line >= first + visible {
        first = caret_line + 1 - visible;
    }
    let lh = g.line_height();
    let (asc, desc) = vmetrics(font, g.px);
    for (k, line) in lines.iter().enumerate().skip(first).take(visible) {
        let shown: String = chars[line.start..line.end].iter().collect();
        let shown = if g.wrap { shown } else { fit_prefix(font, &shown, g.px, g.width) };
        let baseline = g.text_y + (k - first) as f32 * lh + (lh - (asc + desc)) / 2.0 + asc;
        draw_text(cv, font, &shown, g.text_x, baseline, g.px, col, false);
    }
    if focused {
        let line = lines[caret_line];
        let before: String = chars[line.start..caret_at.max(line.start)].iter().collect();
        let cx = (g.text_x + text_width(font, &before, g.px, false)).min(g.text_x + g.width);
        caret(cv, cx, g.text_y + (caret_line - first) as f32 * lh, lh, g.px, d);
    }
}

/// Draw the text caret of a focused field: a thin vertical bar at `cx`, centred in the `row_h`-tall row from `top`,
/// as tall as the text. Shown by the `SearchField` / `TextField` paint while the field holds the keyboard focus.
fn caret(cv: &mut Canvas, cx: f32, top: f32, row_h: f32, px: f32, d: f32) {
    let ch = (px * 1.2).min(row_h);
    let cy = top + (row_h - ch) / 2.0;
    let wline = (1.5 * d).max(1.0);
    cv.fill_rrect(cx, cy, cx + wline, cy + ch, 0.0, Rgba::rgb(0x1a, 0x73, 0xe8));
}

// ── Building the layout ─────────────────────────────────────────────────────────────────────────────────────────

/// Parse `src`, lay it out on a `width`×`height` surface and resolve what every node draws. `None` when the layout
/// cannot be built.
pub(crate) fn lay_out(
    src: &str,
    width: u32,
    height: u32,
    font: Option<&FontHandle>,
    safe_area: Option<(f32, f32)>,
) -> Option<Layout> {
    let Some(root) = Document::cast(parse(src).syntax()).and_then(|d| d.root_element()) else {
        return Some(Layout::Blank);
    };
    let dpr = (width as f32 / DESIGN_WIDTH).max(0.1);
    let bg = attr_color(&root, "BackColor").unwrap_or(Rgba::WHITE);
    // The shell may give the real insets (physical px, e.g. iOS safeAreaInsets); otherwise a phone default.
    let (top, bottom) = safe_area.unwrap_or((SAFE_TOP * dpr, SAFE_BOTTOM * dpr));
    let safe_h = (height as f32 - top - bottom).max(1.0);

    let mut tree = TaffyTree::new();
    // Keep fractional positions: everything is drawn anti-aliased, and rounding a text box down by a fraction
    // of a pixel would make it ellipsize text that fits.
    tree.disable_rounding();
    let mut b = Builder { tree, els: HashMap::new(), font, dpr, item_stack: Vec::new(), texts: HashMap::new(), rich: HashMap::new(), resolved: HashMap::new(), item_roots: HashMap::new(), view_hash: view_hash(src), scroll_ordinal: 0, scrolls: HashMap::new() };
    let root_node = b.build_el(&root, Slot::Flow)?;
    // The root fills the safe area.
    if let Ok(style) = b.tree.style(root_node) {
        let mut style = style.clone();
        style.size = Size { width: length(width as f32), height: length(safe_h) };
        let _ = b.tree.set_style(root_node, style);
    }
    b.compute(root_node, width as f32, safe_h);
    let mut out = Resolved { frame: (width as f32, height as f32), ..Default::default() };
    let mut root = b.node(root_node, 0.0, top, None, None, &mut out).unwrap_or(Node {
        x: 0.0,
        y: top,
        w: 0.0,
        h: 0.0,
        draw: Draw::None,
        clip: None,
        children: Vec::new(),
        ink: Ink::EMPTY,
    });
    occlusion(&mut root, false, width as f32, &mut Vec::new());
    Some(Layout::View(Box::new(View {
        bg,
        dpr,
        bottom,
        root,
        hits: out.hits,
        scrolls: out.scrolls,
        hosts: out.hosts,
        field_rows: out.field_rows,
        images: out.images,
    })))
}

/// What resolving the nodes collects along the way.
#[derive(Default)]
struct Resolved {
    frame: (f32, f32),
    hits: Vec<Hit>,
    scrolls: Vec<ScrollTarget>,
    hosts: Vec<String>,
    field_rows: Option<(f32, f32)>,
    images: Vec<String>,
}

/// Builds the taffy tree from the element tree, then resolves it into [`Node`]s.
struct Builder<'a> {
    tree: TaffyTree<TextSpec>,
    /// The element behind each layout node (synthetic dock boxes have none).
    els: HashMap<NodeId, Element>,
    font: Option<&'a FontHandle>,
    dpr: f32,
    /// The repeater item scopes in effect while building a subtree (innermost last); bindings resolve against these,
    /// then the root data context.
    item_stack: Vec<crate::data::Scope>,
    /// The resolved text of each text node (its `{Bind …}` evaluated at build time, with the item scope then active).
    texts: HashMap<NodeId, String>,
    /// The runs of each rich text node (its bindings evaluated at build time, like [`Self::texts`]).
    rich: HashMap<NodeId, Arc<Vec<Piece>>>,
    /// For each node, the resolved value of any *bound* attribute whose binding must be evaluated with the item scope
    /// that was active at build time (the scope is gone when the nodes are resolved): currently `Image`, `BackColor`,
    /// `ForeColor`. A literal (non-`{Bind}`) attribute is not stored - it is read straight from the element.
    resolved: HashMap<NodeId, HashMap<String, String>>,
    /// For each node that is a top-level child of a `Repeater` template expansion, the item index it was built for.
    /// The index flows down to its descendants while resolving, so a tap on any part of a row knows its row.
    item_roots: HashMap<NodeId, usize>,
    /// The per-screen namespace for this view's `ScrollArea` ids (FNV of the source).
    view_hash: u64,
    /// How many `ScrollArea`s have been built so far: each gets a position-stable id within the screen.
    scroll_ordinal: u32,
    /// The stable scroll id of each `ScrollArea` layout node, so resolving applies its offset.
    scrolls: HashMap<NodeId, u64>,
}

/// Whether a resolved `Visible` value counts as shown. Falsy = empty, `false`, `0`, `no`, `off` (case-insensitive,
/// trimmed); everything else (including a plain non-empty string) is truthy. An absent bound key resolves to the
/// empty string, so a missing flag hides the element.
fn is_truthy(value: &str) -> bool {
    !matches!(value.trim().to_ascii_lowercase().as_str(), "" | "false" | "0" | "no" | "off")
}

/// If `raw` is a binding (`{Bind path}` or `{Binding Path=path}` / `{Binding path}`), its path; else `None`.
fn binding_path(raw: &str) -> Option<&str> {
    let inner = raw.trim().strip_prefix('{')?.strip_suffix('}')?.trim();
    let rest = inner.strip_prefix("Binding").or_else(|| inner.strip_prefix("Bind"))?.trim_start();
    let path = rest.strip_prefix("Path=").map(str::trim_start).unwrap_or(rest).trim();
    (!path.is_empty()).then_some(path)
}

impl Builder<'_> {
    // ── Data binding ──────────────────────────────────────────────────────────────────────────────────────

    /// Resolve `{Bind path}` against the current item scopes (innermost first), then the root data context; a plain
    /// string is returned unchanged.
    fn resolve(&self, raw: &str) -> String {
        match binding_path(raw) {
            Some(path) => self.lookup(path).unwrap_or_default(),
            None => raw.to_string(),
        }
    }

    /// The text bound to `path` in the item-scope stack, then the root context.
    fn lookup(&self, path: &str) -> Option<String> {
        for scope in self.item_stack.iter().rev() {
            if let Some(t) = scope.text(path) {
                return Some(t.to_string());
            }
        }
        crate::data::with_root(|r| r.text(path).map(str::to_string))
    }

    /// The list bound to `path` (for a `Repeater`), in the item-scope stack, then the root context.
    fn lookup_list(&self, path: &str) -> Vec<crate::data::Scope> {
        for scope in self.item_stack.iter().rev() {
            if let Some(l) = scope.items(path) {
                return l.to_vec();
            }
        }
        crate::data::with_root(|r| r.items(path).map(<[_]>::to_vec)).unwrap_or_default()
    }

    /// A text element's resolved text (its `Text` attribute or inline content, with any `{Bind …}` evaluated).
    fn text_of(&self, el: &Element) -> String {
        self.resolve(&label_text(el))
    }

    /// Resolve the *bound* attributes whose value must be evaluated with the current repeater item scope (gone once
    /// the nodes are resolved) and stash them per node: `Image` (the source key), `BackColor` and `ForeColor`
    /// (colours). A literal (non-`{Bind}`) attribute is left to be read straight from the element. Called from the
    /// build wrapper, so the item scope active when the element was built is the one that resolves it.
    fn record_bound_attrs(&mut self, node: NodeId, el: &Element) {
        let mut found: HashMap<String, String> = HashMap::new();
        for name in ["Image", "BackColor", "ForeColor"] {
            if let Some(raw) = attr(el, name) {
                if binding_path(&raw).is_some() {
                    found.insert(name.to_string(), self.resolve(&raw));
                }
            }
        }
        if !found.is_empty() {
            self.resolved.insert(node, found);
        }
    }

    // ── Layout ───────────────────────────────────────────────────────────────────────────────────────────

    /// The flex style shared by every element: explicit size, margin, padding, `Stack.Fill`, and its slot.
    fn base_style(&self, el: &Element, slot: Slot) -> Style {
        let d = self.dpr;
        let mut style = Style {
            size: Size {
                width: attr_f32(el, "Width").map(|v| length(v * d)).unwrap_or(Dimension::Auto),
                height: attr_f32(el, "Height").map(|v| length(v * d)).unwrap_or(Dimension::Auto),
            },
            ..Default::default()
        };
        let m = four(el, "Margin", d);
        style.margin = Rect { left: length(m.0), top: length(m.1), right: length(m.2), bottom: length(m.3) };
        let p = four(el, "Padding", d);
        style.padding = Rect { left: length(p.0), top: length(p.1), right: length(p.2), bottom: length(p.3) };
        // Like `min-width: 0` on the web: a box may shrink below its content (text then ellipsizes / wraps).
        style.min_size = Size {
            width: length(0.0_f32),
            height: attr_f32(el, "MinHeight").map(|v| length(v * d)).unwrap_or(Dimension::Auto),
        };
        if let Some(v) = attr_f32(el, "MaxHeight") {
            style.max_size.height = length(v * d);
        }
        if attr(el, "Stack.Fill").as_deref() == Some("true") {
            style.flex_grow = 1.0;
            style.flex_shrink = 1.0;
            style.flex_basis = length(0.0_f32);
        }
        match slot {
            Slot::Flow => {}
            Slot::ScrollChild | Slot::DockEdge => style.flex_shrink = 0.0,
            Slot::DockFill => {
                style.position = Position::Absolute;
                style.inset = Rect { left: length(0.0_f32), top: length(0.0_f32), right: length(0.0_f32), bottom: length(0.0_f32) };
                style.size = Size { width: Dimension::Auto, height: Dimension::Auto };
            }
            Slot::Absolute(x, y) => {
                style.position = Position::Absolute;
                style.inset = Rect { left: length(x), top: length(y), right: auto(), bottom: auto() };
            }
        }
        style
    }

    /// A fixed-size leaf (icon, avatar, switch…): its natural size, and it never shrinks.
    fn fixed(&mut self, el: &Element, slot: Slot, w: f32, h: f32) -> Option<NodeId> {
        let mut style = self.base_style(el, slot);
        if style.size.width == Dimension::Auto {
            style.size.width = length(w);
        }
        if style.size.height == Dimension::Auto {
            style.size.height = length(h);
        }
        style.flex_shrink = 0.0;
        style.min_size = Size { width: Dimension::Auto, height: Dimension::Auto };
        let node = self.tree.new_leaf(style).ok()?;
        self.els.insert(node, el.clone());
        Some(node)
    }

    /// Build the layout node of `el` (and its subtree), honouring a `Visible` binding and recording its bound
    /// attributes for later.
    ///
    /// `Visible` is the view vocabulary's conditional: a `Visible="{Bind flag}"` (or a literal `Visible="false"`)
    /// that resolves to a falsy value (`false`/`0`/`no`/`off`/empty, or an absent bound key) drops the element
    /// entirely - it is never laid out, painted or hit-tested, and the layout collapses as if it were absent.
    fn build_el(&mut self, el: &Element, slot: Slot) -> Option<NodeId> {
        if let Some(raw) = attr(el, "Visible") {
            if !is_truthy(&self.resolve(&raw)) {
                return None;
            }
        }
        let node = self.build_el_inner(el, slot)?;
        self.record_bound_attrs(node, el);
        Some(node)
    }

    /// Build the layout node of `el` (and its subtree). The `build_el` wrapper handles `Visible` and bound-attribute
    /// recording around this.
    fn build_el_inner(&mut self, el: &Element, slot: Slot) -> Option<NodeId> {
        let d = self.dpr;
        let name = el.name().unwrap_or_default();
        match name.as_str() {
            "Label" | "TextBlock" => {
                let style = self.base_style(el, slot);
                // Resolve any `{Bind …}` now, with the current repeater item scope; keep the result for paint time.
                let rich = rich::is_rich(el).then(|| {
                    let base = InlineStyle {
                        bold: is_bold(el),
                        italic: attr(el, "FontStyle").is_some_and(|s| matches!(s.trim(), "Italic" | "Oblique")),
                        underline: false,
                        strike: false,
                        color: attr(el, "ForeColor")
                            .or_else(|| attr(el, "Foreground"))
                            .and_then(|c| parse_color(&self.resolve(&c)))
                            .unwrap_or(INK),
                        background: None,
                        px: role_px(attr(el, "Role").as_deref()),
                    };
                    Arc::new(rich::collect(el, &base, &|raw| self.resolve(raw)))
                });
                let text = if rich.is_some() { String::new() } else { self.text_of(el) };
                let spec = TextSpec {
                    text: text.clone(),
                    px: role_px(attr(el, "Role").as_deref()) * d,
                    wrap: if rich.is_some() { rich_wraps(el) } else { wraps(el) },
                    bold: is_bold(el),
                    rich: rich.clone(),
                    edit: None,
                };
                let node = self.tree.new_leaf_with_context(style, spec).ok()?;
                self.els.insert(node, el.clone());
                self.texts.insert(node, text);
                if let Some(r) = rich {
                    self.rich.insert(node, r);
                }
                Some(node)
            }
            "Repeater" => {
                // Expand the template children once per item of the bound list, each with that item scope active, so
                // the subtree is plain nodes the rest of the renderer handles unchanged.
                let path = attr(el, "Items").map(|k| binding_path(&k).unwrap_or(&k).to_string());
                let items = path.map(|p| self.lookup_list(&p)).unwrap_or_default();
                let templates: Vec<Element> = el.children().collect();
                let mut kids: Vec<NodeId> = Vec::new();
                for (idx, item) in items.into_iter().enumerate() {
                    self.item_stack.push(item);
                    for t in &templates {
                        if let Some(n) = self.build_el(t, slot) {
                            // Tag this item's root node with its index; descendants inherit it while resolving.
                            self.item_roots.insert(n, idx);
                            kids.push(n);
                        }
                    }
                    self.item_stack.pop();
                }
                let mut style = self.base_style(el, slot);
                style.flex_direction = FlexDirection::Column;
                let gap = attr_f32(el, "Gap").unwrap_or(0.0) * d;
                style.gap = Size { width: length(gap), height: length(gap) };
                let node = self.tree.new_with_children(style, &kids).ok()?;
                self.els.insert(node, el.clone());
                Some(node)
            }
            "Icon" => {
                let s = attr_f32(el, "Size").unwrap_or(20.0) * d;
                self.fixed(el, slot, s, s)
            }
            "IconButton" => {
                let s = attr_f32(el, "Diameter").unwrap_or(36.0) * d;
                self.fixed(el, slot, s, s)
            }
            "Avatar" => {
                let s = attr_f32(el, "AvatarSize").unwrap_or(36.0) * d;
                self.fixed(el, slot, s, s)
            }
            "Switch" => self.fixed(el, slot, 40.0 * d, 22.0 * d),
            "Badge" => {
                let px = 11.0 * d;
                let tw = attr(el, "Text").map(|t| text_width(self.font, &t, px, true)).unwrap_or(0.0);
                self.fixed(el, slot, tw + 12.0 * d, 18.0 * d)
            }
            "Button" => {
                let px = button_font_px(attr(el, "Size").as_deref()) * d;
                let tw = attr(el, "Text").map(|t| text_width(self.font, &t, px, true)).unwrap_or(0.0);
                let mut style = self.base_style(el, slot);
                if style.size.height == Dimension::Auto {
                    style.size.height = length(button_height(attr(el, "Size").as_deref()) * d);
                }
                style.min_size = Size { width: length(tw + 2.0 * 22.0 * d), height: Dimension::Auto };
                style.flex_shrink = 0.0;
                let node = self.tree.new_leaf(style).ok()?;
                self.els.insert(node, el.clone());
                Some(node)
            }
            "Separator" => {
                let t = (1.0 * d).max(1.0);
                let mut style = self.base_style(el, slot);
                if attr(el, "Orientation").as_deref() == Some("Vertical") {
                    style.size.width = length(t);
                } else {
                    style.size.height = length(t);
                }
                style.align_self = Some(AlignSelf::Stretch);
                style.flex_shrink = 0.0;
                let node = self.tree.new_leaf(style).ok()?;
                self.els.insert(node, el.clone());
                Some(node)
            }
            "SearchField" | "TextField" | "TextArea" | "ProgressBar" => {
                if is_multiline(el) {
                    return self.build_multiline(el, slot);
                }
                let h = match name.as_str() {
                    "SearchField" => 40.0,
                    "ProgressBar" => 6.0,
                    _ => {
                        if attr(el, "Label").is_some_and(|l| !l.is_empty()) {
                            60.0
                        } else {
                            40.0
                        }
                    }
                } * d;
                let mut style = self.base_style(el, slot);
                if style.size.height == Dimension::Auto {
                    style.size.height = length(h);
                }
                style.flex_shrink = 0.0;
                let node = self.tree.new_leaf(style).ok()?;
                self.els.insert(node, el.clone());
                Some(node)
            }
            "Stack" => {
                let mut style = self.base_style(el, slot);
                style.flex_direction = if attr(el, "Direction").as_deref() == Some("LeftToRight") {
                    FlexDirection::Row
                } else {
                    FlexDirection::Column
                };
                let gap = attr_f32(el, "Gap").unwrap_or(0.0) * d;
                style.gap = Size { width: length(gap), height: length(gap) };
                style.align_items = Some(match attr(el, "CrossAlign").as_deref() {
                    Some("Start") => AlignItems::FlexStart,
                    Some("Center") => AlignItems::Center,
                    Some("End") => AlignItems::FlexEnd,
                    _ => AlignItems::Stretch,
                });
                style.justify_content = match attr(el, "Justify").as_deref() {
                    Some("Center") => Some(JustifyContent::Center),
                    Some("End") => Some(JustifyContent::FlexEnd),
                    Some("SpaceBetween") => Some(JustifyContent::SpaceBetween),
                    _ => None,
                };
                let kids: Vec<NodeId> = el.children().filter_map(|c| self.build_el(&c, Slot::Flow)).collect();
                let node = self.tree.new_with_children(style, &kids).ok()?;
                self.els.insert(node, el.clone());
                Some(node)
            }
            "ScrollArea" => {
                let mut style = self.base_style(el, slot);
                style.flex_direction = FlexDirection::Column;
                style.overflow = taffy::Point { x: Overflow::Hidden, y: Overflow::Hidden };
                style.min_size = Size { width: length(0.0_f32), height: length(0.0_f32) };
                let kids: Vec<NodeId> =
                    el.children().filter_map(|c| self.build_el(&c, Slot::ScrollChild)).collect();
                let node = self.tree.new_with_children(style, &kids).ok()?;
                self.els.insert(node, el.clone());
                // Give this ScrollArea a position-stable id within the screen (an `x:Name` overrides the ordinal, so a
                // named area keeps its offset even if other areas appear around it) so its offset survives re-layouts.
                let id = match attr(el, "x:Name") {
                    Some(name) => self.view_hash ^ view_hash(&name),
                    None => self.view_hash ^ u64::from(self.scroll_ordinal).wrapping_mul(0x9E37_79B9_7F4A_7C15),
                };
                self.scroll_ordinal += 1;
                self.scrolls.insert(node, id);
                Some(node)
            }
            // A Panel / UserControl / Card / unknown box.
            _ => {
                let kids: Vec<Element> = el.children().collect();
                let mut style = self.base_style(el, slot);
                style.flex_direction = FlexDirection::Column;
                let children: Vec<NodeId> = if kids.is_empty() {
                    Vec::new()
                } else if attr(el, "Layout").as_deref() == Some("Absolute") {
                    kids.iter()
                        .filter_map(|c| {
                            let x = attr_f32(c, "X").unwrap_or(0.0) * d;
                            let y = attr_f32(c, "Y").unwrap_or(0.0) * d;
                            self.build_el(c, Slot::Absolute(x, y))
                        })
                        .collect()
                } else {
                    // A background layer (a full-bleed host control, e.g. an app's map) fills the whole panel and
                    // sits behind the docked content, which floats over it; everything else docks / fills the panel
                    // as usual, on top.
                    let (bg, rest): (Vec<Element>, Vec<Element>) = kids
                        .iter()
                        .cloned()
                        .partition(|c| c.name().is_some_and(|n| crate::host::is_background(&n)));
                    let edges: Vec<Element> =
                        rest.iter().filter(|c| dock_edge(c).is_some()).cloned().collect();
                    let fills: Vec<Element> = rest.iter().filter(|c| dock_edge(c).is_none()).cloned().collect();
                    let mut layers: Vec<NodeId> =
                        bg.iter().filter_map(|c| self.build_el(c, Slot::DockFill)).collect();
                    layers.push(self.build_dock(&edges, &fills)?);
                    layers
                };
                let node = self.tree.new_with_children(style, &children).ok()?;
                self.els.insert(node, el.clone());
                Some(node)
            }
        }
    }

    /// A multiline text field: a leaf measured by wrapping its current text, so its height follows the text between
    /// `MinLines` and `MaxLines` (a fixed `Height` wins and the text scrolls inside it).
    fn build_multiline(&mut self, el: &Element, slot: Slot) -> Option<NodeId> {
        let d = self.dpr;
        let mut style = self.base_style(el, slot);
        style.flex_shrink = 0.0;
        let text = attr(el, "x:Name")
            .and_then(|n| crate::text_input::value(&n))
            .or_else(|| attr(el, "Text").map(|t| self.resolve(&t)))
            .unwrap_or_default();
        let spec = TextSpec { text, px: 13.5 * d, wrap: false, bold: false, rich: None, edit: Some(edit_spec(el, d)) };
        let node = self.tree.new_leaf_with_context(style, spec).ok()?;
        self.els.insert(node, el.clone());
        Some(node)
    }

    /// A DockPanel as nested flex boxes: the first docked child takes its edge, the rest dock into what remains,
    /// and the undocked children fill (and overlay) the final remaining area.
    fn build_dock(&mut self, edges: &[Element], fills: &[Element]) -> Option<NodeId> {
        let grow = |dir: FlexDirection| Style {
            flex_direction: dir,
            flex_grow: 1.0,
            flex_shrink: 1.0,
            flex_basis: length(0.0_f32),
            min_size: Size { width: length(0.0_f32), height: length(0.0_f32) },
            ..Default::default()
        };
        let Some((first, rest)) = edges.split_first() else {
            let kids: Vec<NodeId> = fills.iter().filter_map(|f| self.build_el(f, Slot::DockFill)).collect();
            return self.tree.new_with_children(grow(FlexDirection::Column), &kids).ok();
        };
        let rest_node = self.build_dock(rest, fills)?;
        // A hidden (`Visible` falsy) dock child is simply skipped: what remains docks as if it were absent.
        let Some(me) = self.build_el(first, Slot::DockEdge) else { return Some(rest_node) };
        let (dir, kids) = match dock_edge(first) {
            Some("Top") => (FlexDirection::Column, [me, rest_node]),
            Some("Bottom") => (FlexDirection::Column, [rest_node, me]),
            Some("Left") => (FlexDirection::Row, [me, rest_node]),
            _ => (FlexDirection::Row, [rest_node, me]),
        };
        self.tree.new_with_children(grow(dir), &kids).ok()
    }

    /// Run the flexbox layout, measuring text leaves (wrapped to the width they get).
    fn compute(&mut self, root: NodeId, width: f32, height: f32) {
        let font = self.font;
        let dpr = self.dpr;
        let _ = self.tree.compute_layout_with_measure(
            root,
            Size { width: AvailableSpace::Definite(width), height: AvailableSpace::Definite(height) },
            |known: Size<Option<f32>>,
             avail: Size<AvailableSpace>,
             _node: NodeId,
             ctx: Option<&mut TextSpec>,
             _style: &Style|
             -> Size<f32> {
                let Some(spec) = ctx else { return Size::ZERO };
                let lh = spec.px * LINE;
                if spec.rich.is_some() || spec.edit.is_some() {
                    let limit = known.width.or(match avail.width {
                        AvailableSpace::Definite(w) => Some(w),
                        AvailableSpace::MinContent => Some(0.0),
                        AvailableSpace::MaxContent => None,
                    });
                    if let Some(pieces) = &spec.rich {
                        let lines = rich::layout(font, pieces, dpr, if spec.wrap { limit } else { None });
                        let (w, h) = rich::size(&lines);
                        return Size { width: known.width.unwrap_or(w), height: known.height.unwrap_or(h) };
                    }
                    if let Some(e) = spec.edit {
                        let inner = if e.wrap { limit.map(|w| (w - 2.0 * e.pad_x).max(0.0)) } else { None };
                        let mut shown = edit_lines(font, &spec.text, spec.px, inner).len().max(e.min_lines.max(1));
                        if e.max_lines > 0 {
                            shown = shown.min(e.max_lines);
                        }
                        return Size {
                            width: known.width.unwrap_or(limit.unwrap_or(0.0)),
                            height: known.height.unwrap_or(e.label_h + shown as f32 * lh + 2.0 * e.pad_y),
                        };
                    }
                }
                if spec.wrap {
                    let limit = known.width.or(match avail.width {
                        AvailableSpace::Definite(w) => Some(w),
                        AvailableSpace::MinContent => Some(0.0),
                        AvailableSpace::MaxContent => None,
                    });
                    let lines = wrap_lines(font, &spec.text, spec.px, limit, spec.bold);
                    let w = lines.iter().map(|l| text_width(font, l, spec.px, spec.bold)).fold(0.0, f32::max);
                    Size {
                        width: known.width.unwrap_or(w),
                        height: known.height.unwrap_or(lines.len().max(1) as f32 * lh),
                    }
                } else {
                    Size {
                        width: known.width.unwrap_or_else(|| text_width(font, &spec.text, spec.px, spec.bold)),
                        height: known.height.unwrap_or(lh),
                    }
                }
            },
        );
    }

    // ── Resolving ────────────────────────────────────────────────────────────────────────────────────────

    /// The laid-out node `id` (whose parent's origin is `ox`,`oy`) and its subtree, with what each draws; collects the
    /// tappable targets (ancestors before descendants), the scrollable areas, the host controls, the fields' rows and
    /// the images.
    ///
    /// `item` is the index of the enclosing `Repeater` item (the innermost), `clip` the box of the enclosing scroll
    /// viewport: a hit box is cut to it (as the pixels are), so a row scrolled out of sight catches no taps. A
    /// `ScrollArea` shifts its descendants up by its (clamped) scroll offset.
    fn node(&self, id: NodeId, ox: f32, oy: f32, item: Option<usize>, clip: Option<HostRect>, out: &mut Resolved) -> Option<Node> {
        let l = self.tree.layout(id).ok()?;
        let (x, y, w, h) = (ox + l.location.x, oy + l.location.y, l.size.width, l.size.height);
        // A repeater item root switches the current item index; its descendants keep it.
        let item = self.item_roots.get(&id).copied().or(item);
        let el = self.els.get(&id);
        let mut is_scroll = false;
        let (draw, own_ink) = match el {
            None => (Draw::None, Ink::EMPTY),
            Some(el) => {
                let name = attr(el, "x:Name");
                let events = event_handlers(el);
                let field = field_spec(el);
                if field.is_some() {
                    let (a, b) = out.field_rows.unwrap_or((f32::MAX, f32::MIN));
                    out.field_rows = Some((a.min(y), b.max(y + h)));
                }
                if name.is_some() || !events.is_empty() || field.is_some() {
                    // Clip the hit box to the enclosing scroll viewport (as the pixels are clipped).
                    let rect = HostRect { x, y, w, h };
                    if let Some(rect) = clip.map_or(Some(rect), |c| rect.intersect(c)) {
                        let text = field.as_ref().map(|_| self.resolve(&attr(el, "Text").unwrap_or_default()));
                        let geometry = field.as_ref().and_then(|_| multiline_geometry(el, x, y, w, h, self.dpr));
                        out.hits.push(Hit { name, events, rect, field, text, geometry, item });
                    }
                }
                let control = el.name().unwrap_or_default();
                is_scroll = control == "ScrollArea";
                self.resolve_draw(el, &control, id, x, y, w, h, out)
            }
        };
        // A scroll area records its (clipped) viewport, narrows the clip for its descendants, and offsets them by its
        // scroll offset so their boxes match what is on screen.
        let (child_oy, child_clip) = match self.scrolls.get(&id) {
            Some(&sid) => {
                let view = HostRect { x, y, w, h };
                let view = clip.map_or(Some(view), |c| view.intersect(c));
                if let Some(view) = view {
                    out.scrolls.push(ScrollTarget { id: sid, rect: view });
                }
                (y - self.scroll_offset(id, sid, h), view.or(clip))
            }
            None => (y, clip),
        };
        let children: Vec<Node> = self
            .tree
            .children(id)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|c| self.node(c, x, child_oy, item, child_clip, out))
            .collect();
        let content = children.iter().fold(Ink::EMPTY, |a, c| a.union(c.ink));
        let clip = if is_scroll { scroll_clip(x, y, w, h, content, out.frame) } else { None };
        // The subtree's ink: its own, and its content's, cut to the viewport's rows when it clips them.
        let content = match clip {
            Some(c) if !content.is_empty() => Ink {
                x0: content.x0,
                y0: content.y0.max(c.rows.0 as f32),
                x1: content.x1,
                y1: content.y1.min(c.rows.1 as f32),
            },
            _ => content,
        };
        Some(Node { x, y, w, h, draw, clip, children, ink: own_ink.union(content) })
    }

    /// The total laid-out height of a `ScrollArea`'s content (physical px): the bottom edge of its lowest child plus
    /// its own bottom padding. The children keep their natural size (they do not shrink to the viewport), so this is
    /// the full scroll height; their positions are relative to this node, so the extent is in its own space.
    fn content_height(&self, node: NodeId) -> f32 {
        let mut bottom = 0.0_f32;
        for c in self.tree.children(node).unwrap_or_default() {
            if let Ok(l) = self.tree.layout(c) {
                bottom = bottom.max(l.location.y + l.size.height);
            }
        }
        let pad_bottom = self.els.get(&node).map_or(0.0, |el| four(el, "Padding", self.dpr).3);
        bottom + pad_bottom
    }

    /// The clamped vertical scroll offset of the `ScrollArea` `node` (scroll id `sid`) given its viewport height
    /// `viewport`. Records the content and viewport with [`crate::scroll`] (so the stored offset is re-clamped) and
    /// returns it.
    fn scroll_offset(&self, node: NodeId, sid: u64, viewport: f32) -> f32 {
        crate::scroll::clamp_and_get(sid, viewport, self.content_height(node), self.anchor_end(node))
    }

    /// Whether the `ScrollArea` `node` anchors to the end (`Anchor="End"`): it opens on the newest content and stays
    /// pinned there while content grows, until the user scrolls up (see [`crate::scroll::clamp_and_get`]).
    fn anchor_end(&self, node: NodeId) -> bool {
        self.els.get(&node).and_then(|el| attr(el, "Anchor")).as_deref() == Some("End")
    }

    /// What element `el` (control `name`) draws in its box, and the ink of that drawing. Mirrors the shared control
    /// vocabulary's look; any change here is a change of the rendered pixels.
    #[allow(clippy::too_many_arguments)]
    fn resolve_draw(&self, el: &Element, name: &str, id: NodeId, x: f32, y: f32, w: f32, h: f32, out: &mut Resolved) -> (Draw, Ink) {
        let d = self.dpr;
        let font = self.font;
        let grey = Rgba::rgb(0x5f, 0x63, 0x68);
        let edge = Ink::of(x, y, w, h, 2.0 * d.max(1.0));
        match name {
            "Label" | "TextBlock" => {
                let bx = self.box_style(el, id, w, h, out);
                let p = four(el, "Padding", d);
                let (ix, iy, iw, ih) = (x + p.0, y + p.1, w - p.0 - p.2, h - p.1 - p.3);
                if let Some(pieces) = self.rich.get(&id) {
                    let limit = rich_wraps(el).then_some(iw);
                    let lines = rich::layout(font, pieces, d, limit);
                    let placed = rich::place(&lines, &attr(el, "TextAlign").unwrap_or_default(), ix, iy, iw, ih);
                    let block = RichBlock { frags: placed };
                    let ink = box_ink(bx.as_ref(), x, y, w, h, d).union(rich_ink(&block, x, w)).union(edge);
                    return (Draw::Rich(bx, block), ink);
                }
                let px = role_px(attr(el, "Role").as_deref()) * d;
                let color = color_override(self.resolved.get(&id), el, "ForeColor").unwrap_or(INK);
                let text = self.texts.get(&id).cloned().unwrap_or_else(|| label_text(el));
                let block = (!text.is_empty()).then(|| {
                    let bold = is_bold(el);
                    let lines = if wraps(el) {
                        wrap_lines(font, &text, px, Some(iw), bold)
                    } else {
                        vec![ellipsize(font, &text, px, iw, bold)]
                    };
                    let align = attr(el, "TextAlign").unwrap_or_default();
                    TextBlock::place(lines, font, px, color, &align, bold, ix, iy, iw, ih)
                });
                let ink = box_ink(bx.as_ref(), x, y, w, h, d).union(text_ink(block.as_ref(), x, w)).union(edge);
                (Draw::Label(bx, block), ink)
            }
            "Icon" => {
                let size = attr_f32(el, "Size").unwrap_or(20.0) * d;
                let color = attr_color(el, "ForeColor").unwrap_or(grey);
                let name = attr(el, "Name").unwrap_or_default();
                (Draw::Icon { name, size, color }, Ink::of(x, y, w, h, size))
            }
            "IconButton" => {
                let bg = attr_color(el, "BackColor");
                let size = attr_f32(el, "IconSize").unwrap_or(20.0) * d;
                let color = attr_color(el, "IconColor").unwrap_or(grey);
                let icon = attr(el, "Icon").unwrap_or_default();
                (Draw::IconButton { bg, icon, size, color }, Ink::of(x, y, w, h, size))
            }
            "Avatar" => {
                let (cx, cy, r) = (x + w / 2.0, y + h / 2.0, w.min(h) / 2.0);
                let display = attr(el, "DisplayName").unwrap_or_default();
                let bg = match attr(el, "Tint").as_deref() {
                    Some("Accent") => Rgba::rgb(0x1a, 0x73, 0xe8),
                    _ if !display.is_empty() => avatar_color(&display),
                    _ => Rgba::rgb(0x9a, 0xa0, 0xa6),
                };
                let text = attr(el, "Initials").filter(|s| !s.is_empty()).unwrap_or_else(|| initials(&display));
                let px = r * 0.8;
                let tw = text_width(font, &text, px, true);
                let block = TextBlock { px, color: Rgba::WHITE, bold: true, lines: vec![(text, cx - tw / 2.0, cy + px * 0.36)] };
                let ink = edge.union(text_ink(Some(&block), x, w));
                (Draw::Avatar { bg, text: block }, ink)
            }
            "Separator" => {
                let color = attr_color(el, "BackColor")
                    .or_else(|| attr_color(el, "ForeColor"))
                    .unwrap_or(Rgba::rgb(0xe0, 0xe0, 0xe0));
                (Draw::Separator(color), edge)
            }
            "SearchField" | "TextField" | "TextArea" => {
                let field = Field {
                    geo: multiline_geometry(el, x, y, w, h, d),
                    name: attr(el, "x:Name"),
                    spec: field_spec(el),
                    text: attr(el, "Text").map(|t| self.resolve(&t)),
                    placeholder: attr(el, "Placeholder").unwrap_or_default(),
                    left_icon: attr(el, "LeftIcon").filter(|i| !i.is_empty()),
                };
                // The typed text is ellipsized to the field, the caret and icons stay inside it.
                let ink = Ink::of(x, y, w, h, 13.5 * d);
                if name == "SearchField" {
                    (Draw::SearchField(field), ink)
                } else {
                    let label = attr(el, "Label").filter(|l| !l.is_empty()).map(|lbl| {
                        TextBlock::place(vec![lbl], font, 12.0 * d, grey, "TopLeft", false, x, y, w, 20.0 * d)
                    });
                    let ink = ink.union(text_ink(label.as_ref(), x, w));
                    (Draw::TextField(field, label), ink)
                }
            }
            "Switch" => (Draw::Switch(attr(el, "On").as_deref() == Some("true")), edge),
            "ProgressBar" => {
                let max = attr_f32(el, "Maximum").unwrap_or(100.0).max(1.0);
                let frac = (attr_f32(el, "Value").unwrap_or(0.0) / max).clamp(0.0, 1.0);
                (Draw::ProgressBar(frac), edge)
            }
            "Badge" => {
                let block = attr(el, "Text").map(|text| {
                    TextBlock::place(vec![text], font, 11.0 * d, Rgba::rgb(0x1a, 0x73, 0xe8), "MiddleCenter", true, x, y, w, h)
                });
                let ink = edge.union(text_ink(block.as_ref(), x, w));
                (Draw::Badge(block), ink)
            }
            "Button" => {
                let (bg, fg) = variant_colors(attr(el, "Variant").as_deref());
                let radius = attr_f32(el, "CornerRadius").map(|v| v * d).unwrap_or(8.0 * d);
                let block = attr(el, "Text").map(|text| {
                    let px = button_font_px(attr(el, "Size").as_deref()) * d;
                    TextBlock::place(vec![text], font, px, fg, "MiddleCenter", true, x, y, w, h)
                });
                let ink = edge.union(text_ink(block.as_ref(), x, w));
                (Draw::Button { bg, radius, text: block }, ink)
            }
            _ if crate::host::get(name).is_some() => {
                // An app's control may paint the whole surface (a full-bleed map): never culled.
                if !out.hosts.iter().any(|n| n == name) {
                    out.hosts.push(name.to_string());
                }
                let all = Ink { x0: f32::MIN, y0: f32::MIN, x1: f32::MAX, y1: f32::MAX };
                (Draw::Host { name: name.to_string(), el: el.clone(), hidden: Vec::new() }, all)
            }
            _ => {
                let bx = self.box_style(el, id, w, h, out);
                let ink = box_ink(bx.as_ref(), x, y, w, h, d);
                (Draw::Box(bx), ink)
            }
        }
    }

    /// A box's look (see [`BoxStyle`]); `None` for an empty box.
    /// `BackColor` and the `Image` source key may be bound (`{Bind …}`): their per-node values resolved at build time
    /// win over the element's literal attribute.
    fn box_style(&self, el: &Element, id: NodeId, w: f32, h: f32, out: &mut Resolved) -> Option<BoxStyle> {
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let d = self.dpr;
        let resolved = self.resolved.get(&id);
        let image = attr_override(resolved, el, "Image");
        if let Some(key) = &image {
            if !out.images.contains(key) {
                out.images.push(key.clone());
            }
        }
        Some(BoxStyle {
            radius: (attr_f32(el, "CornerRadius").unwrap_or(0.0) * d).min(w / 2.0).min(h / 2.0),
            bg: color_override(resolved, el, "BackColor").or_else(|| surface_color(attr(el, "Surface").as_deref())),
            shadow: elevation_level(attr(el, "Elevation").as_deref()),
            image,
            border: attr_color(el, "BorderBrush").map(|c| (c, attr_f32(el, "BorderThickness").unwrap_or(1.0) * d)),
        })
    }
}

/// Tell each host control which frame rows the opaque boxes painted after it cover entirely, so it does not draw
/// what will not show (a map under its sheets). Walks the tree in reverse paint order, gathering the rows of every
/// full-width opaque box met (outside scroll viewports, which may cut them).
fn occlusion(n: &mut Node, clipped: bool, frame_w: f32, later: &mut Vec<(i32, i32)>) {
    let inner = clipped || n.clip.is_some();
    for c in n.children.iter_mut().rev() {
        occlusion(c, inner, frame_w, later);
    }
    match &mut n.draw {
        Draw::Host { hidden, .. } => hidden.clone_from(later),
        Draw::Box(Some(bx)) | Draw::Label(Some(bx), _) | Draw::Rich(Some(bx), _) if !clipped => {
            if let Some(rows) = opaque_rows(bx, n.x, n.y, n.w, n.h, frame_w) {
                later.push(rows);
            }
        }
        _ => {}
    }
}

/// The rows a box's opaque background covers entirely across the whole frame width: those of its straight sides
/// (between its corners), when it spans the frame from edge to edge. Every pixel of them is wholly inside the box, so
/// its fill sets it to the background colour whatever was drawn there before.
fn opaque_rows(bx: &BoxStyle, x: f32, y: f32, w: f32, h: f32, frame_w: f32) -> Option<(i32, i32)> {
    let bg = bx.bg?;
    if bg.3 != 0xff || x.ceil() > 0.0 || (x + w).floor() < frame_w {
        return None;
    }
    let (a, b) = ((y + bx.radius).ceil() as i32, (y + h - bx.radius).floor() as i32);
    (a < b).then_some((a, b))
}

/// The ink of a box: its rectangle (plus anti-aliasing and border), widened by its shadow.
fn box_ink(bx: Option<&BoxStyle>, x: f32, y: f32, w: f32, h: f32, d: f32) -> Ink {
    let Some(bx) = bx else { return Ink::EMPTY };
    // A box with nothing to draw (a plain layout container) has no ink of its own.
    if bx.bg.is_none_or(|c| !c.is_visible()) && bx.shadow.is_none() && bx.image.is_none() && bx.border.is_none() {
        return Ink::EMPTY;
    }
    let border = bx.border.map_or(0.0, |b| b.1);
    let mut ink = Ink::of(x, y, w, h, 2.0 + border);
    if let Some(level) = bx.shadow {
        // As `Canvas::draw_shadow` places its raster: `pad` around the box, `off` down, rounded to whole pixels.
        let sigma = (level * 0.6 * d).max(1.0);
        let pad = (sigma * 2.6).ceil() + 2.0;
        let off = level * 0.3 * d;
        ink = ink.union(Ink { x0: x - pad, y0: y - pad + off, x1: x + w + pad, y1: y + h + pad + off });
    }
    ink
}

/// The ink of text lines (glyphs reach about an em above the baseline, half below; sideways, the box).
fn text_ink(t: Option<&TextBlock>, x: f32, w: f32) -> Ink {
    let Some(t) = t else { return Ink::EMPTY };
    let Some((y0, y1)) = t.ink() else { return Ink::EMPTY };
    let x0 = t.lines.iter().map(|l| l.1).fold(x, f32::min) - t.px;
    let x1 = t.lines.iter().map(|l| l.1 + l.0.chars().count() as f32 * t.px).fold(x + w, f32::max) + t.px;
    Ink { x0, y0, x1, y1 }
}

/// The clip of a scroll viewport at `x,y,w,h` whose content has ink `content`, on a `frame`-sized surface: the pixel
/// rows / columns a non-anti-aliased mask of the viewport covers (centre inside, as tiny-skia fills it), and whether the
/// content actually needs cutting.
fn scroll_clip(x: f32, y: f32, w: f32, h: f32, content: Ink, frame: (f32, f32)) -> Option<Clip> {
    let r = sk::Rect::from_xywh(x, y, w.max(1.0), h.max(1.0))?;
    let round = |v: f32| (v + 0.5).floor() as i32;
    let rows = (round(r.top()), round(r.bottom()));
    let cols = (round(r.left()), round(r.right()));
    if content.is_empty() {
        return Some(Clip { rows, cols, vertical: false, sideways: false });
    }
    let vertical = content.y0 < rows.0 as f32 || content.y1 > rows.1 as f32;
    // Past the frame's own sides nothing shows anyway: only a cut inside the frame needs a mask.
    let left = cols.0 > 0 && content.x0 < cols.0 as f32;
    let right = (cols.1 as f32) < frame.0 && content.x1 > cols.1 as f32;
    Some(Clip { rows, cols, vertical, sideways: left || right })
}

// ── Vocabulary → pixels ─────────────────────────────────────────────────────────────────────────────────────────

/// The ink colour for text with no `ForeColor`.
const INK: Rgba = Rgba::rgb(0x1a, 0x1a, 0x1a);

/// Whether a control's `FontWeight` reads as bold (SemiBold and up; Medium stays regular to avoid over-bolding).
fn is_bold(el: &Element) -> bool {
    matches!(attr(el, "FontWeight").as_deref(), Some("SemiBold" | "Bold" | "ExtraBold" | "Black"))
}

/// Logical font size (px) of a `Label` role - the Kubuno typography scale (theme values, like the web).
fn role_px(role: Option<&str>) -> f32 {
    match role.unwrap_or("Body") {
        "Micro" => 10.5,
        "Meta" | "Caption" => 12.0,
        "Badge" => 11.0,
        "Body" => 13.5,
        "Heading" => 15.5,
        "Subtitle" => 16.0,
        "Title" => 21.5,
        "Display" => 24.0,
        _ => 13.5,
    }
}

fn button_font_px(size: Option<&str>) -> f32 {
    match size.unwrap_or("Md") {
        "Sm" => 12.5,
        "Lg" => 15.0,
        _ => 13.5,
    }
}

fn button_height(size: Option<&str>) -> f32 {
    match size.unwrap_or("Md") {
        "Sm" => 28.0,
        "Lg" => 44.0,
        _ => 36.0,
    }
}

/// A button's (background, foreground) for its `Variant`, as the default Kubuno theme renders them.
fn variant_colors(variant: Option<&str>) -> (Rgba, Rgba) {
    match variant.unwrap_or("Primary") {
        "Secondary" => (Rgba::rgb(0xee, 0xee, 0xf2), Rgba::rgb(0x1e, 0x1e, 0x1e)),
        "Danger" => (Rgba::rgb(0xd9, 0x30, 0x25), Rgba::WHITE),
        "Ghost" | "Text" => (Rgba(0, 0, 0, 0), Rgba::rgb(0x1a, 0x73, 0xe8)),
        // Primary (default): the theme accent, white label.
        _ => (Rgba::rgb(0x1a, 0x73, 0xe8), Rgba::WHITE),
    }
}

/// The elevation level of an `Elevation` value (drives the shadow's blur, offset and opacity).
fn elevation_level(elevation: Option<&str>) -> Option<f32> {
    match elevation? {
        "Sm" => Some(3.0),
        "Md" => Some(7.0),
        "Lg" => Some(13.0),
        _ => None,
    }
}

/// A theme surface colour (`Surface` property), as a fallback when no `BackColor` is given.
fn surface_color(surface: Option<&str>) -> Option<Rgba> {
    Some(match surface? {
        "Card" | "Raised" => Rgba::WHITE,
        "Layer" => Rgba::rgb(0xf5, 0xf5, 0xf7),
        "Well" => Rgba::rgb(0xee, 0xee, 0xf2),
        _ => return None,
    })
}

/// Resolve a Kubuno colour value: a theme token (default-theme values) or a literal `#RRGGBB`/`#AARRGGBB`.
fn attr_color(el: &Element, name: &str) -> Option<Rgba> {
    parse_color(&attr(el, name)?)
}

/// The colour of a possibly-bound colour attribute: the value resolved from the repeater item scope at build time
/// ([`Builder::record_bound_attrs`]) when the attribute was a `{Bind …}`, else the element's literal value. So
/// `BackColor="{Bind row_bg}"` / `ForeColor="{Bind sender_color}"` paint a per-row colour from the data.
fn color_override(resolved: Option<&HashMap<String, String>>, el: &Element, name: &str) -> Option<Rgba> {
    attr_override(resolved, el, name).and_then(|v| parse_color(&v))
}

/// The value of attribute `name`, preferring a resolved (bound) override recorded for this node over the element's
/// literal attribute.
fn attr_override(resolved: Option<&HashMap<String, String>>, el: &Element, name: &str) -> Option<String> {
    resolved.and_then(|m| m.get(name).cloned()).or_else(|| attr(el, name))
}

/// Resolve a Kubuno colour string: a theme token (default-theme values) or a literal `#RRGGBB`/`#AARRGGBB`.
pub(crate) fn parse_color(v: &str) -> Option<Rgba> {
    let v = v.trim();
    if v.starts_with('#') {
        return parse_hex_color(v);
    }
    // The token may carry an opacity suffix (`Token/NN`); ignore it for now.
    Some(match v.split('/').next().unwrap_or(v) {
        "Background" => Rgba::rgb(0x12, 0x12, 0x16),
        "Surface" | "Surface0" => Rgba::WHITE,
        "Surface1" => Rgba::rgb(0xf5, 0xf5, 0xf7),
        "Surface2" => Rgba::rgb(0xee, 0xee, 0xf2),
        "Surface3" => Rgba::rgb(0xe4, 0xe4, 0xea),
        "Primary" => Rgba::rgb(0x0e, 0x70, 0xc0),
        "PrimaryLight" => Rgba::rgb(0xd6, 0xe6, 0xf7),
        "OnPrimary" => Rgba::WHITE,
        "Success" => Rgba::rgb(0x1e, 0x8e, 0x3e),
        "Danger" => Rgba::rgb(0xd9, 0x30, 0x25),
        "Warning" => Rgba::rgb(0xe3, 0x74, 0x00),
        "TextPrimary" => Rgba::rgb(0x1a, 0x1a, 0x1a),
        "TextSecondary" => Rgba::rgb(0x5f, 0x5f, 0x5f),
        "TextTertiary" => Rgba::rgb(0x90, 0x90, 0x90),
        "Border" => Rgba::rgb(0xcc, 0xce, 0xd3),
        _ => return None,
    })
}

fn parse_hex_color(s: &str) -> Option<Rgba> {
    let s = s.trim().strip_prefix('#')?;
    let byte = |i: usize| u8::from_str_radix(s.get(i..i + 2)?, 16).ok();
    match s.len() {
        6 => Some(Rgba::rgb(byte(0)?, byte(2)?, byte(4)?)),
        8 => Some(Rgba(byte(2)?, byte(4)?, byte(6)?, byte(0)?)),
        _ => None,
    }
}

/// Up to two uppercase initials from a display name (split on space, `@`, `.`); `?` when empty.
fn initials(name: &str) -> String {
    let s: String = name
        .split(|c: char| c.is_whitespace() || c == '@' || c == '.')
        .filter(|p| !p.is_empty())
        .take(2)
        .filter_map(|p| p.chars().next())
        .flat_map(|c| c.to_uppercase())
        .collect();
    if s.is_empty() {
        "?".to_string()
    } else {
        s
    }
}

/// A stable avatar background colour hashed from a name, matching the Kubuno avatar palette (the same eight
/// tints the web/desktop avatars use), so a list of people reads as distinct dots rather than a wall of grey.
fn avatar_color(name: &str) -> Rgba {
    const PALETTE: &[Rgba] = &[
        Rgba::rgb(0x1a, 0x73, 0xe8),
        Rgba::rgb(0xd9, 0x30, 0x25),
        Rgba::rgb(0x1e, 0x8e, 0x3e),
        Rgba::rgb(0x93, 0x34, 0xe6),
        Rgba::rgb(0xe8, 0x71, 0x0a),
        Rgba::rgb(0x12, 0xb5, 0xcb),
        Rgba::rgb(0xd0, 0x18, 0x84),
        Rgba::rgb(0xf9, 0xab, 0x00),
    ];
    let hash = name.bytes().fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
    PALETTE[(hash as usize) % PALETTE.len()]
}

// ── Attribute helpers ───────────────────────────────────────────────────────────────────────────────────────────

pub(crate) fn attr(el: &Element, name: &str) -> Option<String> {
    el.attribute(name).and_then(|a| a.value())
}

fn attr_f32(el: &Element, name: &str) -> Option<f32> {
    attr(el, name).and_then(|v| v.trim().parse::<f32>().ok())
}

/// A boolean attribute (`true` / `false`, any case); `None` when absent or not a boolean.
fn attr_bool(el: &Element, name: &str) -> Option<bool> {
    match attr(el, name)?.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Whether a plain text block wraps: `Overflow="Wrap"` or `TextWrapping="Wrap"` (otherwise it is cut with an ellipsis).
fn wraps(el: &Element) -> bool {
    attr(el, "Overflow").as_deref() == Some("Wrap") || attr(el, "TextWrapping").is_some_and(|w| w.eq_ignore_ascii_case("Wrap"))
}

/// Whether a rich text block wraps: it does, like a paragraph, unless `TextWrapping="NoWrap"` or `Overflow` says otherwise.
fn rich_wraps(el: &Element) -> bool {
    !(attr(el, "TextWrapping").is_some_and(|w| w.eq_ignore_ascii_case("NoWrap"))
        || attr(el, "Overflow").is_some_and(|o| matches!(o.as_str(), "Ellipsis" | "Clip" | "NoWrap")))
}

fn label_text(el: &Element) -> String {
    attr(el, "Text").unwrap_or_else(|| el.text().trim().to_string())
}

/// The edge a `Panel` child docks to, if any (`Fill` / none = fills the remaining area).
fn dock_edge(el: &Element) -> Option<&'static str> {
    match attr(el, "Dock").as_deref() {
        Some("Top") => Some("Top"),
        Some("Bottom") => Some("Bottom"),
        Some("Left") => Some("Left"),
        Some("Right") => Some("Right"),
        _ => None,
    }
}

/// A four-sided attribute (`Padding` / `Margin`) as physical px (left, top, right, bottom): one value (all
/// sides), two (vertical, horizontal) or four.
fn four(el: &Element, name: &str, dpr: f32) -> (f32, f32, f32, f32) {
    let Some(v) = attr(el, name) else { return (0.0, 0.0, 0.0, 0.0) };
    let parts: Vec<f32> = v.split(',').filter_map(|p| p.trim().parse::<f32>().ok()).map(|p| p * dpr).collect();
    match parts.as_slice() {
        [all] => (*all, *all, *all, *all),
        [l, t, r, b] => (*l, *t, *r, *b),
        [v0, h0] => (*h0, *v0, *h0, *v0),
        _ => (0.0, 0.0, 0.0, 0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_tokens() {
        assert_eq!(parse_hex_color("#6e59f0"), Some(Rgba::rgb(0x6e, 0x59, 0xf0)));
        assert_eq!(parse_hex_color("#806e59f0"), Some(Rgba(0x6e, 0x59, 0xf0, 0x80)));
        assert!(role_px(Some("Display")) > role_px(Some("Body")));
    }

    #[test]
    fn hits_carry_names_and_events_and_hit_test_finds_the_topmost() {
        let src = r#"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x" Layout="Absolute">
            <Stack x:Name="go" OnClick="do_go" X="20" Y="100" Width="120" Height="48"/>
            <Stack x:Name="stop" OnClick="do_stop" OnLongPress="hold" X="20" Y="200" Width="120" Height="48"/>
          </Panel>"#;
        let hits = view_hits(src, 390, 400, None, Some((0.0, 0.0)));
        // Both tappable elements are collected, with their handlers (and the unnamed root Panel is not).
        let go = hits.iter().find(|h| h.name.as_deref() == Some("go")).expect("go hit");
        assert_eq!(go.events, vec![("Click".to_string(), "do_go".to_string())]);
        let stop = hits.iter().find(|h| h.name.as_deref() == Some("stop")).expect("stop hit");
        assert!(stop.events.contains(&("Click".to_string(), "do_stop".to_string())));
        assert!(stop.events.contains(&("LongPress".to_string(), "hold".to_string())));
        // A tap inside a box resolves to it; a tap on empty space (only the nameless Panel) resolves to nothing.
        assert_eq!(hit_test(&hits, 80.0, 120.0).and_then(|h| h.name.as_deref()), Some("go"));
        assert_eq!(hit_test(&hits, 80.0, 220.0).and_then(|h| h.name.as_deref()), Some("stop"));
        assert!(hit_test(&hits, 300.0, 380.0).is_none());
    }

    #[test]
    fn input_controls_declare_their_field_kind_from_the_shared_attributes() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let src = r#"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x" Layout="Absolute">
            <TextField x:Name="login" X="0" Y="0" Width="200" Height="40" TabIndex="1" Text="zoe"/>
            <TextField x:Name="password" InputType="Password" MaxLength="64" X="0" Y="50" Width="200" Height="40"/>
            <TextField x:Name="pin" PasswordChar="*" X="0" Y="100" Width="200" Height="40"/>
            <TextField x:Name="locked" ReadOnly="true" X="0" Y="150" Width="200" Height="40"/>
            <SearchField x:Name="query" OnSearch="run" X="0" Y="200" Width="200" Height="40"/>
          </Panel>"#;
        let hits = view_hits(src, 390, 400, None, Some((0.0, 0.0)));
        let spec = |n: &str| hits.iter().find(|h| h.name.as_deref() == Some(n)).and_then(|h| h.field.clone());
        let login = spec("login").expect("login is editable");
        assert!(!login.masked);
        assert_eq!(login.tab_index, Some(1));
        let password = spec("password").expect("password is editable");
        assert!(password.masked && password.mask == '•' && password.max_len == Some(64));
        assert_eq!(spec("pin").map(|s| (s.masked, s.mask)), Some((true, '*')));
        assert!(spec("locked").is_none(), "ReadOnly is not editable");
        assert_eq!(spec("query").map(|s| s.control), Some("SearchField".to_string()));
        let login_hit = hits.iter().find(|h| h.name.as_deref() == Some("login")).expect("hit");
        assert_eq!(login_hit.text.as_deref(), Some("zoe"), "the static Text seeds the value");
        // A password field paints its mask, never the text.
        crate::text_input::set_value("password", "secret");
        assert!(render_view(src, 390, 400, None, Some((0.0, 0.0))).is_some());
    }

    #[test]
    fn repeater_expands_per_item_and_bindings_resolve() {
        use crate::{set_data, Scope};
        assert_eq!(binding_path("{Bind name}"), Some("name"));
        assert_eq!(binding_path("{Binding Path=title}"), Some("title"));
        assert_eq!(binding_path("{Binding detail}"), Some("detail"));
        assert_eq!(binding_path("plain text"), None);
        set_data(
            Scope::new().set("title", "Résultats").list(
                "rows",
                vec![Scope::new().set("name", "A"), Scope::new().set("name", "B"), Scope::new().set("name", "C")],
            ),
        );
        let src = r#"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x">
            <Repeater Items="rows">
                <Stack x:Name="row" OnClick="pick" Width="200" Height="40"><Label Text="{Bind name}"/></Stack>
            </Repeater>
          </Panel>"#;
        // The template is built once per item, with each item scope active for its `{Bind name}`.
        let hits = view_hits(src, 390, 800, None, Some((0.0, 0.0)));
        let rows: Vec<&Hit> = hits.iter().filter(|h| h.name.as_deref() == Some("row")).collect();
        assert_eq!(rows.len(), 3);
        // Each expanded row carries its item index, in order, so a tap knows which record it hit.
        assert_eq!(rows.iter().map(|h| h.item).collect::<Vec<_>>(), vec![Some(0), Some(1), Some(2)]);
        assert!(render_view(src, 390, 800, None, Some((0.0, 0.0))).is_some());
    }

    #[test]
    fn scroll_area_offsets_its_content_and_its_hit_mapping() {
        use crate::{set_data, Scope};
        // 30 rows of 40 px inside a 300 px viewport: 1200 px of content, so it can scroll.
        let rows: Vec<Scope> = (0..30).map(|i| Scope::new().set("n", format!("row {i}"))).collect();
        set_data(Scope::new().list("rows", rows));
        let src = r#"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x" Layout="Absolute">
            <ScrollArea X="0" Y="0" Width="390" Height="300">
              <Repeater Items="rows">
                <Stack x:Name="row" OnClick="pick" Height="40"><Label Text="{Bind n}"/></Stack>
              </Repeater>
            </ScrollArea>
          </Panel>"#;
        // 390 px wide = 1 physical px per design px; no safe area.
        let (_, scrolls) = view_targets(src, 390, 300, None, Some((0.0, 0.0)));
        assert_eq!(scrolls.len(), 1, "one scroll area");
        let id = scrolls[0].id;
        assert!(crate::scroll::is_scrollable(id), "1200 px of content in a 300 px box scrolls");
        // The row shown at a given y, resolved against the current offset (re-lays the view out each time).
        let item_at = |y: f32| {
            hit_test(&view_targets(src, 390, 300, None, Some((0.0, 0.0))).0, 10.0, y).and_then(|h| h.item)
        };
        assert_eq!(item_at(20.0), Some(0), "at the top, row 0 is under y=20");
        assert_eq!(item_at(290.0), Some(7), "row 7 (280..320) is the last partly visible one");
        // Drag the finger up 200 px: the content scrolls up by 200, so row 5 (200..240) is now under y=20.
        assert!(crate::scroll::scroll_by(id, -200.0));
        assert_eq!(item_at(20.0), Some(5), "after scrolling, the tap maps to the scrolled-in row");
        // Dragging far past the bottom clamps; the last row (29) becomes reachable and nothing is lost below it.
        crate::scroll::scroll_by(id, -100_000.0);
        assert_eq!(item_at(290.0), Some(29), "clamped at the bottom, the last row sits at the viewport bottom");
        assert!(render_view(src, 390, 300, None, Some((0.0, 0.0))).is_some());
    }

    #[test]
    fn visibility_binding_and_literal_hide_an_element_entirely() {
        use crate::{set_data, Scope};
        assert!(is_truthy("yes") && is_truthy("1") && is_truthy("true"));
        assert!(!is_truthy("") && !is_truthy("false") && !is_truthy("0") && !is_truthy(" Off "));
        // Three rows, each with a `starred` flag: true, false, and absent (so it resolves to empty = hidden).
        set_data(Scope::new().list(
            "rows",
            vec![Scope::new().set("starred", "true"), Scope::new().set("starred", "false"), Scope::new()],
        ));
        let src = r#"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x">
            <Repeater Items="rows">
              <Stack x:Name="row" Height="40">
                <Icon x:Name="star" Name="Star" Size="20" Visible="{Bind starred}"/>
              </Stack>
            </Repeater>
          </Panel>"#;
        let hits = view_hits(src, 390, 800, None, Some((0.0, 0.0)));
        assert_eq!(hits.iter().filter(|h| h.name.as_deref() == Some("row")).count(), 3, "every row is laid out");
        let stars: Vec<&Hit> = hits.iter().filter(|h| h.name.as_deref() == Some("star")).collect();
        assert_eq!(stars.len(), 1, "only the row whose flag is truthy keeps its star");
        assert_eq!(stars[0].item, Some(0), "it is the first row's star");
        // A literal `Visible="false"` also drops the element; `Visible="true"` keeps it.
        let lit = r#"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x" Layout="Absolute">
            <Stack x:Name="a" Visible="false" X="0" Y="0" Width="10" Height="10"/>
            <Stack x:Name="b" Visible="true" X="0" Y="20" Width="10" Height="10"/>
          </Panel>"#;
        let hits = view_hits(lit, 390, 400, None, Some((0.0, 0.0)));
        assert!(hits.iter().all(|h| h.name.as_deref() != Some("a")), "Visible=false is absent");
        assert!(hits.iter().any(|h| h.name.as_deref() == Some("b")), "Visible=true is present");
    }

    /// Test helper: the hit rectangle of the element named `name`.
    fn rect_of(hits: &[Hit], name: &str) -> HostRect {
        hits.iter().find(|h| h.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no hit named {name}")).rect
    }

    #[test]
    fn hidden_stack_children_take_no_size_and_no_gap() {
        use crate::{set_data, Scope};
        set_data(Scope::new().set("off", "false").set("on", "true"));
        // Row: hidden, hidden, visible icon, hidden, then a box; Gap 16, so only one gap separates icon and box.
        let src = r#"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x">
            <Stack Direction="LeftToRight" Gap="16" Padding="0">
              <Icon x:Name="h1" Size="40" OnClick="x" Visible="{Bind off}"/>
              <Icon x:Name="h2" Size="40" OnClick="x" Visible="false"/>
              <Icon x:Name="shown" Size="40" OnClick="a" Visible="{Bind on}"/>
              <Icon x:Name="h3" Size="40" OnClick="x" Visible="{Bind missing}"/>
              <Stack x:Name="text" Width="100" Height="20" OnClick="b"/>
            </Stack>
          </Panel>"#;
        let hits = view_hits(src, 390, 800, None, Some((0.0, 0.0)));
        let icon = rect_of(&hits, "shown");
        let text = rect_of(&hits, "text");
        assert!(icon.x.abs() < 0.5, "hidden leading children leave no offset, got x={}", icon.x);
        assert!((text.x - (icon.x + icon.w) - 16.0).abs() < 0.5, "exactly one gap: {}", text.x - (icon.x + icon.w));
        for n in ["h1", "h2", "h3"] {
            assert!(hits.iter().all(|h| h.name.as_deref() != Some(n)), "{n} is not hit-testable");
        }
        // Same for a column with a hidden sibling in the middle.
        let col = r#"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x">
            <Stack Gap="10">
              <Stack x:Name="a" Height="20" OnClick="a"/>
              <Stack x:Name="gone" Height="50" Visible="false" OnClick="g"/>
              <Stack x:Name="b" Height="20" OnClick="b"/>
            </Stack>
          </Panel>"#;
        let hits = view_hits(col, 390, 800, None, Some((0.0, 0.0)));
        let (a, b) = (rect_of(&hits, "a"), rect_of(&hits, "b"));
        assert!((b.y - (a.y + a.h) - 10.0).abs() < 0.5, "one gap between a and b");
    }

    #[test]
    fn hidden_dock_children_are_skipped_instead_of_failing_the_layout() {
        use crate::{set_data, Scope};
        set_data(Scope::new().set("off", "false"));
        let src = r#"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x">
            <Stack x:Name="top" Dock="Top" Visible="{Bind off}" Height="50" OnClick="t"/>
            <Stack x:Name="bottom" Dock="Bottom" Height="60" OnClick="b"/>
            <Stack x:Name="left" Dock="Left" Visible="false" Width="30" OnClick="l"/>
            <Stack x:Name="body" OnClick="c"/>
          </Panel>"#;
        let hits = view_hits(src, 390, 800, None, Some((0.0, 0.0)));
        assert!(hits.iter().all(|h| !matches!(h.name.as_deref(), Some("top" | "left"))), "hidden dock children absent");
        let (bottom, body) = (rect_of(&hits, "bottom"), rect_of(&hits, "body"));
        assert!((bottom.h - 60.0).abs() < 0.5 && (bottom.y - 740.0).abs() < 0.5, "bottom bar docks: {bottom:?}");
        assert!(body.y.abs() < 0.5 && (body.h - 740.0).abs() < 0.5, "body fills the rest: {body:?}");
        assert!(render_view(src, 390, 800, None, Some((0.0, 0.0))).is_some());
        // Every dock child hidden: the fill content is still there.
        let all = r#"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x">
            <Stack Dock="Top" Visible="false" Height="50"/>
            <Stack x:Name="body" OnClick="c"/>
          </Panel>"#;
        let hits = view_hits(all, 390, 800, None, Some((0.0, 0.0)));
        assert!((rect_of(&hits, "body").h - 800.0).abs() < 0.5);
    }

    #[test]
    fn bound_colour_paints_the_resolved_per_row_colour() {
        use crate::{set_data, Scope};
        set_data(Scope::new().set("bg", "#ff0000"));
        let src = r#"<Panel xmlns="https://kubuno.com/views" Layout="Absolute">
            <Stack X="0" Y="0" Width="390" Height="100" BackColor="{Bind bg}"/>
          </Panel>"#;
        let pm = render_view(src, 390, 400, None, Some((0.0, 0.0))).expect("render");
        let p = pm.pixel(10, 10).expect("pixel");
        assert_eq!((p.red(), p.green(), p.blue()), (0xff, 0x00, 0x00), "BackColor bound to #ff0000 is painted");
    }

    #[test]
    fn a_bound_image_resolves_per_repeater_row() {
        use crate::{register_dynamic_image, set_data, Scope};
        const JPEG: &[u8] = include_bytes!("../tests/fixtures/sample.jpg");
        register_dynamic_image("row_a", JPEG);
        // row_b has no registered image: its box keeps its blue background.
        set_data(Scope::new().list(
            "rows",
            vec![Scope::new().set("thumb", "row_a"), Scope::new().set("thumb", "row_b")],
        ));
        let src = r##"<Stack xmlns="https://kubuno.com/views" Direction="TopToBottom">
            <Repeater Items="rows">
              <Stack Image="{Bind thumb}" BackColor="#0000ff" Width="390" Height="100"/>
            </Repeater>
          </Stack>"##;
        // 390 px wide => 1 physical px per design px; two 100 px rows stacked from the top.
        let pm = render_view(src, 390, 220, None, Some((0.0, 0.0))).expect("render");
        let blue = |x: u32, y: u32| {
            let p = pm.pixel(x, y).expect("pixel");
            (p.red(), p.green(), p.blue()) == (0x00, 0x00, 0xff)
        };
        assert!(!blue(195, 50), "row 0 shows its bound image over the background");
        assert!(blue(195, 150), "row 1 has no image for its key: the box keeps its background colour");
    }

    #[test]
    fn an_end_anchored_scroll_area_opens_on_the_newest_row() {
        use crate::{set_data, Scope};
        let rows: Vec<Scope> = (0..30).map(|i| Scope::new().set("n", format!("row {i}"))).collect();
        set_data(Scope::new().list("rows", rows));
        // A unique source (the `Anchor="End"` attribute) so this area's scroll id is fresh for this test.
        let src = r#"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x" Layout="Absolute">
            <ScrollArea x:Name="feed" Anchor="End" X="0" Y="0" Width="390" Height="300">
              <Repeater Items="rows">
                <Stack x:Name="row" OnClick="pick" Height="40"><Label Text="{Bind n}"/></Stack>
              </Repeater>
            </ScrollArea>
          </Panel>"#;
        // 30 rows of 40 px = 1200 px of content in a 300 px viewport (max offset 900). End-anchored, the first
        // layout opens at the bottom, so the newest row (29) sits at the viewport bottom and row 0 is scrolled off.
        let hits = view_targets(src, 390, 300, None, Some((0.0, 0.0))).0;
        let item_at = |y: f32| hit_test(&hits, 10.0, y).and_then(|h| h.item);
        assert_eq!(item_at(290.0), Some(29), "opens anchored at the end: the newest row is at the bottom");
        assert_ne!(item_at(10.0), Some(0), "the oldest row is scrolled off the top on open");
    }


    #[test]
    fn renders_the_sample_and_an_empty_view_without_panicking() {
        assert!(render_view(crate::SAMPLE_KBVIEW, 1080, 2340, None, None).is_some());
        assert!(render_view("", 100, 100, None, None).is_some());
    }

    #[test]
    fn an_image_registered_by_the_app_fills_its_box() {
        // A box naming `Image="swatch"` shows the white page until the app registers a JPEG under that key.
        const SAMPLE_JPEG: &[u8] = include_bytes!("../tests/fixtures/sample.jpg");
        let src = r#"<Panel xmlns="https://kubuno.com/views" Layout="Absolute">
            <Stack X="0" Y="0" Width="100" Height="100" Image="swatch"/>
          </Panel>"#;
        let white = |pm: &sk::Pixmap| {
            (10..90).step_by(8).all(|i| {
                let p = pm.pixel(i, i).expect("pixel");
                (p.red(), p.green(), p.blue()) == (0xff, 0xff, 0xff)
            })
        };
        let before = render_view(src, 390, 400, None, Some((0.0, 0.0))).expect("render");
        assert!(white(&before), "no image registered yet: the page shows");
        crate::register_image("swatch", SAMPLE_JPEG);
        let after = render_view(src, 390, 400, None, Some((0.0, 0.0))).expect("render");
        assert!(!white(&after), "the registered image covers its box");
    }

    const NS: &str = r#"xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x""#;

    /// The box of the hit named `name` in `src` on a 390 px wide surface (1 px per design px, no font: 6.75 px a
    /// character at the body size).
    fn hit_named(src: &str, name: &str) -> Hit {
        view_hits(src, 390, 800, None, Some((0.0, 0.0))).into_iter().find(|h| h.name.as_deref() == Some(name)).expect("hit")
    }

    #[test]
    fn a_multiline_field_grows_with_its_text_between_min_and_max_lines() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::text_input::clear();
        let src = format!(r#"<Stack {NS}><TextArea x:Name="doc" MinLines="2" MaxLines="4"/></Stack>"#);
        let line = 13.5 * LINE;
        let height = |text: &str| {
            crate::text_input::set_value("doc", text);
            hit_named(&src, "doc").rect.h
        };
        let pad = 20.0;
        assert!((height("") - (2.0 * line + pad)).abs() < 0.01, "an empty field shows MinLines lines");
        assert!((height("one line") - (2.0 * line + pad)).abs() < 0.01);
        assert!((height("a
b
c") - (3.0 * line + pad)).abs() < 0.01, "a line per paragraph");
        assert!((height("1
2
3
4
5
6
7
8") - (4.0 * line + pad)).abs() < 0.01, "capped at MaxLines");
        // Wrapping by width: 6.75 px a character, 366 px of text width = 54 characters a line.
        let long = "word ".repeat(30);
        assert!((height(&long) - (3.0 * line + pad)).abs() < 0.01, "150 characters wrap to 3 lines");
        crate::text_input::clear();
    }

    #[test]
    fn a_multiline_field_reports_its_geometry_and_a_fixed_height_scrolls() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::text_input::clear();
        let src = format!(
            r#"<Stack {NS} Padding="8"><TextField x:Name="a" AcceptsReturn="true" Height="100" Label="Notes"/><TextField x:Name="b"/></Stack>"#
        );
        let a = hit_named(&src, "a");
        assert_eq!(a.rect.h, 100.0, "a fixed Height wins");
        let spec = a.field.expect("field");
        assert!(spec.multiline && spec.accepts_return);
        let g = a.geometry.expect("geometry");
        assert_eq!((g.text_x, g.wrap), (8.0 + 12.0, true));
        assert_eq!(g.text_y, a.rect.y + 20.0 + 10.0, "below the label and the inset");
        // 100 - 20 (label) - 20 (insets) = 60 px: three whole 18.9 px lines.
        assert_eq!(g.visible_lines, 3);
        let b = hit_named(&src, "b");
        assert!(b.geometry.is_none() && !b.field.expect("field").multiline, "a plain TextField stays single-line");
    }

    #[test]
    fn word_wrap_false_and_accepts_return_false_are_read() {
        let src = format!(r#"<Stack {NS}><TextArea x:Name="t" WordWrap="false" AcceptsReturn="false"/></Stack>"#);
        let t = hit_named(&src, "t");
        assert!(!t.geometry.expect("geometry").wrap);
        let spec = t.field.expect("field");
        assert!(spec.multiline && !spec.accepts_return);
    }

    #[test]
    fn min_and_max_height_bound_a_box() {
        let src = format!(r#"<Stack {NS}><Stack x:Name="small" MinHeight="50"/><Panel x:Name="tall" Height="400" MaxHeight="120"/></Stack>"#);
        assert_eq!(hit_named(&src, "small").rect.h, 50.0);
        assert_eq!(hit_named(&src, "tall").rect.h, 120.0);
    }

    #[test]
    fn rich_text_wraps_across_runs_and_grows_with_its_width() {
        let rich = |width: &str| {
            format!(
                r#"<Stack {NS}><TextBlock x:Name="t" {width} OnClick="x">Hello <Bold>bold world</Bold> and <Run Text="more words" FontStyle="Italic"/> in a longer sentence.</TextBlock></Stack>"#
            )
        };
        let wide = hit_named(&rich(""), "t").rect;
        let narrow = hit_named(&rich(r#"Width="120""#), "t").rect;
        let line = 13.5 * LINE;
        assert!((wide.h - line).abs() < 0.01, "fits on one line at full width: {}", wide.h);
        assert!(narrow.h > 2.0 * line, "wraps on several lines when narrow: {}", narrow.h);
        // A larger run makes its line taller.
        let big = format!(r#"<Stack {NS}><TextBlock x:Name="t" OnClick="x">small <Run Text="BIG" FontSize="30"/></TextBlock></Stack>"#);
        assert!((hit_named(&big, "t").rect.h - 30.0 * LINE).abs() < 0.01);
    }

    #[test]
    fn rich_text_binds_run_text_and_paints() {
        let src = format!(r##"<Stack {NS}><TextBlock x:Name="t" OnClick="x"><Run Text="{{Bind who}}" FontWeight="Bold" ForeColor="#ff0000"/> is <Italic>here</Italic></TextBlock></Stack>"##);
        crate::set_data(crate::Scope::new().set("who", "Zoe"));
        let font = FontHandle::from_bytes(std::fs::read("C:/Windows/Fonts/arial.ttf").unwrap_or_default());
        let have_font = std::fs::metadata("C:/Windows/Fonts/arial.ttf").is_ok();
        let pm = render_view(&src, 390, 200, have_font.then_some(&font), Some((0.0, 0.0))).expect("pixmap");
        let red = pm.data().as_chunks::<4>().0.iter().filter(|p| p[0] > 200 && p[1] < 80 && p[2] < 80).count();
        if have_font {
            assert!(red > 20, "the red bound run is painted");
        }
        // The bound value feeds the layout: a longer name makes a wider block.
        let width = |who: &str| {
            crate::set_data(crate::Scope::new().set("who", who));
            let wide = format!(r#"<Stack {NS} CrossAlign="Start"><TextBlock x:Name="t" OnClick="x"><Run Text="{{Bind who}}"/></TextBlock></Stack>"#);
            hit_named(&wide, "t").rect.w
        };
        assert!(width("a much longer name") > width("Zoe"));
        crate::set_data(crate::Scope::new());
    }

    #[test]
    fn a_plain_text_block_still_uses_text_wrapping() {
        let src = format!(
            r#"<Stack {NS}><TextBlock x:Name="t" OnClick="x" Width="100" TextWrapping="Wrap" Text="aaa bbb ccc ddd eee fff ggg hhh"/></Stack>"#
        );
        assert!(hit_named(&src, "t").rect.h > 2.0 * 13.5 * LINE);
    }

    #[test]
    fn stack_fill_splits_a_row_evenly() {
        // Four Stack.Fill tiles in a row share the width equally (the Photos grid).
        let src = r#"<Panel xmlns="https://kubuno.com/views" Layout="Dock">
            <Stack Dock="Top" Direction="LeftToRight" Gap="2">
              <Stack Stack.Fill="true" Height="90"/><Stack Stack.Fill="true" Height="90"/>
              <Stack Stack.Fill="true" Height="90"/><Stack Stack.Fill="true" Height="90"/>
            </Stack></Panel>"#;
        let root = Document::cast(parse(src).syntax()).and_then(|d| d.root_element()).expect("root");
        let mut b = Builder {
            tree: TaffyTree::new(),
            els: HashMap::new(),
            font: None,
            dpr: 1.0,
            item_stack: Vec::new(),
            texts: HashMap::new(),
            rich: HashMap::new(),
            resolved: HashMap::new(),
            item_roots: HashMap::new(),
            view_hash: 0,
            scroll_ordinal: 0,
            scrolls: HashMap::new(),
        };
        let node = b.build_el(&root, Slot::Flow).expect("node");
        let mut style = b.tree.style(node).expect("style").clone();
        style.size = Size { width: length(390.0_f32), height: length(800.0_f32) };
        b.tree.set_style(node, style).expect("set");
        b.compute(node, 390.0, 800.0);
        let widths: Vec<f32> = b
            .els
            .iter()
            .filter(|(_, e)| attr(e, "Stack.Fill").is_some())
            .map(|(n, _)| b.tree.layout(*n).expect("layout").size.width)
            .collect();
        assert_eq!(widths.len(), 4);
        for w in &widths {
            assert!((w - (390.0 - 6.0) / 4.0).abs() < 0.5, "tile width {w}");
        }
    }

    /// The scroll clip's rows and columns are exactly the pixels a non-anti-aliased mask of the viewport covers.
    #[test]
    fn the_scroll_clip_matches_a_mask_of_the_viewport() {
        let (w, h) = (64u32, 64u32);
        for &(x, y, cw, ch) in &[(3.2f32, 5.5f32, 40.3f32, 20.49f32), (0.5, 0.49, 63.5, 10.51), (10.0, 10.0, 0.4, 0.6), (7.75, 12.25, 30.5, 31.5)] {
            let mut m = sk::Mask::new(w, h).expect("mask");
            let r = sk::Rect::from_xywh(x, y, cw.max(1.0), ch.max(1.0)).expect("rect");
            m.fill_path(&sk::PathBuilder::from_rect(r), sk::FillRule::Winding, false, sk::Transform::identity());
            let clip = scroll_clip(x, y, cw, ch, Ink::EMPTY, (w as f32, h as f32)).expect("clip");
            for py in 0..h as i32 {
                for px in 0..w as i32 {
                    let inside = py >= clip.rows.0 && py < clip.rows.1 && px >= clip.cols.0 && px < clip.cols.1;
                    let covered = m.data()[(py as u32 * w + px as u32) as usize] == 255;
                    assert_eq!(inside, covered, "pixel {px},{py} of {x},{y},{cw},{ch}");
                }
            }
        }
    }

    /// A test host control: fills the whole surface red (as a full-bleed background) and stamps a blue overlay
    /// square at the top-left, counting its paints.
    struct Probe(std::rc::Rc<std::cell::Cell<u32>>);

    impl crate::HostControl for Probe {
        fn is_background(&self) -> bool {
            true
        }
        fn paint(&self, canvas: &mut HostCanvas<'_, '_>, el: &HostElement<'_>, _rect: HostRect) {
            assert_eq!(el.attr("Tone").as_deref(), Some("red"));
            let (w, h) = (canvas.width(), canvas.height());
            canvas.fill_rect(0.0, 0.0, w, h, 0.0, Rgba::rgb(0xff, 0x00, 0x00));
            self.0.set(self.0.get() + 1);
        }
        fn paint_overlay(&self, canvas: &mut HostCanvas<'_, '_>) {
            canvas.fill_rect(0.0, 0.0, 4.0, 4.0, 0.0, Rgba::rgb(0x00, 0x00, 0xff));
        }
    }

    #[test]
    fn host_control_paints_behind_docked_content_and_draws_its_overlay() {
        let paints = std::rc::Rc::new(std::cell::Cell::new(0));
        crate::register_host_control("ProbeView", Probe(paints.clone()));
        // The probe is a background layer under a white bar docked at the top.
        let src = r##"<Panel xmlns="https://kubuno.com/views">
            <ProbeView Tone="red"/>
            <Stack Dock="Top" Height="40" BackColor="#ffffff"/>
          </Panel>"##;
        // 390 px wide = 1 physical px per design px, so the bar is exactly 40 px tall.
        let pm = render_view(src, 390, 800, None, Some((0.0, 0.0))).expect("render");
        assert_eq!(paints.get(), 1, "the host control paints once");
        let px = |x: u32, y: u32| pm.pixel(x, y).expect("pixel");
        let (overlay, bar, map) = (px(1, 1), px(195, 20), px(195, 600));
        assert_eq!((overlay.red(), overlay.blue()), (0x00, 0xff), "overlay drawn last, on top");
        assert_eq!((bar.red(), bar.green(), bar.blue()), (0xff, 0xff, 0xff), "docked bar over the layer");
        assert_eq!((map.red(), map.green(), map.blue()), (0xff, 0x00, 0x00), "layer fills the rest");
    }
}

/// Helpers for the canvas tests.
#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    pub(crate) fn box_style(bg: Rgba, radius: f32) -> BoxStyle {
        BoxStyle { radius, bg: Some(bg), shadow: None, image: None, border: None }
    }

    pub(crate) fn opaque_rows(bx: &BoxStyle, x: f32, y: f32, w: f32, h: f32, frame_w: f32) -> Option<(i32, i32)> {
        super::opaque_rows(bx, x, y, w, h, frame_w)
    }
}
