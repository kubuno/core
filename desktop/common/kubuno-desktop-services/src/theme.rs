//! The system's colour scheme and accent colour.
//!
//! [`detect`] reads them (Linux: the settings portal's `org.freedesktop.appearance` namespace; macOS:
//! `NSApp.effectiveAppearance` and `NSColor.controlAccentColor`; other systems: `None`). Following them live is the
//! caller's job: [`start_watching`] (Linux) bumps [`generation`] whenever the portal reports a change, and on macOS
//! the generation never moves, so a caller that wants to follow both simply compares [`detect`] with its last answer
//! on a timer (cheap on macOS, and a no-op while the generation is unchanged on Linux).

use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

/// What the system says about its appearance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemTheme {
    /// The user prefers a dark interface.
    pub dark: bool,
    /// The accent colour (sRGB), when the system has one.
    pub accent: Option<[u8; 3]>,
}

static GENERATION: AtomicU64 = AtomicU64::new(0);
type ChangeCallback = std::sync::Arc<dyn Fn() + Send + Sync>;

static ON_CHANGE: std::sync::Mutex<Option<ChangeCallback>> = std::sync::Mutex::new(None);

/// Installs a callback run (on the watcher's thread) each time [`generation`] changes: the place to wake a UI loop.
pub fn set_change_callback(callback: impl Fn() + Send + Sync + 'static) {
    if let Ok(mut slot) = ON_CHANGE.lock() {
        *slot = Some(std::sync::Arc::new(callback));
    }
}


/// A counter that changes each time the system reported an appearance change (Linux, after [`start_watching`]).
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn bump() {
    GENERATION.fetch_add(1, Ordering::Relaxed);
    let callback = ON_CHANGE.lock().ok().and_then(|s| s.clone());
    if let Some(callback) = callback {
        callback();
    }
}

/// The system theme now, or `None` when it cannot be read (no portal, no settings service, an unsupported OS).
pub fn detect() -> Option<SystemTheme> {
    #[cfg(all(unix, not(target_os = "macos")))]
    return linux::detect();
    #[cfg(target_os = "macos")]
    return macos::detect();
    #[cfg(not(any(all(unix, not(target_os = "macos")), target_os = "macos")))]
    return None;
}

/// Starts following the system's changes in the background (Linux: the portal's `SettingChanged` signal);
/// `true` when something is being watched. Idempotent.
pub fn start_watching() -> bool {
    #[cfg(all(unix, not(target_os = "macos")))]
    return linux::start_watching();
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    return false;
}

/// The portal's `color-scheme` value: 1 dark, 2 light, 0 (or anything else) no preference.
pub fn parse_color_scheme(value: u32) -> Option<bool> {
    match value {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// The portal's `accent-color` (three doubles in 0..=1): `None` when a component is out of range, which the
/// specification defines as "no accent colour".
pub fn accent_from_components(r: f64, g: f64, b: f64) -> Option<[u8; 3]> {
    let ok = |c: f64| (0.0..=1.0).contains(&c);
    if !(ok(r) && ok(g) && ok(b)) {
        return None;
    }
    let byte = |c: f64| (c * 255.0).round() as u8;
    Some([byte(r), byte(g), byte(b)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_scheme_values() {
        assert_eq!(parse_color_scheme(1), Some(true));
        assert_eq!(parse_color_scheme(2), Some(false));
        assert_eq!(parse_color_scheme(0), None);
        assert_eq!(parse_color_scheme(7), None);
    }

    #[test]
    fn accent_components() {
        assert_eq!(accent_from_components(1.0, 0.0, 0.5), Some([255, 0, 128]));
        assert_eq!(accent_from_components(-1.0, 0.0, 0.0), None, "out of range means no accent");
        assert_eq!(accent_from_components(0.0, 2.0, 0.0), None);
    }
}
