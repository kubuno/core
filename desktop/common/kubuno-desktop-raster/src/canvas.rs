//! The portable [`Canvas`]: tiny-skia rasterisation into a CPU pixmap.
//!
//! Its geometry follows the Direct2D painter line by line (same pixel snapping, same rounded-rect
//! semantics, same shadow rings, same text box rules: vertically centred line box, baseline on a
//! device pixel, `widthIncludingTrailingWhitespace` measurement, character ellipsis), so the two
//! backends agree on every box; only the rasteriser and the font differ.

use kubuno_desktop_gfx::RectExt;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use kubuno_desktop_gfx::{Color, Image, TextAlign, TextFormat};
use kubuno_drive_desktop_app_controls::themes::shape::ShadowLayer;
use kubuno_drive_desktop_app_controls::{Canvas, LayerRole, Rect, TextFormats, Theme, VectorIcons};
use kurbo::Shape;
use tiny_skia::{BlendMode, FillRule, LineCap, LineJoin, Mask, Paint, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform};

use crate::glyphs::{GlyphCache, SUBPIXEL_STEPS};
use crate::text::TextEngine;

/// Curve flattening tolerance of the shapes built here, in DIP (kurbo arcs to cubics).
const SHAPE_TOLERANCE: f64 = 0.01;

/// What survives from one frame to the next: the text engine (fonts, shaping scratch, measurements),
/// the glyph masks, and the parsed icon paths. One per window (or per thread).
pub struct RasterContext {
    text: RefCell<TextEngine>,
    glyphs: RefCell<GlyphCache>,
    icons: RefCell<VectorIcons>,
    icon_paths: RefCell<HashMap<(&'static str, usize), Option<tiny_skia::Path>>>,
    shadows: RefCell<crate::shadow::ShadowCache>,
    /// Shaped text by (text, format, box width bits, ellipsis): a repainted label is only blended.
    shaped: RefCell<HashMap<ShapeKey, std::rc::Rc<Shaped>>>,
    /// Time spent per primitive kind (calls, ms), when `KUBUNO_RASTER_PROFILE` is set.
    profile: Option<RefCell<HashMap<&'static str, (u64, f64)>>>,
}

/// (text, format, box width bits, ellipsis).
type ShapeKey = (String, TextFormat, u32, bool);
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
    /// [`TextEngine::add_fallback_font`]); drops the shaped-text cache.
    pub fn add_fallback_font(&self, data: Vec<u8>) -> bool {
        let added = self.text.borrow_mut().add_fallback_font(data);
        if added {
            self.shaped.borrow_mut().clear();
        }
        added
    }

    /// Text width in DIP, outside a paint pass (layout before drawing).
    pub fn measure(&self, text: &str, format: &TextFormat) -> f32 {
        self.text.borrow_mut().measure(text, format)
    }

    /// `text` shaped and laid out in `format` for a box `box_w` DIP wide (ellipsis-trimmed when
    /// asked), with DirectWrite's line boxes; cached.
    fn shape(&self, text: &str, format: &TextFormat, box_w: f32, ellipsis: bool) -> std::rc::Rc<Shaped> {
        // The box width only matters when it can change the result.
        let width_key = if ellipsis || format.wrap != kubuno_desktop_gfx::WordWrap::NoWrap { box_w.to_bits() } else { 0 };
        let key = (text.to_string(), format.clone(), width_key, ellipsis);
        if let Some(s) = self.shaped.borrow().get(&key) {
            return s.clone();
        }
        let mut engine = self.text.borrow_mut();
        let mut layout = engine.layout(text, format, Some(box_w));
        if ellipsis && layout.full_width() > box_w + 0.01 {
            let trimmed = trim_with_ellipsis(&mut engine, text, format, box_w);
            layout = engine.layout(&trimmed, format, Some(box_w));
        }
        let mut runs = Vec::new();
        let mut line_top = 0.0f32;
        for line in layout.lines() {
            // Vertical metrics as DirectWrite computes them (OS/2 win ascent/descent, hhea gap
            // beyond them): the same line boxes, hence the same baselines, as the Direct2D backend.
            let first = line.items().find_map(|item| match item {
                parley::PositionedLayoutItem::GlyphRun(run) => Some((run.run().font().clone(), run.run().font_size())),
                _ => None,
            });
            let (font, size) = first.unwrap_or_else(|| (engine.ui_font(), format.size));
            let m = engine.vertical_metrics(&font);
            let (line_height, ascent) = ((m.ascent + m.descent + m.line_gap) * size, m.ascent * size);
            // Parley's own baseline for this line, replaced by DirectWrite's.
            let parley_baseline = line.metrics().baseline;
            let baseline = line_top + ascent;
            line_top += line_height;
            for item in line.items() {
                let parley::PositionedLayoutItem::GlyphRun(run) = item else { continue };
                let coords = run
                    .run()
                    .normalized_coords()
                    .iter()
                    .map(|c| skrifa::instance::NormalizedCoord::from_bits(c.to_bits()))
                    .collect();
                let skew = run.run().synthesis().skew().map(|deg| libm::tanf(deg.to_radians())).unwrap_or(0.0);
                let glyphs = run
                    .positioned_glyphs()
                    .map(|g| ShapedGlyph { id: g.id, x: g.x, y: baseline + (g.y - parley_baseline) })
                    .collect();
                runs.push(ShapedRun { font: run.run().font().clone(), size: run.run().font_size(), coords, skew, glyphs });
            }
        }
        let shaped = std::rc::Rc::new(Shaped { width: layout.width(), height: line_top, runs });
        let mut cache = self.shaped.borrow_mut();
        if cache.len() >= 4096 {
            cache.clear();
        }
        cache.insert(key, shaped.clone());
        shaped
    }

