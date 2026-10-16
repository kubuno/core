//! How a frame is produced: the CPU work the shells' painter does when the view (or its state) changed.

use kubuno_mobile_render::{register_input_fields, render_view, tiny_skia as sk, view_hits, FontHandle};

use crate::Mode;

/// Produces frames of a screen and exposes the last one.
pub trait Engine {
    fn name(&self) -> &'static str;
    /// Produce one frame of `src` for `mode` at `width`x`height`.
    fn frame(&mut self, src: &'static str, mode: Mode, width: u32, height: u32, font: &FontHandle) -> Result<(), String>;
    /// The last frame: (premultiplied RGBA bytes, width, height, stride in pixels).
    fn pixels(&self) -> Option<(&[u8], u32, u32, u32)>;
}

pub const DEFAULT: &str = "legacy";
pub const NAMES: &str = "legacy";

pub fn create(name: &str) -> Option<Box<dyn Engine>> {
    match name {
        "legacy" => Some(Box::new(Legacy { last: None })),
        _ => None,
    }
}

/// The shells' painter before the frame pipeline: on any change, a new pixmap rasterised from the parsed view
/// (`render_view`), then the view parsed and laid out a second time for its tap targets (`view_hits`), which are
/// registered with the text input. Every mode costs the same.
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
