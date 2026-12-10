//! The portable [`Canvas`]: a paint pass recorded into a display list, rasterised by tiles when the
//! pass ends.
//!
//! Its geometry follows the Direct2D painter line by line (same pixel snapping, same rounded-rect
//! semantics, same shadow rings, same text box rules: vertically centred line box, baseline on a
//! device pixel, `widthIncludingTrailingWhitespace` measurement, character ellipsis), so the two
//! backends agree on every box; only the rasteriser and the font differ.
//!
//! How a pass works (PORTABLE-DESKTOP.md, M7 notes):
//!
//! 1. **Record.** Every call is resolved right away into device-space [`Op`]s: text is shaped and
//!    its glyph masks looked up, shapes are flattened into fixed-point geometry (cached), images
//!    become paints, clips become clip nodes. Recording touches no pixel.
//! 2. **Rasterise** (when the canvas is finished or dropped): the surface is cut into tiles, each
//!    tile hashes the ops that touch it, and only the tiles whose hash changed since the last frame
//!    of the same surface are rasterised - in parallel, each into its own rows of the surface.
//!
//! Every op is rasterised from GLOBAL coordinates in integer arithmetic once its geometry is
//! fixed (`geom`, `scan`), so a tile gets exactly the bytes a whole-surface pass gives it, whatever
//! the tile size, the thread count or the frames before.
//!
//! Coordinates: device position = linear part (`scale`, and any pushed transform) applied to the
//! local point, plus a translation whose WHOLE-PIXEL part - the scroll offsets pushed outside any
//! transform - is added last in integers. A list scrolled by whole pixels is therefore the same
//! geometry with another integer offset: the same pixels, moved.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use kubuno_desktop_gfx::{
    Affine, Brush, Color, FillRule as GfxFillRule, Image, ParagraphAlign, Path, Pen, Point, RectExt, TextAlign, TextFormat,
    TextLayout, TextMetrics, WordWrap,
};
use kubuno_drive_desktop_app_controls::themes::shape::ShadowLayer;
use kubuno_drive_desktop_app_controls::{Canvas, LayerRole, Rect, TextFormats, Theme, VectorIcons};
use kurbo::Shape;
use tiny_skia::{LineCap, LineJoin, PathBuilder, Pixmap, Stroke};

use crate::blend::premul8;
use crate::display::{ClipNode, ClipShape, DisplayList, Op, OpKind, Paint, PlacedGlyph};
use crate::geom::{self, Fx, Geometry, Linear, ONE};
use crate::color_glyphs::ColorGlyphCache;
use crate::glyphs::{GlyphCache, SUBPIXEL_STEPS};
use crate::lru::Lru;
use crate::sample::{ImagePaint, Quality};
use crate::scan::IRect;
use crate::shadow::ShadowMap;
use crate::text::{RunBrush, TextEngine};
use crate::tiles::{Damage, Surface};

/// Curve flattening tolerance of the kurbo shapes built here, in DIP (kurbo arcs to cubics).
const SHAPE_TOLERANCE: f64 = 0.01;

/// Memory budgets of the context's caches (bytes).
const SHAPED_CACHE_BYTES: usize = 1 << 20;
const RICH_CACHE_BYTES: usize = 1 << 20;
const GEOMETRY_CACHE_BYTES: usize = 1 << 20;
const SHADOW_CACHE_BYTES: usize = 1 << 20;

/// The origin before a `push_offset`: in DIP and in whole device pixels.
type SavedOrigin = ((f32, f32), (i32, i32));

/// What survives from one frame to the next: the text engine (fonts, shaping scratch, measurements),
/// the glyph masks, shaped text, flattened shapes, shadows and the parsed icon paths - each cache
/// within a small byte budget, with least-recently-used eviction. One per window (or per thread).
pub struct RasterContext {
    text: RefCell<TextEngine>,
    glyphs: RefCell<GlyphCache>,
    /// Colour glyphs (emoji), rendered with their own colours.
    color_glyphs: RefCell<ColorGlyphCache>,
    icons: RefCell<VectorIcons>,
    icon_paths: RefCell<HashMap<(&'static str, usize), Option<tiny_skia::Path>>>,
    shadows: RefCell<Lru<crate::shadow::Key, Arc<ShadowMap>>>,
    /// Shaped text by (text, format, box width bits, box height bits, ellipsis): a repainted label is
    /// only blended.
    shaped: RefCell<Lru<ShapeKey, Rc<Shaped>>>,
    /// Shaped multi-run layouts by content hash (the full value is compared on a hit).
    rich: RefCell<Lru<u64, Rc<Vec<RichEntry>>>>,
    /// Flattened shapes (rounded rects, strokes, icon layers, paths) by shape and linear map.
    geoms: RefCell<Lru<GeomKey, Arc<Geometry>>>,
    /// Decoded image files (icons drawn from a file, `Graphics` images), by path and pixel size.
    pub(crate) images: RefCell<crate::images::ImageFiles>,
    /// Time spent per primitive kind (calls, ms), when `KUBUNO_RASTER_PROFILE` is set.
    profile: Option<RefCell<HashMap<&'static str, (u64, f64)>>>,
    /// Statistics of the last finished pass.
    last: Cell<crate::tiles::FrameStats>,
}

/// A shaped multi-run layout with the value it was shaped from.
type RichEntry = (TextLayout, Rc<Shaped>);
/// (text, format, box width bits, box height bits, ellipsis).
type ShapeKey = (String, TextFormat, u32, u32, bool);
/// Calls and milliseconds per primitive kind.
type Profile = HashMap<&'static str, (u64, f64)>;

/// What a flattened shape is keyed on (the linear map as f32 bits).
#[derive(Clone, PartialEq, Eq, Hash)]
enum GeomKey {
    /// A `w` x `h` rounded rect (radius `r`), filled or stroked (`width` 0 = filled).
    RRect { w: u32, h: u32, r: u32, width: u32, l: [u32; 4] },
    /// Rounded top corners only.
    TopRRect { w: u32, h: u32, r: u32, l: [u32; 4] },
    /// Layer `layer` of icon `name`, filled (`stroke` 0) or stroked.
    Icon { name: &'static str, layer: u32, stroke: u32, even_odd: bool, l: [u32; 4] },
    /// An arc stroked around its centre.
    Arc { r: u32, start: u32, sweep: u32, width: u32, l: [u32; 4] },
    /// Any path, by content hash, with its fill rule or stroke.
    Path { hash: u64, stroke: u64, even_odd: bool, l: [u32; 4] },
}

/// Adds the time from its creation to its drop to one primitive kind of the profile.
struct ProfileScope<'a> {
    profile: Option<(&'a RefCell<Profile>, &'static str, std::time::Instant)>,
}

impl Drop for ProfileScope<'_> {
    fn drop(&mut self) {
        if let Some((profile, name, start)) = self.profile.take() {
            let mut p = profile.borrow_mut();
            let e = p.entry(name).or_insert((0, 0.0));
            e.0 += 1;
            e.1 += start.elapsed().as_secs_f64() * 1000.0;
        }
    }
}

impl Default for RasterContext {
    fn default() -> Self {
        Self::new()
    }
}

/// Estimated memory of a shaped text.
fn shaped_bytes(s: &Shaped) -> usize {
    std::mem::size_of::<Shaped>()
        + s.lines
            .iter()
            .map(|l| {
                std::mem::size_of::<ShapedLine>()
                    + l.runs.iter().map(|r| std::mem::size_of::<ShapedRun>() + r.glyphs.len() * 12 + r.coords.len() * 2 + r.decorations.len() * 16).sum::<usize>()
            })
            .sum::<usize>()
}

impl RasterContext {
    pub fn new() -> Self {
        Self {
            text: RefCell::new(TextEngine::new()),
            glyphs: RefCell::new(GlyphCache::default()),
            color_glyphs: RefCell::new(ColorGlyphCache::default()),
            icons: RefCell::new(VectorIcons::default()),
            icon_paths: RefCell::new(HashMap::new()),
            shadows: RefCell::new(Lru::new(SHADOW_CACHE_BYTES)),
            shaped: RefCell::new(Lru::new(SHAPED_CACHE_BYTES)),
            rich: RefCell::new(Lru::new(RICH_CACHE_BYTES)),
            geoms: RefCell::new(Lru::new(GEOMETRY_CACHE_BYTES)),
            images: RefCell::new(Default::default()),
            profile: std::env::var_os("KUBUNO_RASTER_PROFILE").map(|_| RefCell::new(HashMap::new())),
            last: Cell::new(Default::default()),
        }
    }