    /// (hits, misses) of the glyph cache since the context was created.
    pub fn glyph_cache_stats(&self) -> (u64, u64) {
        let g = self.glyphs.borrow();
        (g.hits, g.misses)
    }
}

/// Text shaped and laid out: glyph positions relative to the block's left edge and top.
struct Shaped {
    width: f32,
    height: f32,
    runs: Vec<ShapedRun>,
}

struct ShapedRun {
    font: parley::FontData,
    size: f32,
    coords: Vec<skrifa::instance::NormalizedCoord>,
    skew: f32,
    glyphs: Vec<ShapedGlyph>,
}

struct ShapedGlyph {
    id: u32,
    x: f32,
    /// The baseline, from the block's top.
    y: f32,
}

/// One `begin_extent` scope (see the Direct2D painter: same bookkeeping).
struct ExtentScope {
    origin: (f32, f32),
    clip_depth: usize,
    reach: Option<(f32, f32)>,
}

/// A paint pass into a pixmap. Coordinates are DIP; `scale` maps them to device pixels.
pub struct RasterCanvas<'a> {
    ctx: &'a RasterContext,
    pixmap: RefCell<&'a mut Pixmap>,
    theme: &'a Theme,
    formats: &'a TextFormats,
    scale: f32,
    bg_stack: RefCell<Vec<Color>>,
    ground: Cell<Color>,
    /// Sum of the pushed offsets (DIP, already snapped to device pixels).
    origin: Cell<(f32, f32)>,
    offsets: RefCell<Vec<(f32, f32)>>,
    /// The clips in force, in SURFACE DIP (for the extents).
    clips: RefCell<Vec<Rect>>,
    /// The clip masks in force; the last one is the intersection of all.
    masks: RefCell<Vec<Option<Mask>>>,
    extents: RefCell<Vec<ExtentScope>>,
}

impl<'a> RasterCanvas<'a> {
    pub fn new(ctx: &'a RasterContext, pixmap: &'a mut Pixmap, scale: f32, theme: &'a Theme, formats: &'a TextFormats) -> Self {
        Self {
            ctx,
            pixmap: RefCell::new(pixmap),
            theme,
            formats,
            scale: scale.max(0.01),
            bg_stack: RefCell::new(Vec::new()),
            ground: Cell::new(theme.window_background),
            origin: Cell::new((0.0, 0.0)),
            offsets: RefCell::new(Vec::new()),
            clips: RefCell::new(Vec::new()),
            masks: RefCell::new(Vec::new()),
            extents: RefCell::new(Vec::new()),
        }
    }

    /// What `current_bg` answers while nothing has been pushed.
    pub fn set_ground(&self, colour: Color) {
        self.ground.set(colour);
    }

