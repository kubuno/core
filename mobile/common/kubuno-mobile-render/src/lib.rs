//! The portable (OS-neutral) Kubuno mobile renderer.
//!
//! It lays out and paints a `.kbview`/`.kbcontrol` (parsed with the shared Kubuno grammar) on the CPU - [`taffy`]
//! flexbox layout, [`tiny_skia`] rasterisation (see `view`) - straight into the frame buffer the OS shell hands it
//! ([`Frame`]: on Android the window's own buffer, on iOS the bitmap behind the window's layer). It knows nothing
//! about a window system: the shell (`android/`, `ios/`) creates the window, loads a font, keeps a
//! [`ViewRenderer`] and asks it, for each frame, what changed ([`ViewRenderer::prepare`]) and to paint those rows
//! ([`ViewRenderer::paint`]). A view is laid out again only when it, its data, the font or the surface changes; a
//! typed key repaints only the text fields' rows; an unchanged view repaints nothing. No GPU is needed.
//!
//! This crate is the *shared* engine every Kubuno mobile app runs on; it holds no module's app. A module ships its
//! mobile app in its own repository (`<module>/mobile`): its screens, its [`App`] descriptor and any control of its
//! own as a [`HostControl`] (e.g. Maps' `MapView`) and the images its screens show ([`register_image`], e.g. the
//! Photos sample photos), handed to the Android / iOS shell by a thin entry point.

mod canvas;
mod data;
mod frame;
mod host;
mod icons;
mod images;
mod tasks;
mod text;
mod text_input;
mod view;
pub use data::{set_data, Scope, Value};
pub use tasks::{post_ui, run_ui_tasks, set_waker};
/// Text input of the general input controls: the shells translate keys into [`InputKey`] and pass them to
/// [`input_key`]; apps read and set field values ([`input_value`], [`input_set_value`]) and may move the focus.
pub use text_input::{
    blur as input_blur, clear as input_clear, focus as input_focus, focused as input_focused, handle_key as input_key,
    set_value as input_set_value, value as input_value, FieldSpec, Key as InputKey,
};
pub use host::{register_host_control, HostCanvas, HostControl, HostElement, HostRect};
pub use images::{decode_jpeg, register_image};
pub use frame::{Damage, Frame, ViewRenderer};
pub use view::{hit_test, render_view, view_hits, Hit, Rgba};

/// The rasteriser the renderer paints with, re-exported so an app's host controls use the very same version.
pub use tiny_skia;

/// Gesture API for the shells: a one-finger drag (`gesture_pan`), a two-finger pinch (`gesture_zoom`) and a reset
/// (`gesture_reset`), routed to the app's host controls. Deltas and focus are in physical pixels; `w`,`h` is the
/// surface size.
pub use host::{pan as gesture_pan, reset as gesture_reset, zoom as gesture_zoom};

/// A mobile app the shells run: a module's app, described by the module itself (e.g.
/// `kubuno_maps_mobile_common::APP` in `maps/mobile`) and handed to the Android / iOS shell by the module's own
/// entry point.
#[derive(Clone, Copy)]
pub struct App {
    /// The lowercase module id (`"maps"`).
    pub id: &'static str,
    /// The display name (`"Kubuno Maps"`).
    pub label: &'static str,
    /// The screens the app shows (the home screen first). Without [`Self::view_index`] the shell cycles through them
    /// on tap (the demo); with it, the app chooses which one is shown from its own state.
    pub views: &'static [&'static str],
    /// Called once on the UI thread before the first frame: registers the app's host controls and seeds its state.
    pub setup: fn(),
    /// Handle a resolved tap - the top-most `x:Name`/evented element under the touch (see [`TapEvent`]) - by mutating
    /// the app's own state. `None` keeps the shell's tap-to-advance demo (for an app not wired yet).
    pub on_event: Option<fn(&TapEvent)>,
    /// The index into [`Self::views`] to show now, read from the app's state after each event. `None` keeps the
    /// shell's own cycling index.
    pub view_index: Option<fn() -> usize>,
}

