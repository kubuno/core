//! The Kubuno Android shell: a `NativeActivity` driven from Rust (no Tauri/webview; its only Java is the tiny `KubunoActivity`
//! glue in `java/`, which keeps `onActivityResult` / `onNewIntent` for the picker, camera and notification taps), shared by every
//! module's Android app.
//!
//! It owns the Android window: it loads a device font, turns touches into gestures and drives the portable renderer
//! ([`kubuno_mobile_render`]), which paints straight into the window's own buffer - `ANativeWindow_lock` hands out
//! the next buffer of the window's queue as plain CPU memory (RGBX 8888, the renderer's pixel layout), the renderer
//! paints the rows that changed, `ANativeWindow_unlockAndPost` shows it. No GPU device, no texture, no copy of the
//! frame: the window's buffers are the only frame memory. Only the rows a change dirtied are repainted (the window
//! copies the rest from the previous buffer), and nothing is posted while nothing changes.
//!
//! It holds no app: a module's Android crate (e.g. `maps/mobile/android/kubuno-maps-mobile-android`) defines the
//! `android_main` of its APK and calls [`run`] with its [`App`]. The `standalone` feature (on by default) keeps a
//! demo `android_main` showing the renderer's sample screen, to try the engine and this shell without any module; a
//! module's crate depends on this shell with `default-features = false`.

mod clipboard;
mod export;
mod intent_results;
mod jni_util;
mod location;
mod notify;
mod platform;
mod safe_area;
mod secret_store;

pub use secret_store::AndroidSecretStore;

use std::sync::Arc;
use std::time::{Duration, Instant};

use android_activity::input::{Keycode, MetaState};
use android_activity::{AndroidApp, MainEvent, PollEvent};
use kubuno_mobile_render::{
    gesture_pan, gesture_zoom, input_focused, input_key, scroll_by, App, Damage, FontHandle, Frame, InputKey, PressEnd, PressTracker, Tap,
    ViewRenderer,
};
use ndk::hardware_buffer_format::HardwareBufferFormat;
use ndk::native_window::{NativeWindow, Rect};

/// Set at build time (`KUBUNO_PERF_LOG=1 cargo apk build …`) to log every presented frame's timing: what was
/// repainted, the paint time and the post time. Off in normal builds (no logging per frame).
const PERF_LOG: bool = option_env!("KUBUNO_PERF_LOG").is_some();

/// How long the loop waits for an event while frames are being shown, and once idle.
const POLL_ACTIVE: Duration = Duration::from_millis(250);
const POLL_IDLE: Duration = Duration::from_secs(5);