    /// Fills the whole pixmap with `colour` (replacing what is there).
    pub fn clear(&self, colour: Color) {
        let _profile = self.ctx.scope("clear");
        self.pixmap.borrow_mut().fill(sk_color(&colour));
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

    /// DIP (current, offset coordinates) → device pixels.
    fn transform(&self) -> Transform {
        let (ox, oy) = self.origin.get();
        Transform::from_row(self.scale, 0.0, 0.0, self.scale, ox * self.scale, oy * self.scale)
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

    // ── Painting helpers ────────────────────────────────────────────────────

    fn fill(&self, path: &tiny_skia::Path, color: &Color, transform: Transform, rule: FillRule) {
        let paint = solid(color);
        let masks = self.masks.borrow();
        let mask = masks.last().and_then(Option::as_ref);
        self.pixmap.borrow_mut().fill_path(path, &paint, rule, transform, mask);
    }

    fn stroke(&self, path: &tiny_skia::Path, color: &Color, stroke: &Stroke, transform: Transform) {
        let paint = solid(color);
        let masks = self.masks.borrow();
        let mask = masks.last().and_then(Option::as_ref);
        self.pixmap.borrow_mut().stroke_path(path, &paint, stroke, transform, mask);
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
        let s = self.scale;
        let (ox, oy) = self.origin.get();
        let (l, t, r, b) = ((rect.left + ox) * s, (rect.top + oy) * s, (rect.right + ox) * s, (rect.bottom + oy) * s);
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
                if let Some(mid) = tiny_skia::Rect::from_ltrb(l, t + cap, r, b - cap) {
                    let paint = solid(color);
                    let masks = self.masks.borrow();
                    let mask = masks.last().and_then(Option::as_ref);
                    self.pixmap.borrow_mut().fill_rect(mid, &paint, Transform::identity(), mask);
                }
                return;
            }
        }
        if let Some(path) = Self::rounded_path(rect, radius) {
            self.fill(&path, color, self.transform(), FillRule::Winding);
        }
    }

    fn device_size(&self) -> (u32, u32) {
        let p = self.pixmap.borrow();
        (p.width(), p.height())
    }

    /// Pushes the intersection of the current clip with `path` (DIP, current coordinates).
    fn push_mask(&self, path: Option<tiny_skia::Path>) {
        let _profile = self.ctx.scope("clip");
        let (w, h) = self.device_size();
        let mut masks = self.masks.borrow_mut();
        let Some(mut mask) = Mask::new(w, h) else {
            masks.push(None);
            return;
        };
        if let Some(path) = path {
            mask.fill_path(&path, FillRule::Winding, true, self.transform());
        }
        if let Some(Some(prev)) = masks.last() {
            for (m, p) in mask.data_mut().iter_mut().zip(prev.data()) {
                *m = mul255(*m, *p);
            }
        }
        masks.push(Some(mask));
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
        let shaped = self.ctx.shape(text, format, box_w, ellipsis);
        let dx = match align {
            TextAlign::Leading | TextAlign::Justified => 0.0,
            TextAlign::Center => (box_w - shaped.width) / 2.0,
            TextAlign::Trailing => box_w - shaped.width,
        };
        // DWRITE_PARAGRAPH_ALIGNMENT_CENTER: the block of lines is centred in the box.
        let top = r.top + (r.height() - shaped.height) / 2.0;
        let left = r.left + dx;
        self.touch(&Rect::new(left, top, left + shaped.width, top + shaped.height));

        let s = self.scale;
        let (ox, oy) = self.origin.get();
        let rgba = premul8(color);
        let mut glyphs = self.ctx.glyphs.borrow_mut();
        let mut pixmap = self.pixmap.borrow_mut();
        let masks = self.masks.borrow();
        let clip = masks.last().and_then(Option::as_ref);
        for run in &shaped.runs {
            let ppem = run.size * s;
            for g in &run.glyphs {
                let x = (left + ox + g.x) * s;
                // Baselines on whole device pixels, as Direct2D snaps text vertically.
                let baseline = libm::roundf((top + oy + g.y) * s) as i32;
                let xq = libm::roundf(x * SUBPIXEL_STEPS) / SUBPIXEL_STEPS;
                let xi = libm::floorf(xq);
                let phase = ((xq - xi) * SUBPIXEL_STEPS) as u8;
                let Some(mask) = glyphs.get(run.font.data.id(), run.font.data.data(), run.font.index, g.id, ppem, phase, &run.coords, run.skew) else {
                    continue;
                };
                blend_mask(&mut pixmap, clip, mask, xi as i32 + mask.left, baseline + mask.top, rgba);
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

    fn vector(&self, name: &'static str, rect: &Rect, size: f32, pick: &dyn Fn(LayerRole, f32, Option<Color>) -> Color) {
        let _profile = self.ctx.scope("icon");
        let spec = kubuno_drive_desktop_app_controls::icon_source::parse(name);
        if spec.is_image() {
            // Image files are a host service (decoding, SVG); not part of the spike.
            return;
        }
        let (name, size) = (spec.source, spec.size.map_or(size, |(w, h)| w.min(h)));
        let tint = spec
            .tint
            .and_then(kubuno_drive_desktop_app_controls::icon_source::parse_hex_color)
            .map(|[r, g, b, a]| Color { r, g, b, a });
        let mut icons = self.ctx.icons.borrow_mut();
        let Some((layers, viewbox)) = icons.get_layers(name) else { return };
        let k = size / viewbox;
        let left = self.px((rect.left + rect.right) / 2.0 - size / 2.0);
        let top = self.px((rect.top + rect.bottom) / 2.0 - size / 2.0);
        self.touch(&Rect::new(left, top, left + size, top + size));
        let (flip, shift) = if spec.mirror { (-1.0, size) } else { (1.0, 0.0) };
        let (ox, oy) = self.origin.get();
        let s = self.scale;
        let mut paths = self.ctx.icon_paths.borrow_mut();
        for (index, layer) in layers.iter().enumerate() {
            let path = paths.entry((name, index)).or_insert_with(|| to_sk_path(layer.path.elements().iter().copied()));
            let Some(path) = path.as_ref() else { continue };
            let [a, b, c, d, e, f] = layer.transform;
            // Design units → DIP (scale k, placement, mirror, scroll offset) → device pixels.
            let transform = Transform::from_row(
                s * flip * a * k,
                s * b * k,
                s * flip * c * k,
                s * d * k,
                s * (flip * e * k + shift + left + ox),
                s * (f * k + top + oy),
            );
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
                        kubuno_desktop_gfx::FillRule::EvenOdd => FillRule::EvenOdd,
                        kubuno_desktop_gfx::FillRule::NonZero => FillRule::Winding,
                    };
                    self.fill(path, &colour, transform, rule);
                }
            }
        }
    }

