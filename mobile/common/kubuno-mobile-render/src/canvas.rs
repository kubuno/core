//! The paint target and the drawing primitives.
//!
//! A [`Canvas`] is one *band* of the frame: a run of whole rows of the frame buffer (contiguous memory, so no copy),
//! seen by tiny-skia as a pixmap as wide as the buffer's stride. Painting the whole frame is one band from row 0; a
//! partial repaint (the rows a typed key changed) or a scroll viewport's clip is a narrower band. Drawing in a band
//! starting at row `top` is the same drawing shifted up by `top` whole pixels: geometry is computed in frame
//! coordinates exactly as for a full frame, then translated by an exact integer, so a band starting at row 0 paints
//! byte for byte what a full-frame pass paints. (A primitive crossing a band edge is cut there by tiny-skia's clipper;
//! its pixels next to that edge may then differ by one step of anti-aliasing from a full-frame pass.)
//!
//! A clip that is not a full-width band (a scroll viewport narrower than the frame whose content overflows it
//! sideways) falls back to a coverage [`sk::Mask`] - as large as the band, not the frame.
//!
//! Every primitive skips itself when its ink (anti-aliasing, stroke, shadow and glyph overhang included) misses the
//! band, so a partial repaint only rasterises what it shows.
//!
//! Phase 2 (the raster pieces shared with the desktop) plugs in here: the rounded-rect fast path behind
//! [`Canvas::fill_rrect`] / [`Canvas::stroke_rrect`], the glyph-mask cache behind `view::draw_text`, and the
//! band-parallel scheduler, which hands each worker a [`Canvas`] over its own rows of the one frame buffer.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use kurbo::{BezPath, PathEl};
use tiny_skia as sk;

use crate::icons::icon_paths;
use crate::view::Rgba;

// ── Path builders ───────────────────────────────────────────────────────────────────────────────────────────────

/// A path larger than this many verbs is not kept for reuse (bounds the memory the spare builder holds).
const SPARE_PATH_MAX_VERBS: usize = 16 * 1024;

thread_local! {
    /// A cleared path builder whose buffers the next path reuses (shapes and text lines are built every frame).
    // Clippy on Android targets reports this already-`const` initialiser as missing `const` (a false positive).
    #[allow(clippy::missing_const_for_thread_local)]
    static SPARE_PATH: RefCell<Option<sk::PathBuilder>> = const { RefCell::new(None) };
}

/// An empty path builder, reusing the buffers of the last recycled path when there is one.
pub(crate) fn path_builder() -> sk::PathBuilder {
    SPARE_PATH.with(|s| s.borrow_mut().take()).unwrap_or_default()
}

/// Give a drawn path's buffers back for the next [`path_builder`].
pub(crate) fn recycle(path: sk::Path) {
    if path.len() <= SPARE_PATH_MAX_VERBS {
        SPARE_PATH.with(|s| *s.borrow_mut() = Some(path.clear()));
    }
}

// ── Icons ───────────────────────────────────────────────────────────────────────────────────────────────────────

/// Bytes of parsed icon outlines kept (the whole Lucide set the renderer embeds is far below it).
const ICON_CACHE_BYTES: usize = 512 * 1024;

#[derive(Default)]
struct IconCache {
    bytes: usize,
    paths: HashMap<String, Arc<[sk::Path]>>,
}

/// The parsed outlines of the icons drawn so far: an icon's SVG path data is parsed once, not every frame. One
/// process-wide cache (behind a lock), not one per thread, so the band-parallel paint (`crate::frame`) parses each
/// icon once for the whole process instead of once per worker thread, and holds one copy of the set.
static ICONS: LazyLock<Mutex<IconCache>> = LazyLock::new(|| Mutex::new(IconCache::default()));

fn icons() -> std::sync::MutexGuard<'static, IconCache> {
    ICONS.lock().unwrap_or_else(|e| e.into_inner())
}

fn kurbo_to_skia(b: &BezPath) -> Option<sk::Path> {
    let mut pb = sk::PathBuilder::new();
    for el in b.elements() {
        match *el {
            PathEl::MoveTo(p) => pb.move_to(p.x as f32, p.y as f32),
            PathEl::LineTo(p) => pb.line_to(p.x as f32, p.y as f32),
            PathEl::QuadTo(a, p) => pb.quad_to(a.x as f32, a.y as f32, p.x as f32, p.y as f32),
            PathEl::CurveTo(a, c, p) => pb.cubic_to(a.x as f32, a.y as f32, c.x as f32, c.y as f32, p.x as f32, p.y as f32),
            PathEl::ClosePath => pb.close(),
        }
    }
    pb.finish()
}

/// The outlines of icon `name` on the 24-unit grid (parsed once, then cached up to [`ICON_CACHE_BYTES`]).
fn icon_outline(name: &str) -> Option<Arc<[sk::Path]>> {
    if let Some(hit) = icons().paths.get(name).cloned() {
        return Some(hit);
    }
    let paths: Arc<[sk::Path]> = icon_paths(name)?
        .iter()
        .filter_map(|d| BezPath::from_svg(d).ok().and_then(|b| kurbo_to_skia(&b)))
        .collect();
    let bytes = paths.iter().map(|p| p.points().len() * 8 + p.len()).sum::<usize>() + name.len() + 64;
    {
        let mut c = icons();
        if c.bytes + bytes > ICON_CACHE_BYTES {
            c.paths.clear();
            c.bytes = 0;
        }
        c.bytes += bytes;
        c.paths.insert(name.to_string(), paths.clone());
    }
    Some(paths)
}

/// Stroke a Lucide icon's outline(s) centred in the box, scaled to `size` (physical px), in `color`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_icon(cv: &mut Canvas, name: &str, x: f32, y: f32, w: f32, h: f32, size: f32, color: Rgba) {
    let top = y + (h - size) / 2.0;
    // The 2-unit stroke and round caps reach a twelfth of the size past the grid; allow more.
    if !cv.touches(top - size * 0.25, top + size * 1.25) {
        return;
    }
    let Some(paths) = icon_outline(name) else { return };
    let scale = size / 24.0;
    let tf = sk::Transform::from_row(scale, 0.0, 0.0, scale, x + (w - size) / 2.0, top);
    // Lucide: a 2-unit stroke on the 24 grid, round caps and joins (scaled with the transform).
    let stroke = sk::Stroke { width: 2.0, line_cap: sk::LineCap::Round, line_join: sk::LineJoin::Round, ..Default::default() };
    let paint = color.paint();
    for path in paths.iter() {
        cv.stroke_path(path, &paint, &stroke, tf);
    }
}