    fn scope(&self, name: &'static str) -> ProfileScope<'_> {
        ProfileScope { profile: self.profile.as_ref().map(|p| (p, name, std::time::Instant::now())) }
    }

    pub(crate) fn add_profile(&self, name: &'static str, ms: f64) {
        if let Some(p) = &self.profile {
            let mut p = p.borrow_mut();
            let e = p.entry(name).or_insert((0, 0.0));
            e.0 += 1;
            e.1 += ms;
        }
    }

    /// The accumulated profile (kind, calls, ms), largest first, and resets it.
    pub fn take_profile(&self) -> Vec<(&'static str, u64, f64)> {
        let Some(p) = &self.profile else { return Vec::new() };
        let mut v: Vec<_> = p.borrow_mut().drain().map(|(k, (n, ms))| (k, n, ms)).collect();
        v.sort_by(|a, b| b.2.total_cmp(&a.2));
        v
    }

    /// Statistics of the last finished paint pass (record and rasterisation times, tiles redrawn).
    pub fn last_frame(&self) -> crate::tiles::FrameStats {
        self.last.get()
    }

    /// Memory held by the caches, in bytes (glyphs, shaped text, shapes, shadows, image icons).
    pub fn cache_bytes(&self) -> usize {
        self.glyphs.borrow().bytes()
            + self.color_glyphs.borrow().bytes()
            + self.shaped.borrow().bytes()
            + self.rich.borrow().bytes()
            + self.geoms.borrow().bytes()
            + self.shadows.borrow().bytes()
            + self.images.borrow().bytes()
    }

    /// The caches' memory, per cache: (name, bytes, entries).
    pub fn cache_report(&self) -> Vec<(&'static str, usize, usize)> {
        vec![
            ("glyphs", self.glyphs.borrow().bytes(), 0),
            ("colour glyphs", self.color_glyphs.borrow().bytes(), 0),
            ("shaped text", self.shaped.borrow().bytes(), self.shaped.borrow().len()),
            ("rich text", self.rich.borrow().bytes(), self.rich.borrow().len()),
            ("shapes", self.geoms.borrow().bytes(), self.geoms.borrow().len()),
            ("shadows", self.shadows.borrow().bytes(), self.shadows.borrow().len()),
            ("image icons", self.images.borrow().bytes(), 0),
        ]
    }

    /// Gives back the memory of every cache (a window that is hidden, minimised or idle); the next
    /// frame rebuilds what it needs. Fonts and the text engine stay.
    pub fn trim(&self) {
        self.glyphs.borrow_mut().clear();
        self.color_glyphs.borrow_mut().clear();
        self.shaped.borrow_mut().clear();
        self.rich.borrow_mut().clear();
        self.geoms.borrow_mut().clear();
        self.shadows.borrow_mut().clear();
        self.images.borrow_mut().clear();
        crate::tiles::trim_scratch();
    }

    /// Registers a fallback font for the characters the UI font lacks (see
    /// [`TextEngine::add_fallback_font`]); drops the shaped-text caches.
    pub fn add_fallback_font(&self, data: Vec<u8>) -> bool {
        let added = self.text.borrow_mut().add_fallback_font(data);
        if added {
            self.shaped.borrow_mut().clear();
            self.rich.borrow_mut().clear();
        }
        added
    }

    /// Text width in DIP, outside a paint pass (layout before drawing).
    pub fn measure(&self, text: &str, format: &TextFormat) -> f32 {
        self.text.borrow_mut().measure(text, format)
    }

    /// The metrics of `text` on one line in `format` (Canvas v2 `measure_text`), outside a paint pass.
    pub fn measure_text(&self, text: &str, format: &TextFormat) -> TextMetrics {
        let width = self.measure(text, format);
        let mut engine = self.text.borrow_mut();
        let m = engine.format_metrics(format);
        let (ascent, descent, line_gap) = (m.ascent * format.size, m.descent * format.size, m.line_gap * format.size);
        TextMetrics { width, height: ascent + descent + line_gap, ascent, descent, line_gap }
    }

    /// `text` shaped and laid out in `format` for a box `box_w` x `box_h` DIP (ellipsis-trimmed when
    /// asked), with DirectWrite's line boxes; cached.
    fn shape(&self, text: &str, format: &TextFormat, box_w: f32, box_h: f32, ellipsis: bool) -> Rc<Shaped> {
        let wraps = format.wrap != WordWrap::NoWrap;
        // The box only matters when it can change the result.
        let width_key = if ellipsis || wraps { box_w.to_bits() } else { 0 };
        let height_key = if ellipsis && wraps { box_h.to_bits() } else { 0 };
        let key = (text.to_string(), format.clone(), width_key, height_key, ellipsis);
        if let Some(s) = self.shaped.borrow_mut().get(&key) {
            return s.clone();
        }
        let rich = TextLayout { ellipsis, ..TextLayout::new(text, format.clone(), box_w, box_h) };
        let shaped = Rc::new(self.shape_layout(&rich));
        let bytes = shaped_bytes(&shaped) + key.0.len() + 96;
        self.shaped.borrow_mut().insert(key, shaped.clone(), bytes);
        shaped
    }

    /// A multi-run layout shaped, cached by value.
    fn shape_rich(&self, layout: &TextLayout) -> Rc<Shaped> {
        let hash = layout_hash(layout);
        let found = self.rich.borrow_mut().get(&hash).and_then(|v| v.iter().find(|(l, _)| l == layout).map(|(_, s)| s.clone()));
        if let Some(found) = found {
            return found;
        }
        let shaped = Rc::new(self.shape_layout(layout));
        let mut cache = self.rich.borrow_mut();
        let mut entries: Vec<RichEntry> = cache.get(&hash).map(|v| v.as_ref().clone()).unwrap_or_default();
        entries.push((layout.clone(), shaped.clone()));
        let bytes = entries.iter().map(|(l, s)| shaped_bytes(s) + l.text.len() + l.runs.len() * 64 + 128).sum();
        cache.insert(hash, Rc::new(entries), bytes);
        shaped
    }

    /// Lays `layout` out (wrapping at its width when its format wraps, trimmed with an ellipsis when
    /// asked) into lines of positioned glyph runs.
    fn shape_layout(&self, layout: &TextLayout) -> Shaped {
        let _profile = self.scope("text_shape");
        let mut engine = self.text.borrow_mut();
        let wraps = layout.format.wrap != WordWrap::NoWrap;
        let width = wraps.then_some(layout.max_width.max(0.0));
        let mut built = engine.layout_rich(layout, width);
        if layout.ellipsis && !layout.text.is_empty() {
            let over_width = !wraps && built.full_width() > layout.max_width + 0.01;
            let over_height = wraps && shaped_height(&mut engine, &built) > layout.max_height + 0.01 && built.len() > 1;
            if over_width || over_height {
                let trimmed = trim_with_ellipsis(&mut engine, layout, width, wraps);
                built = engine.layout_rich(&trimmed, width);
            }
        }
        build_shaped(&mut engine, &built, layout.format.size)
    }

    /// (hits, misses) of the glyph cache since the context was created.
    pub fn glyph_cache_stats(&self) -> (u64, u64) {
        let g = self.glyphs.borrow();
        (g.hits(), g.misses())
    }

    /// A flattened shape from the cache, built by `make` on a miss.
    fn geometry(&self, key: GeomKey, make: impl FnOnce() -> Option<Geometry>) -> Option<Arc<Geometry>> {
        if let Some(g) = self.geoms.borrow_mut().get(&key) {
            return Some(g.clone());
        }
        let _profile = self.scope("flatten");
        let g = Arc::new(make()?);
        let bytes = g.bytes();
        self.geoms.borrow_mut().insert(key, g.clone(), bytes);
        Some(g)
    }
}

/// A stable hash of a layout's value (the cache compares the full value on a hit).
fn layout_hash(l: &TextLayout) -> u64 {
    let mut h = Fx::default();
    l.text.hash(&mut h);
    l.format.hash(&mut h);
    l.max_width.to_bits().hash(&mut h);
    l.max_height.to_bits().hash(&mut h);
    l.align.hash(&mut h);
    l.paragraph_align.hash(&mut h);
    l.ellipsis.hash(&mut h);
    for r in &l.runs {
        r.range.hash(&mut h);
        r.family.hash(&mut h);
        r.size.map(f32::to_bits).hash(&mut h);
        r.weight.hash(&mut h);
        r.style.hash(&mut h);
        r.color.map(|c| [c.r.to_bits(), c.g.to_bits(), c.b.to_bits(), c.a.to_bits()]).hash(&mut h);
        r.underline.hash(&mut h);
        r.strikethrough.hash(&mut h);
    }
    h.finish()
}

/// The total height of `layout`'s DirectWrite line boxes.
fn shaped_height(engine: &mut TextEngine, layout: &parley::Layout<RunBrush>) -> f32 {
    let mut h = 0.0;
    for line in layout.lines() {
        h += line_box(engine, &line, 0.0).1;
    }
    h
}

/// (baseline from the line's top, height) of a line box as DirectWrite computes it with its default
/// line spacing: ascent and descent from the OS/2 win metrics, the hhea gap beyond them, the gap
/// placed ABOVE the line (DirectWrite's convention), the largest of the line's runs; `size` for an
/// empty line. A run in a colour (emoji) font is left out when the line has text in another font: the emoji is drawn
/// into the em box of the text around it, so it never makes a line taller (a line of emoji only uses their own
/// metrics).
fn line_box(engine: &mut TextEngine, line: &parley::Line<'_, RunBrush>, size: f32) -> (f32, f32) {
    // (ascent, descent, gap) of the text runs, and of the colour-font runs apart.
    let mut text = (0.0f32, 0.0f32, 0.0f32, false);
    let mut emoji = (0.0f32, 0.0f32, 0.0f32, false);
    for item in line.items() {
        let parley::PositionedLayoutItem::GlyphRun(run) = item else { continue };
        let colour = engine.is_colour_font(run.run().font());
        let m = engine.vertical_metrics(run.run().font());
        let s = run.run().font_size();
        let acc = if colour { &mut emoji } else { &mut text };
        acc.0 = acc.0.max(m.ascent * s);
        acc.1 = acc.1.max(m.descent * s);
        acc.2 = acc.2.max(m.line_gap * s);
        acc.3 = true;
    }
    let (ascent, descent, gap, any) = if text.3 { text } else { emoji };
    if !any {
        let font = engine.ui_font();
        let m = engine.vertical_metrics(&font);
        return ((m.line_gap + m.ascent) * size, (m.ascent + m.descent + m.line_gap) * size);
    }
    (gap + ascent, ascent + descent + gap)
}

fn build_shaped(engine: &mut TextEngine, layout: &parley::Layout<RunBrush>, size: f32) -> Shaped {
    let mut lines = Vec::new();
    let mut line_top = 0.0f32;
    let mut width = 0.0f32;
    for line in layout.lines() {
        let (ascent, height) = line_box(engine, &line, size);
        // Parley's own baseline for this line, replaced by DirectWrite's.
        let parley_baseline = line.metrics().baseline;
        let baseline = line_top + ascent;
        let advance = line.metrics().advance - line.metrics().hanging_advance;
        width = width.max(advance);
        let mut runs = Vec::new();
        for item in line.items() {
            let parley::PositionedLayoutItem::GlyphRun(run) = item else { continue };
            let coords = run.run().normalized_coords().iter().map(|c| skrifa::instance::NormalizedCoord::from_bits(c.to_bits())).collect();
            let skew = run.run().synthesis().skew().map(|deg| libm::tanf(deg.to_radians())).unwrap_or(0.0);
            let glyphs = run.positioned_glyphs().map(|g| ShapedGlyph { id: g.id, x: g.x, y: baseline + (g.y - parley_baseline) }).collect();
            let style = run.style();
            let metrics = run.run().font_metrics();
            let (x0, x1) = (run.offset(), run.offset() + run.advance());
            let mut decorations = Vec::new();
            if let Some(u) = &style.underline {
                let offset = u.offset.unwrap_or(metrics.underline_offset);
                let thickness = u.size.unwrap_or(metrics.underline_size).max(0.5);
                decorations.push(Decoration { x0, x1, top: baseline - offset, thickness });
            }
            if let Some(s) = &style.strikethrough {
                let offset = s.offset.unwrap_or(metrics.strikethrough_offset);
                let thickness = s.size.unwrap_or(metrics.strikethrough_size).max(0.5);
                decorations.push(Decoration { x0, x1, top: baseline - offset, thickness });
            }
            runs.push(ShapedRun {
                font: run.run().font().clone(),
                size: run.run().font_size(),
                coords,
                skew,
                brush: style.brush,
                glyphs,
                decorations,
            });
        }
        lines.push(ShapedLine { advance, runs });
        line_top += height;
    }
    if lines.is_empty() {
        // An empty text still has a line box (a caret's height).
        let font = engine.ui_font();
        let m = engine.vertical_metrics(&font);
        line_top = (m.ascent + m.descent + m.line_gap) * size;
    }
    Shaped { width, full_width: layout.full_width(), height: line_top, lines }
}

/// Text shaped and laid out: glyph positions relative to the block's left edge and top.
struct Shaped {
    /// The widest line, trailing whitespace excluded (what alignment uses).
    width: f32,
    /// The widest line, trailing whitespace included (what measuring answers).
    full_width: f32,
    height: f32,
    lines: Vec<ShapedLine>,
}

struct ShapedLine {
    /// The line's advance, trailing whitespace excluded.
    advance: f32,
    runs: Vec<ShapedRun>,
}

struct ShapedRun {
    font: parley::FontData,
    size: f32,
    coords: Vec<skrifa::instance::NormalizedCoord>,
    skew: f32,
    brush: RunBrush,
    glyphs: Vec<ShapedGlyph>,
    decorations: Vec<Decoration>,
}

struct ShapedGlyph {
    id: u32,
    x: f32,
    /// The baseline, from the block's top.
    y: f32,
}

/// An underline or a strikethrough: a bar from `x0` to `x1` whose top is `top` (block coordinates).
struct Decoration {
    x0: f32,
    x1: f32,
    top: f32,
    thickness: f32,
}

/// One `begin_extent` scope (see the Direct2D painter: same bookkeeping).
struct ExtentScope {
    origin: (f32, f32),
    clip_depth: usize,
    reach: Option<(f32, f32)>,
}

/// One frame of the transform state (see `d2d_v2::TransformStack`): a scroll offset (snapped DIP,
/// and the same in whole device pixels) or a Canvas v2 transform.
enum TFrame {
    Offset { dip: (f32, f32), dev: (i32, i32) },
    Transform(Affine),
}

/// The current local DIP -> device mapping: `l` applied to the local point, plus `frac` (device
/// pixels), plus `int` (whole device pixels, added last).
#[derive(Clone, Copy)]
struct Dev {
    l: Linear,
    frac: (f64, f64),
    int: (i32, i32),
}

impl Dev {
    /// `l(p) + frac`, without the whole-pixel part (f64).
    #[inline]
    fn rel(&self, x: f32, y: f32) -> (f64, f64) {
        let l = &self.l;
        (l.a as f64 * x as f64 + l.c as f64 * y as f64 + self.frac.0, l.b as f64 * x as f64 + l.d as f64 * y as f64 + self.frac.1)
    }

    /// The device position of local point (`x`, `y`).
    #[inline]
    fn map(&self, x: f32, y: f32) -> (f64, f64) {
        let (rx, ry) = self.rel(x, y);
        (rx + self.int.0 as f64, ry + self.int.1 as f64)
    }

    /// The fixed-point anchor of local point (`x`, `y`): the rounding happens before the whole
    /// pixels are added, so whole-pixel moves are exact.
    #[inline]
    fn anchor(&self, x: f32, y: f32) -> (i64, i64) {
        let (rx, ry) = self.rel(x, y);
        (geom::to_fixed(rx) + self.int.0 as i64 * ONE, geom::to_fixed(ry) + self.int.1 as i64 * ONE)
    }

    /// No rotation or shear.
    fn axis_aligned(&self) -> bool {
        self.l.b == 0.0 && self.l.c == 0.0
    }

