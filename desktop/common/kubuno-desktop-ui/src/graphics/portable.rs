//! Executes ops with Canvas v2 (transforms, path clips, paths with brushes and pens, transformed
//! images, laid-out text): the full `Graphics` API on any canvas that implements it - the portable
//! raster canvas on every OS, the Direct2D canvases when they do not lend their renderer. It
//! follows the Direct2D executor (`d2d.rs`) op by op: the clips in the transform they were set in
//! (an axis-aligned rectangle as an axis-aligned clip, anything else as a path layer), then the op's
//! own transform, the shape unsnapped, and the canvas told what was drawn.
//!
//! Not expressible through Canvas v2, hence approximated: aliased edges (`SmoothingMode::None`) and
//! the text rendering hints are drawn anti-aliased; tiled gradients (`WrapMode::Tile*`) and a
//! radial gradient's moved focus draw clamped and centred; `CompositingMode::SourceCopy` is honoured
//! by `Clear` only.

use kubuno_desktop_gfx as gfx;
use kubuno_drive_desktop_app_controls::{Canvas, Rect};
use kurbo::Shape as _;

use super::display::{ClipShape, Op, Shape};
use super::paint::{Brush, LineCap, LineJoin, Pen, PenAlignment};
use super::path::{FillMode, GraphicsPath, Segment};
use super::text::{Font, FontStyle, StringAlignment, StringFormat, StringFormatFlags, StringTrimming};
use super::types::{Matrix, RectExt};

/// Flattening tolerance of curves built here (ellipses, arcs), in DIP.
const TOLERANCE: f64 = 0.01;

pub fn execute(c: &dyn Canvas, op: &Op) {
    let Some(state) = op.state() else {
        if let Op::Canvas(call) = op {
            super::run_canvas_call(c, call);
        }
        return;
    };
    // The clips, each in the transform it was set in.
    let mut pushed = Vec::with_capacity(state.clips.len());
    for clip in state.clips.iter() {
        match &clip.shape {
            ClipShape::Rect(r) if clip.transform.is_axis_aligned() => {
                c.push_clip(&clip.transform.transform_bounds(r));
                pushed.push(false);
            }
            shape => {
                let mut path = match shape {
                    ClipShape::Rect(r) => {
                        let mut p = GraphicsPath::new();
                        p.add_rectangle(*r);
                        p
                    }
                    ClipShape::Path(p) => p.clone(),
                };
                path.transform(&clip.transform);
                c.push_layer(1.0, Some(&to_path(&path)));
                pushed.push(true);
            }
        }
    }
    let m = state.transform;
    match op {
        // The icon is placed by the canvas itself (its pixel snapping): the rectangle and size
        // transformed, no transform pushed - as the Direct2D executor does.
        Op::Icon { name, rect, size, color, .. } => c.vector_icon(name, &m.transform_bounds(rect), size * m.mean_scale(), &color.to_d2d()),
        Op::Clear { color, .. } => {
            let area = state.clip_bounds().unwrap_or(Rect::new(-1.0e6, -1.0e6, 1.0e6, 1.0e6));
            c.erase_rounded(&area, 0.0);
            c.fill_path(&area.to_kurbo().to_path(TOLERANCE), gfx::FillRule::NonZero, &gfx::Brush::Solid(color.to_d2d()));
        }
        _ => {
            let transformed = !m.is_identity();
            if transformed {
                c.push_transform(&affine(&m));
            }
            draw(c, op);
            if transformed {
                c.pop_transform();
            }
        }
    }
    for layer in pushed.iter().rev() {
        if *layer {
            c.pop_layer();
        } else {
            c.pop_clip();
        }
    }
    if let Some(b) = op.bounds() {
        c.note_drawn(&b);
    }
}

fn draw(c: &dyn Canvas, op: &Op) {
    match op {
        Op::Fill { shape, brush, .. } => {
            if matches!(shape, Shape::Line(..)) {
                return;
            }
            let rule = match shape {
                Shape::Path(p) => fill_rule(p.fill_mode),
                _ => gfx::FillRule::NonZero,
            };
            c.fill_path(&shape_path(shape, 0.0), rule, &brush_of(brush));
        }
        Op::Stroke { shape, pen, .. } => {
            let inset = if pen.alignment == PenAlignment::Inset { pen.width / 2.0 } else { 0.0 };
            c.stroke_path(&shape_path(shape, inset), &pen_of(pen), &brush_of(&pen.brush));
        }
        Op::Text { text, font, brush, layout, format, .. } => {
            let layout_value = text_layout(c, text, font, layout, format);
            let clip = !format.flags.contains(StringFormatFlags::NO_CLIP);
            if clip {
                c.push_clip(layout);
            }
            c.draw_text_layout(&layout_value, gfx::Point::new(layout.left, layout.top), &brush_of(brush));
            if clip {
                c.pop_clip();
            }
        }
        Op::Image { image, dest, src, opacity, .. } => {
            if let Some(bitmap) = image.bitmap_portable() {
                c.draw_image(&bitmap, dest, src.as_ref(), *opacity, None);
            }
        }
        Op::Icon { .. } | Op::Clear { .. } | Op::Canvas(_) => {}
    }
}