/// Bytes of scratch (shadow buffers) kept from one frame to the next while frames keep coming (a gesture, an
/// animation), so they are not allocated again every frame; anything larger is freed at the end of the pass, and
/// everything when the window goes idle ([`crate::ViewRenderer::trim`]).
const SCRATCH_KEEP: usize = 8 * 1024 * 1024;

/// Reusable working memory of a paint pass (shadow silhouettes and blur buffers), so a frame allocates nothing per
/// shadow. Capped: see [`SCRATCH_KEEP`] and [`Scratch::trim`].
#[derive(Default)]
pub(crate) struct Scratch {
    /// The shadow: its kept alpha plane (first quarter), blurred, then widened into its composite source (RGBA).
    shadow: Vec<u8>,
    /// A band of the silhouette's rows (RGBA), rasterised before its kept columns are copied out.
    band: Vec<u8>,
    /// One row, for the horizontal blur.
    row: Vec<u8>,
    /// The vertical blur's running column sums and its ring of original rows.
    sums: Vec<u32>,
    ring: Vec<u8>,
}

impl Scratch {
    /// Free what exceeds the cap (end of a pass), or everything (`all`, e.g. the app went idle or hidden).
    pub(crate) fn trim(&mut self, all: bool) {
        let keep = if all { 0 } else { SCRATCH_KEEP };
        let total = self.shadow.capacity() + self.band.capacity() + self.row.capacity() + self.sums.capacity() * 4 + self.ring.capacity();
        if total > keep {
            *self = Scratch::default();
        }
    }
}

thread_local! {
    /// The scratch of the render thread (the shells render on their one UI thread).
    pub(crate) static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

/// The frame rows a canvas paints, and how it is clipped.
pub(crate) struct Canvas<'a> {
    pm: sk::PixmapMut<'a>,
    /// The band's first frame row: drawing is shifted up by it.
    top: i32,
    /// The visible frame size (the layout's), which a full-bleed control fills.
    width: f32,
    height: f32,
    /// A sideways clip inside the band (rare: see the module doc), as large as the band.
    mask: Option<&'a sk::Mask>,
}

impl<'a> Canvas<'a> {
    /// A canvas over rows `top..top + rows` of a frame buffer whose rows are `stride` pixels apart (`data` holds exactly
    /// those rows), for a `width`x`height` frame.
    pub(crate) fn new(data: &'a mut [u8], stride: u32, rows: u32, top: u32, width: u32, height: u32) -> Option<Self> {
        let pm = sk::PixmapMut::from_bytes(data, stride, rows)?;
        Some(Canvas { pm, top: top as i32, width: width as f32, height: height as f32, mask: None })
    }

