//! Platform services of the portable Kubuno desktop that need no window connection (PORTABLE-DESKTOP.md 4.9,
//! milestone M5), behind one API per service whatever the operating system:
//!
//! | Service | Linux | macOS | Windows |
//! |---|---|---|---|
//! | [`notify`] | `org.freedesktop.Notifications` (zbus), actions and click callbacks | `UNUserNotificationCenter` when run from an `.app` bundle; unbundled: logged only, reported as [`notify::Delivery::LoggedOnly`] | not here: the framework's `NotifyIcon` balloon |
//! | [`dialogs`] | `org.freedesktop.portal.FileChooser` (zbus); no portal: [`dialogs::DialogError::Unavailable`] | `NSOpenPanel` / `NSSavePanel` run modally | not here: `IFileDialog` in the framework |
//! | [`theme`] | portal Settings `org.freedesktop.appearance` (`color-scheme`, `accent-color`), live | `NSApp.effectiveAppearance`, `NSColor.controlAccentColor` | not here: the registry in the framework |
//!
//! Nothing here spawns a process (the project forbids it): D-Bus is spoken directly, AppKit is called in process.
//! The crate compiles on every OS; off Linux and macOS every service answers `Unavailable`.

pub mod dialogs;
pub mod notify;
pub mod theme;
