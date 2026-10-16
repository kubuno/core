//! The backends: one own backend per window system, plus winit for comparison (feature `winit`).

use crate::Backend;

#[cfg(target_os = "macos")]
pub mod appkit;
#[cfg(all(unix, not(target_os = "macos")))]
pub mod wayland;
#[cfg(windows)]
pub mod win32;
#[cfg(feature = "winit")]
pub mod winit;
#[cfg(all(unix, not(target_os = "macos")))]
pub mod x11;

/// Creates the backend named `wanted` (empty: the OS default).
pub fn create(wanted: &str) -> Result<Box<dyn Backend>, String> {
    match wanted {
        #[cfg(feature = "winit")]
        "winit" => Ok(Box::new(winit::WinitBackend::new()?)),
        #[cfg(windows)]
        "" | "win32" => Ok(Box::new(win32::Win32Backend::new()?)),
        #[cfg(all(unix, not(target_os = "macos")))]
        "x11" => Ok(Box::new(x11::X11Backend::new()?)),
        #[cfg(all(unix, not(target_os = "macos")))]
        "wayland" => Ok(Box::new(wayland::WaylandBackend::new()?)),
        #[cfg(all(unix, not(target_os = "macos")))]
        "" => {
            if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                Ok(Box::new(wayland::WaylandBackend::new()?))
            } else {
                Ok(Box::new(x11::X11Backend::new()?))
            }
        }
        #[cfg(target_os = "macos")]
        "" | "appkit" => Ok(Box::new(appkit::AppKitBackend::new()?)),
        other => Err(format!("unknown or unavailable platform backend '{other}'")),
    }
}
