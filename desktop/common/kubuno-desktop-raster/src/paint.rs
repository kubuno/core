//! Canvas v2 brushes and pens as tiny-skia paints and strokes, with Direct2D's conventions: stops
//! interpolated in straight sRGB and clamped past the ends (`D2D1_EXTEND_MODE_CLAMP`), dashes in
//! multiples of the pen width, the dash caps those of the line's end.

use kubuno_desktop_gfx::{Brush, Color, GradientStop, LineCap, LineJoin, Pen};
use tiny_skia::{Paint, Point, SpreadMode, Stroke, StrokeDash, Transform};

fn sk(c: &Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba(c.r.clamp(0.0, 1.0), c.g.clamp(0.0, 1.0), c.b.clamp(0.0, 1.0), c.a.clamp(0.0, 1.0))
        .unwrap_or(tiny_skia::Color::TRANSPARENT)
}

fn stops(stops: &[GradientStop]) -> Vec<tiny_skia::GradientStop> {
    let mut sorted: Vec<&GradientStop> = stops.iter().collect();
    sorted.sort_by(|a, b| a.offset.total_cmp(&b.offset));
    sorted.into_iter().map(|s| tiny_skia::GradientStop::new(s.offset.clamp(0.0, 1.0), sk(&s.color))).collect()
}

/// The paint of `brush` (anti-aliased); `None` for a gradient without stops.
pub fn brush_paint(brush: &Brush) -> Option<Paint<'static>> {
    let mut paint = Paint { anti_alias: true, ..Paint::default() };
    match brush {
        Brush::Solid(c) => paint.set_color(sk(c)),
        Brush::Linear { start, end, stops: s } => {
            let list = stops(s);
            let last = last_color(s)?;
            paint.shader = tiny_skia::LinearGradient::new(Point::from_xy(start.x, start.y), Point::from_xy(end.x, end.y), list, SpreadMode::Pad, Transform::identity())
                // A degenerate gradient (start = end) shows its last colour, as Direct2D does.
                .unwrap_or(tiny_skia::Shader::SolidColor(last));
        }
        Brush::Radial { center, radius_x, radius_y, stops: s } => {
            let list = stops(s);
            let last = last_color(s)?;
            let (rx, ry) = (radius_x.max(0.0), radius_y.max(0.0));
            if rx <= 0.0 || ry <= 0.0 {
                paint.set_color(last);
                return Some(paint);
            }
            // An ellipse: a circle of radius `rx` squeezed vertically about the centre.
            let squeeze = Transform::from_translate(center.x, center.y).pre_scale(1.0, ry / rx).pre_translate(-center.x, -center.y);
            let c = Point::from_xy(center.x, center.y);
            paint.shader = tiny_skia::RadialGradient::new(c, 0.0, c, rx, list, SpreadMode::Pad, squeeze)
                .unwrap_or(tiny_skia::Shader::SolidColor(last));
        }
    }
    Some(paint)
}

/// The colour of the last stop (by offset); `None` without stops.
fn last_color(s: &[GradientStop]) -> Option<tiny_skia::Color> {
    s.iter().max_by(|a, b| a.offset.total_cmp(&b.offset)).map(|g| sk(&g.color))
}

/// One colour standing for `brush` (a gradient's middle stop).
pub fn representative(brush: &Brush) -> Color {
    match brush {
        Brush::Solid(c) => *c,
        Brush::Linear { stops, .. } | Brush::Radial { stops, .. } => {
            let mut sorted: Vec<&GradientStop> = stops.iter().collect();
            sorted.sort_by(|a, b| a.offset.total_cmp(&b.offset));
            sorted.get(sorted.len() / 2).map(|s| s.color).unwrap_or(Color::BLACK)
        }
    }
}

/// The tiny-skia stroke of `pen` (Direct2D: the dash pattern and offset are in multiples of the
/// width, the dashes take the end cap).
pub fn pen_stroke(pen: &Pen) -> Stroke {
    let cap = |c: LineCap| match c {
        LineCap::Butt => tiny_skia::LineCap::Butt,
        LineCap::Round => tiny_skia::LineCap::Round,
        LineCap::Square => tiny_skia::LineCap::Square,
    };
    let dash = pen.dash.as_deref().filter(|d| !d.is_empty()).and_then(|d| {
        let w = pen.width.max(0.0);
        let mut list: Vec<f32> = d.iter().map(|v| (v * w).max(0.0)).collect();
        if list.len() % 2 == 1 {
            list.extend_from_within(..);
        }
        StrokeDash::new(list, pen.dash_offset * w)
    });
    Stroke {
        width: pen.width.max(0.0),
        miter_limit: pen.miter_limit.max(1.0),
        line_cap: cap(if dash.is_some() { pen.end_cap } else { pen.start_cap }),
        line_join: match pen.join {
            LineJoin::Miter => tiny_skia::LineJoin::Miter,
            LineJoin::Round => tiny_skia::LineJoin::Round,
            LineJoin::Bevel => tiny_skia::LineJoin::Bevel,
        },
        dash,
    }
}