/// Touch-gesture state kept across poll iterations: one finger drags (scrolls a `ScrollArea` under it, else pans the
/// host controls), two fingers pinch (zoom), a quick tap (no drag) is a tap. The drag target is resolved once per
/// gesture (a scroll area's id, or `None` for a host-control pan) and kept for the whole drag.
#[derive(Default)]
struct Touch {
    down: bool,
    moved: bool,
    pinch: bool,
    reseed: bool,
    last: (f32, f32),
    down_pos: (f32, f32),
    pinch_dist: f32,
    /// Whether this drag's target has been resolved yet (once per gesture).
    drag_resolved: bool,
    /// The scroll area this drag scrolls (its id), or `None` to pan the host controls (a map).
    scroll: Option<u64>,
    /// Tap versus long press of the finger that is down (see `kubuno_mobile_render::PressTracker`).
    press: PressTracker,
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// The window being drawn, while it exists (between `InitWindow` and `TerminateWindow`).
struct Surface {
    window: NativeWindow,
    /// The window's buffers no longer hold what the renderer last painted (new window, resize, redraw request).
    stale: bool,
}

/// The standalone demo APK: the renderer's sample screen. A module's own Android crate disables this feature and
/// provides its own `android_main`.
#[cfg(feature = "standalone")]
#[no_mangle]
fn android_main(app: AndroidApp) {
    run(app, kubuno_mobile_render::SAMPLE_APP);
}

/// Run `kubuno_app` in this NativeActivity until the activity is destroyed. A module's `android_main` calls it.
pub fn run(app: AndroidApp, kubuno_app: App) {
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info),
    );
    log::info!("KUBUNO: {} started (NativeActivity shell)", kubuno_app.label);
    // The OS secret store (Android Keystore) for the account layer, before the app restores its session in `setup`.
    match app.internal_data_path().map(|d| AndroidSecretStore::new(d.join("kubuno-secrets"))) {
        Some(Ok(store)) => kubuno_mobile_account::set_platform_store(Arc::new(store)),
        Some(Err(e)) => log::error!("KUBUNO: no secret store: {e}"),
        None => log::error!("KUBUNO: no internal data path: no secret store"),
    }
    // The platform services (private storage, ...) the app reaches through `kubuno-mobile-platform`.
    platform::install_all(&app);
    // Register the app's host controls before the first frame.
    (kubuno_app.setup)();
    // The notification that launched the app (queued until the app registers its tap handler).
    notify::poll_launch_notification();
    intent_results::poll_results();
    // Background work (network calls) posts its result to the UI thread; its waker nudges this loop so the result is
    // applied at once instead of waiting for the next poll.
    let waker = app.create_waker();
    kubuno_mobile_render::set_waker(move || waker.wake());

    let font = load_system_font().map(|f| match load_emoji_font() {
        Some(emoji) => f.with_emoji(emoji),
        None => f,
    });
    if font.is_none() {
        log::warn!("KUBUNO: no system font found; text will be skipped");
    }
    let mut renderer = ViewRenderer::new();
    let mut surface: Option<Surface> = None;
    let mut quit = false;
    // The app's screens: tap anywhere to advance to the next one.
    let views = kubuno_app.views;
    if views.is_empty() {
        log::error!("KUBUNO: {} has no screen", kubuno_app.label);
        return;
    }
    let mut view_idx: usize = 0;
    let mut touch = Touch::default();
    // The clock the long-press recogniser measures from.
    let epoch = Instant::now();
    // Whether the soft keyboard was last asked to show (it follows the text input's focus).
    let mut keyboard_up = false;
    // When the last frame was shown: the loop polls slowly and frees the renderer's scratch once idle.
    let mut last_frame = Instant::now();
    let mut trimmed = false;

    while !quit {
        // Apply any results background work posted back to the UI thread (updates the app's state / data context).
        kubuno_mobile_render::run_ui_tasks();
        let (sw, sh) = surface
            .as_ref()
            .map(|s| (s.window.width() as f32, s.window.height() as f32))
            .unwrap_or((1080.0, 2340.0));
        let idle = last_frame.elapsed() > Duration::from_secs(2);
        if idle && !trimmed {
            renderer.trim();
            trimmed = true;
        }
        // Wake in time for a long press that is about to be due.
        let mut wait = if idle { POLL_IDLE } else { POLL_ACTIVE };
        if let Some(due) = touch.press.due_in(epoch.elapsed()) {
            wait = wait.min(due.max(Duration::from_millis(5)));
        }
        app.poll_events(Some(wait), |event| match event {
            PollEvent::Main(MainEvent::InitWindow { .. }) => {
                surface = app.native_window().and_then(|window| {
                    // The renderer's layout: premultiplied 8-bit RGBA, opaque (the compositor need not blend it).
                    if let Err(e) = window.set_buffers_geometry(0, 0, Some(HardwareBufferFormat::R8G8B8X8_UNORM)) {
                        log::error!("KUBUNO: cannot set the window's buffer format: {e}");
                        return None;
                    }
                    log::info!("KUBUNO: window {}x{} (CPU buffers)", window.width(), window.height());
                    // Lay the content out below the status bar and above the navigation / gesture bar (the shell draws
                    // edge to edge). iOS reads these from UIKit; on Android we read the platform inset resources
                    // through JNI.
                    if let Some((top, bottom)) = safe_area::system_insets_px() {
                        log::info!("KUBUNO: safe-area insets = top {top} px, bottom {bottom} px");
                        renderer.set_safe_area(top, bottom);
                    } else {
                        log::warn!("KUBUNO: no safe-area insets read; using the renderer default");
                    }
                    Some(Surface { window, stale: true })
                });
            }
            PollEvent::Main(MainEvent::Resume { .. }) => {
                // `KubunoActivity` has kept the picker / camera result and any new notification intent.
                notify::poll_launch_notification();
                intent_results::poll_results();
            }
            PollEvent::Main(MainEvent::TerminateWindow { .. }) => {
                log::info!("KUBUNO: TerminateWindow");
                surface = None;
                renderer.trim();
            }
            PollEvent::Main(
                MainEvent::RedrawNeeded { .. } | MainEvent::WindowResized { .. } | MainEvent::ContentRectChanged { .. },
            ) => {
                if let Some(s) = surface.as_mut() {
                    s.stale = true;
                }
            }
            PollEvent::Main(MainEvent::Destroy) => quit = true,
            _ => {}
        });

        // Gestures: one finger scrolls the `ScrollArea` under it (else pans the app's host controls, e.g. a map), two
        // fingers pinch-zoom (host controls), a quick tap is a tap.
        if let Ok(mut iter) = app.input_events_iter() {
            let mut tap: Option<(f32, f32)> = None;
            // The net single-finger drag of this iteration, accumulated in the closure and routed after the loop
            // (routing needs the renderer, which the input closure must not also borrow).
            let mut pan: (f32, f32) = (0.0, 0.0);
            // Key-down events collected this iteration; applied to the focused field after the loop (the character map
            // lookup needs `app`, which the input closure must not also borrow).
            let mut keys: Vec<(Keycode, MetaState, i32)> = Vec::new();
            const SLOP: f32 = 18.0;
            loop {
                let more = iter.next(|event| {
                    use android_activity::input::{InputEvent, KeyAction, MotionAction};
                    if let InputEvent::KeyEvent(k) = &event {
                        if k.action() == KeyAction::Down {
                            keys.push((k.key_code(), k.meta_state(), k.device_id()));
                        }
                    }
                    if let InputEvent::MotionEvent(m) = event {
                        let n = m.pointer_count();
                        let mut it = m.pointers();
                        let p0 = it.next();
                        let p1 = it.next();
                        let x0 = p0.as_ref().map(|p| p.x()).unwrap_or(0.0);
                        let y0 = p0.as_ref().map(|p| p.y()).unwrap_or(0.0);
                        let x1 = p1.as_ref().map(|p| p.x()).unwrap_or(0.0);
                        let y1 = p1.as_ref().map(|p| p.y()).unwrap_or(0.0);
                        match m.action() {
                            MotionAction::Down => {
                                touch.down = true;
                                touch.moved = false;
                                touch.pinch = false;
                                touch.last = (x0, y0);
                                touch.down_pos = (x0, y0);
                                touch.press.down(x0, y0, epoch.elapsed());
                                // A new gesture: its drag target is resolved on the first move.
                                touch.drag_resolved = false;
                                touch.scroll = None;
                            }
                            MotionAction::PointerDown if n >= 2 => {
                                touch.pinch = true;
                                touch.moved = true;
                                touch.pinch_dist = dist((x0, y0), (x1, y1));
                                touch.press.cancel();
                            }
                            MotionAction::Move => {
                                if n >= 2 {
                                    touch.pinch = true;
                                    touch.moved = true;
                                    let d2 = dist((x0, y0), (x1, y1));
                                    if touch.pinch_dist > 1.0 {
                                        let factor = d2 / touch.pinch_dist;
                                        gesture_zoom(factor, (x0 + x1) / 2.0, (y0 + y1) / 2.0, sw, sh);
                                    }
                                    touch.pinch_dist = d2;
                                } else if touch.down && !touch.pinch {
                                    if touch.reseed {
                                        touch.last = (x0, y0);
                                        touch.reseed = false;
                                    }
                                    // Accumulate the drag; it is routed to scroll or pan after the loop.
                                    pan.0 += x0 - touch.last.0;
                                    pan.1 += y0 - touch.last.1;
                                    touch.last = (x0, y0);
                                    touch.press.moved(x0, y0);
                                    if dist((x0, y0), touch.down_pos) > SLOP {
                                        touch.moved = true;
                                    }
                                }
                            }
                            MotionAction::PointerUp => {
                                // Back to one finger: stop pinching and re-seed the pan anchor on the next move.
                                touch.pinch = false;
                                touch.pinch_dist = 0.0;
                                touch.reseed = true;
                            }
                            MotionAction::Up | MotionAction::Cancel => {
                                let end = if matches!(m.action(), MotionAction::Cancel) {
                                    touch.press.cancel();
                                    touch.press.up()
                                } else {
                                    touch.press.up()
                                };
                                if touch.down && !touch.moved && !touch.pinch {
                                    // A quick tap (not a long press that already fired): its position is where the
                                    // finger went down (it did not move).
                                    if let PressEnd::Tap(x, y) = end {
                                        tap = Some((x, y));
                                    }
                                }
                                touch.down = false;
                                touch.pinch = false;
                                touch.moved = false;
                            }
                            _ => {}
                        }
                    }
                    android_activity::InputStatus::Unhandled
                });
                if !more {
                    break;
                }
            }
            // Route this iteration's single-finger drag: scroll the ScrollArea under the finger, or pan the host
            // controls (a map) when there is nothing scrollable there. `pan` is only ever accumulated by a
            // single-finger drag move, so a non-zero `pan` means real drag movement happened this iteration - apply
            // it even when the finger's Up arrived in the same drain (which already cleared `touch.down`), otherwise
            // the last chunk of a quick swipe would be dropped. The target is resolved once, from where the finger
            // went down, and kept for the whole gesture.
            if pan.0 != 0.0 || pan.1 != 0.0 {
                if !touch.drag_resolved {
                    touch.scroll = renderer.resolve_drag(touch.down_pos.0, touch.down_pos.1);
                    touch.drag_resolved = true;
                }
                match touch.scroll {
                    Some(id) => {
                        scroll_by(id, pan.1);
                    }
                    None => gesture_pan(pan.0, pan.1),
                }
            }

            if let Some((tx, ty)) = tap {
                match kubuno_app.on_event {
                    // The app handles the tap: resolve it against the on-screen view and let the app update its state.
                    Some(on_event) => match renderer.resolve_tap(tx, ty) {
                        Tap::Event(ev) => {
                            log::info!("KUBUNO: tap -> {:?} / {}", ev.name, ev.handler);
                            on_event(&ev);
                        }
                        // Tapping a field always brings the keyboard back (the user may have dismissed it while the
                        // field kept the focus).
                        Tap::Focused => {
                            log::info!("KUBUNO: tap -> focus text field");
                            app.show_soft_input(true);
                            keyboard_up = true;
                        }
                        Tap::Ignored => {}
                    },
                    // Not wired yet: the demo advances to the next screen.
                    None => {
                        view_idx = (view_idx + 1) % views.len();
                        log::info!("KUBUNO: tap -> view {}/{}", view_idx + 1, views.len());
                    }
                }
            }

            // Keys while a field is focused: the shell only translates them; the engine edits the field and returns the
            // events the view declared (OnTextChanged, OnSearch, OnKeyDown), which go to the app.
            if input_focused().is_some() {
                use android_activity::input::KeyMapChar;
                for (code, meta, dev) in keys {
                    let key = match code {
                        Keycode::Del => Some(InputKey::Backspace),
                        Keycode::Enter | Keycode::NumpadEnter => Some(InputKey::Enter),
                        Keycode::Escape => Some(InputKey::Escape),
                        // Caret keys (an external keyboard, or an input method's arrows): they move the caret of a
                        // multiline field.
                        Keycode::DpadLeft => Some(InputKey::Left),
                        Keycode::DpadRight => Some(InputKey::Right),
                        Keycode::DpadUp => Some(InputKey::Up),
                        Keycode::DpadDown => Some(InputKey::Down),
                        Keycode::MoveHome => Some(InputKey::Home),
                        Keycode::MoveEnd => Some(InputKey::End),
                        Keycode::ForwardDel => Some(InputKey::Delete),
                        // A character, through the device's key-character map (the virtual keyboard, id -1, for
                        // injected / unknown devices).
                        _ => app
                            .device_key_character_map(dev)
                            .or_else(|_| app.device_key_character_map(-1))
                            .ok()
                            .and_then(|m| m.get(code, meta).ok())
                            .and_then(|c| match c {
                                KeyMapChar::Unicode(ch) => Some(InputKey::Text(ch.to_string())),
                                _ => None,
                            }),
                    };
                    for ev in key.map(input_key).unwrap_or_default() {
                        log::info!("KUBUNO: field {:?} -> {} (key {:?})", ev.name, ev.handler, ev.key);
                        if let Some(on_event) = kubuno_app.on_event {
                            on_event(&ev);
                        }
                    }
                }
            }
        }

        // A finger held still on an element that declares `OnLongPress` fires that handler once, while it is down.
        if let Some((x, y)) = touch.press.tick(epoch.elapsed(), |x, y| renderer.resolve_long_press(x, y).is_some()) {
            if let (Some(ev), Some(on_event)) = (renderer.resolve_long_press(x, y), kubuno_app.on_event) {
                log::info!("KUBUNO: long press -> {:?} / {}", ev.name, ev.handler);
                on_event(&ev);
            }
        }

        // The soft keyboard follows the keyboard focus, whatever moved it: a tap, Enter going to the next field or
        // closing the form, the app, or a network result posted back to the UI thread.
        let want_keyboard = input_focused().is_some();
        if want_keyboard != keyboard_up {
            if want_keyboard {
                app.show_soft_input(true);
            } else {
                app.hide_soft_input(true);
            }
            keyboard_up = want_keyboard;
        }

        if let Some(s) = surface.as_mut() {
            let view_now = kubuno_app.view_index.map(|f| f().min(views.len() - 1)).unwrap_or(view_idx);
            if present(s, &mut renderer, font.as_ref(), views[view_now]) {
                last_frame = Instant::now();
                trimmed = false;
            }
        }
    }
}