    /// The same band, borrowed again (for a host control's canvas).
    pub(crate) fn reborrow(&mut self) -> Option<Canvas<'_>> {
        let (stride, rows) = (self.pm.width(), self.pm.height());
        let pm = sk::PixmapMut::from_bytes(self.pm.data_mut(), stride, rows)?;
        Some(Canvas { pm, top: self.top, width: self.width, height: self.height, mask: self.mask })
    }

    /// Whether drawing here is clipped sideways (see [`Canvas::band_mask`]).
    pub(crate) fn has_mask(&self) -> bool {
        self.mask.is_some()
    }

    /// Fill every pixel of the band with an opaque colour (the screen background).
    pub(crate) fn fill_all(&mut self, c: Rgba) {
        self.pm.fill(sk::Color::from_rgba8(c.0, c.1, c.2, 0xff));
    }

    /// The frame's width (physical px).
    pub(crate) fn width(&self) -> f32 {
        self.width
    }

    /// The frame's height (physical px).
    pub(crate) fn height(&self) -> f32 {
        self.height
    }

    /// The band's rows, `[first, end)`, in frame coordinates.
    pub(crate) fn rows(&self) -> (i32, i32) {
        (self.top, self.top + self.pm.height() as i32)
    }

    /// Whether ink spanning frame rows `[y0, y1]` (anti-aliasing included) can touch this band.
    pub(crate) fn touches(&self, y0: f32, y1: f32) -> bool {
        let (a, b) = self.rows();
        y1 >= a as f32 - 1.0 && y0 <= b as f32 + 1.0
    }

    /// A narrower band of this one: rows `[y0, y1)` (frame coordinates, clamped to this band), optionally clipped
    /// sideways by `mask` (as large as the new band). `None` when it is empty.
    pub(crate) fn sub<'b>(&'b mut self, y0: i32, y1: i32, mask: Option<&'b sk::Mask>) -> Option<Canvas<'b>> {
        let (a, b) = self.rows();
        let (y0, y1) = (y0.max(a), y1.min(b));
        if y0 >= y1 {
            return None;
        }
        let stride = self.pm.width();
        let row_bytes = stride as usize * 4;
        let data = self.pm.data_mut();
        let slice = data.get_mut((y0 - a) as usize * row_bytes..(y1 - a) as usize * row_bytes)?;
        let pm = sk::PixmapMut::from_bytes(slice, stride, (y1 - y0) as u32)?;
        // A sideways clip of the parent band carries over to the narrower one only through `mask`.
        Some(Canvas { pm, top: y0, width: self.width, height: self.height, mask })
    }

    /// The parent's sideways mask, cut to rows `[y0, y1)` of the band, intersected with the column span `[x0, x1)`:
    /// the mask a narrower band clipped sideways needs.
    pub(crate) fn band_mask(&self, y0: i32, y1: i32, x0: i32, x1: i32) -> Option<sk::Mask> {
        let (a, b) = self.rows();
        let (y0, y1) = (y0.max(a), y1.min(b));
        if y0 >= y1 {
            return None;
        }
        let stride = self.pm.width() as usize;
        let rows = (y1 - y0) as usize;
        let mut data = vec![0u8; stride * rows];
        let (x0, x1) = (x0.clamp(0, stride as i32) as usize, x1.clamp(0, stride as i32) as usize);
        for (r, row) in data.chunks_mut(stride).enumerate() {
            if x0 < x1 {
                row[x0..x1].fill(255);
            }
            if let Some(parent) = self.mask {
                let src = &parent.data()[(y0 - a) as usize * stride + r * stride..][..stride];
                for (d, s) in row.iter_mut().zip(src) {
                    *d = ((*d as u16 * *s as u16) / 255) as u8;
                }
            }
        }
        sk::Mask::from_vec(data, sk::IntSize::from_wh(stride as u32, rows as u32)?)
    }

    /// The shift that maps frame coordinates into this band.
    fn shift(&self) -> sk::Transform {
        sk::Transform::from_translate(0.0, -(self.top as f32))
    }

    /// Fill `path` (frame coordinates).
    pub(crate) fn fill_path(&mut self, path: &sk::Path, paint: &sk::Paint, rule: sk::FillRule) {
        let ts = if self.top == 0 { sk::Transform::identity() } else { self.shift() };
        self.pm.fill_path(path, paint, rule, ts, self.mask);
    }

    /// Stroke `path` (in the space `tf` maps to frame coordinates), as tiny-skia's `stroke_path` would on a full frame.
    pub(crate) fn stroke_path(&mut self, path: &sk::Path, paint: &sk::Paint, stroke: &sk::Stroke, tf: sk::Transform) {
        if self.top == 0 {
            self.pm.stroke_path(path, paint, stroke, tf, self.mask);
            return;
        }
        // tiny-skia strokes in the path's own space then fills the outline through `tf`; do the same, then shift the
        // outline by the band's whole rows (exact), so the band matches the full-frame pass.
        let res_scale = sk::PathStroker::compute_resolution_scale(&tf);
        if stroke.width * res_scale <= 1.0 {
            // A hairline (thinner than a pixel): tiny-skia draws it directly; shift through the transform.
            self.pm.stroke_path(path, paint, stroke, tf.post_concat(self.shift()), self.mask);
            return;
        }
        let Some(outline) = path.stroke(stroke, res_scale) else { return };
        let outline = if tf.is_identity() { Some(outline) } else { outline.transform(tf) };
        if let Some(outline) = outline {
            let shift = self.shift();
            self.pm.fill_path(&outline, paint, sk::FillRule::Winding, shift, self.mask);
        }
    }

    /// Fill exactly the frame pixels `px` with `paint` - an image pattern placed in frame coordinates by its shader
    /// transform. Used to composite (part of) a raster. The rectangle handed to tiny-skia is the band's part of `px`,
    /// so it never has a negative corner (see [`round_like_tiny_skia`]).
    fn fill_pixels(&mut self, px: sk::IntRect, paint: &sk::Paint) {
        let (a, b) = self.rows();
        let Some(part) = sk::IntRect::from_ltrb(0, a, self.pm.width() as i32, b).and_then(|band| px.intersect(&band)) else { return };
        let Some(local) = sk::IntRect::from_xywh(part.x(), part.y() - a, part.width(), part.height()) else { return };
        if self.top == 0 {
            self.pm.fill_rect(local.to_rect(), paint, sk::Transform::identity(), self.mask);
        } else {
            let mut paint = paint.clone();
            paint.shader.transform(self.shift());
            self.pm.fill_rect(local.to_rect(), &paint, sk::Transform::identity(), self.mask);
        }
    }

    /// Draw `img` at whole pixel (`x`, `y`) through `tf`, as `Pixmap::draw_pixmap` on a full frame.
    pub(crate) fn draw_pixmap(&mut self, x: i32, y: i32, img: sk::PixmapRef, paint: &sk::PixmapPaint, tf: sk::Transform) {
        if self.top == 0 {
            self.pm.draw_pixmap(x, y, img, paint, tf, self.mask);
        } else if tf.is_identity() {
            // `draw_pixmap` is a `fill_rect` of the image's rectangle with the image as a pattern.
            let pattern = sk::Paint {
                shader: sk::Pattern::new(img, sk::SpreadMode::Pad, paint.quality, paint.opacity, sk::Transform::from_translate(x as f32, y as f32)),
                blend_mode: paint.blend_mode,
                anti_alias: false,
                force_hq_pipeline: false,
                colorspace: sk::ColorSpace::default(),
            };
            // The pixels a full-frame `draw_pixmap` covers, with tiny-skia's own rounding.
            if let Some(px) = sk::IntRect::from_xywh(x, y, img.width(), img.height()).and_then(|r| round_like_tiny_skia(r.to_rect())) {
                self.fill_pixels(px, &pattern);
            }
        } else {
            let shift = self.shift();
            self.pm.draw_pixmap(x, y, img, paint, tf.post_concat(shift), self.mask);
        }
    }

    // ── Shapes ──────────────────────────────────────────────────────────────────────────────────────────────────

    /// Fill a rounded rectangle (`r` clamped to half the smaller side; a plain rectangle when ~0).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fill_rrect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32, c: Rgba) {
        if !self.touches(y0, y1) {
            return;
        }
        if let Some(path) = rrect_path(x0, y0, x1, y1, r) {
            self.fill_path(&path, &c.paint(), sk::FillRule::Winding);
            recycle(path);
        }
    }

    /// Stroke a rounded rectangle's border inside the box.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stroke_rrect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32, width: f32, c: Rgba) {
        if !self.touches(y0 - width, y1 + width) {
            return;
        }
        // Inset by half the stroke so the border sits inside the box (crisp, not clipped by neighbours).
        let hw = width / 2.0;
        if let Some(path) = rrect_path(x0 + hw, y0 + hw, x1 - hw, y1 - hw, (r - hw).max(0.0)) {
            let stroke = sk::Stroke { width, ..Default::default() };
            self.stroke_path(&path, &c.paint(), &stroke, sk::Transform::identity());
            recycle(path);
        }
    }

    /// Fill a circle.
    pub(crate) fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, c: Rgba) {
        if !self.touches(cy - r, cy + r) {
            return;
        }
        // Same path as `PathBuilder::from_circle`, built in a reused builder.
        let mut pb = path_builder();
        pb.push_circle(cx, cy, r.max(0.1));
        if let Some(path) = pb.finish() {
            self.fill_path(&path, &c.paint(), sk::FillRule::Winding);
            recycle(path);
        }
    }

    /// Stroke a polyline (round caps/joins).
    pub(crate) fn stroke_polyline(&mut self, pts: &[(f32, f32)], width: f32, c: Rgba) {
        if pts.len() < 2 {
            return;
        }
        let (lo, hi) = pts.iter().fold((f32::MAX, f32::MIN), |(lo, hi), p| (lo.min(p.1), hi.max(p.1)));
        if !self.touches(lo - width, hi + width) {
            return;
        }
        let mut pb = path_builder();
        pb.move_to(pts[0].0, pts[0].1);
        for &(px, py) in &pts[1..] {
            pb.line_to(px, py);
        }
        if let Some(path) = pb.finish() {
            let stroke = sk::Stroke { width, line_cap: sk::LineCap::Round, line_join: sk::LineJoin::Round, ..Default::default() };
            self.stroke_path(&path, &c.paint(), &stroke, sk::Transform::identity());
            recycle(path);
        }
    }

    /// Draw `img` translated to (`sx`, `sy`) and uniformly scaled by `scale` (bilinear).
    ///
    /// `hidden` are frame rows (`[start, end)`) an opaque box painted later covers entirely: they are skipped. The rows
    /// drawn get exactly the pixels a whole draw gives them (the same transformed rectangle, cut at whole rows, the
    /// same pattern).
    pub(crate) fn draw_image_xform(&mut self, img: &sk::Pixmap, sx: f32, sy: f32, scale: f32, hidden: &[(i32, i32)]) {
        if scale <= 0.0 || !self.touches(sy, sy + img.height() as f32 * scale) {
            return;
        }
        let paint = sk::PixmapPaint { quality: sk::FilterQuality::Bilinear, ..Default::default() };
        let tf = sk::Transform::from_row(scale, 0.0, 0.0, scale, sx, sy);
        if hidden.is_empty() {
            self.draw_pixmap(0, 0, img.as_ref(), &paint, tf);
            return;
        }
        // `draw_pixmap` fills the image's rectangle through `tf` (not anti-aliased) with the image as a pattern placed
        // by `tf`: fill the same rectangle, cut to the visible rows, with the same pattern.
        let Some(dev) = sk::Rect::from_xywh(0.0, 0.0, img.width() as f32, img.height() as f32)
            .map(sk::PathBuilder::from_rect)
            .and_then(|p| p.transform(tf))
            .map(|p| p.bounds())
        else {
            return;
        };
        let pattern = sk::Paint {
            shader: sk::Pattern::new(img.as_ref(), sk::SpreadMode::Pad, paint.quality, paint.opacity, tf),
            blend_mode: paint.blend_mode,
            anti_alias: false,
            force_hq_pipeline: false,
            colorspace: sk::ColorSpace::default(),
        };
        for (a, b) in visible_rows(dev.top().floor() as i32 - 1, dev.bottom().ceil() as i32 + 1, hidden) {
            let rect = sk::Rect::from_ltrb(dev.left(), dev.top().max(a as f32), dev.right(), dev.bottom().min(b as f32));
            if let Some(path) = rect.map(sk::PathBuilder::from_rect) {
                if self.touches(path.bounds().top(), path.bounds().bottom()) {
                    self.fill_path(&path, &pattern, sk::FillRule::Winding);
                }
            }
        }
    }

    /// Draw an image to cover the box `[x,y,w,h]` (scaled to fill, centre-cropped), clipped to its rounded corners.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_image_cover(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, img: &sk::Pixmap) {
        if w <= 0.0 || h <= 0.0 || !self.touches(y, y + h) {
            return;
        }
        let (iw, ih) = (img.width() as f32, img.height() as f32);
        if iw <= 0.0 || ih <= 0.0 {
            return;
        }
        let scale = (w / iw).max(h / ih);
        let (ox, oy) = (x + (w - iw * scale) / 2.0, y + (h - ih * scale) / 2.0);
        let shader = sk::Pattern::new(
            img.as_ref(),
            sk::SpreadMode::Pad,
            sk::FilterQuality::Bilinear,
            1.0,
            sk::Transform::from_translate(ox, oy).pre_scale(scale, scale),
        );
        let paint = sk::Paint { shader, anti_alias: true, ..Default::default() };
        if let Some(path) = rrect_path(x, y, x + w, y + h, radius) {
            self.fill_path(&path, &paint, sk::FillRule::Winding);
            recycle(path);
        }
    }

    /// A soft drop shadow: the box's silhouette Gaussian-blurred (three box-blur passes each way), composited slightly
    /// offset down at an opacity that grows with the elevation. `hidden` is the part of the shadow the caller is
    /// about to cover with an opaque fill (whole pixels); it is not composited.
    ///
    /// Same pixels as rasterising the silhouette into a fresh pixmap, blurring its alpha and drawing that pixmap, for
    /// a fraction of the work and memory: away from its corners a rounded rectangle's rows are all alike (and its
    /// columns), and three box-blur passes of radius `r` only mix pixels `3r` apart, so the rows of the long middle
    /// stretch stay alike after the blur. The silhouette is rasterised and blurred with that stretch cut to `6r + 2`
    /// rows (and columns) - every kept pixel sees exactly the neighbours it would see in the whole raster - and the
    /// composite draws each cut stretch from its one representative row (column). The vertical passes walk rows
    /// (cache-friendly) with the same integer sums, and the division is an exact reciprocal multiply.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_shadow(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, level: f32, dpr: f32, hidden: Option<sk::IntRect>) {
        let sigma = (level * 0.6 * dpr).max(1.0);
        let off = level * 0.3 * dpr;
        let pad = (sigma * 2.6).ceil();
        let sw = (w + 2.0 * pad).ceil() as usize;
        let sh = (h + 2.0 * pad).ceil() as usize;
        if sw == 0 || sh == 0 || sw > 8192 || sh > 8192 {
            return;
        }
        let (dx, dy) = ((x - pad).round() as i32, (y - pad + off).round() as i32);
        if !self.touches(dy as f32, (dy + sh as i32) as f32) {
            return;
        }
        let r = ((sigma - 0.5).round() as usize).max(1);
        let opacity = (0.12 + level * 0.009).min(0.26);
        SCRATCH.with(|s| {
            let mut s = s.borrow_mut();
            let s = &mut *s;
            let (mut rows, mut cols) = (Axis::new(sh, pad, h, radius, r), Axis::new(sw, pad, w, radius, r));
            if !silhouette(s, sw, sh, pad, w, h, radius, rows, cols) {
                // The stretch was not uniform after all (a degenerate box): blur the whole raster.
                (rows, cols) = (Axis::whole(sh), Axis::whole(sw));
                silhouette(s, sw, sh, pad, w, h, radius, rows, cols);
            }
            let (cw, ch) = (cols.kept(), rows.kept());
            let n = cw * ch;
            {
                let (alpha, _) = s.shadow.split_at_mut(n);
                for _ in 0..3 {
                    box_blur_h(alpha, cw, ch, r, &mut s.row);
                    box_blur_v(alpha, cw, ch, r, &mut s.sums, &mut s.ring);
                }
            }
            // Expand to black premultiplied RGBA in place, from the end (each pixel's 4 bytes sit at or after its alpha).
            for i in (0..n).rev() {
                let a = s.shadow[i];
                s.shadow[i * 4..i * 4 + 4].copy_from_slice(&[0, 0, 0, a]);
            }
            let Some(src) = sk::PixmapRef::from_bytes(&s.shadow[..n * 4], cw as u32, ch as u32) else { return };
            // The pixels `draw_pixmap` of the whole raster would cover (tiny-skia's rounding), minus the covered part,
            // cut along the kept / cut stretches; each piece samples the kept raster through its own mapping.
            let whole = sk::IntRect::from_xywh(dx, dy, sw as u32, sh as u32);
            let Some(covered) = whole.and_then(|r| round_like_tiny_skia(r.to_rect())) else { return };
            for (ry0, ry1, ky, ty) in rows.segments(dy) {
                for (rx0, rx1, kx, tx) in cols.segments(dx) {
                    let Some(piece) = sk::IntRect::from_ltrb(rx0, ry0, rx1, ry1).and_then(|p| p.intersect(&covered)) else {
                        continue;
                    };
                    let pattern = sk::Paint {
                        shader: sk::Pattern::new(
                            src,
                            sk::SpreadMode::Pad,
                            sk::FilterQuality::Nearest,
                            opacity,
                            sk::Transform::from_row(kx, 0.0, 0.0, ky, tx, ty),
                        ),
                        blend_mode: sk::BlendMode::SourceOver,
                        anti_alias: false,
                        force_hq_pipeline: false,
                        colorspace: sk::ColorSpace::default(),
                    };
                    let parts = match hidden {
                        Some(hide) => around(piece, hide),
                        None => [Some(piece), None, None, None],
                    };
                    for part in parts.into_iter().flatten() {
                        if self.touches(part.y() as f32, part.bottom() as f32) {
                            self.fill_pixels(part, &pattern);
                        }
                    }
                }
            }
        });
    }
}

