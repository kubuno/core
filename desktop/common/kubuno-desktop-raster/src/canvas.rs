//! The portable [`Canvas`]: tiny-skia rasterisation into a CPU pixmap.
//!
//! Its geometry follows the Direct2D painter line by line (same pixel snapping, same rounded-rect
//! semantics, same shadow rings, same text box rules: vertically centred line box, baseline on a
//! device pixel, `widthIncludingTrailingWhitespace` measurement, character ellipsis), so the two
//! backends agree on every box; only the rasteriser and the font differ.
//!
//! State kept like the Direct2D canvases keep it:
//!
//! * **Transforms**: the scroll offsets (`push_offset`, a pure translation snapped to device
//!   pixels) and the Canvas v2 transforms (`push_transform`), composed innermost first as
//!   `d2d_v2::TransformStack` does. Pixel snapping happens in the current (local) coordinates,
//!   before the transform, exactly as Direct2D snaps the values it is given.
//! * **Clips**: each clip is a device-space shape; its mask (the intersection with every clip below
//!   it) is only rasterised when a primitive actually crosses its edge - a primitive wholly inside
//!   the clip's inner box is drawn unmasked, one wholly outside is skipped.
//! * **Layers** (`push_layer`): an opacity layer is a transparent pixmap of the surface's size,
//!   composited on `pop_layer` through its clip mask; a fully opaque layer is just a clip.

use std::cell::{Cell, OnceCell, Ref, RefCell, RefMut};
use std::collections::HashMap;
use std::rc::Rc;

use kubuno_desktop_gfx::{
    Affine, Brush, Color, FillRule as GfxFillRule, Image, ParagraphAlign, Path, Pen, Point, RectExt, TextAlign, TextFormat,
    TextLayout, TextMetrics, WordWrap,
};
use kubuno_drive_desktop_app_controls::themes::shape::ShadowLayer;
use kubuno_drive_desktop_app_controls::{Canvas, LayerRole, Rect, TextFormats, Theme, VectorIcons};
use kurbo::Shape;
use tiny_skia::{BlendMode, FillRule, LineCap, LineJoin, Mask, Paint, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform};

use crate::glyphs::{GlyphCache, SUBPIXEL_STEPS};
use crate::text::{RunBrush, TextEngine};

/// Curve flattening tolerance of the shapes built here, in DIP (kurbo arcs to cubics).
const SHAPE_TOLERANCE: f64 = 0.01;

/// Shaped rich layouts kept between frames (Documents repaints the same runs every frame).
const RICH_CACHE_LIMIT: usize = 4096;

/// What survives from one frame to the next: the text engine (fonts, shaping scratch, measurements),
/// the glyph masks, and the parsed icon paths. One per window (or per thread).
pub struct RasterContext {
    text: RefCell<TextEngine>,
    glyphs: RefCell<GlyphCache>,
    icons: RefCell<VectorIcons>,
    icon_paths: RefCell<HashMap<(&'static str, usize), Option<tiny_skia::Path>>>,
    shadows: RefCell<crate::shadow::ShadowCache>,
    /// Shaped text by (text, format, box width bits, box height bits, ellipsis): a repainted label is
    /// only blended.
    shaped: RefCell<HashMap<ShapeKey, Rc<Shaped>>>,
    /// Shaped multi-run layouts by content hash (the full value is compared on a hit).
    rich: RefCell<HashMap<u64, Vec<RichEntry>>>,
    rich_count: Cell<usize>,
    /// Decoded image files (icons drawn from a file, `Graphics` images), by path and pixel size.
    pub(crate) images: RefCell<crate::images::ImageFiles>,
    /// Pixmaps of finished layers, reused by the next ones (cleared on reuse).
    layer_pool: RefCell<Vec<(Pixmap, Option<DevBox>)>>,
    /// Time spent per primitive kind (calls, ms), when `KUBUNO_RASTER_PROFILE` is set.
    profile: Option<RefCell<HashMap<&'static str, (u64, f64)>>>,
}

/// A shaped multi-run layout with the value it was shaped from.
type RichEntry = (TextLayout, Rc<Shaped>);
/// (text, format, box width bits, box height bits, ellipsis).
type ShapeKey = (String, TextFormat, u32, u32, bool);
/// Calls and milliseconds per primitive kind.
type Profile = HashMap<&'static str, (u64, f64)>;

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

impl RasterContext {
    pub fn new() -> Self {
        Self {
            text: RefCell::new(TextEngine::new()),
            glyphs: RefCell::new(GlyphCache::default()),
            icons: RefCell::new(VectorIcons::default()),
            icon_paths: RefCell::new(HashMap::new()),
            shadows: RefCell::new(Default::default()),
            shaped: RefCell::new(HashMap::new()),
            rich: RefCell::new(HashMap::new()),
            rich_count: Cell::new(0),
            images: RefCell::new(Default::default()),
            layer_pool: RefCell::new(Vec::new()),
            profile: std::env::var_os("KUBUNO_RASTER_PROFILE").map(|_| RefCell::new(HashMap::new())),
        }
    }