/// Bring the window up to date with `view`: ask the renderer what changed, lock the window's next buffer for those
/// rows, let the renderer paint them into it and post it. Returns whether a frame was posted (nothing is posted when
/// nothing changed).
fn present(s: &mut Surface, renderer: &mut ViewRenderer, font: Option<&FontHandle>, view: &str) -> bool {
    let (w, h) = (s.window.width().max(0) as u32, s.window.height().max(0) as u32);
    if w == 0 || h == 0 {
        return false;
    }
    if s.stale {
        renderer.invalidate();
    }
    let t0 = Instant::now();
    let (top, bottom) = match renderer.prepare(view, w, h, font) {
        Damage::None => return false,
        Damage::Full => (0, h),
        Damage::Rows { top, bottom } => (top, bottom),
    };
    let t_layout = t0.elapsed();
    // The rows to repaint; the window widens them when it cannot copy the rest from the previous buffer (a new
    // buffer, a buffer that is not the last one shown) - then everything it asks for is repainted.
    let mut dirty = Rect { left: 0, top: top as i32, right: w as i32, bottom: bottom as i32 };
    let mut guard = match s.window.lock(Some(&mut dirty)) {
        Ok(g) => g,
        Err(e) => {
            log::warn!("KUBUNO: cannot lock the window buffer: {e}");
            return false;
        }
    };
    let (bw, bh, stride) = (guard.width() as u32, guard.height() as u32, guard.stride() as u32);
    let Some(bytes) = guard.bytes() else {
        log::warn!("KUBUNO: the window buffer has an unknown pixel format ({:?})", guard.format());
        return false;
    };
    // SAFETY: the locked buffer is CPU-mapped memory of `stride * height` pixels the window lends us until it is
    // unlocked; every row the renderer reads it has painted first in this pass (the band's background is filled
    // before anything is blended onto it).
    let data = unsafe { std::slice::from_raw_parts_mut(bytes.as_mut_ptr().cast::<u8>(), bytes.len()) };
    let (top, bottom) = (dirty.top.clamp(0, bh as i32) as u32, dirty.bottom.clamp(0, bh as i32) as u32);
    let t1 = Instant::now();
    let mut frame = Frame { data, width: bw.min(w), height: bh.min(h), stride };
    renderer.paint(&mut frame, top, bottom, font);
    let t_paint = t1.elapsed();
    let t2 = Instant::now();
    // Unlock and post the buffer.
    drop(guard);
    s.stale = false;
    if PERF_LOG {
        log::info!(
            "KUBUNO: perf frame rows {top}..{bottom} of {bh} layout+prepare={:.2}ms paint={:.2}ms post={:.2}ms",
            t_layout.as_secs_f64() * 1e3,
            t_paint.as_secs_f64() * 1e3,
            t2.elapsed().as_secs_f64() * 1e3
        );
    }
    true
}