/// One axis of a shadow raster of `len` pixels: the pixels `[0, keep0)` and `[keep1, len)` are kept; the cut stretch
/// `[keep0, keep1)` is, after the blur, a copy of pixel `keep0 - 1`. `run` is the stretch of the silhouette that is
/// uniform along this axis (inside the straight part of the box's edges).
#[derive(Clone, Copy, Debug)]
struct Axis {
    len: usize,
    keep0: usize,
    keep1: usize,
    run: (usize, usize),
}

impl Axis {
    /// The axis of a box of `extent` at `pad` in a `len` raster, corners of `radius`, blurred three times at `r`.
    fn new(len: usize, pad: f32, extent: f32, radius: f32, r: usize) -> Self {
        // Whole pixels strictly inside the straight part, one pixel of margin on each side.
        let a = (pad + radius).ceil() as i64 + 1;
        let b = (pad + extent - radius).floor() as i64 - 1;
        // The blur reaches 3r pixels: keep 3r + 1 of the run beyond each kept side.
        let k = 3 * r as i64 + 1;
        if a < 0 || b > len as i64 || b - a <= 2 * k + 2 {
            return Self::whole(len);
        }
        Axis { len, keep0: (a + k) as usize, keep1: (b - k) as usize, run: (a as usize, b as usize) }
    }

