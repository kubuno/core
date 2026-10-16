//! Icons drawn from image files (`icon_source`: a path with options), rasterised at the device size
//! they cover and cached.
//!
//! Decoding files and rendering SVG documents is a service of the layer above (the controls crate
//! renders them with the same code on every backend), installed once with [`set_icon_hooks`]; the
//! raster canvas only places and caches the result. Without hooks such icons draw nothing.

use std::collections::HashMap;
use std::sync::OnceLock;

use kubuno_desktop_gfx::{Color, Image};
use kubuno_drive_desktop_app_controls::Theme;

/// The services an image icon needs from the layer above.
#[derive(Clone, Copy)]
pub struct IconHooks {
    /// Renders icon `value` (an image file or a glyph, with its options) into `width` x `height`
    /// pixels in `color` (an SVG's `currentColor`), as premultiplied RGBA.
    pub rasterize: fn(value: &str, width: u32, height: u32, color: Color, theme: &Theme) -> Option<Image>,
    /// Resolves a tint option that names a theme colour.
    pub tint: fn(name: &str, theme: &Theme) -> Option<Color>,
}

static HOOKS: OnceLock<IconHooks> = OnceLock::new();

/// Installs the icon services (the first call wins).
pub fn set_icon_hooks(hooks: IconHooks) {
    let _ = HOOKS.set(hooks);
}

/// The colour of tint `text`: `#rrggbb[aa]`, else a theme colour through the hooks.
pub(crate) fn tint_color(text: &str, theme: &Theme) -> Option<Color> {
    if let Some([r, g, b, a]) = kubuno_drive_desktop_app_controls::icon_source::parse_hex_color(text) {
        return Some(Color { r, g, b, a });
    }
    HOOKS.get().and_then(|h| (h.tint)(text, theme))
}

/// Past this many rendered icons the cache starts over.
const ICON_CACHE_LIMIT: usize = 512;

/// Rendered image icons by (value, pixel width, pixel height, colour).
#[derive(Default)]
pub struct ImageFiles {
    icons: HashMap<(String, u32, u32, u32), Option<Image>>,
}

impl ImageFiles {
    /// Icon `value` rendered at `width` x `height` pixels in `color` (the colour does not key a
    /// tinted icon, which takes its tint whatever the colour).
    pub fn icon(&mut self, value: &str, width: u32, height: u32, color: Color, tinted: bool, theme: &Theme) -> Option<Image> {
        let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
        let key_color = if tinted { 0 } else { (b(color.r) << 24) | (b(color.g) << 16) | (b(color.b) << 8) | b(color.a) };
        let key = (value.to_string(), width, height, key_color);
        if let Some(found) = self.icons.get(&key) {
            return found.clone();
        }
        let made = HOOKS.get().and_then(|h| (h.rasterize)(value, width, height, color, theme));
        if self.icons.len() >= ICON_CACHE_LIMIT {
            self.icons.clear();
        }
        self.icons.insert(key, made.clone());
        made
    }
}
