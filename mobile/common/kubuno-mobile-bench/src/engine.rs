//! How a frame is produced: the CPU work a shell does when the view (or its state) changed.

use kubuno_mobile_render::{
    register_input_fields, render_view, tiny_skia as sk, view_hits, Damage, FontHandle, Frame, ViewRenderer,
};

use crate::Mode;

/// Produces frames of a screen and exposes the last one.
pub trait Engine {
    fn name(&self) -> &'static str;
    /// Produce one frame of `src` for `mode` at `width`x`height`.
    fn frame(&mut self, src: &'static str, mode: Mode, width: u32, height: u32, font: &FontHandle) -> Result<(), String>;
    /// The last frame: (premultiplied RGBA bytes, width, height, stride in pixels).
    fn pixels(&self) -> Option<(&[u8], u32, u32, u32)>;
}

pub const DEFAULT: &str = "frame";
pub const NAMES: &str = "frame, legacy";

pub fn create(name: &str) -> Option<Box<dyn Engine>> {
    match name {
        "frame" => Some(Box::new(Shell { renderer: ViewRenderer::new(), buf: Vec::new(), size: (0, 0) })),
        "legacy" => Some(Box::new(Legacy { last: None })),
        _ => None,
    }
}

/// What a shell does now: one [`ViewRenderer`] and one frame buffer, kept for the window's life. A screen change lays
/// the view out and paints the whole frame; a repaint (a host control's new state) paints it again from the kept
/// layout; a typed key repaints only the rows of the text fields.
struct Shell {
    renderer: ViewRenderer,
    buf: Vec<u8>,
    size: (u32, u32),
}

impl Engine for Shell {
    fn name(&self) -> &'static str {
        "frame"
    }

    fn frame(&mut self, src: &'static str, mode: Mode, width: u32, height: u32, font: &FontHandle) -> Result<(), String> {
        if self.size != (width, height) {
            self.buf = vec![0; width as usize * height as usize * 4];
            self.size = (width, height);
            self.renderer.invalidate();
        }
        match mode {
            // Another screen: drop what the renderer laid out (as a navigation does), then paint everything.
            Mode::Nav => self.renderer = ViewRenderer::new(),
            // A host control's new state (e.g. a map pan): the frame is stale, the layout is not.
            Mode::Repaint => self.renderer.invalidate(),
            Mode::Type => {}
        }
        let damage = self.renderer.prepare(src, width, height, Some(font));
        let (top, bottom) = match damage {
            Damage::None => return Ok(()),
            Damage::Full => (0, height),
            Damage::Rows { top, bottom } => (top, bottom),
        };
        let mut frame = Frame { data: &mut self.buf, width, height, stride: width };
        self.renderer.paint(&mut frame, top, bottom, Some(font));
        Ok(())
    }

    fn pixels(&self) -> Option<(&[u8], u32, u32, u32)> {
        (self.size.0 > 0).then_some((self.buf.as_slice(), self.size.0, self.size.1, self.size.0))
    }
}

/// The shells' painter before the frame pipeline: on any change, a new pixmap rasterised from the parsed view
/// (`render_view`), then the view parsed and laid out a second time for its tap targets (`view_hits`), which are
/// registered with the text input. Every mode costs the same. (With the current renderer, this measures the
/// compatibility API.)
struct Legacy {
    last: Option<sk::Pixmap>,
}

impl Engine for Legacy {
    fn name(&self) -> &'static str {
        "legacy"
    }

    fn frame(&mut self, src: &'static str, _mode: Mode, width: u32, height: u32, font: &FontHandle) -> Result<(), String> {
        // The painter kept no pixmap between frames (it was uploaded, then dropped).
        self.last = None;
        let pm = render_view(src, width, height, Some(font), None).ok_or("cannot allocate the view pixmap")?;
        let hits = view_hits(src, width, height, Some(font), None);
        register_input_fields(&hits);
        self.last = Some(pm);
        Ok(())
    }

    fn pixels(&self) -> Option<(&[u8], u32, u32, u32)> {
        self.last.as_ref().map(|p| (p.data(), p.width(), p.height(), p.width()))
    }
}
