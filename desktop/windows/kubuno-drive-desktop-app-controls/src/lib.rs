//! Custom controls of the Kubuno desktop, painted through the backend-neutral [`Canvas`] trait.
//! Rust port of `Files.App.Controls`.
//!
//! Portable since spike S1 (docs/PORTABLE-DESKTOP.md 5.2): the controls, the theme, the text formats
//! and the vector icons speak [`kubuno_desktop_gfx`] types and build on Windows, Linux and macOS. The
//! Direct2D backend ([`renderer`], [`d2d`]) is Windows only and converts at its boundary.

// The module tree mirrors the folders of `Files.App.Controls` one to one, as
// the port requires - which puts `foo/foo.rs` under `foo`.
#![allow(clippy::module_inception)]
pub mod blade_view;
pub mod breadcrumb_bar;
pub mod button;
pub mod canvas;
pub mod compat;
#[cfg(windows)]
pub mod d2d;
#[cfg(windows)]
mod d2d_path;
#[cfg(windows)]
pub mod d2d_v2;
pub mod edit_box;
pub mod geometry;
pub mod grid_splitter;
pub mod icon_source;
pub mod omnibar;
#[cfg(windows)]
pub mod renderer;
pub mod scrollbar;
pub mod sidebar;
pub mod storage;
pub mod switch;
pub mod text_formats;
pub mod toolbar;
pub mod themed_icon;
pub mod themes;

pub use breadcrumb_bar::{layout_breadcrumbs, BreadcrumbLayout, BreadcrumbLayoutParams};
pub use canvas::Canvas;
pub use edit_box::EditView;
pub use geometry::Rect;
pub use kubuno_desktop_gfx as gfx;
pub use kubuno_desktop_gfx::{Color, Image, TextAlign, TextFormat};
pub use scrollbar::Scrollbar;
pub use text_formats::{create_text_formats_styled, Images, TextFormats, TextStyle};
pub use themes::{system_uses_light_theme, Theme, ThemeMode};
pub use themed_icon::{icon_name, IconLayer, LayerRole, VectorIcons};
#[cfg(windows)]
pub use d2d::D2dCanvas;
#[cfg(windows)]
pub use renderer::Renderer;