    fn scope(&self, name: &'static str) -> ProfileScope<'_> {
        ProfileScope { profile: self.profile.as_ref().map(|p| (p, name, std::time::Instant::now())) }
    }

    /// The accumulated profile (kind, calls, ms), largest first, and resets it.
    pub fn take_profile(&self) -> Vec<(&'static str, u64, f64)> {
        let Some(p) = &self.profile else { return Vec::new() };
        let mut v: Vec<_> = p.borrow_mut().drain().map(|(k, (n, ms))| (k, n, ms)).collect();
        v.sort_by(|a, b| b.2.total_cmp(&a.2));
        v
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
        if let Some(s) = self.shaped.borrow().get(&key) {
            return s.clone();
        }
        let rich = TextLayout { ellipsis, ..TextLayout::new(text, format.clone(), box_w, box_h) };
        let shaped = Rc::new(self.shape_layout(&rich));
        let mut cache = self.shaped.borrow_mut();
        if cache.len() >= 4096 {
            cache.clear();
        }
        cache.insert(key, shaped.clone());
        shaped
    }

    /// A multi-run layout shaped, cached by value.
    fn shape_rich(&self, layout: &TextLayout) -> Rc<Shaped> {
        let hash = layout_hash(layout);
        if let Some(found) = self.rich.borrow().get(&hash).and_then(|v| v.iter().find(|(l, _)| l == layout).map(|(_, s)| s.clone())) {
            return found;
        }
        let shaped = Rc::new(self.shape_layout(layout));
        let mut cache = self.rich.borrow_mut();
        if self.rich_count.get() >= RICH_CACHE_LIMIT {
            cache.clear();
            self.rich_count.set(0);
        }
        cache.entry(hash).or_default().push((layout.clone(), shaped.clone()));
        self.rich_count.set(self.rich_count.get() + 1);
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
        (g.hits, g.misses)
    }
}

/// A stable hash of a layout's value (the cache compares the full value on a hit).
fn layout_hash(l: &TextLayout) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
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
/// empty line.
fn line_box(engine: &mut TextEngine, line: &parley::Line<'_, RunBrush>, size: f32) -> (f32, f32) {
    let (mut ascent, mut descent, mut gap, mut any) = (0.0f32, 0.0f32, 0.0f32, false);
    for item in line.items() {
        let parley::PositionedLayoutItem::GlyphRun(run) = item else { continue };
        let m = engine.vertical_metrics(run.run().font());
        let s = run.run().font_size();
        ascent = ascent.max(m.ascent * s);
        descent = descent.max(m.descent * s);
        gap = gap.max(m.line_gap * s);
        any = true;
    }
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
        lines.push(ShapedLine { advance, top: line_top, height, runs });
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
    #[allow(dead_code)]
    top: f32,
    #[allow(dead_code)]
    height: f32,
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

/// One frame of the transform state (see `d2d_v2::TransformStack`).
enum TFrame {
    Offset(f32, f32),
    Transform(Affine),
}

/// A device-space bounding box: left, top, right, bottom (device pixels).
type DevBox = [f32; 4];

/// The shape of a clip, in device pixels.
enum ClipShape {
    /// An axis-aligned rectangle (anti-aliased at fractional edges, as `PushAxisAlignedClip` is).
    Rect(DevBox),
    /// Any path, filled anti-aliased with the given transform.
    Path(tiny_skia::Path, Transform),
}

struct ClipEntry {
    shape: ClipShape,
    /// Everything this clip and the ones below it let through lies inside `outer`.
    outer: DevBox,
    /// Everything inside `inner` is fully let through (no mask needed there).
    inner: Option<DevBox>,
    /// The intersection of this clip with all the ones below it, rasterised on demand.
    mask: OnceCell<Option<Mask>>,
    /// This clip and every one below it are rectangles on whole device pixels: together they are
    /// exactly `outer` (no mask is needed to clip a pixel-aligned rectangle fill).
    aligned: bool,
}

/// An open opacity layer.
struct Layer {
    pixmap: Pixmap,
    opacity: f32,
    clip: Option<Mask>,
    /// The device box the layer's content can occupy (its clip's box, the clips in force).
    bounds: DevBox,
    /// The device box drawn into so far (what is composited, and cleared before the pixmap is reused).
    drawn: Option<DevBox>,
}

/// What `push_layer` pushed: a real layer, or just a clip (an opaque layer).
enum LayerKind {
    Opacity,
    Clip,
    None,
}

/// How a primitive with given device bounds meets the clips in force.
enum ClipUse<'r> {
    /// Wholly outside: draw nothing.
    Skip,
    /// Wholly inside (or no clip): draw without a mask.
    Free,
    /// Crossing an edge: draw through this mask.
    Masked(Ref<'r, Mask>),
}

/// A paint pass into a pixmap. Coordinates are DIP; `scale` maps them to device pixels.
pub struct RasterCanvas<'a> {
    ctx: &'a RasterContext,
    root: RefCell<&'a mut Pixmap>,
    layers: RefCell<Vec<Layer>>,
    layer_kinds: RefCell<Vec<LayerKind>>,
    theme: &'a Theme,
    formats: &'a TextFormats,
    scale: f32,
    size: (u32, u32),
    bg_stack: RefCell<Vec<Color>>,
    ground: Cell<Color>,
    /// Sum of the pushed offsets (DIP, already snapped to device pixels).
    origin: Cell<(f32, f32)>,
    offsets: RefCell<Vec<(f32, f32)>>,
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
}

impl<'a> RasterCanvas<'a> {
    pub fn new(ctx: &'a RasterContext, pixmap: &'a mut Pixmap, scale: f32, theme: &'a Theme, formats: &'a TextFormats) -> Self {
        let size = (pixmap.width(), pixmap.height());
        Self {
            ctx,
            root: RefCell::new(pixmap),
            layers: RefCell::new(Vec::new()),
            layer_kinds: RefCell::new(Vec::new()),
            theme,
            formats,
            scale: scale.max(0.01),
            size,
            bg_stack: RefCell::new(Vec::new()),
            ground: Cell::new(theme.window_background),
            origin: Cell::new((0.0, 0.0)),
            offsets: RefCell::new(Vec::new()),
            frames: RefCell::new(Vec::new()),
            transforms: Cell::new(0),
            clips: RefCell::new(Vec::new()),
            clip_stack: RefCell::new(Vec::new()),
            extents: RefCell::new(Vec::new()),
            on_offset: None,
        }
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

    /// Fills the whole pixmap with `colour` (replacing what is there).
    pub fn clear(&self, colour: Color) {
        let _profile = self.ctx.scope("clear");
        let (w, h) = self.size;
        self.note_layer_bounds([0.0, 0.0, w as f32, h as f32]);
        self.target().fill(sk_color(&colour));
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

    /// Current (local) DIP -> surface DIP, when a transform is pushed (`None`: the pure translation
    /// by `origin`).
    fn local(&self) -> Option<Affine> {
        if !self.transformed() {
            return None;
        }
        let mut m = Affine::IDENTITY;
        for frame in self.frames.borrow().iter() {
            let f = match frame {
                TFrame::Offset(dx, dy) => Affine::translate((*dx as f64, *dy as f64)),
                TFrame::Transform(t) => *t,
            };
            m *= f;
        }
        Some(m)
    }

    /// Current (local) DIP -> device pixels.
    fn device(&self) -> Transform {
        match self.local() {
            None => {
                let (ox, oy) = self.origin.get();
                Transform::from_row(self.scale, 0.0, 0.0, self.scale, ox * self.scale, oy * self.scale)
            }
            Some(m) => {
                let [a, b, c, d, e, f] = m.as_coeffs();
                let s = self.scale;
                Transform::from_row(a as f32 * s, b as f32 * s, c as f32 * s, d as f32 * s, e as f32 * s, f as f32 * s)
            }
        }
    }

    /// The device bounding box of a local rect.
    fn dev_box(&self, r: &Rect) -> DevBox {
        let t = self.device();
        let pts = [(r.left, r.top), (r.right, r.top), (r.left, r.bottom), (r.right, r.bottom)];
        let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
        for (x, y) in pts {
            let (dx, dy) = (t.sx * x + t.kx * y + t.tx, t.ky * x + t.sy * y + t.ty);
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

    // ── Target, clips and layers ────────────────────────────────────────────

    /// The pixmap drawing goes to: the innermost open layer, else the surface.
    fn target(&self) -> RefMut<'_, Pixmap> {
        let layers = self.layers.borrow_mut();
        match RefMut::filter_map(layers, |l| l.last_mut().map(|l| &mut l.pixmap)) {
            Ok(p) => p,
            Err(_) => RefMut::map(self.root.borrow_mut(), |p| &mut **p),
        }
    }

    /// How a primitive covering device box `b` (anti-aliasing margin included by the caller) meets
    /// the clips in force.
    fn clip_use(&self, b: DevBox) -> ClipUse<'_> {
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
        match Ref::filter_map(stack, |s| combined_mask(s, s.len() - 1, w, h)) {
            Ok(m) => ClipUse::Masked(m),
            // The mask could not be built (no memory for it): draw nothing rather than unclipped.
            Err(_) => ClipUse::Skip,
        }
    }

    /// Records a layer's reach for its composite.
    fn note_layer_bounds(&self, b: DevBox) {
        if let Some(layer) = self.layers.borrow_mut().last_mut() {
            layer.drawn = Some(match layer.drawn {
                Some(d) => [d[0].min(b[0]), d[1].min(b[1]), d[2].max(b[2]), d[3].max(b[3])],
                None => b,
            });
        }
    }

    fn push_clip_shape(&self, shape: ClipShape) {
        let (outer, inner) = match &shape {
            ClipShape::Rect(r) => {
                let inner = [r[0].ceil(), r[1].ceil(), r[2].floor(), r[3].floor()];
                (*r, (inner[0] < inner[2] && inner[1] < inner[3]).then_some(inner))
            }
            ClipShape::Path(p, t) => {
                let b = p.bounds().transform(*t).map(|b| [b.left(), b.top(), b.right(), b.bottom()]).unwrap_or([0.0; 4]);
                (b, None)
            }
        };
        let integral = |v: f32| v.fract() == 0.0;
        let own_aligned = matches!(&shape, ClipShape::Rect(r) if r.iter().all(|v| integral(*v)));
        let mut stack = self.clip_stack.borrow_mut();
        let aligned = own_aligned && stack.last().is_none_or(|p| p.aligned);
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
        stack.push(ClipEntry { shape, outer, inner, mask: OnceCell::new(), aligned });
    }

    fn pop_clip_shape(&self) {
        let _ = self.clip_stack.borrow_mut().pop();
    }

    /// The device box of the clips in force (the surface when none).
    fn clip_box(&self) -> DevBox {
        let (w, h) = self.size;
        let full = [0.0, 0.0, w as f32, h as f32];
        self.clip_stack.borrow().last().map_or(full, |c| intersect(c.outer, full))
    }

    // ── Painting helpers ────────────────────────────────────────────────────

    /// Fills the device rectangle (`l`, `t`, `r`, `b`), on whole pixels, with an OPAQUE colour by
    /// writing the pixels directly - the same bytes tiny-skia writes, without its pipeline - when
    /// the clips in force are pixel-aligned rectangles too. `false` when it cannot (the caller then
    /// fills through tiny-skia).
    fn fill_rect_fast(&self, l: f32, t: f32, r: f32, b: f32, color: &Color) -> bool {
        if color.a < 1.0 || ![l, t, r, b].iter().all(|v| v.fract() == 0.0) {
            return false;
        }
        let (w, h) = self.size;
        let mut area = [l.max(0.0), t.max(0.0), r.min(w as f32), b.min(h as f32)];
        {
            let stack = self.clip_stack.borrow();
            if let Some(top) = stack.last() {
                if !top.aligned {
                    return false;
                }
                area = intersect(area, top.outer);
            }
        }
        let _profile = self.ctx.scope("fill_fast");
        let [x0, y0, x1, y1] = area.map(|v| v as i64);
        if x1 <= x0 || y1 <= y0 {
            return true;
        }
        let px = tiny_skia::Color::from_rgba(color.r.clamp(0.0, 1.0), color.g.clamp(0.0, 1.0), color.b.clamp(0.0, 1.0), 1.0)
            .map(|c| c.premultiply().to_color_u8())
            .map(|c| [c.red(), c.green(), c.blue(), c.alpha()]);
        let Some(px) = px else { return false };
        self.note_layer_bounds([x0 as f32, y0 as f32, x1 as f32, y1 as f32]);
        let mut target = self.target();
        let stride = target.width() as usize * 4;
        let data = target.data_mut();
        for y in y0 as usize..y1 as usize {
            let row = &mut data[y * stride + x0 as usize * 4..y * stride + x1 as usize * 4];
            for p in row.as_chunks_mut::<4>().0 {
                *p = px;
            }
        }
        true
    }

    fn paint_into(&self, b: DevBox, draw: impl FnOnce(&mut Pixmap, Option<&Mask>)) {
        let b = [b[0] - 1.0, b[1] - 1.0, b[2] + 1.0, b[3] + 1.0];
        match self.clip_use(b) {
            ClipUse::Skip => {}
            ClipUse::Free => {
                self.note_layer_bounds(b);
                draw(&mut self.target(), None);
            }
            ClipUse::Masked(m) => {
                self.note_layer_bounds(b);
                draw(&mut self.target(), Some(&m));
            }
        }
    }

    fn fill_with(&self, path: &tiny_skia::Path, paint: &Paint, transform: Transform, rule: FillRule) {
        let Some(b) = path.bounds().transform(transform) else { return };
        self.paint_into([b.left(), b.top(), b.right(), b.bottom()], |pm, mask| pm.fill_path(path, paint, rule, transform, mask));
    }

    fn fill(&self, path: &tiny_skia::Path, color: &Color, transform: Transform, rule: FillRule) {
        self.fill_with(path, &solid(color), transform, rule);
    }

    fn stroke_with(&self, path: &tiny_skia::Path, paint: &Paint, stroke: &Stroke, transform: Transform) {
        let Some(b) = path.bounds().transform(transform) else { return };
        // The pen's reach, in device pixels (the transform's largest stretch).
        let k = (transform.sx.hypot(transform.ky)).max(transform.kx.hypot(transform.sy));
        let pad = stroke.width * k * (if stroke.line_join == LineJoin::Miter { stroke.miter_limit.max(1.0) } else { 1.0 }) / 2.0 + 1.0;
        self.paint_into([b.left() - pad, b.top() - pad, b.right() + pad, b.bottom() + pad], |pm, mask| {
            pm.stroke_path(path, paint, stroke, transform, mask)
        });
    }

    fn stroke(&self, path: &tiny_skia::Path, color: &Color, stroke: &Stroke, transform: Transform) {
        self.stroke_with(path, &solid(color), stroke, transform);
    }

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

    fn fill_rounded_raw(&self, rect: &Rect, radius: f32, color: &Color) {
        // Large surfaces on the device grid (panels, cards): the straight middle band goes through
        // tiny-skia's rectangle blitter, only the two rounded caps through the path rasteriser.
        if !self.transformed() {
            let s = self.scale;
            let (ox, oy) = self.origin.get();
            let (l, t, r, b) = ((rect.left + ox) * s, (rect.top + oy) * s, (rect.right + ox) * s, (rect.bottom + oy) * s);
            if radius <= 0.0 && self.fill_rect_fast(l, t, r, b, color) {
                return;
            }
            let integral = [l, t, r, b].iter().all(|v| v.fract() == 0.0);
            if integral && (r - l) * (b - t) > 65_536.0 {
                let rp = (radius * s).min((r - l) / 2.0).min((b - t) / 2.0).max(0.0);
                let cap = rp.ceil();
                if b - t > 2.0 * cap {
                    let _profile = self.ctx.scope("fill_big");
                    if cap > 0.0 {
                        use std::f64::consts::{FRAC_PI_2, PI};
                        let (l, t, r, b, rp, cap) = (l as f64, t as f64, r as f64, b as f64, rp as f64, cap as f64);
                        // Each cap: the band edge (a pixel row) closed by the two corner arcs.
                        let caps = [
                            // Top: from the band edge up the left side, over both corners, down the right.
                            (t + cap, (l, t + rp), (l + rp, t + rp), PI, (r - rp, t + rp), -FRAC_PI_2, (r, t + cap)),
                            // Bottom: from the band edge down the right side, under both corners, up the left.
                            (b - cap, (r, b - rp), (r - rp, b - rp), 0.0, (l + rp, b - rp), FRAC_PI_2, (l, b - cap)),
                        ];
                        for (edge, side_a, centre_a, start_a, centre_b, start_b, side_b) in caps {
                            let mut p = kurbo::BezPath::new();
                            p.move_to((side_a.0, edge));
                            p.line_to(side_a);
                            kurbo::Arc::new(centre_a, (rp, rp), start_a, FRAC_PI_2, 0.0)
                                .to_cubic_beziers(SHAPE_TOLERANCE, |a, b2, c| p.curve_to(a, b2, c));
                            p.line_to(kurbo::Point::new(centre_b.0, centre_b.1) + kurbo::Vec2::from_angle(start_b) * rp);
                            kurbo::Arc::new(centre_b, (rp, rp), start_b, FRAC_PI_2, 0.0)
                                .to_cubic_beziers(SHAPE_TOLERANCE, |a, b2, c| p.curve_to(a, b2, c));
                            p.line_to((side_b.0, edge));
                            p.close_path();
                            if let Some(path) = to_sk_path(p.elements().iter().copied()) {
                                self.fill(&path, color, Transform::identity(), FillRule::Winding);
                            }
                        }
                    }
                    if !self.fill_rect_fast(l, t + cap, r, b - cap, color) {
                        if let Some(mid) = tiny_skia::Rect::from_ltrb(l, t + cap, r, b - cap) {
                            let paint = solid(color);
                            self.paint_into([l, t + cap, r, b - cap], |pm, mask| pm.fill_rect(mid, &paint, Transform::identity(), mask));
                        }
                    }
                    return;
                }
            }
        }
        if let Some(path) = Self::rounded_path(rect, radius) {
            self.fill(&path, color, self.device(), FillRule::Winding);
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
    fn draw_shaped(&self, shaped: &Shaped, left: f32, top: f32, box_w: f32, align: TextAlign, rtl: bool, colours: &[Color], gradient: Option<&Paint>) {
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

        let device = self.device();
        let local = self.local();
        // The fast path: glyph masks from the cache, blended at device positions. It needs a
        // translation and a uniform positive scale (no rotation, no shear).
        let simple = match local {
            None => Some(1.0f32),
            Some(m) => {
                let [a, b, c, d, _, _] = m.as_coeffs();
                (b == 0.0 && c == 0.0 && a > 0.0 && (a - d).abs() < 1e-9).then_some(a as f32)
            }
        };
        let s = self.scale;
        let colour_of = |brush: RunBrush| colours.get(brush as usize).or_else(|| colours.first()).copied().unwrap_or(Color::BLACK);

        // The block's device box, for the clip decision (one per block).
        let block = Rect::new(left + block_dx - 4.0, top - 4.0, left + block_dx + shaped.width.max(box_w) + 8.0, top + shaped.height + 8.0);
        let dev = self.dev_box(&block);
        let clip = self.clip_use(dev);
        let mask: Option<&Mask> = match &clip {
            ClipUse::Skip => return,
            ClipUse::Free => None,
            ClipUse::Masked(m) => Some(m),
        };
        self.note_layer_bounds(dev);

        for line in &shaped.lines {
            let dx = dx_of(line.advance);
            for run in &line.runs {
                let colour = colour_of(run.brush);
                let use_gradient = run.brush == 0 && gradient.is_some();
                match (simple, use_gradient) {
                    (Some(k), false) => {
                        let rgba = premul8(&colour);
                        let ppem = run.size * s * k;
                        let mut glyphs = self.ctx.glyphs.borrow_mut();
                        let mut target = self.target();
                        let (ox, oy) = self.origin.get();
                        for g in &run.glyphs {
                            let (x, y) = match local {
                                None => ((left + dx + ox + g.x) * s, (top + oy + g.y) * s),
                                Some(_) => (device.sx * (left + dx + g.x) + device.tx, device.sy * (top + g.y) + device.ty),
                            };
                            // Baselines on whole device pixels, as Direct2D snaps text vertically.
                            let baseline = libm::roundf(y) as i32;
                            let xq = libm::roundf(x * SUBPIXEL_STEPS) / SUBPIXEL_STEPS;
                            let xi = libm::floorf(xq);
                            let phase = ((xq - xi) * SUBPIXEL_STEPS) as u8;
                            let Some(gm) = glyphs.get(run.font.data.id(), run.font.data.data(), run.font.index, g.id, ppem, phase, &run.coords, run.skew) else {
                                continue;
                            };
                            blend_mask(&mut target, mask, gm, xi as i32 + gm.left, baseline + gm.top, rgba);
                        }
                    }
                    (None, false) => {
                        // Rotated, sheared or unequally scaled text: masks cached per transform.
                        let rgba = premul8(&colour);
                        let mut glyphs = self.ctx.glyphs.borrow_mut();
                        let mut target = self.target();
                        for g in &run.glyphs {
                            let t = device.pre_translate(left + dx + g.x, top + g.y);
                            let (xq, yq) = (libm::roundf(t.tx * SUBPIXEL_STEPS) / SUBPIXEL_STEPS, libm::roundf(t.ty * SUBPIXEL_STEPS) / SUBPIXEL_STEPS);
                            let (xi, yi) = (libm::floorf(xq), libm::floorf(yq));
                            let phase = (((xq - xi) * SUBPIXEL_STEPS) as u8, ((yq - yi) * SUBPIXEL_STEPS) as u8);
                            let matrix = [t.sx, t.ky, t.kx, t.sy];
                            let Some(gm) = glyphs.get_transformed(run.font.data.id(), run.font.data.data(), run.font.index, g.id, run.size, &run.coords, run.skew, matrix, phase)
                            else {
                                continue;
                            };
                            blend_mask(&mut target, mask, gm, xi as i32 + gm.left, yi as i32 + gm.top, rgba);
                        }
                    }
                    _ => {
                        // A gradient brush: the outlines as paths.
                        let paint = match (use_gradient, gradient) {
                            (true, Some(p)) => p.clone(),
                            _ => solid(&colour),
                        };
                        for g in &run.glyphs {
                            let Some(path) = crate::glyphs::outline(run.font.data.data(), run.font.index, g.id, run.size, &run.coords, run.skew) else {
                                continue;
                            };
                            let t = device.pre_translate(left + dx + g.x, top + g.y);
                            self.target().fill_path(&path, &paint, FillRule::Winding, t, mask);
                        }
                    }
                }
                for d in &run.decorations {
                    let bar = Rect::new(left + dx + d.x0, top + d.top, left + dx + d.x1, top + d.top + d.thickness);
                    if let Some(path) = Self::rounded_path(&bar, 0.0) {
                        let paint = match (use_gradient, gradient) {
                            (true, Some(p)) => p.clone(),
                            _ => solid(&colour),
                        };
                        self.target().fill_path(&path, &paint, FillRule::Winding, device, mask);
                    }
                }
            }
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
        let (ox, oy) = self.origin.get();
        let s = self.scale;
        let local = self.local();
        let mut paths = self.ctx.icon_paths.borrow_mut();
        for (index, layer) in layers.iter().enumerate() {
            let path = paths.entry((name, index)).or_insert_with(|| to_sk_path(layer.path.elements().iter().copied()));
            let Some(path) = path.as_ref() else { continue };
            let [a, b, c, d, e, f] = layer.transform;
            // Design units → DIP (scale k, placement, mirror, scroll offset) → device pixels.
            let transform = match local {
                None => Transform::from_row(
                    s * flip * a * k,
                    s * b * k,
                    s * flip * c * k,
                    s * d * k,
                    s * (flip * e * k + shift + left + ox),
                    s * (f * k + top + oy),
                ),
                Some(_) => {
                    // Under a pushed transform (Canvas v2), the icon's placement composes onto it.
                    let icon = Transform::from_row(flip * a * k, b * k, flip * c * k, d * k, flip * e * k + shift + left, f * k + top);
                    icon.post_concat(self.device())
                }
            };
            let colour = match tint {
                Some(t) => Color { a: t.a * layer.opacity, ..t },
                None => pick(layer.role, layer.opacity, layer.color),
            };
            match layer.stroke {
                Some(width) => {
                    let stroke = Stroke { width, line_cap: LineCap::Round, line_join: LineJoin::Round, miter_limit: 10.0, dash: None };
                    self.stroke(path, &colour, &stroke, transform);
                }
                None => {
                    let rule = match layer.fill_rule {
                        GfxFillRule::EvenOdd => FillRule::EvenOdd,
                        GfxFillRule::NonZero => FillRule::Winding,
                    };
                    self.fill(path, &colour, transform, rule);
                }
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
        // A glyph or an SVG is already rendered in `base`; a raster image takes its transparency.
        let raster = spec.is_image()
            && kubuno_drive_desktop_app_controls::icon_source::image_extension(spec.source) != Some("svg")
            && spec.tint.is_none();
        let opacity = if raster { base.a.clamp(0.0, 1.0) } else { 1.0 };
        let whole = Rect::new(0.0, 0.0, image.size_dip().0, image.size_dip().1);
        self.draw_image_into(&image, &dest, Some(&whole), opacity, None, tiny_skia::FilterQuality::Bicubic);
    }

    /// The web's layered `box-shadow`: the limit of the Direct2D ring recipe, per pixel (`shadow`).
    pub fn draw_layered_shadow(&self, rect: &Rect, radius: f32, layers: &[ShadowLayer], colour: (f32, f32, f32)) {
        let _profile = self.ctx.scope("shadow");
        self.touch(rect);
        // In surface DIP: the offset (or, under a pushed transform, its translation and scale).
        let (r, radius, layers): (Rect, f32, std::borrow::Cow<[ShadowLayer]>) = match self.local() {
            None => {
                let (ox, oy) = self.origin.get();
                (rect.offset(ox, oy), radius, std::borrow::Cow::Borrowed(layers))
            }
            Some(m) => {
                let k = m.as_coeffs()[0].hypot(m.as_coeffs()[1]) as f32;
                let p0 = m * kurbo::Point::new(rect.left as f64, rect.top as f64);
                let p1 = m * kurbo::Point::new(rect.right as f64, rect.bottom as f64);
                let r = Rect::new(p0.x.min(p1.x) as f32, p0.y.min(p1.y) as f32, p0.x.max(p1.x) as f32, p0.y.max(p1.y) as f32);
                let scaled: Vec<ShadowLayer> =
                    layers.iter().map(|l| ShadowLayer { dy: l.dy * k, blur: l.blur * k, spread: l.spread * k, opacity: l.opacity }).collect();
                (r, radius * k, std::borrow::Cow::Owned(scaled))
            }
        };
        let reach = layers.iter().map(|l| l.blur + l.spread.abs() + l.dy.abs()).fold(0.0f32, f32::max);
        let s = self.scale;
        let dev = [(r.left - reach) * s, (r.top - reach) * s, (r.right + reach) * s, (r.bottom + reach) * s];
        let clip = self.clip_use([dev[0] - 2.0, dev[1] - 2.0, dev[2] + 2.0, dev[3] + 2.0]);
        let mask: Option<&Mask> = match &clip {
            ClipUse::Skip => return,
            ClipUse::Free => None,
            ClipUse::Masked(m) => Some(m),
        };
        self.note_layer_bounds([dev[0] - 2.0, dev[1] - 2.0, dev[2] + 2.0, dev[3] + 2.0]);
        self.ctx.shadows.borrow_mut().draw(&mut self.target(), mask, &r, radius, &layers, colour, s);
    }

    // ── Images ──────────────────────────────────────────────────────────────

    /// Draws `image` (its `src` part, in the image's DIP - Direct2D's convention for a source
    /// rectangle - or all of it) stretched into `dest`, after `extra` (applied to `dest`).
    fn draw_image_into(&self, image: &Image, dest: &Rect, src: Option<&Rect>, opacity: f32, extra: Option<&Affine>, quality: tiny_skia::FilterQuality) {
        let _profile = self.ctx.scope("image");
        let (iw, ih) = (image.width(), image.height());
        if iw == 0 || ih == 0 || dest.is_empty() || opacity <= 0.0 {
            return;
        }
        let Some(pixels) = tiny_skia::PixmapRef::from_bytes(image.pixels(), iw, ih) else { return };
        let (kx, ky) = (image.dpi().0 / 96.0, image.dpi().1 / 96.0);
        let (sl, st, sr, sb) = match src {
            Some(r) => (r.left * kx, r.top * ky, r.right * kx, r.bottom * ky),
            None => (0.0, 0.0, iw as f32, ih as f32),
        };
        if sr <= sl || sb <= st {
            return;
        }
        // Image pixels -> local DIP.
        let fit = Transform::from_row((dest.right - dest.left) / (sr - sl), 0.0, 0.0, (dest.bottom - dest.top) / (sb - st), dest.left, dest.top)
            .pre_translate(-sl, -st);
        let mut device = self.device();
        if let Some(t) = extra {
            let [a, b, c, d, e, f] = t.as_coeffs();
            device = Transform::from_row(a as f32, b as f32, c as f32, d as f32, e as f32, f as f32).post_concat(device);
        }
        // A 1:1, axis-aligned, pixel-aligned draw needs no filter (and no edge anti-aliasing).
        let full = fit.post_concat(device);
        let aligned = full.kx == 0.0 && full.ky == 0.0 && full.tx.fract() == 0.0 && full.ty.fract() == 0.0;
        let one_to_one = aligned && full.sx == 1.0 && full.sy == 1.0;
        let quality = if one_to_one { tiny_skia::FilterQuality::Nearest } else { quality };
        let paint = Paint {
            shader: tiny_skia::Pattern::new(pixels, tiny_skia::SpreadMode::Pad, quality, opacity.clamp(0.0, 1.0), fit),
            anti_alias: !aligned,
            ..Paint::default()
        };
        let Some(rect) = tiny_skia::Rect::from_ltrb(dest.left, dest.top, dest.right, dest.bottom) else { return };
        self.fill_with(&PathBuilder::from_rect(rect), &paint, device, FillRule::Winding);
    }

    /// Draws premultiplied pixels 1:1 with their top-left corner at device pixel (`x`, `y`) - a
    /// part rasterised by the system at the exact device size (a themed control part).
    pub fn draw_device_pixels(&self, image: &Image, x: i32, y: i32) {
        let Some(pixels) = tiny_skia::PixmapRef::from_bytes(image.pixels(), image.width(), image.height()) else { return };
        let b = [x as f32, y as f32, (x + image.width() as i32) as f32, (y + image.height() as i32) as f32];
        let paint = PixmapPaint { opacity: 1.0, blend_mode: BlendMode::SourceOver, quality: tiny_skia::FilterQuality::Nearest };
        self.paint_into(b, |pm, mask| pm.draw_pixmap(x, y, pixels, &paint, Transform::identity(), mask));
    }

    /// The device pixel scale and the current origin (DIP), for callers placing device-exact
    /// content (`draw_device_pixels`).
    pub fn device_origin(&self) -> (f32, f32) {
        self.origin.get()
    }

    /// Whether a Canvas v2 transform is in force (device-exact helpers then do not apply).
    pub fn has_transform(&self) -> bool {
        self.transformed()
    }
}

thread_local! {
    /// Clip masks rasterised (diagnostics).
    static PROFILE_MASKS: Cell<u64> = const { Cell::new(0) };
}

/// Clip masks rasterised on this thread so far (each a surface-sized coverage map).
pub fn clip_masks_built() -> u64 {
    PROFILE_MASKS.with(|p| p.get())
}

/// The intersection of two boxes.
fn intersect(a: DevBox, b: DevBox) -> DevBox {
    [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]
}

/// The combined mask of clip `i` (with every clip below it), rasterised on first use. Only the
/// clip's own box is written (the rest of a fresh mask is already zero, and so is the product).
fn combined_mask(stack: &[ClipEntry], i: usize, w: u32, h: u32) -> Option<&Mask> {
    let entry = stack.get(i)?;
    entry
        .mask
        .get_or_init(|| {
            PROFILE_MASKS.with(|p| p.set(p.get() + 1));
            let mut mask = Mask::new(w, h)?;
            let o = entry.outer;
            let x0 = (o[0].floor().max(0.0) as usize).min(w as usize);
            let y0 = (o[1].floor().max(0.0) as usize).min(h as usize);
            let x1 = (o[2].ceil().max(0.0) as usize).min(w as usize);
            let y1 = (o[3].ceil().max(0.0) as usize).min(h as usize);
            if x1 <= x0 || y1 <= y0 {
                return Some(mask);
            }
            let stride = w as usize;
            match &entry.shape {
                // A rectangle on whole pixels: full coverage inside (what the rasteriser writes).
                ClipShape::Rect(r) if r.iter().all(|v| v.fract() == 0.0) => {
                    let data = mask.data_mut();
                    for y in y0..y1 {
                        data[y * stride + x0..y * stride + x1].fill(255);
                    }
                }
                ClipShape::Rect(r) => {
                    let rect = tiny_skia::Rect::from_ltrb(r[0], r[1], r[2], r[3])?;
                    mask.fill_path(&PathBuilder::from_rect(rect), FillRule::Winding, true, Transform::identity());
                }
                ClipShape::Path(p, t) => mask.fill_path(p, FillRule::Winding, true, *t),
            }
            // The shape may reach past the clips below it: what lies outside their box is cleared
            // (the product with their mask is zero there).
            let shape_box = match &entry.shape {
                ClipShape::Rect(r) => Some(*r),
                ClipShape::Path(p, t) => p.bounds().transform(*t).map(|b| [b.left(), b.top(), b.right(), b.bottom()]),
            };
            if let Some(sb) = shape_box {
                let sx0 = ((sb[0] - 1.0).floor().max(0.0) as usize).min(w as usize);
                let sy0 = ((sb[1] - 1.0).floor().max(0.0) as usize).min(h as usize);
                let sx1 = ((sb[2] + 1.0).ceil().max(0.0) as usize).min(w as usize);
                let sy1 = ((sb[3] + 1.0).ceil().max(0.0) as usize).min(h as usize);
                let data = mask.data_mut();
                for y in sy0..sy1 {
                    let row = y * stride;
                    if y < y0 || y >= y1 {
                        data[row + sx0..row + sx1.max(sx0)].fill(0);
                    } else {
                        if sx0 < x0 {
                            data[row + sx0..row + x0].fill(0);
                        }
                        if x1 < sx1 {
                            data[row + x1..row + sx1].fill(0);
                        }
                    }
                }
            }
            if i > 0 {
                if let Some(prev) = combined_mask(stack, i - 1, w, h) {
                    let (data, pd) = (mask.data_mut(), prev.data());
                    for y in y0..y1 {
                        let row = y * stride;
                        for (m, p) in data[row + x0..row + x1].iter_mut().zip(&pd[row + x0..row + x1]) {
                            *m = mul255(*m, *p);
                        }
                    }
                }
            }
            Some(mask)
        })
        .as_ref()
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
        let rad = radius as f64;
        let (l, t, rr, b) = (r.left as f64, r.top as f64, r.right as f64, r.bottom as f64);
        let mut p = kurbo::BezPath::new();
        p.move_to((l + rad, t));
        p.line_to((rr - rad, t));
        kurbo::Arc::new((rr - rad, t + rad), (rad, rad), -std::f64::consts::FRAC_PI_2, std::f64::consts::FRAC_PI_2, 0.0)
            .to_cubic_beziers(SHAPE_TOLERANCE, |a, b2, c| p.curve_to(a, b2, c));
        p.line_to((rr, b));
        p.line_to((l, b));
        p.line_to((l, t + rad));
        kurbo::Arc::new((l + rad, t + rad), (rad, rad), std::f64::consts::PI, std::f64::consts::FRAC_PI_2, 0.0)
            .to_cubic_beziers(SHAPE_TOLERANCE, |a, b2, c| p.curve_to(a, b2, c));
        p.close_path();
        if let Some(path) = to_sk_path(p.elements().iter().copied()) {
            self.fill(&path, color, self.device(), FillRule::Winding);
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
            self.fill(&path, color, self.device(), FillRule::Winding);
        }
    }

    fn stroke_arc(&self, centre: (f32, f32), radius: f32, start: f32, sweep: f32, width: f32, color: &Color) {
        let _profile = self.ctx.scope("arc");
        if radius <= 0.0 || width <= 0.0 || sweep == 0.0 {
            return;
        }
        let pad = radius + width / 2.0;
        self.touch(&Rect::new(centre.0 - pad, centre.1 - pad, centre.0 + pad, centre.1 + pad));
        let sweep = sweep.clamp(-std::f32::consts::TAU, std::f32::consts::TAU);
        let arc = kurbo::Arc::new((centre.0 as f64, centre.1 as f64), (radius as f64, radius as f64), start as f64, sweep as f64, 0.0);
        let mut p = kurbo::BezPath::new();
        p.move_to(arc.center + kurbo::Vec2::from_angle(arc.start_angle) * arc.radii.x);
        arc.to_cubic_beziers(SHAPE_TOLERANCE, |a, b, c| p.curve_to(a, b, c));
        if let Some(path) = to_sk_path(p.elements().iter().copied()) {
            let stroke = Stroke { width, line_cap: LineCap::Round, line_join: LineJoin::Round, miter_limit: 10.0, dash: None };
            self.stroke(&path, color, &stroke, self.device());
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
        if snapped.width() <= 0.0 || snapped.height() <= 0.0 {
            // A one-pixel line given as a flat rect: Direct2D strokes the degenerate rectangle, i.e.
            // a band one pixel thick reaching half a pixel past both ends.
            let h = 0.5 / s;
            let band = Rect::new(snapped.left - h, snapped.top - h, snapped.right.max(snapped.left) + h, snapped.bottom.max(snapped.top) + h);
            if let Some(path) = Self::rounded_path(&band, 0.0) {
                self.fill(&path, color, self.device(), FillRule::Winding);
            }
            return;
        }
        if let Some(path) = Self::rounded_path(&snapped, radius) {
            let stroke = Stroke { width: 1.0 / s, ..Stroke::default() };
            self.stroke(&path, color, &stroke, self.device());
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
        if inner.width() == 0.0 || inner.height() == 0.0 {
            // Direct2D strokes a degenerate rectangle as a line `width` thick: a filled band.
            let band = inner.inflate(half, half);
            if let Some(path) = Self::rounded_path(&band, 0.0) {
                self.fill(&path, color, self.device(), FillRule::Winding);
            }
            return;
        }
        if let Some(path) = Self::rounded_path(&inner, (radius - half).max(0.0)) {
            let stroke = Stroke { width, ..Stroke::default() };
            self.stroke(&path, color, &stroke, self.device());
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
        self.draw_image_into(image, &dest, Some(&whole), alpha, None, tiny_skia::FilterQuality::Bicubic);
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
        if let Some(path) = Self::rounded_path(&self.snap(rect), radius) {
            let mut paint = solid(&Color::TRANSPARENT);
            paint.blend_mode = BlendMode::Source;
            self.fill_with(&path, &paint, self.device(), FillRule::Winding);
        }
    }

    fn push_clip(&self, rect: &Rect) {
        let (ox, oy) = self.origin.get();
        self.clips.borrow_mut().push(rect.offset(ox, oy));
        // `PushAxisAlignedClip`: the rect in the current transform, its device bounding box.
        self.push_clip_shape(ClipShape::Rect(self.dev_box(rect)));
    }

    fn pop_clip(&self) {
        let _ = self.clips.borrow_mut().pop();
        self.pop_clip_shape();
    }

    fn push_clip_rounded(&self, rect: &Rect, radius: f32) {
        let (ox, oy) = self.origin.get();
        self.clips.borrow_mut().push(rect.offset(ox, oy));
        match Self::rounded_path(&self.snap(rect), radius) {
            Some(path) => self.push_clip_shape(ClipShape::Path(path, self.device())),
            None => self.push_clip_shape(ClipShape::Rect([0.0; 4])),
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
        let (dx, dy) = (self.px(dx), self.px(dy));
        let prev = self.origin.get();
        self.offsets.borrow_mut().push(prev);
        self.frames.borrow_mut().push(TFrame::Offset(dx, dy));
        self.origin.set((prev.0 + dx, prev.1 + dy));
        if let Some(f) = self.on_offset {
            f(dx, dy);
        }
    }

    fn pop_offset(&self) {
        if let Some(prev) = self.offsets.borrow_mut().pop() {
            let now = self.origin.get();
            {
                let mut frames = self.frames.borrow_mut();
                if let Some(i) = frames.iter().rposition(|f| matches!(f, TFrame::Offset(..))) {
                    frames.remove(i);
                }
            }
            self.origin.set(prev);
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
        if opacity >= 1.0 {
            // An opaque layer only clips: the same pixels as compositing it, without the pixmap.
            let kind = match clip_path {
                Some(p) => {
                    self.push_clip_shape(ClipShape::Path(p, self.device()));
                    LayerKind::Clip
                }
                None => match clip {
                    // A clip path with no area clips everything out.
                    Some(_) => {
                        self.push_clip_shape(ClipShape::Rect([0.0; 4]));
                        LayerKind::Clip
                    }
                    None => LayerKind::None,
                },
            };
            self.layer_kinds.borrow_mut().push(kind);
            return;
        }
        let _profile = self.ctx.scope("layer");
        let (w, h) = self.size;
        let pooled = self.ctx.layer_pool.borrow_mut().pop().filter(|(p, _)| p.width() == w && p.height() == h);
        let pixmap = match pooled {
            // Only what the last layer drew needs clearing.
            Some((mut p, dirty)) => {
                if let Some(d) = dirty {
                    let x0 = (d[0].floor().max(0.0) as usize).min(w as usize);
                    let x1 = (d[2].ceil().max(0.0) as usize).min(w as usize);
                    let y0 = (d[1].floor().max(0.0) as usize).min(h as usize);
                    let y1 = (d[3].ceil().max(0.0) as usize).min(h as usize);
                    let stride = w as usize * 4;
                    let data = p.data_mut();
                    for y in y0..y1 {
                        data[y * stride + x0 * 4..y * stride + x1.max(x0) * 4].fill(0);
                    }
                }
                Some(p)
            }
            None => Pixmap::new(w, h),
        };
        let Some(pixmap) = pixmap else {
            self.layer_kinds.borrow_mut().push(LayerKind::None);
            return;
        };
        let device = self.device();
        let (mask, mut bounds) = match (&clip_path, clip) {
            (Some(p), _) => {
                let mut m = Mask::new(w, h);
                if let Some(m) = m.as_mut() {
                    m.fill_path(p, FillRule::Winding, true, device);
                }
                let b = p.bounds().transform(device).map(|b| [b.left() - 1.0, b.top() - 1.0, b.right() + 1.0, b.bottom() + 1.0]);
                (m, b.unwrap_or([0.0; 4]))
            }
            (None, Some(_)) => (Mask::new(w, h), [0.0; 4]),
            (None, None) => (None, [0.0, 0.0, w as f32, h as f32]),
        };
        bounds = intersect(bounds, self.clip_box());
        self.layers.borrow_mut().push(Layer { pixmap, opacity, clip: mask, bounds, drawn: None });
        self.layer_kinds.borrow_mut().push(LayerKind::Opacity);
    }

    fn pop_layer(&self) {
        let Some(kind) = self.layer_kinds.borrow_mut().pop() else { return };
        match kind {
            LayerKind::None => {}
            LayerKind::Clip => self.pop_clip_shape(),
            LayerKind::Opacity => {
                let Some(layer) = self.layers.borrow_mut().pop() else { return };
                let _profile = self.ctx.scope("layer");
                let Some(drawn) = layer.drawn else {
                    let mut pool = self.ctx.layer_pool.borrow_mut();
                    if pool.len() < 4 {
                        pool.push((layer.pixmap, None));
                    }
                    return;
                };
                let b = intersect(layer.bounds, drawn);
                let (x0, y0) = (b[0].floor().max(0.0) as i32, b[1].floor().max(0.0) as i32);
                let (x1, y1) = (b[2].ceil().min(self.size.0 as f32) as i32, b[3].ceil().min(self.size.1 as f32) as i32);
                if x1 > x0 && y1 > y0 {
                    if let Some(part) = tiny_skia::IntRect::from_ltrb(x0, y0, x1, y1).and_then(|r| layer.pixmap.clone_rect(r)) {
                        let paint = PixmapPaint { opacity: layer.opacity, blend_mode: BlendMode::SourceOver, quality: tiny_skia::FilterQuality::Nearest };
                        self.target().draw_pixmap(x0, y0, part.as_ref(), &paint, Transform::identity(), layer.clip.as_ref());
                    }
                }
                let mut pool = self.ctx.layer_pool.borrow_mut();
                if pool.len() < 4 {
                    pool.push((layer.pixmap, Some(drawn)));
                }
            }
        }
    }

    fn fill_path(&self, path: &Path, fill_rule: GfxFillRule, brush: &Brush) {
        let _profile = self.ctx.scope("path");
        let b = path.bounding_box();
        self.touch(&Rect::new(b.x0 as f32, b.y0 as f32, b.x1 as f32, b.y1 as f32));
        let Some(sk) = to_sk_path(path.elements().iter().copied()) else { return };
        let Some(paint) = crate::paint::brush_paint(brush) else { return };
        let rule = match fill_rule {
            GfxFillRule::NonZero => FillRule::Winding,
            GfxFillRule::EvenOdd => FillRule::EvenOdd,
        };
        self.fill_with(&sk, &paint, self.device(), rule);
    }

    fn stroke_path(&self, path: &Path, pen: &Pen, brush: &Brush) {
        let _profile = self.ctx.scope("path");
        let b = path.bounding_box();
        let h = pen.width / 2.0;
        self.touch(&Rect::new(b.x0 as f32 - h, b.y0 as f32 - h, b.x1 as f32 + h, b.y1 as f32 + h));
        let Some(sk) = to_sk_path(path.elements().iter().copied()) else { return };
        let Some(paint) = crate::paint::brush_paint(brush) else { return };
        let stroke = crate::paint::pen_stroke(pen);
        self.stroke_with(&sk, &paint, &stroke, self.device());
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
        self.draw_image_into(image, dest, src, opacity, transform, tiny_skia::FilterQuality::Bicubic);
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
            other => (crate::paint::representative(other), crate::paint::brush_paint(other)),
        };
        colours.push(base);
        colours.extend(layout.runs.iter().map(|r| r.color.unwrap_or(base)));
        // A box as wide as the text when the layout has none (an unbounded width).
        let box_w = if layout.max_width.is_finite() && layout.max_width < 1.0e6 { layout.max_width } else { shaped.width };
        let rtl = crate::text::is_rtl(&layout.format);
        self.draw_shaped(&shaped, origin.x, top, box_w, layout.align, rtl, &colours, gradient.as_ref());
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
    candidate(lo)
}

fn sk_color(c: &Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba(c.r.clamp(0.0, 1.0), c.g.clamp(0.0, 1.0), c.b.clamp(0.0, 1.0), c.a.clamp(0.0, 1.0))
        .unwrap_or(tiny_skia::Color::TRANSPARENT)
}

pub(crate) fn solid(c: &Color) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color(sk_color(c));
    paint.anti_alias = true;
    paint
}

/// `a * b / 255`, rounded, in integers.
fn mul255(a: u8, b: u8) -> u8 {
    let t = a as u32 * b as u32 + 128;
    ((t + (t >> 8)) >> 8) as u8
}

/// The colour as premultiplied 8-bit RGBA.
fn premul8(c: &Color) -> [u8; 4] {
    let a = c.a.clamp(0.0, 1.0);
    let q = |v: f32| libm::roundf(v.clamp(0.0, 1.0) * a * 255.0) as u8;
    [q(c.r), q(c.g), q(c.b), libm::roundf(a * 255.0) as u8]
}

/// Source-over blend of `colour` (premultiplied) through `mask`'s coverage (and the clip) at device
/// position (`x`, `y`). Integer arithmetic only: identical on every CPU.
fn blend_mask(pixmap: &mut Pixmap, clip: Option<&Mask>, mask: &crate::glyphs::GlyphMask, x: i32, y: i32, colour: [u8; 4]) {
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    let data = pixmap.data_mut();
    let clip_data = clip.map(|m| m.data());
    for row in 0..mask.height as i32 {
        let dy = y + row;
        if dy < 0 || dy >= ph {
            continue;
        }
        for col in 0..mask.width as i32 {
            let dx = x + col;
            if dx < 0 || dx >= pw {
                continue;
            }
            let mut cov = mask.coverage[(row * mask.width as i32 + col) as usize];
            if cov == 0 {
                continue;
            }
            let di = (dy * pw + dx) as usize;
            if let Some(cd) = clip_data {
                cov = mul255(cov, cd[di]);
                if cov == 0 {
                    continue;
                }
            }
            let src = [mul255(colour[0], cov), mul255(colour[1], cov), mul255(colour[2], cov), mul255(colour[3], cov)];
            let inv = 255 - src[3];
            let p = &mut data[di * 4..di * 4 + 4];
            for k in 0..4 {
                p[k] = src[k].saturating_add(mul255(p[k], inv));
            }
        }
    }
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