/// An event a view raised for the app: a tap on an element (its `OnClick`), or a text field's event (`OnTextChanged`,
/// `OnSearch`, `OnKeyDown`). The shells hand it to [`App::on_event`]; the engine runs no app logic itself.
#[derive(Clone, Debug, PartialEq)]
pub struct TapEvent {
    /// The element's `x:Name`, if any.
    pub name: Option<String>,
    /// The handler the view named for this event (`OnClick="…"`, `OnSearch="…"`…), or empty.
    pub handler: String,
    /// The touch point (physical px); 0 for a keyboard event.
    pub x: f32,
    pub y: f32,
    /// A text field's value, for its events; `None` for a tap.
    pub text: Option<String>,
    /// The key behind an `OnKeyDown` / `OnSearch` (`"Enter"`); `None` otherwise.
    pub key: Option<String>,
}

/// Tell the text input which editable fields the view on screen has (from its [`view_hits`]): their declarations,
/// static text, events and tab order, for Enter's next-field and the fields' events. [`ViewRenderer::prepare`] does it
/// each time it lays a view out; a tool or a test that lays views out without a GPU calls it itself.
pub fn register_input_fields(hits: &[Hit]) {
    text_input::set_view_fields(
        hits.iter()
            .filter_map(|h| {
                Some(text_input::ViewField {
                    name: h.name.clone()?,
                    spec: h.field.clone()?,
                    initial: h.text.clone().unwrap_or_default(),
                    events: h.events.clone(),
                })
            })
            .collect(),
    );
}

/// What a resolved tap asks of the shell, so it can manage the soft keyboard. The engine has already updated the
/// keyboard focus (focusing a text field, or blurring on any other tap), so the shell may simply show the keyboard
/// while [`input_focused`] is `Some` and hide it otherwise; the variant spells out the common cases.
#[derive(Clone, Debug, PartialEq)]
pub enum Tap {
    /// The touch hit nothing tappable: focus was dropped, the shell hides the keyboard.
    Ignored,
    /// The touch focused a text field: the shell shows the soft keyboard.
    Focused,
    /// The touch fired an app handler: the shell runs it ([`App::on_event`]) and hides the keyboard.
    Event(TapEvent),
}

use std::sync::Arc;

/// A loaded font: the regular weight, and optionally a bold weight (read with skrifa for metrics and glyph
/// outlines). The shell reads the files from the device (e.g. Android's `/system/fonts`); when no bold file is
/// given, the renderer synthesises bold by stroking the glyphs.
pub struct FontHandle {
    regular: Arc<Vec<u8>>,
    bold: Option<Arc<Vec<u8>>>,
}

impl FontHandle {
    /// Wrap the regular TTF/OTF bytes. The shell reads them from the device (e.g. Android's /system/fonts).
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self { regular: Arc::new(bytes), bold: None }
    }

    /// Add the bold TTF/OTF bytes, so `FontWeight="SemiBold"`/`"Bold"` uses a real bold face.
    pub fn with_bold(mut self, bold: Vec<u8>) -> Self {
        self.bold = Some(Arc::new(bold));
        self
    }

    /// The font bytes for a weight: the bold face when `bold` and one was given, else the regular face.
    pub(crate) fn data(&self, bold: bool) -> &[u8] {
        match (bold, &self.bold) {
            (true, Some(b)) => b,
            _ => &self.regular,
        }
    }

    /// Whether a real bold face is loaded (otherwise bold is faked by stroking the outlines).
    pub(crate) fn has_bold(&self) -> bool {
        self.bold.is_some()
    }

    /// An identity of the loaded faces (part of the layout's cache key).
    pub(crate) fn id(&self) -> usize {
        Arc::as_ptr(&self.regular) as usize ^ self.bold.as_ref().map_or(0, |b| (Arc::as_ptr(b) as usize).rotate_left(17))
    }
}

/// The renderer's sample screen, authored as a real `.kbview` file edited in Visual Studio and embedded so the exact
/// file the developer edits is the one parsed and rendered - one source of truth across designer and device. It
/// exercises the shared control vocabulary; no module's app lives here (each ships its own in `<module>/mobile`).
pub const SAMPLE_KBVIEW: &str = include_str!("views/home.kbview");

/// The renderer's own sample as an [`App`]: what the shells' standalone demo build runs, to try the engine and a
/// shell without any module.
pub const SAMPLE_APP: App =
    App { id: "sample", label: "Kubuno", views: &[SAMPLE_KBVIEW], setup: no_setup, on_event: None, view_index: None };

/// An app with no host control or image to register.
fn no_setup() {}

/// Serialises the tests that change the text input (its version is process-wide).
#[cfg(test)]
pub(crate) static INPUT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
