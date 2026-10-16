//! Rectangle in DIP - the geometric primitive shared by every control (counterpart of the `Rect`/`Point`
//! types from WinUI in `Files.App.Controls`).
//!
//! The type itself is the portable [`kubuno_desktop_gfx::Rect`] (same fields and methods as before; on
//! Windows it still offers `d2d()`), re-exported so `geometry::Rect` keeps resolving.

pub use kubuno_desktop_gfx::{Point, Rect, Size};