/// The text format of `font`: the theme's own format for a plain role, else one for its family,
/// size and weight (the Direct2D executor's rule).
pub(super) fn font_format(c: &dyn Canvas, font: &Font) -> gfx::TextFormat {
    let role = super::role_format(c.formats(), font.role);
    if font.is_plain_role() {
        return role.clone();
    }
    let family = font.family.clone().unwrap_or_else(|| role.family.to_string());
    let size = font.size.unwrap_or(role.size).max(0.1);
    let bold = font.style.contains(FontStyle::BOLD) || role.weight >= gfx::weight::BOLD && font.family.is_none();
    let italic = font.style.contains(FontStyle::ITALIC);
    let weight = if bold {
        gfx::weight::BOLD
    } else if font.family.is_none() {
        role.weight
    } else {
        gfx::weight::NORMAL
    };
    let mut f = gfx::TextFormat::new(&family, size, weight);
    if italic {
        f = f.with_style(gfx::FontStyle::Italic);
    }
    f.locale = std::sync::Arc::from("");
    f
}

/// `text` in `font` laid out in `rect` as `format` says (alignment both ways, wrapping, trimming,
/// direction, decorations).
pub(super) fn text_layout(c: &dyn Canvas, text: &str, font: &Font, rect: &Rect, format: &StringFormat) -> gfx::TextLayout {
    let mut f = font_format(c, font);
    f.wrap = if format.wraps() { gfx::WordWrap::Wrap } else { gfx::WordWrap::NoWrap };
    if format.flags.contains(StringFormatFlags::DIRECTION_RIGHT_TO_LEFT) {
        f.direction = gfx::ReadingDirection::RightToLeft;
    }
    let mut l = gfx::TextLayout::new(text, f, rect.width().max(0.0), rect.height().max(0.0));
    l.align = match format.alignment {
        StringAlignment::Near => gfx::TextAlign::Leading,
        StringAlignment::Center => gfx::TextAlign::Center,
        StringAlignment::Far => gfx::TextAlign::Trailing,
    };
    l.paragraph_align = match format.line_alignment {
        StringAlignment::Near => gfx::ParagraphAlign::Near,
        StringAlignment::Center => gfx::ParagraphAlign::Center,
        StringAlignment::Far => gfx::ParagraphAlign::Far,
    };
    l.ellipsis = matches!(format.trimming, StringTrimming::EllipsisCharacter | StringTrimming::EllipsisWord | StringTrimming::EllipsisPath);
    let underline = font.style.contains(FontStyle::UNDERLINE);
    let strike = font.style.contains(FontStyle::STRIKEOUT);
    if underline || strike {
        l.runs.push(gfx::TextRun { range: 0..text.len(), underline, strikethrough: strike, ..Default::default() });
    }
    l
}

/// The size of `text` laid out for `format`, wrapped at `max_width` (the Direct2D executor's
/// `measure`, through Canvas v2).
pub(super) fn measure(c: &dyn Canvas, text: &str, font: &Font, max_width: Option<f32>, format: &StringFormat) -> (f32, f32) {
    const UNBOUNDED: f32 = 65_536.0;
    let width = max_width.filter(|w| *w > 0.0 && format.wraps()).unwrap_or(UNBOUNDED);
    let fmt = if max_width.is_some() { *format } else { format.with_flags(StringFormatFlags::NO_WRAP) };
    let fmt = fmt.with_alignment(StringAlignment::Near).with_line_alignment(StringAlignment::Near);
    let l = text_layout(c, text, font, &Rect::new(0.0, 0.0, width, UNBOUNDED), &fmt);
    let (w, w_trailing, h) = c.measure_text_layout(&l);
    (if format.flags.contains(StringFormatFlags::MEASURE_TRAILING_SPACES) { w_trailing } else { w }, h)
}

fn affine(m: &Matrix) -> gfx::Affine {
    gfx::Affine::new([m.m11 as f64, m.m12 as f64, m.m21 as f64, m.m22 as f64, m.dx as f64, m.dy as f64])
}