    /// The whole affine map (a, b, c, d, e, f) in f64.
    fn affine(&self) -> [f64; 6] {
        let l = &self.l;
        [l.a as f64, l.b as f64, l.c as f64, l.d as f64, self.frac.0 + self.int.0 as f64, self.frac.1 + self.int.1 as f64]
    }
}

/// A device-space box: left, top, right, bottom (device pixels).
type DevBox = [f32; 4];

/// One clip in force, as the canvas tracks it for its decisions.
struct ClipEntry {
    /// Index into the display list's clip nodes.
    node: u32,
    /// Everything this clip and the ones below it let through lies inside `outer`.
    outer: DevBox,
    /// Everything inside `inner` is fully let through (no mask needed there).
    inner: Option<DevBox>,
}

/// What `push_layer` pushed: a real layer (the push op, when one was recorded), just a clip (an
/// opaque layer), or nothing.
enum LayerKind {
    Opacity { push: Option<usize> },
    Clip,
    None,
}

/// How a primitive with given device bounds meets the clips in force.
enum ClipUse {
    /// Wholly outside: draw nothing.
    Skip,
    /// Wholly inside (or no clip): draw without a mask.
    Free,
    /// Crossing an edge: drawn through clip node `node`, within `outer`.
    Masked { node: u32, outer: DevBox },
}

/// Where the pass is rasterised when it ends.
enum Target<'a> {
    Pixmap(&'a mut Pixmap),
    Surface(Surface<'a>),
    /// Recorded only: rasterised by [`RasterCanvas::finish_into`] into a surface handed over later
    /// (a window system's buffer lent after the page has painted).
    Deferred,
    /// Already rasterised (`finish` was called).
    Done,
}

/// A paint pass. Coordinates are DIP; `scale` maps them to device pixels.
pub struct RasterCanvas<'a> {
    ctx: &'a RasterContext,
    target: RefCell<Target<'a>>,
    damage: RefCell<Option<&'a mut Damage>>,
    list: RefCell<DisplayList>,
    layer_kinds: RefCell<Vec<LayerKind>>,
    /// The device box every op is cut to (the surface, then each open layer's bounds).
    layer_bounds: RefCell<Vec<IRect>>,
    theme: &'a Theme,
    formats: &'a TextFormats,
    scale: f32,
    size: (u32, u32),
    bg_stack: RefCell<Vec<Color>>,
    ground: Cell<Color>,
    /// Sum of the pushed offsets (DIP, already snapped to device pixels).
    origin: Cell<(f32, f32)>,
    /// The same in whole device pixels.
    origin_dev: Cell<(i32, i32)>,
    offsets: RefCell<Vec<SavedOrigin>>,
    frames: RefCell<Vec<TFrame>>,
    transforms: Cell<usize>,
    /// The clips in force, in SURFACE DIP (for the extents), as the Direct2D painter records them.
    clips: RefCell<Vec<Rect>>,
    /// The clips in force, in device space; the last one is the intersection of all.
    clip_stack: RefCell<Vec<ClipEntry>>,
    extents: RefCell<Vec<ExtentScope>>,
    /// Called on every `push_offset` / `pop_offset` with the change of the summed offset (the host's
    /// content-offset bookkeeping, `host::shift_content_offset`).
    on_offset: Option<&'a dyn Fn(f32, f32)>,
    started: std::time::Instant,
    /// Thread count and tile edge for this pass (tests, benchmarks); the defaults otherwise.
    options: Cell<Option<(usize, i32)>>,
}

/// A tiny hash of a few words.
fn mix(parts: &[u64]) -> u64 {
    let mut h = Fx::default();
    for p in parts {
        h.add(*p);
    }
    h.finish()
}

fn rect_bits(r: IRect) -> u64 {
    mix(&[r.x0 as u32 as u64, r.y0 as u32 as u64, r.x1 as u32 as u64, r.y1 as u32 as u64])
}

/// A device box as whole pixels (outward).
fn pixel_box(b: [f64; 4]) -> IRect {
    IRect::from_i64([libm::floor(b[0]) as i64, libm::floor(b[1]) as i64, libm::ceil(b[2]) as i64, libm::ceil(b[3]) as i64])
}

fn integral(v: f64) -> bool {
    v.fract() == 0.0 && v.is_finite()
}

impl<'a> RasterCanvas<'a> {
    /// A pass into `pixmap` (RGBA): every pixel is rasterised when the pass ends.
    pub fn new(ctx: &'a RasterContext, pixmap: &'a mut Pixmap, scale: f32, theme: &'a Theme, formats: &'a TextFormats) -> Self {
        let size = (pixmap.width(), pixmap.height());
        Self::with_target(ctx, Target::Pixmap(pixmap), size, scale, theme, formats)
    }

    /// A pass into `surface` (RGBA or BGRA rows, for instance a window's DIB section).
    pub fn with_surface(ctx: &'a RasterContext, surface: Surface<'a>, scale: f32, theme: &'a Theme, formats: &'a TextFormats) -> Self {
        let size = (surface.width, surface.height);
        Self::with_target(ctx, Target::Surface(surface), size, scale, theme, formats)
    }

    fn with_target(ctx: &'a RasterContext, target: Target<'a>, size: (u32, u32), scale: f32, theme: &'a Theme, formats: &'a TextFormats) -> Self {
        let surface = IRect::new(0, 0, size.0 as i32, size.1 as i32);
        Self {
            ctx,
            target: RefCell::new(target),
            damage: RefCell::new(None),
            list: RefCell::new(DisplayList::new(size.0, size.1)),
            layer_kinds: RefCell::new(Vec::new()),
            layer_bounds: RefCell::new(vec![surface]),
            theme,
            formats,
            scale: scale.max(0.01),
            size,
            bg_stack: RefCell::new(Vec::new()),
            ground: Cell::new(theme.window_background),
            origin: Cell::new((0.0, 0.0)),
            origin_dev: Cell::new((0, 0)),
            offsets: RefCell::new(Vec::new()),
            frames: RefCell::new(Vec::new()),
            transforms: Cell::new(0),
            clips: RefCell::new(Vec::new()),
            clip_stack: RefCell::new(Vec::new()),
            extents: RefCell::new(Vec::new()),
            on_offset: None,
            started: std::time::Instant::now(),
            options: Cell::new(None),
        }
    }

    /// A pass that only records: the frame is rasterised by [`RasterCanvas::finish_into`] into a surface of
    /// `size` pixels lent later (a window system's buffer, borrowed only while it is written). Dropped
    /// without `finish_into`, nothing is rasterised.
    pub fn recording(ctx: &'a RasterContext, size: (u32, u32), scale: f32, theme: &'a Theme, formats: &'a TextFormats) -> Self {
        Self::with_target(ctx, Target::Deferred, (size.0.max(1), size.1.max(1)), scale, theme, formats)
    }

    /// Rasterises a recording pass ([`RasterCanvas::recording`]) into `surface` (of the recorded size),
    /// only the tiles that changed since the last frame `damage` tracked when one is given (the damaged
    /// rectangles are left in it). A pass with another target rasterises into that target instead.
    pub fn finish_into(&self, surface: Surface<'_>, damage: Option<&mut Damage>) -> crate::tiles::FrameStats {
        let deferred = matches!(*self.target.borrow(), Target::Deferred);
        if !deferred {
            return self.finish();
        }
        *self.target.borrow_mut() = Target::Done;
        let record_ms = self.started.elapsed().as_secs_f64() * 1000.0;
        let list = std::mem::replace(&mut *self.list.borrow_mut(), DisplayList::new(self.size.0, self.size.1));
        let (threads, tile) = self.options.get().unwrap_or_else(|| (crate::tiles::thread_count(), crate::tiles::tile_size()));
        let stats = crate::tiles::render_with(&list, surface, damage, threads, tile);
        let stats = crate::tiles::FrameStats { record_ms, ..stats };
        self.ctx.last.set(stats);
        self.ctx.add_profile("raster", stats.raster_ms);
        self.ctx.glyphs.borrow_mut().evict_unused(1 << 16);
        self.ctx.color_glyphs.borrow_mut().evict_unused(1 << 16);
        stats
    }

    /// Rasterises only the tiles that changed since the last pass tracked by `damage` (the same
    /// surface's previous frame); the damaged rectangles are left in `damage` for the presenter.
    pub fn with_damage(self, damage: &'a mut Damage) -> Self {
        *self.damage.borrow_mut() = Some(damage);
        self
    }

    /// Rasterises with `threads` threads (1..=4) and `tile`-pixel tiles instead of the defaults (the
    /// determinism tests and benchmarks; the bytes do not depend on either).
    pub fn with_raster_options(self, threads: usize, tile: i32) -> Self {
        self.options.set(Some((threads, tile)));
        self
    }

    /// Calls `f(dx, dy)` with every change of the summed scroll offset.
    pub fn with_offset_observer(mut self, f: &'a dyn Fn(f32, f32)) -> Self {
        self.on_offset = Some(f);
        self
    }

    /// The context this pass draws with.
    pub fn context(&self) -> &'a RasterContext {
        self.ctx
    }

    /// What `current_bg` answers while nothing has been pushed.
    pub fn set_ground(&self, colour: Color) {
        self.ground.set(colour);
    }

    /// The colour `current_bg` answers while nothing has been pushed.
    pub fn ground(&self) -> Color {
        self.ground.get()
    }

    /// Fills the whole surface (or the open layer) with `colour`, replacing what is there.
    pub fn clear(&self, colour: Color) {
        let rect = self.layer_box();
        if rect.is_empty() {
            return;
        }
        let rgba = premul8(&colour);
        let hash = mix(&[1, u32::from_le_bytes(rgba) as u64, rect_bits(rect)]);
        self.list.borrow_mut().ops.push(Op { bounds: rect, clip: 0, hash, kind: OpKind::Clear { rect, rgba } });
    }

    /// Rasterises the recorded pass now (the drop does it otherwise) and returns its statistics.
    pub fn finish(&self) -> crate::tiles::FrameStats {
        let target = std::mem::replace(&mut *self.target.borrow_mut(), Target::Done);
        let record_ms = self.started.elapsed().as_secs_f64() * 1000.0;
        let list = std::mem::replace(&mut *self.list.borrow_mut(), DisplayList::new(self.size.0, self.size.1));
        let mut damage = self.damage.borrow_mut();
        let (threads, tile) = self.options.get().unwrap_or_else(|| (crate::tiles::thread_count(), crate::tiles::tile_size()));
        let stats = match target {
            Target::Pixmap(p) => {
                let (w, h) = (p.width(), p.height());
                let surface = Surface { data: p.data_mut(), width: w, height: h, stride: w as usize * 4, bgra: false };
                crate::tiles::render_with(&list, surface, damage.as_deref_mut(), threads, tile)
            }
            Target::Surface(s) => crate::tiles::render_with(&list, s, damage.as_deref_mut(), threads, tile),
            Target::Deferred | Target::Done => return self.ctx.last.get(),
        };
        let stats = crate::tiles::FrameStats { record_ms, ..stats };
        self.ctx.last.set(stats);
        self.ctx.add_profile("raster", stats.raster_ms);
        // Recently unused cache entries go (a frame touches each of its entries once or more).
        self.ctx.glyphs.borrow_mut().evict_unused(1 << 16);
        self.ctx.color_glyphs.borrow_mut().evict_unused(1 << 16);
        stats
    }

    // ── Snapping and transforms (identical to the Direct2D painter) ─────────

    fn px(&self, v: f32) -> f32 {
        (v * self.scale).round() / self.scale
    }

    fn px_center(&self, v: f32) -> f32 {
        ((v * self.scale).round() + 0.5) / self.scale
    }

    fn snap(&self, rect: &Rect) -> Rect {
        Rect::new(self.px(rect.left), self.px(rect.top), self.px(rect.right), self.px(rect.bottom))
    }

    fn transformed(&self) -> bool {
        self.transforms.get() > 0
    }

    /// The current local DIP -> device mapping (see [`Dev`]).
    fn dev(&self) -> Dev {
        let s = self.scale;
        if !self.transformed() {
            return Dev { l: Linear::scale(s), frac: (0.0, 0.0), int: self.origin_dev.get() };
        }
        let frames = self.frames.borrow();
        // The offsets pushed before any transform are whole device pixels, added last.
        let lead = frames.iter().take_while(|f| matches!(f, TFrame::Offset { .. }));
        let mut int = (0, 0);
        let mut n = 0;
        for f in lead {
            if let TFrame::Offset { dev, .. } = f {
                int = (int.0 + dev.0, int.1 + dev.1);
            }
            n += 1;
        }
        let mut m = Affine::IDENTITY;
        for f in frames.iter().skip(n) {
            m *= match f {
                TFrame::Offset { dip, .. } => Affine::translate((dip.0 as f64, dip.1 as f64)),
                TFrame::Transform(t) => *t,
            };
        }
        let [a, b, c, d, e, f] = m.as_coeffs();
        let s64 = s as f64;
        Dev {
            l: Linear { a: (a * s64) as f32, b: (b * s64) as f32, c: (c * s64) as f32, d: (d * s64) as f32 },
            frac: (e * s64, f * s64),
            int,
        }
    }

    /// The device bounding box of a local rect.
    fn dev_box(&self, r: &Rect) -> [f64; 4] {
        let d = self.dev();
        let pts = [(r.left, r.top), (r.right, r.top), (r.left, r.bottom), (r.right, r.bottom)];
        let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
        for (x, y) in pts {
            let (dx, dy) = d.map(x, y);
            b = [b[0].min(dx), b[1].min(dy), b[2].max(dx), b[3].max(dy)];
        }
        b
    }

    fn touch(&self, rect: &Rect) {
        let mut scopes = self.extents.borrow_mut();
        if scopes.is_empty() {
            return;
        }
        let (ox, oy) = self.origin.get();
        let r = rect.offset(ox, oy);
        let clips = self.clips.borrow();
        for scope in scopes.iter_mut() {
            let mut v = r;
            for c in clips.iter().skip(scope.clip_depth) {
                v = v.intersection(c);
            }
            if v.is_empty() {
                continue;
            }
            scope.reach = Some(match scope.reach {
                Some((x, y)) => (x.max(v.right), y.max(v.bottom)),
                None => (v.right, v.bottom),
            });
        }
    }

    // ── Clips, layers and ops ───────────────────────────────────────────────

    /// The box ops are currently cut to (the surface, or the open layer's bounds).
    fn layer_box(&self) -> IRect {
        self.layer_bounds.borrow().last().copied().unwrap_or(IRect::EMPTY)
    }

