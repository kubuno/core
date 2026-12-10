//! Following the system's dark mode and accent colour (PORTABLE-DESKTOP.md 4.9), off Windows.
//!
//! An application that never called [`crate::Application::set_theme`] follows the system by default: its theme is
//! the light or dark one, with the system accent when the system has one. `Application::follow_system_theme(false)`
//! turns it off, `follow_system_theme(true)` forces it. `KUBUNO_THEME=light|dark` pins the theme (captures, tests),
//! `KUBUNO_THEME=system` follows. Changes are followed live: on Linux the settings portal's signal wakes the UI loop,
//! on macOS the appearance is read again every two seconds (a frame each).
//!
//! Windows keeps its own theme handling (the registry), this module does nothing there.

#[cfg(not(windows))]
mod imp {
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    use kubuno_desktop_controls::host;
    use kubuno_desktop_services::theme::{self, SystemTheme};
    use kubuno_desktop_ui::Theme;

    const POLL: Duration = Duration::from_secs(2);

    #[derive(Default)]
    struct State {
        /// `Some(false)` an application opted out, `Some(true)` forced, `None` the default (follow unless the
        /// application chose a theme itself).
        follow: Option<bool>,
        /// The application chose a theme (`Application::set_theme`).
        explicit: bool,
        started: bool,
        watching: bool,
        last_generation: u64,
        last_check: Option<Instant>,
        applied: Option<SystemTheme>,
    }

    thread_local! {
        static STATE: RefCell<State> = RefCell::new(State::default());
    }

    pub(crate) fn set_follow(on: bool) {
        STATE.with(|s| s.borrow_mut().follow = Some(on));
    }

    pub(crate) fn theme_chosen() {
        STATE.with(|s| s.borrow_mut().explicit = true);
    }

    /// The theme the system's `SystemTheme` stands for.
    pub(crate) fn theme_for(system: SystemTheme) -> Theme {
        let base = if system.dark { Theme::dark() } else { Theme::light() };
        match system.accent {
            Some(rgb) => base.with_accent(rgb),
            None => base,
        }
    }

    /// What `KUBUNO_THEME` says: `Some(dark)` pins the theme, `None` leaves it to the system.
    fn pinned() -> Option<bool> {
        match std::env::var("KUBUNO_THEME").ok()?.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(true),
            "light" => Some(false),
            _ => None,
        }
    }

    fn enabled(s: &State) -> bool {
        if pinned().is_some() {
            return false;
        }
        s.follow.unwrap_or(!s.explicit)
    }

    fn apply(system: SystemTheme) {
        let changed = STATE.with(|s| {
            let mut s = s.borrow_mut();
            let changed = s.applied != Some(system);
            s.applied = Some(system);
            changed
        });
        if changed {
            tracing::info!(dark = system.dark, accent = ?system.accent, "following the system theme");
            crate::application::Application::apply_theme(theme_for(system));
        }
    }

    /// Called once per frame of the application's main window.
    pub(crate) fn on_frame() {
        let (go, started) = STATE.with(|s| {
            let s = s.borrow();
            (enabled(&s) || (!s.started && pinned().is_some()), s.started)
        });
        if !go {
            return;
        }
        if !started {
            let pin = pinned();
            let watching = pin.is_none() && {
                let waker = host::ui_waker();
                theme::set_change_callback(move || waker.wake());
                theme::start_watching()
            };
            STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.started = true;
                s.watching = watching;
                s.last_generation = theme::generation();
                s.last_check = Some(Instant::now());
            });
            match pin {
                Some(dark) => apply(SystemTheme { dark, accent: None }),
                None => {
                    if let Some(system) = theme::detect() {
                        apply(system);
                    }
                }
            }
        } else {
            let (generation, watching, due) = STATE.with(|s| {
                let s = s.borrow();
                (s.last_generation, s.watching, s.last_check.is_none_or(|t| t.elapsed() >= POLL))
            });
            let now_generation = theme::generation();
            if pinned().is_none() && (now_generation != generation || (!watching && due)) {
                STATE.with(|s| {
                    let mut s = s.borrow_mut();
                    s.last_generation = now_generation;
                    s.last_check = Some(Instant::now());
                });
                if let Some(system) = theme::detect() {
                    apply(system);
                }
            }
        }
        let watching = STATE.with(|s| s.borrow().watching);
        if !watching && pinned().is_none() {
            host::request_wake_after(POLL.as_millis() as u32);
        }
    }
}

#[cfg(not(windows))]
pub(crate) use imp::{on_frame, set_follow, theme_chosen};

#[cfg(windows)]
pub(crate) fn on_frame() {}
#[cfg(windows)]
pub(crate) fn set_follow(_on: bool) {}
#[cfg(windows)]
pub(crate) fn theme_chosen() {}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::imp::theme_for;
    use kubuno_desktop_services::theme::SystemTheme;
    use kubuno_desktop_ui::ThemeMode;

    #[test]
    fn the_system_theme_picks_the_palette_and_the_accent() {
        let dark = theme_for(SystemTheme { dark: true, accent: Some([10, 200, 90]) });
        assert_eq!(dark.mode, ThemeMode::Dark);
        assert_eq!(dark.accent.g, 200.0 / 255.0);
        let light = theme_for(SystemTheme { dark: false, accent: None });
        assert_eq!(light.mode, ThemeMode::Light);
        assert_eq!(light.accent, kubuno_desktop_ui::Theme::light().accent, "no system accent keeps the application's");
    }
}