    /// Nothing cut.
    fn whole(len: usize) -> Self {
        Axis { len, keep0: len, keep1: len, run: (len, len) }
    }

    fn is_cut(&self) -> bool {
        self.keep1 > self.keep0
    }

    /// Pixels kept.
    fn kept(&self) -> usize {
        self.keep0 + (self.len - self.keep1)
    }

    /// The raster's pixel `i` (kept) in the kept raster.
    fn index(&self, i: usize) -> usize {
        if i < self.keep0 {
            i
        } else {
            i - (self.keep1 - self.keep0)
        }
    }

    /// The frame stretches of this axis for a raster placed at `d` (frame coordinates), with how each samples the kept
    /// raster: `(start, end, scale, offset)` of the map kept → frame. The last stretch runs on past the raster
    /// (tiny-skia's rounding may cover one more pixel, which samples the last one, as `SpreadMode::Pad` does).
    fn segments(&self, d: i32) -> [(i32, i32, f32, f32); 3] {
        let cut = (self.keep1 - self.keep0) as i32;
        let (a, b) = (d + self.keep0 as i32, d + self.keep1 as i32);
        // A cut stretch samples the middle of its representative pixel `keep0 - 1`, whatever its length (a quarter
        // pixel of margin on each side keeps the float mapping well inside it).
        let k = 2.0 * cut.max(1) as f32;
        let c = (self.keep0 as f32 - 1.0) + 0.25;
        [(i32::MIN / 2, a, 1.0, d as f32), (a, b, k, a as f32 - c * k), (b, i32::MAX / 2, 1.0, (d + cut) as f32)]
    }
}

/// Rasterise the silhouette of a shadow raster (`sw`x`sh`, the box at `pad`, `w`x`h`, corners `radius`) into the first
/// bytes of `s.shadow` as the alpha plane of the kept rows and columns; false when a cut stretch turns out not to be
/// uniform. The rows are rasterised in two bands of the whole raster's geometry (shifted by whole rows: exact), as the
/// whole raster would be.
#[allow(clippy::too_many_arguments)]
fn silhouette(s: &mut Scratch, sw: usize, sh: usize, pad: f32, w: f32, h: f32, radius: f32, rows: Axis, cols: Axis) -> bool {
    let (cw, ch) = (cols.kept(), rows.kept());
    let n = cw * ch;
    // Exactly the composite source's size (never twice it), dropping the old buffer first rather than copying it.
    if s.shadow.capacity() < n * 4 {
        s.shadow = Vec::new();
        s.shadow.reserve_exact(n * 4);
    }
    s.shadow.clear();
    s.shadow.resize(n * 4, 0);
    let Some(path) = rrect_path(pad, pad, pad + w, pad + h, radius) else { return true };
    let mut ok = true;
    for (top, bottom) in [(0, rows.keep0.min(sh)), (rows.keep1, sh)] {
        if top >= bottom {
            continue;
        }
        let band_rows = bottom - top;
        let len = sw * band_rows * 4;
        if s.band.capacity() < len {
            s.band = Vec::new();
            s.band.reserve_exact(len);
        }
        s.band.clear();
        s.band.resize(len, 0);
        {
            let Some(mut bp) = sk::PixmapMut::from_bytes(&mut s.band, sw as u32, band_rows as u32) else { break };
            let ts = if top == 0 { sk::Transform::identity() } else { sk::Transform::from_translate(0.0, -(top as f32)) };
            bp.fill_path(&path, &Rgba(0, 0, 0, 0xff).paint(), sk::FillRule::Winding, ts, None);
        }
        let band = &s.band;
        let alpha = |row: usize, col: usize| band[((row - top) * sw + col) * 4 + 3];
        // The cut stretches must be uniform: along the rows (the first and the last row of the run this band keeps) and
        // along the columns (in every row).
        if rows.is_cut() {
            let (p, q) = if top == 0 { (rows.run.0, rows.keep0 - 1) } else { (rows.keep1, rows.run.1 - 1) };
            ok &= (0..sw).all(|c| alpha(p, c) == alpha(q, c));
        }
        if cols.is_cut() {
            ok &= (top..bottom).all(|row| {
                let v = alpha(row, cols.run.0);
                (cols.run.0..cols.run.1).all(|c| alpha(row, c) == v)
            });
        }
        for row in top..bottom {
            let dst = rows.index(row) * cw;
            for col in (0..cols.keep0).chain(cols.keep1..sw) {
                s.shadow[dst + cols.index(col)] = alpha(row, col);
            }
        }
    }
    recycle(path);
    ok
}