    /// How a primitive covering device box `b` meets the clips in force.
    fn clip_use(&self, b: DevBox) -> ClipUse {
        if !(b[0] < b[2] && b[1] < b[3]) {
            return ClipUse::Skip;
        }
        let (w, h) = self.size;
        if b[2] <= 0.0 || b[3] <= 0.0 || b[0] >= w as f32 || b[1] >= h as f32 {
            return ClipUse::Skip;
        }
        let stack = self.clip_stack.borrow();
        let Some(top) = stack.last() else { return ClipUse::Free };
        let o = top.outer;
        if b[2] <= o[0] || b[3] <= o[1] || b[0] >= o[2] || b[1] >= o[3] {
            return ClipUse::Skip;
        }
        if let Some(i) = top.inner {
            if b[0] >= i[0] && b[1] >= i[1] && b[2] <= i[2] && b[3] <= i[3] {
                return ClipUse::Free;
            }
        }
        ClipUse::Masked { node: top.node, outer: o }
    }

    /// Records `kind`, whose ink lies in device box `ink`, through the clips in force.
    fn push_op(&self, ink: [f64; 4], kind: OpKind, hash: u64) {
        let b = [ink[0] as f32, ink[1] as f32, ink[2] as f32, ink[3] as f32];
        let mut bounds = pixel_box(ink);
        let (clip, clip_hash) = match self.clip_use(b) {
            ClipUse::Skip => return,
            ClipUse::Free => (0, 0),
            ClipUse::Masked { node, outer } => {
                bounds = bounds.intersect(&pixel_box([outer[0] as f64, outer[1] as f64, outer[2] as f64, outer[3] as f64]));
                (node + 1, self.list.borrow().clips[node as usize].hash)
            }
        };
        bounds = bounds.intersect(&self.layer_box());
        if bounds.is_empty() {
            return;
        }
        let hash = mix(&[hash, clip_hash, rect_bits(bounds)]);
        self.list.borrow_mut().ops.push(Op { bounds, clip, hash, kind });
    }

    /// A shape `geom` anchored at `anchor`, painted with `paint`.
    fn push_fill(&self, geom: Arc<Geometry>, anchor: (i64, i64), paint: Paint) {
        if geom.is_empty() {
            return;
        }
        if let Paint::Solid(c) = &paint {
            if c[3] == 0 {
                return;
            }
        }
        let pb = geom.pixel_box(anchor);
        let ink = [pb[0] as f64, pb[1] as f64, pb[2] as f64, pb[3] as f64];
        let hash = mix(&[2, geom.hash, anchor.0 as u64, anchor.1 as u64, paint.hash()]);
        self.push_op(ink, OpKind::Fill { geom, anchor, paint }, hash);
    }

    /// A whole-pixel rectangle painted with `paint`.
    fn push_rect(&self, rect: IRect, paint: Paint) {
        if rect.is_empty() {
            return;
        }
        if let Paint::Solid(c) = &paint {
            if c[3] == 0 {
                return;
            }
        }
        let hash = mix(&[3, rect_bits(rect), paint.hash()]);
        self.push_op([rect.x0 as f64, rect.y0 as f64, rect.x1 as f64, rect.y1 as f64], OpKind::Rect { rect, paint }, hash);
    }

    fn push_clip_node(&self, shape: ClipShape, outer: DevBox, inner: Option<DevBox>) {
        let mut stack = self.clip_stack.borrow_mut();
        let mut list = self.list.borrow_mut();
        let parent = stack.last().map(|e| e.node);
        let parent_node = parent.map(|p| &list.clips[p as usize]);
        let parent_aligned = match parent_node {
            None => Some(IRect::new(i32::MIN / 2, i32::MIN / 2, i32::MAX / 2, i32::MAX / 2)),
            Some(p) => p.aligned,
        };
        let aligned = match (&shape, parent_aligned) {
            (ClipShape::Rect(r), Some(pa)) => Some(r.intersect(&pa)),
            _ => None,
        };
        let shape_hash = match &shape {
            ClipShape::Rect(r) => mix(&[10, rect_bits(*r)]),
            ClipShape::Shape(g, a) => mix(&[11, g.hash, a.0 as u64, a.1 as u64]),
        };
        let hash = mix(&[shape_hash, parent_node.map_or(0, |p| p.hash)]);
        list.clips.push(ClipNode { parent: parent.map_or(0, |p| p + 1), shape, aligned, hash });
        let node = (list.clips.len() - 1) as u32;
        let (outer, inner) = match stack.last() {
            Some(prev) => {
                let o = intersect(outer, prev.outer);
                let i = match (inner, prev.inner) {
                    (Some(a), Some(b)) => Some(intersect(a, b)).filter(|i| i[0] < i[2] && i[1] < i[3]),
                    _ => None,
                };
                (o, i)
            }
            None => (outer, inner),
        };
        stack.push(ClipEntry { node, outer, inner });
    }

    fn pop_clip_shape(&self) {
        let _ = self.clip_stack.borrow_mut().pop();
    }

    /// A clip of device box `b` (a `PushAxisAlignedClip`).
    fn push_clip_box(&self, b: [f64; 4]) {
        let outer = [b[0] as f32, b[1] as f32, b[2] as f32, b[3] as f32];
        if b.iter().all(|v| integral(*v)) {
            let r = IRect::from_i64([b[0] as i64, b[1] as i64, b[2] as i64, b[3] as i64]);
            let inner = (r.x0 < r.x1 && r.y0 < r.y1).then_some(outer);
            self.push_clip_node(ClipShape::Rect(r), outer, inner);
            return;
        }
        let inner = [outer[0].ceil(), outer[1].ceil(), outer[2].floor(), outer[3].floor()];
        let inner = (inner[0] < inner[2] && inner[1] < inner[3]).then_some(inner);
        let (x0, y0) = (b[0], b[1]);
        let anchor = (geom::to_fixed(x0), geom::to_fixed(y0));
        let g = Arc::new(geom::rect((b[2] - x0) as f32, (b[3] - y0) as f32, Linear::scale(1.0)));
        self.push_clip_node(ClipShape::Shape(g, anchor), outer, inner);
    }

    /// A clip through the shape `geom` anchored at `anchor`.
    fn push_clip_geom(&self, geom: Arc<Geometry>, anchor: (i64, i64)) {
        if geom.is_empty() {
            self.push_clip_node(ClipShape::Rect(IRect::EMPTY), [0.0; 4], None);
            return;
        }
        let pb = geom.pixel_box(anchor);
        let outer = [pb[0] as f32, pb[1] as f32, pb[2] as f32, pb[3] as f32];
        self.push_clip_node(ClipShape::Shape(geom, anchor), outer, None);
    }

    /// The device box of the clips in force (the surface when none).
    fn clip_box(&self) -> IRect {
        let (w, h) = self.size;
        let full = IRect::new(0, 0, w as i32, h as i32);
        match self.clip_stack.borrow().last() {
            Some(c) => full.intersect(&pixel_box([c.outer[0] as f64, c.outer[1] as f64, c.outer[2] as f64, c.outer[3] as f64])),
            None => full,
        }
    }

    // ── Shapes ──────────────────────────────────────────────────────────────

    /// The flattened rounded rect `w` x `h` (radius `radius`, filled, or stroked `width` wide) under
    /// the current linear map, cached.
    fn rrect_geom(&self, dev: &Dev, w: f32, h: f32, radius: f32, width: f32) -> Option<Arc<Geometry>> {
        let key = GeomKey::RRect { w: w.to_bits(), h: h.to_bits(), r: radius.to_bits(), width: width.to_bits(), l: dev.l.bits() };
        let l = dev.l;
        self.ctx.geometry(key, || {
            let path = rounded_path(&Rect::new(0.0, 0.0, w, h), radius)?;
            if width > 0.0 {
                let stroke = Stroke { width, ..Stroke::default() };
                let outline = path.stroke(&stroke, l.max_scale().max(0.01))?;
                Some(geom::from_path(&outline, l, false))
            } else if radius <= 0.0 {
                Some(geom::rect(w, h, l))
            } else {
                Some(geom::from_path(&path, l, false))
            }
        })
    }

    /// Fills `rect` (local DIP, already snapped) with rounded corners.
    fn fill_rounded_raw(&self, rect: &Rect, radius: f32, color: &Color) {
        if rect.is_empty() {
            return;
        }
        let rgba = premul8(color);
        if rgba[3] == 0 {
            return;
        }
        let dev = self.dev();
        if radius <= 0.0 && dev.axis_aligned() {
            let b = self.dev_box(rect);
            if b.iter().all(|v| integral(*v)) {
                let _profile = self.ctx.scope("fill_fast");
                self.push_rect(IRect::from_i64([b[0] as i64, b[1] as i64, b[2] as i64, b[3] as i64]), Paint::Solid(rgba));
                return;
            }
        }
        let Some(g) = self.rrect_geom(&dev, rect.width(), rect.height(), radius, 0.0) else { return };
        self.push_fill(g, dev.anchor(rect.left, rect.top), Paint::Solid(rgba));
    }

    /// A path (local DIP, anchored at the local origin) filled or stroked with `brush`.
    fn record_path(&self, path: &tiny_skia::Path, even_odd: bool, stroke: Option<&Stroke>, brush: &Brush) {
        let dev = self.dev();
        let Some(paint) = self.paint_of(brush, &dev) else { return };
        let stroke_key = stroke.map_or(0, stroke_hash);
        let key = GeomKey::Path { hash: path_hash(path), stroke: stroke_key, even_odd, l: dev.l.bits() };
        let l = dev.l;
        let g = self.ctx.geometry(key, || match stroke {
            Some(s) => stroked(path, s, l),
            None => Some(geom::from_path(path, l, even_odd)),
        });
        if let Some(g) = g {
            self.push_fill(g, dev.anchor(0.0, 0.0), paint);
        }
    }

    /// The paint of `brush` through the device mapping.
    fn paint_of(&self, brush: &Brush, dev: &Dev) -> Option<Paint> {
        match crate::gradient::resolve(brush, dev.affine())? {
            crate::gradient::Resolved::Solid(c) => Some(Paint::Solid(premul8(&c))),
            crate::gradient::Resolved::Gradient(g) => Some(Paint::Gradient(Arc::new(g))),
        }
    }

    // ── Text ────────────────────────────────────────────────────────────────

    fn draw_text(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color, align: TextAlign, ellipsis: bool) {
        let _profile = self.ctx.scope("text");
        if &*format.family == kubuno_drive_desktop_app_controls::text_formats::ICON_FAMILY {
            self.draw_icon_glyphs(text, rect, format, color, align);
            return;
        }
        if text.is_empty() {
            return;
        }
        let r = self.snap(rect);
        let box_w = r.width().max(0.0);
        let shaped = self.ctx.shape(text, format, box_w, r.height().max(0.0), ellipsis);
        // DWRITE_PARAGRAPH_ALIGNMENT_CENTER: the block of lines is centred in the box.
        let top = r.top + (r.height() - shaped.height) / 2.0;
        let rtl = crate::text::is_rtl(format);
        self.draw_shaped(&shaped, r.left, top, box_w, align, rtl, &[*color], None);
    }

    /// Draws `shaped` with its block's top-left at (`left`, `top`) in a box `box_w` wide, each line
    /// aligned in it; `colours[b]` is the colour of runs with brush `b` (`gradient`, when given,
    /// paints the default brush's runs instead).
    #[allow(clippy::too_many_arguments)]
    fn draw_shaped(&self, shaped: &Shaped, left: f32, top: f32, box_w: f32, align: TextAlign, rtl: bool, colours: &[Color], gradient: Option<&Brush>) {
        let align = match (align, rtl) {
            (TextAlign::Leading, true) => TextAlign::Trailing,
            (TextAlign::Trailing, true) => TextAlign::Leading,
            (a, _) => a,
        };
        let dx_of = |advance: f32| match align {
            TextAlign::Leading | TextAlign::Justified => 0.0,
            TextAlign::Center => (box_w - advance) / 2.0,
            TextAlign::Trailing => box_w - advance,
        };
        // The extent: what the text covers (the box of its lines, as DirectWrite's metrics say).
        let block_dx = shaped.lines.iter().map(|l| dx_of(l.advance)).fold(f32::MAX, f32::min);
        let block_dx = if block_dx == f32::MAX { dx_of(shaped.width) } else { block_dx };
        self.touch(&Rect::new(left + block_dx, top, left + block_dx + shaped.width, top + shaped.height));

        let dev = self.dev();
        // The fast path: glyph masks from the cache at device positions. It needs a translation and
        // a uniform positive scale (no rotation, no shear).
        let l = dev.l;
        let simple = l.b == 0.0 && l.c == 0.0 && l.a > 0.0 && (l.a - l.d).abs() < 1e-6 * l.a.abs().max(1.0);
        let colour_of = |brush: RunBrush| colours.get(brush as usize).or_else(|| colours.first()).copied().unwrap_or(Color::BLACK);
        let gradient_paint = gradient.and_then(|b| self.paint_of(b, &dev));

        for line in &shaped.lines {
            let dx = dx_of(line.advance);
            for run in &line.runs {
                let colour = colour_of(run.brush);
                let use_gradient = run.brush == 0 && gradient_paint.is_some();
                if use_gradient {
                    // A gradient brush: the outlines as shapes.
                    let Some(paint) = gradient_paint.clone() else { continue };
                    for g in &run.glyphs {
                        let Some(path) = crate::glyphs::outline(run.font.data.data(), run.font.index, g.id, run.size, &run.coords, run.skew) else {
                            continue;
                        };
                        let geom = Arc::new(geom::from_path(&path, l, false));
                        self.push_fill(geom, dev.anchor(left + dx + g.x, top + g.y), paint.clone());
                    }
                } else {
                    let rgba = premul8(&colour);
                    if rgba[3] != 0 {
                        self.glyph_run(run, &dev, simple, left + dx, top, rgba);
                    }
                }
                for d in &run.decorations {
                    let bar = Rect::new(left + dx + d.x0, top + d.top, left + dx + d.x1, top + d.top + d.thickness);
                    let paint = match (use_gradient, &gradient_paint) {
                        (true, Some(p)) => p.clone(),
                        _ => Paint::Solid(premul8(&colour)),
                    };
                    self.bar(&bar, &dev, paint);
                }
            }
        }
    }