/// Load a usable system TTF (Roboto ships on every Android device) and hand its bytes to the renderer.
fn load_system_font() -> Option<FontHandle> {
    const CANDIDATES: &[&str] = &[
        "/system/fonts/Roboto-Regular.ttf",
        "/system/fonts/RobotoFlex-Regular.ttf",
        "/system/fonts/DroidSans.ttf",
        "/system/fonts/NotoSans-Regular.ttf",
    ];
    // Same-family bolds only (a mismatched family looks wrong next to the regular face); if none is a real,
    // distinct file the renderer synthesises bold by stroking the regular outlines.
    const BOLD: &[&str] = &["/system/fonts/Roboto-Bold.ttf", "/system/fonts/RobotoFlex-Bold.ttf"];
    for path in CANDIDATES {
        if let Ok(bytes) = std::fs::read(path) {
            log::info!("KUBUNO: loaded font {path} ({} bytes)", bytes.len());
            let mut bold = None;
            for bpath in BOLD {
                match std::fs::read(bpath) {
                    // Some device font names (e.g. DroidSans-Bold) are symlinks to the regular face: only use a
                    // bold file that actually differs, otherwise fall back to synthesised (stroked) bold.
                    Ok(bbytes) if bbytes != bytes => {
                        log::info!("KUBUNO: loaded bold font {bpath} ({} bytes)", bbytes.len());
                        bold = Some(bbytes);
                        break;
                    }
                    _ => {}
                }
            }
            let font = FontHandle::from_bytes(bytes);
            return Some(match bold {
                Some(b) => font.with_bold(b),
                None => font,
            });
        }
    }
    None
}

/// The system colour-emoji font (NotoColorEmoji: COLR v1 on Android 13+, CBDT PNG bitmaps before), if the device has it.
fn load_emoji_font() -> Option<Vec<u8>> {
    const CANDIDATES: &[&str] = &["/system/fonts/NotoColorEmoji.ttf", "/system/fonts/NotoColorEmojiCompat.ttf", "/system/fonts/SamsungColorEmoji.ttf"];
    for path in CANDIDATES {
        if let Ok(bytes) = std::fs::read(path) {
            log::info!("KUBUNO: loaded emoji font {path} ({} bytes)", bytes.len());
            return Some(bytes);
        }
    }
    None
}
