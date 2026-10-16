//! [`Image`]: a picture to draw - a file decoded on first use for the surface's device, or a bitmap
//! the caller already holds.

use kubuno_desktop_gfx as gfx;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

#[cfg(windows)]
use kubuno_drive_desktop_app_controls::Renderer;

use super::types::SizeF;

#[derive(Clone)]
enum Source {
    File(Rc<str>),
    Bitmap(gfx::Image),
}

/// A picture (`System.Drawing.Image`): cheap to clone, decoded lazily.
#[derive(Clone)]
pub struct Image {
    source: Source,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.source {
            Source::File(p) => write!(f, "Image::from_file({p:?})"),
            Source::Bitmap(_) => f.write_str("Image::from_bitmap(..)"),
        }
    }
}

impl PartialEq for Image {
    fn eq(&self, other: &Self) -> bool {
        match (&self.source, &other.source) {
            (Source::File(a), Source::File(b)) => a == b,
            (Source::Bitmap(a), Source::Bitmap(b)) => a == b,
            _ => false,
        }
    }
}

/// Decoded files by (device, path): a device context owns its bitmaps, a new device reloads.
type Decoded = HashMap<(usize, Rc<str>), Option<gfx::Image>>;

thread_local! {
    static DECODED: RefCell<Decoded> = RefCell::new(HashMap::new());
}

impl Image {
    /// A picture file (PNG, JPEG, BMP, GIF, TIFF, ICO - anything WIC decodes), `Image.FromFile`.
    /// Decoded the first time it is drawn; a file that cannot be read draws nothing (logged once).
    pub fn from_file(path: impl AsRef<str>) -> Self {
        Self { source: Source::File(Rc::from(path.as_ref())) }
    }

    /// A bitmap already decoded for the surface's device.
    pub fn from_bitmap(bitmap: gfx::Image) -> Self {
        Self { source: Source::Bitmap(bitmap) }
    }

    /// The file it comes from, if any.
    pub fn path(&self) -> Option<&str> {
        match &self.source {
            Source::File(p) => Some(p),
            Source::Bitmap(_) => None,
        }
    }

    /// The bitmap for `renderer`'s device, decoding the file on first use.
    #[cfg(windows)]
    pub fn bitmap(&self, renderer: &Renderer) -> Option<gfx::Image> {
        match &self.source {
            Source::Bitmap(b) => Some(b.clone()),
            Source::File(path) => {
                let device = windows::core::Interface::as_raw(&renderer.d2d_context) as usize;
                let key = (device, path.clone());
                if let Some(found) = DECODED.with(|m| m.borrow().get(&key).cloned()) {
                    return found;
                }
                let bitmap = match renderer.load_image_file(path) {
                    Ok(b) => Some(b),
                    Err(error) => {
                        tracing::warn!("image {path} could not be loaded: {error}");
                        None
                    }
                };
                DECODED.with(|m| m.borrow_mut().insert(key, bitmap.clone()));
                bitmap
            }
        }
    }

    /// The bitmap without a device (Canvas v2 surfaces draw it themselves): a file is decoded once
    /// per thread - with WIC on Windows (the pixels the Direct2D surface draws), as PNG elsewhere.
    pub fn bitmap_portable(&self) -> Option<gfx::Image> {
        match &self.source {
            Source::Bitmap(b) => Some(b.clone()),
            Source::File(path) => {
                let key = (0usize, path.clone());
                if let Some(found) = DECODED.with(|m| m.borrow().get(&key).cloned()) {
                    return found;
                }
                #[cfg(windows)]
                let decoded = kubuno_drive_desktop_app_controls::Renderer::decode_image_file(path).map_err(|e| e.to_string());
                #[cfg(not(windows))]
                let decoded = std::fs::read(&**path)
                    .map_err(|e| e.to_string())
                    .and_then(|bytes| kubuno_drive_desktop_app_controls::text_formats::decode_png(&bytes).ok_or_else(|| "not a PNG file".to_string()));
                let bitmap = match decoded {
                    Ok(b) => Some(b),
                    Err(error) => {
                        tracing::warn!("image {path} could not be loaded: {error}");
                        None
                    }
                };
                DECODED.with(|m| m.borrow_mut().insert(key, bitmap.clone()));
                bitmap
            }
        }
    }

    /// The size in DIP without a device (see [`Image::bitmap_portable`]).
    pub fn size_portable(&self) -> Option<SizeF> {
        let (w, h) = self.bitmap_portable()?.size_dip();
        Some(SizeF::new(w, h))
    }

    /// The size in DIP, once decoded for `renderer` (`Image.Size`).
    #[cfg(windows)]
    pub fn size(&self, renderer: &Renderer) -> Option<SizeF> {
        let (w, h) = self.bitmap(renderer)?.size_dip();
        Some(SizeF::new(w, h))
    }
}