    /// One run's glyph masks, placed on the device grid, as one op.
    fn glyph_run(&self, run: &ShapedRun, dev: &Dev, simple: bool, left: f32, top: f32, rgba: [u8; 4]) {
        let mut glyphs = Vec::with_capacity(run.glyphs.len());
        // Colour glyphs (emoji) are placed as images of their own: the text colour must not tint them.
        let mut colour_glyphs: Vec<(Image, i32, i32)> = Vec::new();
        let mut ink = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
        let mut h = Fx::default();
        {
            let mut cache = self.ctx.glyphs.borrow_mut();
            let (ix, iy) = dev.int;
            for g in &run.glyphs {
                let placed = if simple {
                    let k = dev.l.a;
                    let ppem = run.size * k;
                    let (x, y) = (k * (left + g.x) + dev.frac.0 as f32, k * (top + g.y) + dev.frac.1 as f32);
                    // Baselines on whole device pixels, as Direct2D snaps text vertically.
                    let baseline = libm::roundf(y) as i32 + iy;
                    let xq = libm::roundf(x * SUBPIXEL_STEPS) / SUBPIXEL_STEPS;
                    let xi = libm::floorf(xq);
                    let phase = ((xq - xi) * SUBPIXEL_STEPS) as u8;
                    if let Some(cg) = self.ctx.color_glyphs.borrow_mut().get(run.font.data.id(), run.font.data.data(), run.font.index, g.id, ppem, phase, &run.coords, rgba) {
                        colour_glyphs.push((cg.image, xi as i32 + ix + cg.left, baseline + cg.top));
                        continue;
                    }
                    let Some(m) = cache.get(run.font.data.id(), run.font.data.data(), run.font.index, g.id, ppem, phase, &run.coords, run.skew) else {
                        continue;
                    };
                    let (px, py) = (xi as i32 + ix + m.left, baseline + m.top);
                    PlacedGlyph { mask: m, x: px, y: py }
                } else {
                    // Rotated, sheared or unequally scaled text: masks cached per transform.
                    let (rx, ry) = dev.rel(left + g.x, top + g.y);
                    let (rx, ry) = (rx as f32, ry as f32);
                    let (xq, yq) = (libm::roundf(rx * SUBPIXEL_STEPS) / SUBPIXEL_STEPS, libm::roundf(ry * SUBPIXEL_STEPS) / SUBPIXEL_STEPS);
                    let (xi, yi) = (libm::floorf(xq), libm::floorf(yq));
                    let phase = (((xq - xi) * SUBPIXEL_STEPS) as u8, ((yq - yi) * SUBPIXEL_STEPS) as u8);
                    let l = dev.l;
                    let matrix = [l.a, l.b, l.c, l.d];
                    let Some(m) = cache.get_transformed(run.font.data.id(), run.font.data.data(), run.font.index, g.id, run.size, &run.coords, run.skew, matrix, phase)
                    else {
                        continue;
                    };
                    let (px, py) = (xi as i32 + ix + m.left, yi as i32 + iy + m.top);
                    PlacedGlyph { mask: m, x: px, y: py }
                };
                let m = &placed.mask;
                ink = [
                    ink[0].min(placed.x as f64),
                    ink[1].min(placed.y as f64),
                    ink[2].max((placed.x + m.width as i32) as f64),
                    ink[3].max((placed.y + m.height as i32) as f64),
                ];
                h.add(m.hash);
                h.add(((placed.x as u32 as u64) << 32) | placed.y as u32 as u64);
                glyphs.push(placed);
            }
        }
        for (image, x, y) in colour_glyphs {
            let ink = [x as f64, y as f64, (x + image.width() as i32) as f64, (y + image.height() as i32) as f64];
            let hash = mix(&[8, image.id(), x as u32 as u64, y as u32 as u64, rgba[3] as u64]);
            self.push_op(ink, OpKind::Image { image, x, y, opacity: rgba[3] }, hash);
        }
        if glyphs.is_empty() {
            return;
        }
        let hash = mix(&[4, h.finish(), u32::from_le_bytes(rgba) as u64]);
        self.push_op(ink, OpKind::Glyphs { glyphs: glyphs.into_boxed_slice(), rgba }, hash);
    }

    /// A bar (an underline, a strikethrough) in local DIP.
    fn bar(&self, bar: &Rect, dev: &Dev, paint: Paint) {
        if bar.is_empty() {
            return;
        }
        if dev.axis_aligned() {
            let b = self.dev_box(bar);
            if b.iter().all(|v| integral(*v)) {
                self.push_rect(IRect::from_i64([b[0] as i64, b[1] as i64, b[2] as i64, b[3] as i64]), paint);
                return;
            }
        }
        if let Some(g) = self.rrect_geom(dev, bar.width(), bar.height(), 0.0, 0.0) {
            self.push_fill(g, dev.anchor(bar.left, bar.top), paint);
        }
    }

    /// The Segoe Fluent Icons glyphs a few controls still draw as text: the portable backend has no
    /// such font and draws the matching vector icon instead, `format.size` DIP square.
    fn draw_icon_glyphs(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color, align: TextAlign) {
        let size = format.size;
        let names: Vec<&'static str> = text.chars().filter_map(fluent_glyph_icon).collect();
        if names.is_empty() {
            return;
        }
        let total = size * names.len() as f32;
        let x0 = match align {
            TextAlign::Leading | TextAlign::Justified => rect.left,
            TextAlign::Center => (rect.left + rect.right) / 2.0 - total / 2.0,
            TextAlign::Trailing => rect.right - total,
        };
        for (i, name) in names.into_iter().enumerate() {
            let left = x0 + size * i as f32;
            let cell = Rect::new(left, rect.top, left + size, rect.bottom);
            self.vector_icon(name, &cell, size, color);
        }
    }

    // ── Vector icons ────────────────────────────────────────────────────────

    fn vector(&self, name: &'static str, rect: &Rect, size: f32, base: Color, pick: &dyn Fn(LayerRole, f32, Option<Color>) -> Color) {
        let _profile = self.ctx.scope("icon");
        // A resource image with a drawing per theme or per size: the one for this paint.
        let dark = self.theme.mode == kubuno_drive_desktop_app_controls::themes::ThemeMode::Dark;
        let name = kubuno_drive_desktop_app_controls::icon_source::variant(name, dark, size);
        let spec = kubuno_drive_desktop_app_controls::icon_source::parse(name);
        if spec.is_image() {
            self.icon_image(name, rect, size, base);
            return;
        }
        let (name, size) = (spec.source, spec.size.map_or(size, |(w, h)| w.min(h)));
        let tint = spec.tint.and_then(|t| crate::images::tint_color(t, self.theme));
        let mut icons = self.ctx.icons.borrow_mut();
        let Some((layers, viewbox)) = icons.get_layers(name) else { return };
        let k = size / viewbox;
        let left = self.px((rect.left + rect.right) / 2.0 - size / 2.0);
        let top = self.px((rect.top + rect.bottom) / 2.0 - size / 2.0);
        self.touch(&Rect::new(left, top, left + size, top + size));
        let (flip, shift) = if spec.mirror { (-1.0, size) } else { (1.0, 0.0) };
        let dev = self.dev();
        for (index, layer) in layers.iter().enumerate() {
            let [a, b, c, d, e, f] = layer.transform;
            // Design units -> DIP (scale k, placement, mirror), then the device mapping.
            let icon = Linear { a: flip * a * k, b: b * k, c: flip * c * k, d: d * k };
            let l = Linear {
                a: dev.l.a * icon.a + dev.l.c * icon.b,
                b: dev.l.b * icon.a + dev.l.d * icon.b,
                c: dev.l.a * icon.c + dev.l.c * icon.d,
                d: dev.l.b * icon.c + dev.l.d * icon.d,
            };
            let anchor = dev.anchor(flip * e * k + shift + left, f * k + top);
            let colour = match tint {
                Some(t) => Color { a: t.a * layer.opacity, ..t },
                None => pick(layer.role, layer.opacity, layer.color),
            };
            let rgba = premul8(&colour);
            if rgba[3] == 0 {
                continue;
            }
            let even_odd = matches!(layer.fill_rule, GfxFillRule::EvenOdd);
            let stroke = layer.stroke;
            let key = GeomKey::Icon { name, layer: index as u32, stroke: stroke.map_or(0, f32::to_bits), even_odd, l: l.bits() };
            let g = self.ctx.geometry(key, || {
                let mut paths = self.ctx.icon_paths.borrow_mut();
                let path = paths.entry((name, index)).or_insert_with(|| to_sk_path(layer.path.elements().iter().copied())).as_ref()?.clone();
                match stroke {
                    Some(width) => {
                        let s = Stroke { width, line_cap: LineCap::Round, line_join: LineJoin::Round, miter_limit: 10.0, dash: None };
                        stroked(&path, &s, l)
                    }
                    None => Some(geom::from_path(&path, l, even_odd)),
                }
            });
            if let Some(g) = g {
                self.push_fill(g, anchor, Paint::Solid(rgba));
            }
        }
    }

    /// An icon given as an image file (`icon_source`: a path, a size, a tint, a mirror): decoded (an
    /// SVG rendered) at the device size it covers and drawn 1:1, centred in `rect`.
    fn icon_image(&self, name: &str, rect: &Rect, size: f32, base: Color) {
        let spec = kubuno_drive_desktop_app_controls::icon_source::parse(name);
        let (bw, bh) = spec.size.unwrap_or((size, size));
        let s = self.scale;
        let (pw, ph) = ((bw * s).round().max(1.0) as u32, (bh * s).round().max(1.0) as u32);
        // On the pixel grid, so the rendered pixels map one to one (the Direct2D placement).
        let (cx, cy) = ((rect.left + rect.right) / 2.0, (rect.top + rect.bottom) / 2.0);
        let left = ((cx * s) - pw as f32 / 2.0).round() / s;
        let top = ((cy * s) - ph as f32 / 2.0).round() / s;
        let dest = Rect::new(left, top, left + pw as f32 / s, top + ph as f32 / s);
        let Some(image) = self.ctx.images.borrow_mut().icon(name, pw, ph, base, spec.tint.is_some(), self.theme) else { return };
        self.touch(&dest);
        // The image is the icon as it shows: in `base`, its opacity included (the hook renders it so).
        let opacity = 1.0;
        let whole = Rect::new(0.0, 0.0, image.size_dip().0, image.size_dip().1);
        self.draw_image_into(&image, &dest, Some(&whole), opacity, None, Quality::Bicubic);
    }