/// The whole pixels tiny-skia's non-anti-aliased `fill_rect` covers for `r`: its `Rect::round` takes `floor(v) + 0.5`
/// truncated toward zero, which is the floor for a positive coordinate but one more than the floor for a negative
/// one. A band pass reproduces it in frame coordinates so it covers the same pixels as a full-frame pass.
fn round_like_tiny_skia(r: sk::Rect) -> Option<sk::IntRect> {
    let round = |v: f32| (v.floor() + 0.5) as i32;
    sk::IntRect::from_xywh(round(r.x()), round(r.y()), (round(r.width()) as u32).max(1), (round(r.height()) as u32).max(1))
}

/// The row stretches of `[top, bottom)` outside every `hidden` stretch, in order.
fn visible_rows(top: i32, bottom: i32, hidden: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut out = vec![(top, bottom)];
    for &(h0, h1) in hidden {
        out = out
            .into_iter()
            .flat_map(|(a, b)| [(a, b.min(h0)), (a.max(h1), b)])
            .filter(|(a, b)| a < b)
            .collect();
    }
    out
}

/// The parts of `full` outside `hole`: up to four rectangles (above, below, left, right).
fn around(full: sk::IntRect, hole: sk::IntRect) -> [Option<sk::IntRect>; 4] {
    let Some(h) = full.intersect(&hole) else { return [Some(full), None, None, None] };
    let ltrb = |l: i32, t: i32, r: i32, b: i32| if l < r && t < b { sk::IntRect::from_ltrb(l, t, r, b) } else { None };
    [
        ltrb(full.left(), full.top(), full.right(), h.top()),
        ltrb(full.left(), h.bottom(), full.right(), full.bottom()),
        ltrb(full.left(), h.top(), h.left(), h.bottom()),
        ltrb(h.right(), h.top(), full.right(), h.bottom()),
    ]
}

