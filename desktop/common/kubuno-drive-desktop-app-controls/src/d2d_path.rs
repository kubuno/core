//! Building Direct2D path geometries from the icons SVG path data (Windows only).
//!
//! This is the parser the vector icons were always drawn with: it feeds the Direct2D sink directly
//! (arcs as `AddArc`, coordinates in `f32`), so the Direct2D backend keeps drawing exactly the same
//! pixels as before the portable paths. The portable backend parses the same data into `kurbo`
//! paths instead (`themed_icon::parse_path`).

use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_BEZIER_SEGMENT, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN,
    D2D1_FILL_MODE_ALTERNATE, D2D1_FILL_MODE_WINDING, D2D_SIZE_F,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Factory, ID2D1PathGeometry, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL,
    D2D1_SWEEP_DIRECTION_CLOCKWISE, D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
};

/// Minimal SVG path parser feeding a D2D geometry sink.
/// Minimal SVG path parser feeding a D2D geometry sink.
pub fn build_geometry(factory: &ID2D1Factory, data: &str) -> Option<ID2D1PathGeometry> {
    unsafe {
        let geometry = factory.CreatePathGeometry().ok()?;
        let sink = geometry.Open().ok()?;
        // XAML default fill rule: EvenOdd; an "F1" prefix selects Nonzero.
        let mut data = data.trim();
        let mut fill_mode = D2D1_FILL_MODE_ALTERNATE;
        if let Some(rest) = data.strip_prefix("F1") {
            fill_mode = D2D1_FILL_MODE_WINDING;
            data = rest.trim_start();
        } else if let Some(rest) = data.strip_prefix("F0") {
            data = rest.trim_start();
        }
        sink.SetFillMode(fill_mode);

        let mut chars = data.chars().peekable();
        let mut command = ' ';
        let mut current = windows_numerics::Vector2::default();
        let mut start = windows_numerics::Vector2::default();
        let mut last_c2 = windows_numerics::Vector2::default();
        let mut in_figure = false;

        let read_number = |chars: &mut std::iter::Peekable<std::str::Chars>| -> Option<f32> {
            let mut s = String::new();
            while let Some(&c) = chars.peek() {
                if c == ',' || c.is_whitespace() {
                    chars.next();
                    if !s.is_empty() {
                        break;
                    }
                } else if c == '-' && !s.is_empty() && !s.ends_with('e') {
                    break;
                } else if c.is_ascii_digit() || c == '.' && !s.contains('.') || c == '-' {
                    // A second '.' starts a new number ("1.5.5" = 1.5, 0.5).
                    if c == '.' && s.contains('.') {
                        break;
                    }
                    s.push(c);
                    chars.next();
                } else {
                    break;
                }
            }
            s.parse().ok()
        };

        loop {
            // Next command letter, or implicit repeat of the previous one.
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || c == ',' {
                    chars.next();
                } else {
                    break;
                }
            }
            let Some(&next) = chars.peek() else { break };
            if next.is_alphabetic() {
                command = next;
                chars.next();
            } else if command == 'm' {
                command = 'l'; // SVG: subsequent implicit pairs after m are lineto
            } else if command == 'M' {
                command = 'L';
            }

            let rel = command.is_lowercase();
            match command.to_ascii_lowercase() {
                'm' => {
                    let x = read_number(&mut chars)?;
                    let y = read_number(&mut chars)?;
                    if in_figure {
                        sink.EndFigure(D2D1_FIGURE_END_OPEN);
                    }
                    current = if rel {
                        windows_numerics::Vector2 { X: current.X + x, Y: current.Y + y }
                    } else {
                        windows_numerics::Vector2 { X: x, Y: y }
                    };
                    start = current;
                    sink.BeginFigure(current, D2D1_FIGURE_BEGIN_FILLED);
                    in_figure = true;
                }
                'l' => {
                    let x = read_number(&mut chars)?;
                    let y = read_number(&mut chars)?;
                    current = if rel {
                        windows_numerics::Vector2 { X: current.X + x, Y: current.Y + y }
                    } else {
                        windows_numerics::Vector2 { X: x, Y: y }
                    };
                    sink.AddLine(current);
                }
                'h' => {
                    let x = read_number(&mut chars)?;
                    current.X = if rel { current.X + x } else { x };
                    sink.AddLine(current);
                }
                'v' => {
                    let y = read_number(&mut chars)?;
                    current.Y = if rel { current.Y + y } else { y };
                    sink.AddLine(current);
                }
                'c' | 's' => {
                    let (p1, p2, p3);
                    if command.eq_ignore_ascii_case(&'c') {
                        let (x1, y1) = (read_number(&mut chars)?, read_number(&mut chars)?);
                        let (x2, y2) = (read_number(&mut chars)?, read_number(&mut chars)?);
                        let (x3, y3) = (read_number(&mut chars)?, read_number(&mut chars)?);
                        p1 = offset(current, x1, y1, rel);
                        p2 = offset(current, x2, y2, rel);
                        p3 = offset(current, x3, y3, rel);
                    } else {
                        // Smooth curve: first control = reflection of last c2.
                        let (x2, y2) = (read_number(&mut chars)?, read_number(&mut chars)?);
                        let (x3, y3) = (read_number(&mut chars)?, read_number(&mut chars)?);
                        p1 = windows_numerics::Vector2 {
                            X: 2.0 * current.X - last_c2.X,
                            Y: 2.0 * current.Y - last_c2.Y,
                        };
                        p2 = offset(current, x2, y2, rel);
                        p3 = offset(current, x3, y3, rel);
                    }
                    sink.AddBezier(&D2D1_BEZIER_SEGMENT { point1: p1, point2: p2, point3: p3 });
                    last_c2 = p2;
                    current = p3;
                    continue; // skip the reset of last_c2 below
                }
                'a' => {
                    // Elliptical arc: rx ry x-rotation large-arc sweep x y.
                    let rx = read_number(&mut chars)?;
                    let ry = read_number(&mut chars)?;
                    let rotation = read_number(&mut chars)?;
                    let large = read_number(&mut chars)?;
                    let sweep = read_number(&mut chars)?;
                    let x = read_number(&mut chars)?;
                    let y = read_number(&mut chars)?;
                    let end = offset(current, x, y, rel);
                    sink.AddArc(&D2D1_ARC_SEGMENT {
                        point: end,
                        size: D2D_SIZE_F { width: rx, height: ry },
                        rotationAngle: rotation,
                        sweepDirection: if sweep != 0.0 {
                            D2D1_SWEEP_DIRECTION_CLOCKWISE
                        } else {
                            D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE
                        },
                        arcSize: if large != 0.0 { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
                    });
                    current = end;
                }
                'z' => {
                    if in_figure {
                        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                        in_figure = false;
                    }
                    current = start;
                }
                _ => {
                    tracing::warn!("unsupported path command '{command}'");
                    return None;
                }
            }
            last_c2 = current;
        }
        if in_figure {
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
        }
        sink.Close().ok()?;
        Some(geometry)
    }
}

fn offset(base: windows_numerics::Vector2, x: f32, y: f32, rel: bool) -> windows_numerics::Vector2 {
    if rel {
        windows_numerics::Vector2 { X: base.X + x, Y: base.Y + y }
    } else {
        windows_numerics::Vector2 { X: x, Y: y }
    }
}