fn fill_rule(mode: FillMode) -> gfx::FillRule {
    match mode {
        FillMode::Alternate => gfx::FillRule::EvenOdd,
        FillMode::Winding => gfx::FillRule::NonZero,
    }
}

/// The outline of `shape`, a rectangle-like one inset by `inset` (an inset pen).
fn shape_path(shape: &Shape, inset: f32) -> gfx::Path {
    let k = |r: &Rect| r.inflated(-inset, -inset).to_kurbo();
    match shape {
        Shape::Line(a, b) => {
            let mut p = gfx::Path::new();
            p.move_to((a.x as f64, a.y as f64));
            p.line_to((b.x as f64, b.y as f64));
            p
        }
        Shape::Rect(r) => k(r).to_path(TOLERANCE),
        Shape::RoundedRect(r, rx, ry) => {
            let radius = ((rx - inset).max(0.0)).min((ry - inset).max(0.0)) as f64;
            kurbo::RoundedRect::from_rect(k(r), radius).to_path(TOLERANCE)
        }
        Shape::Ellipse(r) => kurbo::Ellipse::from_rect(k(r)).to_path(TOLERANCE),
        Shape::Path(p) => to_path(p),
    }
}

/// A `GraphicsPath` as a portable path (arcs converted exactly as SVG arcs, to cubics).
pub(super) fn to_path(path: &GraphicsPath) -> gfx::Path {
    let pt = |p: super::types::PointF| kurbo::Point::new(p.x as f64, p.y as f64);
    let mut out = gfx::Path::new();
    for f in &path.figures {
        if f.segments.is_empty() {
            continue;
        }
        out.move_to(pt(f.start));
        let mut from = pt(f.start);
        for s in &f.segments {
            match *s {
                Segment::Line(p) => {
                    out.line_to(pt(p));
                    from = pt(p);
                }
                Segment::Bezier(a, b, e) => {
                    out.curve_to(pt(a), pt(b), pt(e));
                    from = pt(e);
                }
                Segment::Arc { end, radius_x, radius_y, rotation, large, clockwise } => {
                    let arc = kurbo::SvgArc {
                        from,
                        to: pt(end),
                        radii: kurbo::Vec2::new(radius_x.max(0.0) as f64, radius_y.max(0.0) as f64),
                        x_rotation: (rotation as f64).to_radians(),
                        large_arc: large,
                        sweep: clockwise,
                    };
                    match kurbo::Arc::from_svg_arc(&arc) {
                        Some(a) => a.to_cubic_beziers(TOLERANCE, |p1, p2, p3| out.curve_to(p1, p2, p3)),
                        None => out.line_to(pt(end)),
                    }
                    from = pt(end);
                }
            }
        }
        if f.closed {
            out.close_path();
        }
    }
    out
}

fn brush_of(b: &Brush) -> gfx::Brush {
    let stops = |s: &[super::paint::GradientStop]| s.iter().map(|g| gfx::GradientStop { offset: g.position, color: g.color.to_d2d() }).collect();
    match b {
        Brush::Solid(c) => gfx::Brush::Solid(c.to_d2d()),
        Brush::Linear(l) => gfx::Brush::Linear { start: l.start, end: l.end, stops: stops(&l.stops) },
        Brush::Radial(r) => gfx::Brush::Radial { center: r.center, radius_x: r.radius_x, radius_y: r.radius_y, stops: stops(&r.stops) },
    }
}

fn pen_of(p: &Pen) -> gfx::Pen {
    let cap = |c: LineCap| match c {
        LineCap::Flat => gfx::LineCap::Butt,
        LineCap::Square => gfx::LineCap::Square,
        // A triangle cap is drawn round (the closest cap the portable pen has).
        LineCap::Round | LineCap::Triangle => gfx::LineCap::Round,
    };
    let pattern = p.effective_pattern();
    gfx::Pen {
        width: p.width,
        dash: (!pattern.is_empty()).then(|| pattern.to_vec()),
        dash_offset: p.dash_offset,
        start_cap: cap(p.start_cap),
        end_cap: cap(if pattern.is_empty() { p.end_cap } else { p.dash_cap }),
        join: match p.line_join {
            LineJoin::Miter | LineJoin::MiterClipped => gfx::LineJoin::Miter,
            LineJoin::Bevel => gfx::LineJoin::Bevel,
            LineJoin::Round => gfx::LineJoin::Round,
        },
        miter_limit: p.miter_limit,
    }
}
