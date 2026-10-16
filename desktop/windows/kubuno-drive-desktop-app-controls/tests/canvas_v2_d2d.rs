//! The Direct2D implementation of the Canvas v2 primitives, rendered offscreen on WARP (deterministic,
//! no GPU needed) and read back.
#![cfg(windows)]

use kubuno_desktop_gfx::{Affine, Brush, Color, FillRule, Path, Pen, Point, TextFormat, TextLayout, TextRun};
use kubuno_drive_desktop_app_controls::renderer::Device;
use kubuno_drive_desktop_app_controls::{Canvas, D2dCanvas, Rect, Renderer, Theme};

const W: u32 = 64;
const H: u32 = 64;

/// Renders `paint` on a transparent 64 x 64 surface at 96 DPI; premultiplied RGBA.
fn render(paint: impl Fn(&dyn Canvas)) -> Vec<u8> {
    let renderer = Renderer::new_offscreen(96.0, None, Device::Warp).expect("offscreen renderer");
    let target = renderer.create_target(W, H).expect("target");
    let theme = Theme::light();
    unsafe {
        renderer.d2d_context.SetTarget(&target);
        renderer.d2d_context.BeginDraw();
        renderer.d2d_context.Clear(Some(&Color::TRANSPARENT.into()));
    }
    {
        let canvas = D2dCanvas::new(&renderer, &theme).expect("canvas");
        paint(&canvas);
    }
    unsafe { renderer.d2d_context.EndDraw(None, None) }.expect("EndDraw");
    renderer.read_back(&target).expect("read back").2
}

fn px(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y * W + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

fn square(x: f64, y: f64, s: f64) -> Path {
    let mut p = Path::new();
    p.move_to((x, y));
    p.line_to((x + s, y));
    p.line_to((x + s, y + s));
    p.line_to((x, y + s));
    p.close_path();
    p
}

const RED: Color = Color::new(1.0, 0.0, 0.0, 1.0);

#[test]
fn fill_path_and_transform() {
    let out = render(|c| {
        c.fill_path(&square(0.0, 0.0, 10.0), FillRule::NonZero, &Brush::Solid(RED));
        c.push_transform(&Affine::translate((30.0, 30.0)));
        c.fill_path(&square(0.0, 0.0, 10.0), FillRule::NonZero, &Brush::Solid(RED));
        c.pop_transform();
    });
    assert_eq!(px(&out, 5, 5), [255, 0, 0, 255]);
    assert_eq!(px(&out, 35, 35), [255, 0, 0, 255], "drawn under the pushed transform");
    assert_eq!(px(&out, 20, 20), [0, 0, 0, 0]);
}

#[test]
fn layers_compose_with_their_opacity_and_clip() {
    let out = render(|c| {
        c.push_layer(0.5, Some(&square(0.0, 0.0, 16.0)));
        c.fill_path(&square(0.0, 0.0, 32.0), FillRule::NonZero, &Brush::Solid(RED));
        c.pop_layer();
    });
    let inside = px(&out, 8, 8);
    assert!((126..=129).contains(&inside[3]), "half opaque: {inside:?}");
    assert_eq!(px(&out, 24, 24), [0, 0, 0, 0], "outside the clip");
}

#[test]
fn stroke_path_and_gradient() {
    let out = render(|c| {
        let mut line = Path::new();
        line.move_to((4.0, 32.0));
        line.line_to((60.0, 32.0));
        c.stroke_path(&line, &Pen::round(4.0), &Brush::Solid(RED));
        let stops = vec![
            kubuno_desktop_gfx::GradientStop { offset: 0.0, color: Color::BLACK },
            kubuno_desktop_gfx::GradientStop { offset: 1.0, color: Color::WHITE },
        ];
        let brush = Brush::Linear { start: Point::new(0.0, 0.0), end: Point::new(64.0, 0.0), stops };
        c.fill_path(&square(0.0, 50.0, 64.0), FillRule::NonZero, &brush);
    });
    assert_eq!(px(&out, 32, 32), [255, 0, 0, 255]);
    let (left, right) = (px(&out, 2, 55), px(&out, 61, 55));
    assert!(left[0] < 40 && right[0] > 215, "{left:?} .. {right:?}");
}

#[test]
fn images_and_text_layouts_draw_and_text_measures() {
    let image = kubuno_desktop_gfx::Image::from_premultiplied_rgba(2, 2, [0, 0, 255, 255].repeat(4)).expect("image");
    let out = render(|c| {
        c.draw_image(&image, &Rect::new(0.0, 0.0, 8.0, 8.0), None, 1.0, None);
        let format = TextFormat::new("Segoe UI", 20.0, 700);
        let layout = TextLayout::new("Ab", format, 64.0, 40.0).with_run(TextRun {
            range: 0..1,
            color: Some(RED),
            ..Default::default()
        });
        c.draw_text_layout(&layout, Point::new(16.0, 16.0), &Brush::Solid(Color::BLACK));
    });
    assert_eq!(px(&out, 4, 4), [0, 0, 255, 255]);
    let reddish = (16..W).flat_map(|x| (16..H).map(move |y| (x, y))).any(|(x, y)| {
        let p = px(&out, x, y);
        p[3] > 200 && p[0] > 200 && p[1] < 60
    });
    let dark = (16..W).flat_map(|x| (16..H).map(move |y| (x, y))).any(|(x, y)| {
        let p = px(&out, x, y);
        p[3] > 200 && p[0] < 60
    });
    assert!(reddish && dark, "the run colour and the default brush are both drawn");

    let renderer = Renderer::new_offscreen(96.0, None, Device::Warp).expect("renderer");
    let theme = Theme::light();
    let canvas = D2dCanvas::new(&renderer, &theme).expect("canvas");
    let format = TextFormat::new("Segoe UI", 20.0, 400);
    let m = canvas.measure_text("Kubuno", &format);
    assert_eq!(m.width, canvas.measure("Kubuno", &format));
    assert!(m.ascent > 10.0 && m.descent > 2.0 && m.height >= m.ascent + m.descent - 0.01, "{m:?}");
}