    /// The web's layered `box-shadow`: the limit of the Direct2D ring recipe, per pixel (`shadow`).
    pub fn draw_layered_shadow(&self, rect: &Rect, radius: f32, layers: &[ShadowLayer], colour: (f32, f32, f32)) {
        let _profile = self.ctx.scope("shadow");
        self.touch(rect);
        let (ox, oy) = self.origin.get();
        let masks = self.masks.borrow();
        let mask = masks.last().and_then(Option::as_ref);
        self.ctx.shadows.borrow_mut().draw(&mut self.pixmap.borrow_mut(), mask, &rect.offset(ox, oy), radius, layers, colour, self.scale);
    }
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
            self.fill(&path, color, self.transform(), FillRule::Winding);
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
            self.fill(&path, color, self.transform(), FillRule::Winding);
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
        let arc = kurbo::Arc::new(
            (centre.0 as f64, centre.1 as f64),
            (radius as f64, radius as f64),
            start as f64,
            sweep as f64,
            0.0,
        );
        let mut p = kurbo::BezPath::new();
        p.move_to(arc.center + kurbo::Vec2::from_angle(arc.start_angle) * arc.radii.x);
        arc.to_cubic_beziers(SHAPE_TOLERANCE, |a, b, c| p.curve_to(a, b, c));
        if let Some(path) = to_sk_path(p.elements().iter().copied()) {
            let stroke = Stroke { width, line_cap: LineCap::Round, line_join: LineJoin::Round, miter_limit: 10.0, dash: None };
            self.stroke(&path, color, &stroke, self.transform());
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
                self.fill(&path, color, self.transform(), FillRule::Winding);
            }
            return;
        }
        if let Some(path) = Self::rounded_path(&snapped, radius) {
            let stroke = Stroke { width: 1.0 / s, ..Stroke::default() };
            self.stroke(&path, color, &stroke, self.transform());
        }
    }

    fn stroke_rounded_w(&self, rect: &Rect, radius: f32, color: &Color, width: f32) {
        let _profile = self.ctx.scope("stroke_rounded");
        self.touch(rect);
        let half = width / 2.0;
        let inner = Rect::new(rect.left + half, rect.top + half, rect.right - half, rect.bottom - half);
        if let Some(path) = Self::rounded_path(&inner, (radius - half).max(0.0)) {
            let stroke = Stroke { width, ..Stroke::default() };
            self.stroke(&path, color, &stroke, self.transform());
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
        let _profile = self.ctx.scope("image");
        let s = self.scale;
        let size_px = (size * s).round();
        let cx = (rect.left + rect.right) / 2.0;
        let cy = (rect.top + rect.bottom) / 2.0;
        let left = ((cx * s) - size_px / 2.0).round() / s;
        let top = ((cy * s) - size_px / 2.0).round() / s;
        let dest = Rect::new(left, top, left + size_px / s, top + size_px / s);
        self.touch(&dest);
        let Some(src) = tiny_skia::PixmapRef::from_bytes(image.pixels(), image.width(), image.height()) else { return };
        let (ox, oy) = self.origin.get();
        let sx = size_px / image.width() as f32;
        let sy = size_px / image.height() as f32;
        let transform = Transform::from_row(sx, 0.0, 0.0, sy, (dest.left + ox) * s, (dest.top + oy) * s);
        let paint = PixmapPaint { opacity: alpha.clamp(0.0, 1.0), blend_mode: BlendMode::SourceOver, quality: tiny_skia::FilterQuality::Bicubic };
        let masks = self.masks.borrow();
        let mask = masks.last().and_then(Option::as_ref);
        self.pixmap.borrow_mut().draw_pixmap(0, 0, src, &paint, transform, mask);
    }

    fn vector_icon(&self, name: &'static str, rect: &Rect, size: f32, color: &Color) {
        let color = *color;
        self.vector(name, rect, size, &move |_, opacity, fixed| fixed.unwrap_or(Color { a: color.a * opacity, ..color }));
    }

    fn vector_icon_layered(&self, name: &'static str, rect: &Rect, size: f32, fg: &Color, accent: &Color) {
        let (fg, accent) = (*fg, *accent);
        self.vector(name, rect, size, &move |role, opacity, fixed| {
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
            let masks = self.masks.borrow();
            let mask = masks.last().and_then(Option::as_ref);
            self.pixmap.borrow_mut().fill_path(&path, &paint, FillRule::Winding, self.transform(), mask);
        }
    }

    fn push_clip(&self, rect: &Rect) {
        let (ox, oy) = self.origin.get();
        self.clips.borrow_mut().push(rect.offset(ox, oy));
        let path = tiny_skia::Rect::from_ltrb(rect.left, rect.top, rect.right, rect.bottom).map(PathBuilder::from_rect);
        self.push_mask(path);
    }

    fn pop_clip(&self) {
        let _ = self.clips.borrow_mut().pop();
        let _ = self.masks.borrow_mut().pop();
    }

    fn push_clip_rounded(&self, rect: &Rect, radius: f32) {
        let (ox, oy) = self.origin.get();
        self.clips.borrow_mut().push(rect.offset(ox, oy));
        self.push_mask(Self::rounded_path(&self.snap(rect), radius));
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
        self.origin.set((prev.0 + dx, prev.1 + dy));
    }

    fn pop_offset(&self) {
        if let Some(prev) = self.offsets.borrow_mut().pop() {
            self.origin.set(prev);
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

/// The longest prefix of `text` that fits `width` with "…" appended (DirectWrite's character
/// trimming granularity), measured with the same engine.
fn trim_with_ellipsis(engine: &mut TextEngine, text: &str, format: &TextFormat, width: f32) -> String {
    const ELLIPSIS: &str = "\u{2026}";
    let bounds: Vec<usize> = text.char_indices().map(|(i, _)| i).skip(1).chain(std::iter::once(text.len())).collect();
    // Binary search over char boundaries: widths grow with the prefix.
    let (mut lo, mut hi) = (0usize, bounds.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate = format!("{}{ELLIPSIS}", text[..bounds[mid - 1]].trim_end());
        if engine.measure(&candidate, format) <= width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        return ELLIPSIS.to_string();
    }
    format!("{}{ELLIPSIS}", text[..bounds[lo - 1]].trim_end())
}

fn sk_color(c: &Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba(c.r.clamp(0.0, 1.0), c.g.clamp(0.0, 1.0), c.b.clamp(0.0, 1.0), c.a.clamp(0.0, 1.0))
        .unwrap_or(tiny_skia::Color::TRANSPARENT)
}

fn solid(c: &Color) -> Paint<'static> {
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
fn to_sk_path(elements: impl Iterator<Item = kurbo::PathEl>) -> Option<tiny_skia::Path> {
    let mut pb = PathBuilder::new();
    for el in elements {
        match el {
            kurbo::PathEl::MoveTo(p) => pb.move_to(p.x as f32, p.y as f32),
            kurbo::PathEl::LineTo(p) => pb.line_to(p.x as f32, p.y as f32),
            kurbo::PathEl::QuadTo(a, b) => pb.quad_to(a.x as f32, a.y as f32, b.x as f32, b.y as f32),
            kurbo::PathEl::CurveTo(a, b, c) => {
                pb.cubic_to(a.x as f32, a.y as f32, b.x as f32, b.y as f32, c.x as f32, c.y as f32)
            }
            kurbo::PathEl::ClosePath => pb.close(),
        }
    }
    pb.finish()
}