    /// The web's layered `box-shadow`: the limit of the Direct2D ring recipe, per pixel (`shadow`).
    pub fn draw_layered_shadow(&self, rect: &Rect, radius: f32, layers: &[ShadowLayer], colour: (f32, f32, f32)) {
        let _profile = self.ctx.scope("shadow");
        self.touch(rect);
        let s = self.scale;
        let dev = self.dev();
        // In DIP relative to the whole-pixel origin: the rect (or, under a pushed transform, its
        // translation and scale).
        let (r, radius, layers): (Rect, f32, std::borrow::Cow<[ShadowLayer]>) = if !self.transformed() {
            (*rect, radius, std::borrow::Cow::Borrowed(layers))
        } else {
            let k = (dev.l.a as f64).hypot(dev.l.b as f64) as f32 / s;
            let (x0, y0) = dev.rel(rect.left, rect.top);
            let (x1, y1) = dev.rel(rect.right, rect.bottom);
            let (x0, y0, x1, y1) = (x0 as f32 / s, y0 as f32 / s, x1 as f32 / s, y1 as f32 / s);
            let r = Rect::new(x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1));
            let scaled: Vec<ShadowLayer> = layers.iter().map(|l| ShadowLayer { dy: l.dy * k, blur: l.blur * k, spread: l.spread * k, opacity: l.opacity }).collect();
            (r, radius * k, std::borrow::Cow::Owned(scaled))
        };
        let Some((key, (bx, by))) = crate::shadow::key(&r, radius, &layers, s) else { return };
        let map = {
            let mut cache = self.ctx.shadows.borrow_mut();
            match cache.get(&key) {
                Some(m) => m.clone(),
                None => {
                    let m = Arc::new(crate::shadow::build(&key));
                    let bytes = m.bytes();
                    cache.insert(key, m.clone(), bytes);
                    m
                }
            }
        };
        let (x, y) = (bx + dev.int.0 + map.dx, by + dev.int.1 + map.dy);
        let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        let rgb = [q(colour.0), q(colour.1), q(colour.2)];
        let ink = [x as f64, y as f64, (x + map.width) as f64, (y + map.height) as f64];
        let hash = mix(&[5, map.hash, x as u32 as u64, y as u32 as u64, ((rgb[0] as u64) << 16) | ((rgb[1] as u64) << 8) | rgb[2] as u64]);
        self.push_op(ink, OpKind::Shadow { map, x, y, rgb }, hash);
    }

    // ── Images ──────────────────────────────────────────────────────────────

    /// Draws `image` (its `src` part, in the image's DIP - Direct2D's convention for a source
    /// rectangle - or all of it) stretched into `dest`, after `extra` (applied to `dest`).
    fn draw_image_into(&self, image: &Image, dest: &Rect, src: Option<&Rect>, opacity: f32, extra: Option<&Affine>, quality: Quality) {
        let _profile = self.ctx.scope("image");
        let (iw, ih) = (image.width(), image.height());
        if iw == 0 || ih == 0 || dest.is_empty() || opacity <= 0.0 {
            return;
        }
        let (kx, ky) = (image.dpi().0 / 96.0, image.dpi().1 / 96.0);
        let (sl, st, sr, sb) = match src {
            Some(r) => (r.left * kx, r.top * ky, r.right * kx, r.bottom * ky),
            None => (0.0, 0.0, iw as f32, ih as f32),
        };
        if sr <= sl || sb <= st {
            return;
        }
        let mut dev = self.dev();
        if let Some(t) = extra {
            // The extra transform applies to local coordinates before the device mapping.
            let [a, b, c, d, e, f] = t.as_coeffs();
            let l = dev.l;
            let (ea, eb, ec, ed) = (a as f32, b as f32, c as f32, d as f32);
            let (tx, ty) = dev.rel(e as f32, f as f32);
            dev = Dev {
                l: Linear { a: l.a * ea + l.c * eb, b: l.b * ea + l.d * eb, c: l.a * ec + l.c * ed, d: l.b * ec + l.d * ed },
                frac: (tx, ty),
                int: dev.int,
            };
        }
        // Image pixels -> local DIP.
        let fx = ((dest.right - dest.left) / (sr - sl)) as f64;
        let fy = ((dest.bottom - dest.top) / (sb - st)) as f64;
        let fit = [fx, 0.0, 0.0, fy, dest.left as f64 - sl as f64 * fx, dest.top as f64 - st as f64 * fy];
        let full = compose(fit, dev.affine());
        let opacity8 = libm::roundf(opacity.clamp(0.0, 1.0) * 255.0) as u8;
        // A 1:1, axis-aligned, pixel-aligned draw is a plain copy.
        if full[0] == 1.0 && full[1] == 0.0 && full[2] == 0.0 && full[3] == 1.0 && integral(full[4]) && integral(full[5]) {
            let b = self.dev_box(dest);
            let (x, y) = (full[4] as i32, full[5] as i32);
            let crop = pixel_box(b);
            let ink = [crop.x0 as f64, crop.y0 as f64, crop.x1 as f64, crop.y1 as f64];
            let hash = mix(&[6, image.id(), x as u32 as u64, y as u32 as u64, opacity8 as u64]);
            self.push_op(ink, OpKind::Image { image: image.clone(), x, y, opacity: opacity8 }, hash);
            return;
        }
        let Some(inv) = invert(full) else { return };
        let paint = Paint::Image(Arc::new(ImagePaint::new(image.clone(), inv, quality, opacity8)));
        let key = GeomKey::RRect { w: dest.width().to_bits(), h: dest.height().to_bits(), r: 0, width: 0, l: dev.l.bits() };
        let l = dev.l;
        let (w, h) = (dest.width(), dest.height());
        if let Some(g) = self.ctx.geometry(key, || Some(geom::rect(w, h, l))) {
            self.push_fill(g, dev.anchor(dest.left, dest.top), paint);
        }
    }

    /// Draws premultiplied pixels 1:1 with their top-left corner at device pixel (`x`, `y`) - a
    /// part rasterised by the system at the exact device size (a themed control part).
    pub fn draw_device_pixels(&self, image: &Image, x: i32, y: i32) {
        let ink = [x as f64, y as f64, (x + image.width() as i32) as f64, (y + image.height() as i32) as f64];
        let hash = mix(&[7, image.id(), x as u32 as u64, y as u32 as u64]);
        self.push_op(ink, OpKind::Image { image: image.clone(), x, y, opacity: 255 }, hash);
    }

    /// The current origin (DIP), for callers placing device-exact content (`draw_device_pixels`).
    pub fn device_origin(&self) -> (f32, f32) {
        self.origin.get()
    }

    /// Whether a Canvas v2 transform is in force (device-exact helpers then do not apply).
    pub fn has_transform(&self) -> bool {
        self.transformed()
    }
}

impl Drop for RasterCanvas<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Composes two affine maps: `first`, then `then` (a, b, c, d, e, f).
fn compose(first: [f64; 6], then: [f64; 6]) -> [f64; 6] {
    let [a1, b1, c1, d1, e1, f1] = first;
    let [a2, b2, c2, d2, e2, f2] = then;
    [
        a2 * a1 + c2 * b1,
        b2 * a1 + d2 * b1,
        a2 * c1 + c2 * d1,
        b2 * c1 + d2 * d1,
        a2 * e1 + c2 * f1 + e2,
        b2 * e1 + d2 * f1 + f2,
    ]
}

fn invert(m: [f64; 6]) -> Option<[f64; 6]> {
    let [a, b, c, d, e, f] = m;
    let det = a * d - b * c;
    if det == 0.0 || !det.is_finite() {
        return None;
    }
    Some([d / det, -b / det, -c / det, a / det, (c * f - d * e) / det, (b * e - a * f) / det])
}

/// The intersection of two boxes.
fn intersect(a: DevBox, b: DevBox) -> DevBox {
    [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]
}

/// A rounded rect (or a rectangle) as a tiny-skia path, in local units.
fn rounded_path(rect: &Rect, radius: f32) -> Option<tiny_skia::Path> {
    if rect.is_empty() {
        return None;
    }
    if radius <= 0.0 {
        return tiny_skia::Rect::from_ltrb(rect.left, rect.top, rect.right, rect.bottom).map(PathBuilder::from_rect);
    }
    let rr = kurbo::RoundedRect::from_rect(rect.to_kurbo(), radius as f64);
    to_sk_path(rr.path_elements(SHAPE_TOLERANCE))
}

/// The outline of `path` stroked with `stroke` (dashes first), flattened through `l`.
fn stroked(path: &tiny_skia::Path, stroke: &Stroke, l: Linear) -> Option<Geometry> {
    let res = l.max_scale().max(0.01);
    let dashed;
    let path = match &stroke.dash {
        Some(d) => {
            dashed = path.dash(d, res)?;
            &dashed
        }
        None => path,
    };
    // A zero width is a hairline: one device pixel.
    let mut s = stroke.clone();
    if s.width <= 0.0 {
        s.width = 1.0 / res;
    }
    s.dash = None;
    let outline = path.stroke(&s, res)?;
    Some(geom::from_path(&outline, l, false))
}

fn stroke_hash(s: &Stroke) -> u64 {
    let mut h = Fx::default();
    s.width.to_bits().hash(&mut h);
    s.miter_limit.to_bits().hash(&mut h);
    (s.line_cap as u8).hash(&mut h);
    (s.line_join as u8).hash(&mut h);
    if let Some(d) = &s.dash {
        // tiny-skia keeps the dash array private: its Debug form carries it.
        format!("{d:?}").hash(&mut h);
    }
    h.finish() | 1
}

/// A content hash of a path's points and verbs.
fn path_hash(p: &tiny_skia::Path) -> u64 {
    let mut h = Fx::default();
    for seg in p.segments() {
        match seg {
            tiny_skia::PathSegment::MoveTo(a) => [0, a.x.to_bits(), a.y.to_bits()].hash(&mut h),
            tiny_skia::PathSegment::LineTo(a) => [1, a.x.to_bits(), a.y.to_bits()].hash(&mut h),
            tiny_skia::PathSegment::QuadTo(a, b) => [2, a.x.to_bits(), a.y.to_bits(), b.x.to_bits(), b.y.to_bits()].hash(&mut h),
            tiny_skia::PathSegment::CubicTo(a, b, c) => {
                [3, a.x.to_bits(), a.y.to_bits(), b.x.to_bits(), b.y.to_bits(), c.x.to_bits(), c.y.to_bits()].hash(&mut h)
            }
            tiny_skia::PathSegment::Close => 4u32.hash(&mut h),
        }
    }
    h.finish()
}

