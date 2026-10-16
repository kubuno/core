//! Canvas v2 pens as tiny-skia strokes (Direct2D's conventions: dashes in multiples of the pen width,
//! the dash caps those of the line's end), and the one colour that stands for a gradient brush.
//! Gradients themselves are evaluated by `gradient`.

use kubuno_desktop_gfx::{Brush, Color, GradientStop, LineCap, LineJoin, Pen};
use tiny_skia::{Stroke, StrokeDash};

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