/// A rounded-rectangle path (`r` clamped to half the smaller side; a plain rectangle when ~0).
pub(crate) fn rrect_path(x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> Option<sk::Path> {
    let (w, h) = (x1 - x0, y1 - y0);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let mut pb = path_builder();
    if r < 0.01 {
        // Same verbs and points as `PathBuilder::from_rect`.
        pb.push_rect(sk::Rect::from_ltrb(x0, y0, x1, y1)?);
        return pb.finish();
    }
    let k = 0.552_284_8 * r;
    pb.move_to(x0 + r, y0);
    pb.line_to(x1 - r, y0);
    pb.cubic_to(x1 - r + k, y0, x1, y0 + r - k, x1, y0 + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1);
    pb.line_to(x0 + r, y1);
    pb.cubic_to(x0 + r - k, y1, x0, y1 - r + k, x0, y1 - r);
    pb.line_to(x0, y0 + r);
    pb.cubic_to(x0, y0 + r - k, x0 + r - k, y0, x0 + r, y0);
    pb.close();
    pb.finish()
}

/// `floor(sum / div)` for `sum <= 255 * div` as a multiply and a shift: `m = floor(2^32 / div) + 1` overshoots
/// `2^32 / div` by less than 1, so the error on `sum / div` stays below `sum / 2^32 < 1 / div` - never enough to
/// reach the next integer. Exact (checked for every divisor and sum the blur can meet in the tests).
#[inline]
fn reciprocal(div: u32) -> u64 {
    (1u64 << 32) / div as u64 + 1
}

#[inline]
fn divide(sum: u32, m: u64) -> u8 {
    ((sum as u64 * m) >> 32) as u8
}

/// One horizontal box-blur pass of radius `r` over an alpha plane (`w`x`h`), outside treated as transparent.
fn box_blur_h(a: &mut [u8], w: usize, h: usize, r: usize, row: &mut Vec<u8>) {
    let m = reciprocal((2 * r + 1) as u32);
    row.clear();
    row.resize(w, 0);
    for y in 0..h {
        let line = &mut a[y * w..(y + 1) * w];
        row.copy_from_slice(line);
        let mut sum: u32 = row[..=r.min(w - 1)].iter().map(|v| *v as u32).sum();
        for x in 0..w {
            line[x] = divide(sum, m);
            if x + r + 1 < w {
                sum += row[x + r + 1] as u32;
            }
            if x >= r {
                sum -= row[x - r] as u32;
            }
        }
    }
}

/// One vertical box-blur pass (see [`box_blur_h`]), walking rows: every column's window sum slides down at once, and a
/// ring keeps the last `r + 1` original rows (the ones already overwritten that the window still subtracts).
fn box_blur_v(a: &mut [u8], w: usize, h: usize, r: usize, sums: &mut Vec<u32>, ring: &mut Vec<u8>) {
    let m = reciprocal((2 * r + 1) as u32);
    let slots = r + 1;
    sums.clear();
    sums.resize(w, 0);
    ring.clear();
    ring.resize(slots * w, 0);
    for k in 0..=r.min(h - 1) {
        for (s, v) in sums.iter_mut().zip(&a[k * w..(k + 1) * w]) {
            *s += *v as u32;
        }
    }
    for y in 0..h {
        let slot = (y % slots) * w;
        ring[slot..slot + w].copy_from_slice(&a[y * w..(y + 1) * w]);
        for (d, s) in a[y * w..(y + 1) * w].iter_mut().zip(sums.iter()) {
            *d = divide(*s, m);
        }
        if y + r + 1 < h {
            let add = (y + r + 1) * w;
            for (s, v) in sums.iter_mut().zip(&a[add..add + w]) {
                *s += *v as u32;
            }
        }
        if y >= r {
            let old = ((y - r) % slots) * w;
            for (s, v) in sums.iter_mut().zip(&ring[old..old + w]) {
                *s -= *v as u32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every icon of the table parses: each of its outlines gives a non-empty path.
    #[test]
    fn every_icon_outline_parses() {
        let source = include_str!("icons.rs");
        let names: Vec<&str> = source
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix('"')?.split_once("\" =>").map(|(name, _)| name))
            .collect();
        assert!(names.len() > 50, "icon names not found in icons.rs");
        for name in names {
            let outlines = icon_paths(name).unwrap_or_else(|| panic!("{name} listed but not found"));
            for d in outlines {
                let parsed = BezPath::from_svg(d).ok().and_then(|b| kurbo_to_skia(&b));
                assert!(parsed.is_some(), "icon {name}: outline {d:?} does not parse");
            }
        }
    }

    #[test]
    fn the_reciprocal_divides_exactly() {
        for div in (3u32..=1023).step_by(2) {
            let m = reciprocal(div);
            for sum in 0..=255 * div {
                assert_eq!(divide(sum, m) as u32, sum / div, "{sum} / {div}");
            }
        }
    }

    /// The column-wise reference blur (the renderer's original vertical pass).
    fn reference_v(a: &mut [u8], w: usize, h: usize, r: usize) {
        let div = (2 * r + 1) as u32;
        let mut col = vec![0u8; h];
        for x in 0..w {
            for y in 0..h {
                col[y] = a[y * w + x];
            }
            let mut sum: u32 = col[..=r.min(h - 1)].iter().map(|v| *v as u32).sum();
            for y in 0..h {
                a[y * w + x] = (sum / div) as u8;
                if y + r + 1 < h {
                    sum += col[y + r + 1] as u32;
                }
                if y >= r {
                    sum -= col[y - r] as u32;
                }
            }
        }
    }

    #[test]
    fn the_row_wise_vertical_blur_matches_the_column_wise_one() {
        for (w, h, r) in [(37usize, 53usize, 4usize), (5, 3, 7), (64, 200, 21), (1, 9, 2), (9, 1, 3)] {
            let src: Vec<u8> = (0..w * h).map(|i| ((i * 7919 + 13) % 256) as u8).collect();
            let mut expected = src.clone();
            reference_v(&mut expected, w, h, r);
            let mut got = src.clone();
            box_blur_v(&mut got, w, h, r, &mut Vec::new(), &mut Vec::new());
            assert_eq!(got, expected, "{w}x{h} r{r}");
        }
    }

    /// Painting in a band of rows is the full-frame painting shifted by whole rows: shapes, strokes, a transformed
    /// stroke and a shadow drawn wholly inside the band give the band's rows of a full-frame pass, byte for byte.
    #[test]
    fn a_band_paints_the_same_bytes_as_the_full_frame() {
        let (w, h, top, rows) = (120u32, 300u32, 137u32, 90u32);
        let draw = |cv: &mut Canvas| {
            cv.fill_all(Rgba::rgb(0xf8, 0xf9, 0xfa));
            cv.draw_shadow(20.3, 160.7, 70.2, 40.1, 9.5, 7.0, 1.3, None);
            cv.fill_rrect(20.3, 160.7, 90.5, 200.8, 9.5, Rgba::rgb(0x1a, 0x73, 0xe8));
            cv.stroke_rrect(30.25, 170.4, 80.6, 190.9, 5.0, 1.7, Rgba(0x20, 0x21, 0x24, 0xc0));
            cv.fill_circle(60.4, 210.6, 7.3, Rgba::rgb(0xd9, 0x30, 0x25));
            cv.stroke_polyline(&[(5.5, 150.2), (40.7, 199.9), (110.1, 172.3)], 2.6, Rgba::rgb(0x1e, 0x8e, 0x3e));
            draw_icon(cv, "Search", 70.0, 150.0, 30.0, 30.0, 26.4, Rgba::rgb(0x5f, 0x63, 0x68));
        };
        let mut full = vec![0u8; (w * h * 4) as usize];
        draw(&mut Canvas::new(&mut full, w, h, 0, w, h).expect("canvas"));
        let row = (w * 4) as usize;
        let mut band = vec![0u8; (w * rows * 4) as usize];
        draw(&mut Canvas::new(&mut band, w, rows, top, w, h).expect("canvas"));
        assert_eq!(band, &full[top as usize * row..(top + rows) as usize * row]);
    }

    /// The renderer's original horizontal pass (division).
    fn reference_h(a: &mut [u8], w: usize, h: usize, r: usize) {
        let div = (2 * r + 1) as u32;
        let mut row = vec![0u8; w];
        for y in 0..h {
            row.copy_from_slice(&a[y * w..(y + 1) * w]);
            let mut sum: u32 = row[..=r.min(w - 1)].iter().map(|v| *v as u32).sum();
            for x in 0..w {
                a[y * w + x] = (sum / div) as u8;
                if x + r + 1 < w {
                    sum += row[x + r + 1] as u32;
                }
                if x >= r {
                    sum -= row[x - r] as u32;
                }
            }
        }
    }

    /// The renderer's original shadow: a fresh silhouette pixmap, its alpha blurred column by column, drawn whole.
    #[allow(clippy::too_many_arguments)]
    fn reference_shadow(pm: &mut sk::Pixmap, x: f32, y: f32, w: f32, h: f32, radius: f32, level: f32, dpr: f32) {
        let sigma = (level * 0.6 * dpr).max(1.0);
        let off = level * 0.3 * dpr;
        let pad = (sigma * 2.6).ceil();
        let sw = (w + 2.0 * pad).ceil() as usize;
        let sh = (h + 2.0 * pad).ceil() as usize;
        let mut sp = sk::Pixmap::new(sw as u32, sh as u32).expect("pixmap");
        let path = rrect_path(pad, pad, pad + w, pad + h, radius).expect("path");
        sp.fill_path(&path, &Rgba(0, 0, 0, 0xff).paint(), sk::FillRule::Winding, sk::Transform::identity(), None);
        let mut a: Vec<u8> = sp.data().as_chunks::<4>().0.iter().map(|p| p[3]).collect();
        let r = ((sigma - 0.5).round() as usize).max(1);
        for _ in 0..3 {
            reference_h(&mut a, sw, sh, r);
            reference_v(&mut a, sw, sh, r);
        }
        for (px, av) in sp.data_mut().as_chunks_mut::<4>().0.iter_mut().zip(a) {
            *px = [0, 0, 0, av];
        }
        let opacity = (0.12 + level * 0.009).min(0.26);
        let paint = sk::PixmapPaint { opacity, ..Default::default() };
        pm.draw_pixmap((x - pad).round() as i32, (y - pad + off).round() as i32, sp.as_ref(), &paint, sk::Transform::identity(), None);
    }

    /// The cut, piecewise-composited shadow paints exactly the bytes of the original whole-raster one: alone, and with
    /// the opaque box it hides drawn over it - on a full frame and in bands.
    #[test]
    fn the_cut_shadow_paints_the_same_bytes_as_the_whole_raster() {
        let (fw, fh) = (1200u32, 1500u32);
        let cases: &[(f32, f32, f32, f32, f32, f32, f32)] = &[
            (0.0, 1300.4, 1080.0, 900.0, 44.3, 13.0, 2.769),
            (60.5, 200.25, 900.3, 380.7, 33.0, 7.0, 2.769),
            (40.0, 90.0, 100.0, 40.0, 20.0, 3.0, 2.769),
            (10.3, -7.6, 1100.0, 150.0, 0.0, 7.0, 2.769),
            (300.0, 300.0, 60.0, 900.0, 12.0, 13.0, 1.0),
            (-30.0, 500.0, 1300.0, 20.0, 10.0, 3.0, 3.5),
            (500.0, 700.0, 350.0, 350.0, 175.0, 7.0, 2.0),
        ];
        let row = fw as usize * 4;
        for &(x, y, w, h, radius, level, dpr) in cases {
            let ground = |pm: &mut sk::Pixmap| pm.fill(sk::Color::from_rgba8(0xe6, 0xea, 0xe3, 0xff));
            let mut expected = sk::Pixmap::new(fw, fh).expect("pixmap");
            ground(&mut expected);
            reference_shadow(&mut expected, x, y, w, h, radius, level, dpr);
            let radius_px = radius.min(w / 2.0).min(h / 2.0);
            let hidden = sk::IntRect::from_ltrb(
                x.ceil() as i32 + 1,
                (y + radius_px).ceil() as i32 + 1,
                (x + w).floor() as i32 - 1,
                (y + h - radius_px).floor() as i32 - 1,
            );
            let mut expected_box = expected.clone();
            let bx = rrect_path(x, y, x + w, y + h, radius_px).expect("box");
            expected_box.fill_path(&bx, &Rgba::WHITE.paint(), sk::FillRule::Winding, sk::Transform::identity(), None);
            for (top, rows) in [(0u32, fh), (617, 288), (1290, 210)] {
                // (A band boundary through the box's corners would cut its outline: compare the box on full frames only.)
                let variants = if top == 0 { vec![(None, false, &expected), (hidden, true, &expected_box)] } else { vec![(None, false, &expected)] };
                for (hide, with_box, want) in variants {
                    let mut got = vec![0u8; row * rows as usize];
                    let mut cv = Canvas::new(&mut got, fw, rows, top, fw, fh).expect("canvas");
                    cv.fill_all(Rgba::rgb(0xe6, 0xea, 0xe3));
                    cv.draw_shadow(x, y, w, h, radius_px, level, dpr, hide);
                    if with_box {
                        cv.fill_rrect(x, y, x + w, y + h, radius_px, Rgba::WHITE);
                    }
                    let band = &want.data()[top as usize * row..(top + rows) as usize * row];
                    assert!(got == band, "box {x},{y} {w}x{h} r{radius} level {level} dpr {dpr} box {with_box} hidden {} band {top}+{rows}", hide.is_some());
                }
            }
        }
    }

    /// Skipping the rows a later full-width opaque box covers changes no pixel of the final frame.
    #[test]
    fn an_image_skips_the_rows_an_opaque_box_covers_with_the_same_result() {
        let (fw, fh) = (300u32, 520u32);
        let mut img = sk::Pixmap::new(97, 131).expect("image");
        for (i, px) in img.data_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *px = [(i * 7 % 256) as u8, (i * 13 % 256) as u8, (i * 29 % 256) as u8, 255];
        }
        // A sheet (rounded top corners) and a bar, full width, painted over the image.
        let boxes = [(0.0f32, 330.6f32, 300.0f32, 190.0f32, 16.4f32), (0.0, 40.25, 300.0, 52.5, 0.0)];
        let hidden: Vec<(i32, i32)> = boxes
            .iter()
            .map(|&(x, y, w, h, r)| {
                let bx = crate::view::tests_support::box_style(Rgba::WHITE, r);
                crate::view::tests_support::opaque_rows(&bx, x, y, w, h, fw as f32).expect("opaque rows")
            })
            .collect();
        let paint = |rows: &[(i32, i32)], top: u32, n: u32| {
            let mut buf = vec![0u8; (fw * n * 4) as usize];
            let mut cv = Canvas::new(&mut buf, fw, n, top, fw, fh).expect("canvas");
            cv.fill_all(Rgba::rgb(0xe6, 0xea, 0xe3));
            cv.draw_image_xform(&img, -13.7, -21.3, 4.137, rows);
            for &(x, y, w, h, r) in &boxes {
                cv.fill_rrect(x, y, x + w, y + h, r, Rgba::WHITE);
            }
            buf
        };
        let (a0, b0) = (paint(&[], 0, fh), paint(&hidden, 0, fh));
        let diffs: Vec<(usize, usize)> = a0.as_chunks::<4>().0.iter().zip(b0.as_chunks::<4>().0).enumerate().filter(|(_, (p, q))| p != q).map(|(i, _)| (i % fw as usize, i / fw as usize)).collect();
        assert!(diffs.is_empty(), "hidden {hidden:?}: {} pixels differ, first {:?}, last {:?}", diffs.len(), &diffs[..diffs.len().min(6)], diffs.last());
        // In a band too (a scaled image is resampled through a shifted transform there, so compare band with band).
        assert!(paint(&[], 300, 120) == paint(&hidden, 300, 120));
    }

    #[test]
    fn around_a_hole_covers_the_rest_exactly() {
        let full = sk::IntRect::from_xywh(0, 0, 10, 10).expect("rect");
        let hole = sk::IntRect::from_xywh(2, 3, 4, 5).expect("rect");
        let parts: Vec<sk::IntRect> = around(full, hole).into_iter().flatten().collect();
        let area: u32 = parts.iter().map(|p| p.width() * p.height()).sum();
        assert_eq!(area, 100 - 20);
        assert!(parts.iter().all(|p| p.intersect(&hole).is_none()));
    }
}