impl Canvas for RasterCanvas<'_> {
    fn theme(&self) -> &Theme {
        self.theme
    }

    fn formats(&self) -> &TextFormats {
        self.formats
    }

    fn scale(&self) -> f32 {
        self.scale
    }

    fn fill_rounded(&self, rect: &Rect, radius: f32, color: &Color) {
        let _profile = self.ctx.scope("fill_rounded");
        self.touch(rect);
        self.fill_rounded_raw(&self.snap(rect), radius, color);
    }

    fn fill_top_rounded(&self, rect: &Rect, radius: f32, color: &Color) {
        self.touch(rect);
        let r = self.snap(rect);
        let radius = radius.min(r.width() / 2.0).min(r.height() / 2.0);
        if radius <= 0.5 {
            self.fill_rounded_raw(&r, 0.0, color);
            return;
        }
        let rgba = premul8(color);
        if rgba[3] == 0 || r.is_empty() {
            return;
        }
        let dev = self.dev();
        let (w, h) = (r.width(), r.height());
        let key = GeomKey::TopRRect { w: w.to_bits(), h: h.to_bits(), r: radius.to_bits(), l: dev.l.bits() };
        let l = dev.l;
        let g = self.ctx.geometry(key, || {
            let rad = radius as f64;
            let (l0, t, rr, b) = (0.0, 0.0, w as f64, h as f64);
            let mut p = kurbo::BezPath::new();
            p.move_to((l0 + rad, t));
            p.line_to((rr - rad, t));
            kurbo::Arc::new((rr - rad, t + rad), (rad, rad), -std::f64::consts::FRAC_PI_2, std::f64::consts::FRAC_PI_2, 0.0)
                .to_cubic_beziers(SHAPE_TOLERANCE, |a, b2, c| p.curve_to(a, b2, c));
            p.line_to((rr, b));
            p.line_to((l0, b));
            p.line_to((l0, t + rad));
            kurbo::Arc::new((l0 + rad, t + rad), (rad, rad), std::f64::consts::PI, std::f64::consts::FRAC_PI_2, 0.0)
                .to_cubic_beziers(SHAPE_TOLERANCE, |a, b2, c| p.curve_to(a, b2, c));
            p.close_path();
            to_sk_path(p.elements().iter().copied()).map(|path| geom::from_path(&path, l, false))
        });
        if let Some(g) = g {
            self.push_fill(g, dev.anchor(r.left, r.top), Paint::Solid(rgba));
        }
    }

    fn fill_triangle(&self, a: (f32, f32), b: (f32, f32), c: (f32, f32), color: &Color) {
        self.touch(&Rect::new(a.0.min(b.0).min(c.0), a.1.min(b.1).min(c.1), a.0.max(b.0).max(c.0), a.1.max(b.1).max(c.1)));
        let mut pb = PathBuilder::new();
        pb.move_to(self.px(a.0), self.px(a.1));
        pb.line_to(self.px(b.0), self.px(b.1));
        pb.line_to(self.px(c.0), self.px(c.1));
        pb.close();
        if let Some(path) = pb.finish() {
            self.record_path(&path, false, None, &Brush::Solid(*color));
        }
    }

    fn stroke_arc(&self, centre: (f32, f32), radius: f32, start: f32, sweep: f32, width: f32, color: &Color) {
        let _profile = self.ctx.scope("arc");
        if radius <= 0.0 || width <= 0.0 || sweep == 0.0 {
            return;
        }
        let pad = radius + width / 2.0;
        self.touch(&Rect::new(centre.0 - pad, centre.1 - pad, centre.0 + pad, centre.1 + pad));
        let rgba = premul8(color);
        if rgba[3] == 0 {
            return;
        }
        let sweep = sweep.clamp(-std::f32::consts::TAU, std::f32::consts::TAU);
        let dev = self.dev();
        let key = GeomKey::Arc { r: radius.to_bits(), start: start.to_bits(), sweep: sweep.to_bits(), width: width.to_bits(), l: dev.l.bits() };
        let l = dev.l;
        let g = self.ctx.geometry(key, || {
            let arc = kurbo::Arc::new((0.0, 0.0), (radius as f64, radius as f64), start as f64, sweep as f64, 0.0);
            let mut p = kurbo::BezPath::new();
            p.move_to(arc.center + kurbo::Vec2::from_angle(arc.start_angle) * arc.radii.x);
            arc.to_cubic_beziers(SHAPE_TOLERANCE, |a, b, c| p.curve_to(a, b, c));
            let path = to_sk_path(p.elements().iter().copied())?;
            let stroke = Stroke { width, line_cap: LineCap::Round, line_join: LineJoin::Round, miter_limit: 10.0, dash: None };
            stroked(&path, &stroke, l)
        });
        if let Some(g) = g {
            self.push_fill(g, dev.anchor(centre.0, centre.1), Paint::Solid(rgba));
        }
    }

    fn stroke_rounded(&self, rect: &Rect, radius: f32, color: &Color) {
        let _profile = self.ctx.scope("stroke_rounded");
        self.touch(rect);
        let s = self.scale;
        let snapped = Rect::new(
            self.px_center(rect.left),
            self.px_center(rect.top),
            self.px_center(rect.right - 1.0 / s),
            self.px_center(rect.bottom - 1.0 / s),
        );
        let rgba = premul8(color);
        if rgba[3] == 0 {
            return;
        }
        let dev = self.dev();
        if snapped.width() <= 0.0 || snapped.height() <= 0.0 {
            // A one-pixel line given as a flat rect: Direct2D strokes the degenerate rectangle, i.e.
            // a band one pixel thick reaching half a pixel past both ends.
            let h = 0.5 / s;
            let band = Rect::new(snapped.left - h, snapped.top - h, snapped.right.max(snapped.left) + h, snapped.bottom.max(snapped.top) + h);
            self.bar(&band, &dev, Paint::Solid(rgba));
            return;
        }
        if let Some(g) = self.rrect_geom(&dev, snapped.width(), snapped.height(), radius, 1.0 / s) {
            self.push_fill(g, dev.anchor(snapped.left, snapped.top), Paint::Solid(rgba));
        }
    }

    fn stroke_rounded_w(&self, rect: &Rect, radius: f32, color: &Color, width: f32) {
        let _profile = self.ctx.scope("stroke_rounded");
        self.touch(rect);
        // Drawn INWARD: the stroke straddles the path, so the rect is inset by half the width to
        // keep the border inside the shape (the Direct2D painter's rule, unsnapped).
        let half = width / 2.0;
        let inner = Rect::new(rect.left + half, rect.top + half, rect.right - half, rect.bottom - half);
        if inner.width() < 0.0 || inner.height() < 0.0 {
            return;
        }
        let rgba = premul8(color);
        if rgba[3] == 0 {
            return;
        }
        let dev = self.dev();
        if inner.width() == 0.0 || inner.height() == 0.0 {
            // Direct2D strokes a degenerate rectangle as a line `width` thick: a filled band.
            self.bar(&inner.inflate(half, half), &dev, Paint::Solid(rgba));
            return;
        }
        if let Some(g) = self.rrect_geom(&dev, inner.width(), inner.height(), (radius - half).max(0.0), width) {
            self.push_fill(g, dev.anchor(inner.left, inner.top), Paint::Solid(rgba));
        }
    }

    fn text(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color, centered: bool) {
        let align = if centered { TextAlign::Center } else { TextAlign::Leading };
        self.draw_text(text, rect, format, color, align, false);
    }

    fn text_aligned(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color, alignment: TextAlign) {
        self.draw_text(text, rect, format, color, alignment, false);
    }

    fn text_ellipsis(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color) {
        self.draw_text(text, rect, format, color, TextAlign::Leading, true);
    }

    fn text_ellipsis_center(&self, text: &str, rect: &Rect, format: &TextFormat, color: &Color) {
        self.draw_text(text, rect, format, color, TextAlign::Center, true);
    }

    fn image(&self, image: &Image, rect: &Rect, size: f32) {
        self.image_alpha(image, rect, size, 1.0);
    }

    fn image_alpha(&self, image: &Image, rect: &Rect, size: f32, alpha: f32) {
        let s = self.scale;
        let size_px = (size * s).round();
        let cx = (rect.left + rect.right) / 2.0;
        let cy = (rect.top + rect.bottom) / 2.0;
        let left = ((cx * s) - size_px / 2.0).round() / s;
        let top = ((cy * s) - size_px / 2.0).round() / s;
        let dest = Rect::new(left, top, left + size_px / s, top + size_px / s);
        self.touch(&dest);
        // The whole bitmap stretched into the square (Direct2D's DrawBitmap without a source rect).
        let whole = Rect::new(0.0, 0.0, image.size_dip().0, image.size_dip().1);
        self.draw_image_into(image, &dest, Some(&whole), alpha, None, Quality::Bicubic);
    }

    fn vector_icon(&self, name: &'static str, rect: &Rect, size: f32, color: &Color) {
        let color = *color;
        self.vector(name, rect, size, color, &move |_, opacity, fixed| fixed.unwrap_or(Color { a: color.a * opacity, ..color }));
    }

    fn vector_icon_layered(&self, name: &'static str, rect: &Rect, size: f32, fg: &Color, accent: &Color) {
        let (fg, accent) = (*fg, *accent);
        self.vector(name, rect, size, fg, &move |role, opacity, fixed| {
            if let Some(c) = fixed {
                return c;
            }
            let base = match role {
                LayerRole::Accent => accent,
                LayerRole::AccentContrast => Color::WHITE,
                _ => fg,
            };
            Color { a: base.a * opacity, ..base }
        });
    }

    fn measure(&self, text: &str, format: &TextFormat) -> f32 {
        self.ctx.measure(text, format)
    }

    fn draw_card_shadow(&self, rect: &Rect, radius: f32) {
        use kubuno_drive_desktop_app_controls::themes::shape::{SHADOW_GREY, SHADOW_MENU};
        self.draw_layered_shadow(rect, radius, &SHADOW_MENU, SHADOW_GREY);
    }

    fn draw_shadow(&self, rect: &Rect, radius: f32, layers: &[ShadowLayer], colour: (f32, f32, f32)) {
        self.draw_layered_shadow(rect, radius, layers, colour);
    }

    fn erase_rounded(&self, rect: &Rect, radius: f32) {
        let r = self.snap(rect);
        if r.is_empty() {
            return;
        }
        let dev = self.dev();
        if let Some(g) = self.rrect_geom(&dev, r.width(), r.height(), radius, 0.0) {
            self.push_fill(g, dev.anchor(r.left, r.top), Paint::Erase);
        }
    }

    fn push_clip(&self, rect: &Rect) {
        let (ox, oy) = self.origin.get();
        self.clips.borrow_mut().push(rect.offset(ox, oy));
        // `PushAxisAlignedClip`: the rect in the current transform, its device bounding box.
        self.push_clip_box(self.dev_box(rect));
    }

    fn pop_clip(&self) {
        let _ = self.clips.borrow_mut().pop();
        self.pop_clip_shape();
    }

    fn push_clip_rounded(&self, rect: &Rect, radius: f32) {
        let (ox, oy) = self.origin.get();
        self.clips.borrow_mut().push(rect.offset(ox, oy));
        let r = self.snap(rect);
        if r.is_empty() {
            self.push_clip_node(ClipShape::Rect(IRect::EMPTY), [0.0; 4], None);
            return;
        }
        let dev = self.dev();
        if radius <= 0.0 && dev.axis_aligned() {
            self.push_clip_box(self.dev_box(&r));
            return;
        }
        match self.rrect_geom(&dev, r.width(), r.height(), radius, 0.0) {
            Some(g) => self.push_clip_geom(g, dev.anchor(r.left, r.top)),
            None => self.push_clip_node(ClipShape::Rect(IRect::EMPTY), [0.0; 4], None),
        }
    }

    fn pop_clip_rounded(&self) {
        self.pop_clip();
    }

    fn current_bg(&self) -> Color {
        self.bg_stack.borrow().last().copied().unwrap_or(self.ground.get())
    }

    fn push_bg(&self, colour: Color) {
        self.bg_stack.borrow_mut().push(colour);
    }

    fn pop_bg(&self) {
        let _ = self.bg_stack.borrow_mut().pop();
    }

    fn push_offset(&self, dx: f32, dy: f32) {
        let s = self.scale;
        let (ddx, ddy) = (libm::roundf(dx * s) as i32, libm::roundf(dy * s) as i32);
        let (dx, dy) = (self.px(dx), self.px(dy));
        let prev = self.origin.get();
        let prev_dev = self.origin_dev.get();
        self.offsets.borrow_mut().push((prev, prev_dev));
        self.frames.borrow_mut().push(TFrame::Offset { dip: (dx, dy), dev: (ddx, ddy) });
        self.origin.set((prev.0 + dx, prev.1 + dy));
        self.origin_dev.set((prev_dev.0 + ddx, prev_dev.1 + ddy));
        if let Some(f) = self.on_offset {
            f(dx, dy);
        }
    }

    fn pop_offset(&self) {
        if let Some((prev, prev_dev)) = self.offsets.borrow_mut().pop() {
            let now = self.origin.get();
            {
                let mut frames = self.frames.borrow_mut();
                if let Some(i) = frames.iter().rposition(|f| matches!(f, TFrame::Offset { .. })) {
                    frames.remove(i);
                }
            }
            self.origin.set(prev);
            self.origin_dev.set(prev_dev);
            if let Some(f) = self.on_offset {
                f(prev.0 - now.0, prev.1 - now.1);
            }
        }
    }

    fn begin_extent(&self) {
        let clip_depth = self.clips.borrow().len();
        self.extents.borrow_mut().push(ExtentScope { origin: self.origin.get(), clip_depth, reach: None });
    }

    fn end_extent(&self) -> Option<(f32, f32)> {
        let scope = self.extents.borrow_mut().pop()?;
        scope.reach.map(|(x, y)| (x - scope.origin.0, y - scope.origin.1))
    }

    // ── Canvas v2 ───────────────────────────────────────────────────────────

    fn push_transform(&self, transform: &Affine) {
        self.frames.borrow_mut().push(TFrame::Transform(*transform));
        self.transforms.set(self.transforms.get() + 1);
    }

    fn pop_transform(&self) {
        let mut frames = self.frames.borrow_mut();
        if let Some(i) = frames.iter().rposition(|f| matches!(f, TFrame::Transform(..))) {
            frames.remove(i);
            self.transforms.set(self.transforms.get().saturating_sub(1));
        }
    }

    fn push_layer(&self, opacity: f32, clip: Option<&Path>) {
        let opacity = opacity.clamp(0.0, 1.0);
        let clip_path = clip.and_then(|p| to_sk_path(p.elements().iter().copied()));
        let dev = self.dev();
        let clip_geom = clip_path.as_ref().and_then(|p| {
            let key = GeomKey::Path { hash: path_hash(p), stroke: 0, even_odd: false, l: dev.l.bits() };
            let l = dev.l;
            self.ctx.geometry(key, || Some(geom::from_path(p, l, false)))
        });
        let anchor = dev.anchor(0.0, 0.0);
        if opacity >= 1.0 {
            // An opaque layer only clips: the same pixels as compositing it, without the buffer.
            let kind = match (clip_geom, clip) {
                (Some(g), _) => {
                    self.push_clip_geom(g, anchor);
                    LayerKind::Clip
                }
                // A clip path with no area clips everything out.
                (None, Some(_)) => {
                    self.push_clip_node(ClipShape::Rect(IRect::EMPTY), [0.0; 4], None);
                    LayerKind::Clip
                }
                (None, None) => LayerKind::None,
            };
            self.layer_kinds.borrow_mut().push(kind);
            return;
        }
        let _profile = self.ctx.scope("layer");
        let mut bounds = match (&clip_geom, clip) {
            (Some(g), _) => IRect::from_i64(g.pixel_box(anchor)),
            (None, Some(_)) => IRect::EMPTY,
            (None, None) => IRect::new(0, 0, self.size.0 as i32, self.size.1 as i32),
        };
        bounds = bounds.intersect(&self.clip_box()).intersect(&self.layer_box());
        let opacity8 = libm::roundf(opacity * 255.0) as u8;
        let ops_before = self.list.borrow().ops.len();
        if !bounds.is_empty() {
            let hash = mix(&[8, opacity8 as u64, clip_geom.as_ref().map_or(0, |g| g.hash), anchor.0 as u64, anchor.1 as u64]);
            let ink = [bounds.x0 as f64, bounds.y0 as f64, bounds.x1 as f64, bounds.y1 as f64];
            self.push_op(ink, OpKind::PushLayer { opacity: opacity8, clip: clip_geom.map(|g| (g, anchor)) }, hash);
        }
        let pushed = (self.list.borrow().ops.len() > ops_before).then_some(ops_before);
        let layer_bounds = match pushed {
            Some(i) => self.list.borrow().ops[i].bounds,
            None => IRect::EMPTY,
        };
        self.layer_bounds.borrow_mut().push(layer_bounds);
        self.layer_kinds.borrow_mut().push(LayerKind::Opacity { push: pushed });
    }

    fn pop_layer(&self) {
        let Some(kind) = self.layer_kinds.borrow_mut().pop() else { return };
        match kind {
            LayerKind::None => {}
            LayerKind::Clip => self.pop_clip_shape(),
            LayerKind::Opacity { push } => {
                let _ = self.layer_bounds.borrow_mut().pop();
                let Some(i) = push else { return };
                let mut list = self.list.borrow_mut();
                if list.ops.len() == i + 1 {
                    // Nothing was drawn in the layer.
                    list.ops.pop();
                    return;
                }
                // The layer only covers what was drawn in it: its push and pop are cut to the
                // content's bounds, so tiles the content does not reach neither composite nor hash it.
                let content = list.ops[i + 1..].iter().fold(IRect::EMPTY, |acc, o| acc.union(&o.bounds));
                let (bounds, clip, hash) = {
                    let p = &mut list.ops[i];
                    p.bounds = p.bounds.intersect(&content);
                    p.hash = mix(&[p.hash, rect_bits(p.bounds)]);
                    (p.bounds, p.clip, p.hash)
                };
                list.ops.push(Op { bounds, clip, hash: mix(&[9, hash]), kind: OpKind::PopLayer });
            }
        }
    }

    fn fill_path(&self, path: &Path, fill_rule: GfxFillRule, brush: &Brush) {
        let _profile = self.ctx.scope("path");
        let b = path.bounding_box();
        self.touch(&Rect::new(b.x0 as f32, b.y0 as f32, b.x1 as f32, b.y1 as f32));
        let Some(sk) = to_sk_path(path.elements().iter().copied()) else { return };
        self.record_path(&sk, matches!(fill_rule, GfxFillRule::EvenOdd), None, brush);
    }

    fn stroke_path(&self, path: &Path, pen: &Pen, brush: &Brush) {
        let _profile = self.ctx.scope("path");
        let b = path.bounding_box();
        let h = pen.width / 2.0;
        self.touch(&Rect::new(b.x0 as f32 - h, b.y0 as f32 - h, b.x1 as f32 + h, b.y1 as f32 + h));
        let Some(sk) = to_sk_path(path.elements().iter().copied()) else { return };
        let stroke = crate::paint::pen_stroke(pen);
        self.record_path(&sk, false, Some(&stroke), brush);
    }

    fn draw_image(&self, image: &Image, dest: &Rect, src: Option<&Rect>, opacity: f32, transform: Option<&Affine>) {
        self.touch(dest);
        let whole;
        let src = match src {
            Some(r) => Some(r),
            None => {
                whole = Rect::new(0.0, 0.0, image.size_dip().0, image.size_dip().1);
                Some(&whole)
            }
        };
        self.draw_image_into(image, dest, src, opacity, transform, Quality::Bicubic);
    }

    fn draw_text_layout(&self, layout: &TextLayout, origin: Point, brush: &Brush) {
        let _profile = self.ctx.scope("text");
        if layout.text.is_empty() {
            return;
        }
        let shaped = self.ctx.shape_rich(layout);
        let top = match layout.paragraph_align {
            ParagraphAlign::Near => origin.y,
            ParagraphAlign::Center => origin.y + (layout.max_height - shaped.height) / 2.0,
            ParagraphAlign::Far => origin.y + layout.max_height - shaped.height,
        };
        let mut colours = Vec::with_capacity(layout.runs.len() + 1);
        let (base, gradient) = match brush {
            Brush::Solid(c) => (*c, None),
            other => (crate::paint::representative(other), Some(other)),
        };
        colours.push(base);
        colours.extend(layout.runs.iter().map(|r| r.color.unwrap_or(base)));
        // A box as wide as the text when the layout has none (an unbounded width).
        let box_w = if layout.max_width.is_finite() && layout.max_width < 1.0e6 { layout.max_width } else { shaped.width };
        let rtl = crate::text::is_rtl(&layout.format);
        self.draw_shaped(&shaped, origin.x, top, box_w, layout.align, rtl, &colours, gradient);
    }

    fn measure_text(&self, text: &str, format: &TextFormat) -> TextMetrics {
        self.ctx.measure_text(text, format)
    }

    fn measure_text_layout(&self, layout: &TextLayout) -> (f32, f32, f32) {
        if layout.text.is_empty() {
            return (0.0, 0.0, 0.0);
        }
        let shaped = self.ctx.shape_rich(layout);
        (shaped.width, shaped.full_width, shaped.height)
    }

    fn has_canvas_v2(&self) -> bool {
        true
    }

    fn note_drawn(&self, rect: &Rect) {
        self.touch(rect);
    }
}

