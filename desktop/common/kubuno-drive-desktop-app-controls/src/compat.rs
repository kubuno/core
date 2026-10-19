//! TEMPORARY compatibility names for the move to the portable paint types (M1 of
//! `docs/PORTABLE-DESKTOP.md`, section 4.3).
//!
//! Every paint signature of the framework now takes the portable types of [`kubuno_desktop_gfx`]
//! ([`Color`], [`TextFormat`], [`Image`], [`TextAlign`]). Code written against the former
//! Direct2D/DirectWrite names - the module apps' views and controls in particular - keeps compiling
//! by importing those names from here instead of from `windows::Win32::Graphics::*`:
//!
//! ```ignore
//! // before
//! use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
//! // after (same literals: `D2D1_COLOR_F { r, g, b, a }` is a `Color`, same fields)
//! use kubuno_drive_desktop_app_controls::compat::D2D1_COLOR_F;
//! ```
//!
//! The names are aliases of the portable types, not the Direct2D ones: a value handed to Direct2D
//! itself must be converted (`D2D1_COLOR_F::from(color)`, `.into()`), which only a Direct2D backend
//! does. This module goes away once the apps name the portable types directly (M7).

pub use kubuno_desktop_gfx::Color as D2D1_COLOR_F;
pub use kubuno_desktop_gfx::Image as ID2D1Bitmap1;
pub use kubuno_desktop_gfx::TextAlign as DWRITE_TEXT_ALIGNMENT;
pub use kubuno_desktop_gfx::TextFormat as IDWriteTextFormat;

use kubuno_desktop_gfx::TextAlign;

pub const DWRITE_TEXT_ALIGNMENT_LEADING: TextAlign = TextAlign::Leading;
pub const DWRITE_TEXT_ALIGNMENT_CENTER: TextAlign = TextAlign::Center;
pub const DWRITE_TEXT_ALIGNMENT_TRAILING: TextAlign = TextAlign::Trailing;
pub const DWRITE_TEXT_ALIGNMENT_JUSTIFIED: TextAlign = TextAlign::Justified;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_former_names_build_portable_values() {
        let c = D2D1_COLOR_F { r: 1.0, g: 0.5, b: 0.0, a: 1.0 };
        assert_eq!(c, kubuno_desktop_gfx::Color::new(1.0, 0.5, 0.0, 1.0));
        assert_eq!(DWRITE_TEXT_ALIGNMENT_CENTER, TextAlign::Center);
    }
}
