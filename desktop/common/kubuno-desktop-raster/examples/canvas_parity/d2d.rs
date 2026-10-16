//! The Direct2D reference (Windows only): the same sheet through `D2dCanvas`, offscreen on WARP, read
//! back to RGBA.

use std::time::Instant;

use kubuno_drive_desktop_app_controls::renderer::Device;
use kubuno_drive_desktop_app_controls::{D2dCanvas, Renderer, Theme};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Direct2D::D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE;

use crate::sheet;

pub struct D2dFrame {
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA8.
    pub pixels: Vec<u8>,
    pub regions: Vec<sheet::Region>,
    /// Paint + EndDraw of each timed frame, ms.
    pub frame_ms: Vec<f64>,
}

/// Renders the sheet `frames` times (the last one is read back). `font_override`: `None` = today's
/// UI font (Segoe UI Variable, from the system), `Some("Selawik")` = the bundled UI font.
pub fn render(theme: &Theme, scale: f32, font_override: Option<&str>, device: Device, frames: usize) -> Result<D2dFrame, String> {
    let renderer = Renderer::new_offscreen(96.0 * scale, font_override, device).map_err(|e| e.to_string())?;
    let (w, h) = ((sheet::WIDTH * scale).round() as u32, (sheet::HEIGHT * scale).round() as u32);
    let target = renderer.create_target(w, h).map_err(|e| e.to_string())?;
    let ctx = &renderer.d2d_context;
    let mut regions = Vec::new();
    let mut frame_ms = Vec::new();
    unsafe {
        ctx.SetTarget(&target);
        // What the composition swap chain gives in practice (premultiplied target): grayscale text.
        ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    }
    for _ in 0..frames.max(1) {
        let start = Instant::now();
        let canvas = D2dCanvas::new(&renderer, theme).map_err(|e| e.to_string())?;
        canvas.set_scale(scale);
        unsafe {
            ctx.BeginDraw();
            ctx.Clear(Some(&D2D1_COLOR_F::from(theme.window_background)));
        }
        regions = sheet::paint(&canvas, None);
        unsafe { ctx.EndDraw(None, None).map_err(|e| e.to_string())? };
        frame_ms.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let (width, height, pixels) = renderer.read_back(&target).map_err(|e| e.to_string())?;
    Ok(D2dFrame { width, height, pixels, regions, frame_ms })
}