/// The vector icon drawn for a Segoe Fluent Icons code point (the 16 glyph uses of the framework,
/// PORTABLE-DESKTOP.md 4.6: icons become vector paths, Lucide ISC).
pub fn fluent_glyph_icon(ch: char) -> Option<&'static str> {
    Some(match ch {
        '\u{E70D}' => "ChevronDown",
        '\u{E70E}' => "ChevronUp",
        '\u{E76B}' => "ChevronLeft",
        '\u{E76C}' => "ChevronRight",
        '\u{E712}' => "MoreHorizontal",
        '\u{E894}' | '\u{E711}' | '\u{E8BB}' => "X",
        '\u{E710}' => "Plus",
        '\u{E921}' => "Minus",
        '\u{E922}' => "Square",
        _ => return None,
    })
}

/// Clip masks rasterised so far (one per clip and rasterised region that needs one).
pub fn clip_masks_built() -> u64 {
    crate::tiles::masks_built()
}

/// `layout` with its text trimmed to the longest prefix that, with "…" appended (DirectWrite's
/// character trimming), fits its box: on one line within `max_width` (no wrap), or within
/// `max_height` (wrapped lines, at least one).
fn trim_with_ellipsis(engine: &mut TextEngine, layout: &TextLayout, width: Option<f32>, wraps: bool) -> TextLayout {
    const ELLIPSIS: &str = "\u{2026}";
    let text = &layout.text;
    let bounds: Vec<usize> = text.char_indices().map(|(i, _)| i).skip(1).chain(std::iter::once(text.len())).collect();
    let candidate = |n: usize| {
        let prefix = if n == 0 { "" } else { text[..bounds[n - 1]].trim_end() };
        let mut l = layout.clone();
        l.text = format!("{prefix}{ELLIPSIS}");
        let cut = prefix.len();
        // The runs keep their ranges over the prefix; the ellipsis takes the style of the text before it.
        for r in &mut l.runs {
            if r.range.end >= cut && r.range.start < cut {
                r.range.end = cut + ELLIPSIS.len();
            }
        }
        l.runs.retain(|r| r.range.start < l.text.len());
        l
    };
    let fits = |engine: &mut TextEngine, l: &TextLayout| {
        let built = engine.layout_rich(l, width);
        if wraps {
            built.len() <= 1 || shaped_height(engine, &built) <= layout.max_height + 0.01
        } else {
            built.full_width() <= layout.max_width
        }
    };
    // Binary search over char boundaries: the extent grows with the prefix.
    let (mut lo, mut hi) = (0usize, bounds.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fits(engine, &candidate(mid)) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    // Not even "…" fits on one line (a button whose padding leaves no room for its glyph): like
    // DirectWrite's character trimming, keep the first character rather than draw a lone ellipsis
    // in place of the text ("‹" must not become "…").
    if lo == 0 && !wraps && !fits(engine, &candidate(0)) {
        let mut l = layout.clone();
        let first = bounds.first().copied().unwrap_or(0);
        l.text.truncate(first);
        l.runs.retain(|r| r.range.start < first);
        for r in &mut l.runs {
            r.range.end = r.range.end.min(first);
        }
        return l;
    }
    candidate(lo)
}

/// A kurbo path (DIP) as a tiny-skia path.
pub(crate) fn to_sk_path(elements: impl Iterator<Item = kurbo::PathEl>) -> Option<tiny_skia::Path> {
    let mut pb = PathBuilder::new();
    for el in elements {
        match el {
            kurbo::PathEl::MoveTo(p) => pb.move_to(p.x as f32, p.y as f32),
            kurbo::PathEl::LineTo(p) => pb.line_to(p.x as f32, p.y as f32),
            kurbo::PathEl::QuadTo(a, b) => pb.quad_to(a.x as f32, a.y as f32, b.x as f32, b.y as f32),
            kurbo::PathEl::CurveTo(a, b, c) => pb.cubic_to(a.x as f32, a.y as f32, b.x as f32, b.y as f32, c.x as f32, c.y as f32),
            kurbo::PathEl::ClosePath => pb.close(),
        }
    }
    pb.finish()
}


#[cfg(test)]
mod ellipsis_tests {
    use super::*;

    /// Glyph count of every run of `shaped`.
    fn glyphs(shaped: &Shaped) -> usize {
        shaped.lines.iter().flat_map(|l| &l.runs).map(|r| r.glyphs.len()).sum()
    }

    /// Text that fits its box (a box exactly as wide as it measures) is never trimmed.
    #[test]
    fn text_that_fits_its_measured_width_is_not_ellipsized() {
        let ctx = RasterContext::new();
        let format = TextFormat::new("Segoe UI Variable Text", 13.5, 400);
        for text in ["‹", "›", "Aujourd'hui", "Ajouter un lien", "Nouveau planning"] {
            let width = ctx.measure(text, &format);
            let full = ctx.shape(text, &format, width, 20.0, false);
            let fitted = ctx.shape(text, &format, width, 20.0, true);
            assert_eq!(glyphs(&fitted), glyphs(&full), "{text:?} trimmed in a box of {width}");
        }
    }

    /// A single glyph in a box too narrow even for "…" (a toolbar's "‹" / "›" button whose padding
    /// leaves no room) is still drawn, like DirectWrite's character trimming: never reduced to "…".
    #[test]
    fn a_lone_glyph_in_a_zero_width_box_is_kept() {
        let ctx = RasterContext::new();
        let format = TextFormat::new("Segoe UI Variable Text", 13.5, 400);
        let glyph = ctx.shape("‹", &format, 100.0, 20.0, false);
        for width in [0.0, 1.0, 3.0] {
            let shaped = ctx.shape("‹", &format, width, 20.0, true);
            assert_eq!(glyphs(&shaped), 1, "box of {width}");
            assert_eq!(shaped.full_width, glyph.full_width, "box of {width}: the glyph, not an ellipsis");
        }
        // A longer text in a box too narrow for the ellipsis keeps its first character.
        let word = ctx.shape("Aujourd'hui", &format, 0.0, 20.0, true);
        assert_eq!(glyphs(&word), 1);
        // A box with room for "…" still shows the ellipsis, after as many characters as fit.
        let ellipsis = ctx.shape("Aujourd'hui", &format, 40.0, 20.0, true);
        assert!(glyphs(&ellipsis) > 2 && glyphs(&ellipsis) < 11, "{}", glyphs(&ellipsis));
        assert!(ellipsis.full_width <= 40.0);
    }
}

#[cfg(test)]
mod emoji_tests {
    use super::*;

    /// Draws `text` in `colour` on white at 32 DIP; the premultiplied RGBA pixels.
    fn draw(text: &str, colour: Color) -> Vec<u8> {
        let ctx = RasterContext::new();
        let theme = Theme::light();
        let formats = TextFormats::new(None);
        let mut pixmap = Pixmap::new(96, 64).expect("pixmap");
        {
            let canvas = RasterCanvas::new(&ctx, &mut pixmap, 1.0, &theme, &formats);
            canvas.clear(Color::WHITE);
            let format = TextFormat::new("Segoe UI Variable Text", 32.0, 400);
            canvas.draw_text(text, &Rect::new(8.0, 8.0, 88.0, 56.0), &format, &colour, TextAlign::Leading, false);
        }
        pixmap.data().to_vec()
    }

    /// The most saturated pixel's channel spread (max - min of r, g, b).
    fn max_chroma(px: &[u8]) -> u8 {
        px.as_chunks::<4>().0.iter().map(|p| p[0].max(p[1]).max(p[2]) - p[0].min(p[1]).min(p[2])).max().unwrap_or(0)
    }

    /// The system emoji font is only on Windows (and some Linux); without it there is nothing to test.
    fn has_emoji_font() -> bool {
        std::path::Path::new("C:/Windows/Fonts/seguiemj.ttf").exists()
    }

    /// An emoji is drawn in its own colours, whatever the text colour, and text stays monochrome.
    #[test]
    fn emoji_are_drawn_in_colour_and_not_tinted() {
        if !has_emoji_font() {
            return;
        }
        let black = draw("\u{1F44B}", Color::BLACK);
        let blue = draw("\u{1F44B}", Color { r: 0.0, g: 0.0, b: 1.0, a: 1.0 });
        assert!(max_chroma(&black) > 40, "the emoji is coloured, chroma {}", max_chroma(&black));
        assert_eq!(black, blue, "the text colour does not tint a colour glyph");
        assert_eq!(draw("\u{1F44B}", Color::BLACK), black, "deterministic");
        // Plain text in black stays grey.
        assert_eq!(max_chroma(&draw("Ag", Color::BLACK)), 0);
    }
}

#[cfg(test)]
mod emoji_line_tests {
    use super::*;

    /// An emoji in a line (drawn from a colour font on the systems that have one, else from the text face) never
    /// makes the line taller, and a line of text keeps the same height with or without it.
    #[test]
    fn an_emoji_does_not_change_the_line_height() {
        let ctx = RasterContext::new();
        let theme = Theme::light();
        let formats = TextFormats::new(None);
        let mut pixmap = Pixmap::new(16, 16).expect("pixmap");
        let canvas = RasterCanvas::new(&ctx, &mut pixmap, 1.0, &theme, &formats);
        let format = TextFormat::new("Segoe UI Variable Text", 14.0, 400);
        let plain = canvas.measure_text("Parfait, on se voit", &format);
        let with_emoji = canvas.measure_text("Parfait, on se voit \u{1F44D}", &format);
        assert_eq!(plain.height, with_emoji.height);
        assert!(with_emoji.width > plain.width);
    }
}
