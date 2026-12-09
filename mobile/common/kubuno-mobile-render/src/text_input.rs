//! Text input for the general input controls of the shared vocabulary (`SearchField`, `TextField`, `TextArea`): which
//! field holds the keyboard focus, what has been typed into each field, and what the keyboard's keys do.
//!
//! This is engine behaviour, the same for every app and every input control: an app never handles a key itself. The
//! shell only *translates* its platform key events into a [`Key`] and hands it to [`handle_key`], which edits the
//! focused field and returns the events the view declared for it, for the shell to pass to the app:
//!
//! - a character / Backspace edits the field (honouring `MaxLength`) and raises its `OnTextChanged`;
//! - Enter on a `SearchField` raises its `OnSearch` and closes the keyboard;
//! - Enter on a `TextField` raises its `OnKeyDown` (key `Enter`) when it declares one, then moves the focus to the next
//!   field of the view (by `TabIndex`, else in document order), or closes the keyboard after the last one;
//! - Enter in a multiline field (`TextArea`, or `Multiline` / `AcceptsReturn` on a `TextField`) inserts a line break,
//!   unless it declares `AcceptsReturn="false"`, when it submits like a `TextField`;
//! - Escape drops the focus.
//!
//! A multiline field also has a caret that moves (Left, Right, Home, End, Up, Down; a tap puts it under the finger),
//! inserts and deletes at the caret, and keeps it in view by scrolling whole lines when the field is shorter than its
//! text. The wrapping of the text is the painter's ([`crate::text::edit_lines`]), re-run here on the current text with
//! the geometry the layout recorded, so a key typed before the next frame still moves the caret on the right line.
//! A single-line field keeps its caret at the end.
//!
//! Each field keeps its typed value (keyed by its `x:Name`) until the app replaces or clears it, so a form keeps what was
//! typed in a field after the focus moved on, and the app reads it with [`value`]. The painter draws the value (masked
//! for a password field) and a caret in the focused field. Like the data context, this lives on the UI thread; every
//! change bumps a version the painter folds into its cache key (and, when a multiline field's text changed, a second
//! one that makes the view lay out again, because the field's height follows its text).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use crate::text::{char_advances, edit_lines, LineSpan, LINE};
use crate::{FontHandle, TapEvent};

/// What makes an element an editable text field, read from its attributes.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldSpec {
    /// The control: `SearchField`, `TextField` or `TextArea`.
    pub control: String,
    /// The text is masked: `InputType="Password"`, `UseSystemPasswordChar="true"` or a `PasswordChar`.
    pub masked: bool,
    /// The character a masked field shows for each typed one (`PasswordChar`, else `•`).
    pub mask: char,
    /// `MaxLength`, when set (characters).
    pub max_len: Option<usize>,
    /// `TabIndex`, when set: the order Enter walks the fields in (document order otherwise).
    pub tab_index: Option<i32>,
    /// A multiline field: `TextArea`, or `Multiline="true"` / `AcceptsReturn="true"` on a `TextField`.
    pub multiline: bool,
    /// Whether Enter inserts a line break in a multiline field (`AcceptsReturn`, true by default for one).
    pub accepts_return: bool,
}

impl FieldSpec {
    /// A plain single-line field of control `control`.
    pub fn single_line(control: &str) -> Self {
        FieldSpec {
            control: control.to_string(),
            masked: false,
            mask: '•',
            max_len: None,
            tab_index: None,
            multiline: false,
            accepts_return: false,
        }
    }
}

/// Where a multiline field's text sits on screen and how it wraps, as the last layout placed it (physical px). It is
/// what lets the engine move the caret by lines and put it under a tap without painting anything.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FieldGeometry {
    /// Font size of the text.
    pub px: f32,
    /// Left edge of the text, frame coordinates.
    pub text_x: f32,
    /// Top edge of the first visible line, frame coordinates.
    pub text_y: f32,
    /// Width the lines wrap to (the field's inner width).
    pub width: f32,
    /// Whether long lines wrap (`WordWrap` / `TextWrapping`); when not, they are cut at the field's edge.
    pub wrap: bool,
    /// How many whole lines fit in the field.
    pub visible_lines: usize,
}

impl FieldGeometry {
    /// Height of a text line.
    pub fn line_height(&self) -> f32 {
        self.px * LINE
    }
}

/// A key, as a shell translates its platform key event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    /// Committed text: a typed character, or an input method's commit string.
    Text(String),
    Backspace,
    /// Forward delete: removes the character after the caret (multiline fields).
    Delete,
    /// Enter / the soft keyboard's action key (Go, Search, Next, Done).
    Enter,
    /// Escape / dismiss: drops the focus.
    Escape,
    /// Caret one character left (multiline fields).
    Left,
    /// Caret one character right (multiline fields).
    Right,
    /// Caret one line up, keeping its column (multiline fields).
    Up,
    /// Caret one line down, keeping its column (multiline fields).
    Down,
    /// Caret to the start of its line (multiline fields).
    Home,
    /// Caret to the end of its line (multiline fields).
    End,
}

/// An editable field of the view on screen (collected by the painter with the tappable targets).
#[derive(Clone, Debug)]
pub(crate) struct ViewField {
    pub name: String,
    pub spec: FieldSpec,
    /// Its static `Text` (resolved): the starting value until something is typed.
    pub initial: String,
    /// Its event handlers, `(event, handler)`.
    pub events: Vec<(String, String)>,
    /// Where its text sits (multiline fields).
    pub geometry: Option<FieldGeometry>,
}

impl ViewField {
    fn handler(&self, event: &str) -> Option<String> {
        self.events.iter().find(|(e, _)| e == event).map(|(_, h)| h.clone())
    }
}

#[derive(Default)]
struct Input {
    /// The `x:Name` of the focused field.
    focused: Option<String>,
    /// What has been typed into each field (by `x:Name`), kept until the app replaces or clears it.
    values: HashMap<String, String>,
    /// The editable fields of the view on screen, in tab order.
    fields: Vec<ViewField>,
    /// The caret of each multiline field (character index); absent means the end of the text.
    carets: HashMap<String, usize>,
    /// The column (px from the line start) Up / Down aim for, kept while the caret moves vertically only.
    goal_x: HashMap<String, f32>,
    /// The first visible line of each multiline field that scrolls.
    first_line: HashMap<String, usize>,
    /// The font the text is measured with, as the renderer last used it.
    font: Option<FontHandle>,
    font_id: usize,
}

/// The text-input state of the process. It was a UI-thread `thread_local`; it is now one locked value
/// so the band-parallel painter (`crate::frame`) reads the focused field and its text from every worker
/// thread. A mobile app has one UI thread, so there is still one focus and one set of values.
static INPUT: LazyLock<Mutex<Input>> = LazyLock::new(|| Mutex::new(Input::default()));

fn with_input<R>(f: impl FnOnce(&mut Input) -> R) -> R {
    let mut input = INPUT.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut input)
}

/// Bumped on every change so the painter re-rasterises when a value or the focus changes.
static VERSION: AtomicU64 = AtomicU64::new(0);
/// Bumped when a multiline field's text changed: its height follows the text, so the view is laid out again.
static LAYOUT_VERSION: AtomicU64 = AtomicU64::new(0);

fn bump() {
    VERSION.fetch_add(1, Ordering::Relaxed);
}

fn bump_layout() {
    LAYOUT_VERSION.fetch_add(1, Ordering::Relaxed);
}

/// The text-input version, folded into the painter's cache key.
pub(crate) fn version() -> u64 {
    VERSION.load(Ordering::Relaxed)
}

/// The version of what the layout depends on (the text of the multiline fields), folded into the layout's key.
pub(crate) fn layout_version() -> u64 {
    LAYOUT_VERSION.load(Ordering::Relaxed)
}

/// Remember the font the renderer measures with (so Up / Down wrap the text the way it is painted).
pub(crate) fn set_font(font: Option<&FontHandle>) {
    let id = font.map_or(0, FontHandle::id);
    with_input(|i| {
        if i.font_id != id {
            i.font = font.cloned();
            i.font_id = id;
        }
    });
}

/// Install the editable fields of the view now on screen (the painter calls it each time it lays a view out). They are
/// sorted into tab order. If the focused field is not on this view any more, the focus is dropped.
pub(crate) fn set_view_fields(mut fields: Vec<ViewField>) {
    // Stable: fields without a TabIndex keep their document order, after those that have one.
    fields.sort_by_key(|f| f.spec.tab_index.unwrap_or(i32::MAX));
    let dropped = with_input(|i| {
        i.fields = fields;
        let gone = i.focused.as_ref().is_some_and(|n| !i.fields.iter().any(|f| &f.name == n));
        if gone {
            i.focused = None;
        }
        gone
    });
    if dropped {
        bump();
    }
}

/// Give the keyboard focus to field `name` (a tap on it does this; an app may too, e.g. to open a screen with the
/// keyboard up). The field keeps any value already typed into it.
pub fn focus(name: &str) {
    let changed = with_input(|i| {
        if i.focused.as_deref() == Some(name) {
            return false;
        }
        i.focused = Some(name.to_string());
        true
    });
    if changed {
        bump();
    }
}

/// Drop the keyboard focus. Typed values are kept.
pub fn blur() {
    let had = with_input(|i| i.focused.take().is_some());
    if had {
        bump();
    }
}

/// The `x:Name` of the focused field, if any. The shell shows the soft keyboard while there is one.
pub fn focused() -> Option<String> {
    with_input(|i| i.focused.clone())
}

/// Whether field `name` holds the keyboard focus.
pub fn is_focused(name: &str) -> bool {
    with_input(|i| i.focused.as_deref() == Some(name))
}

/// What has been typed into field `name` (or set by the app), `None` if nothing was - the field then shows its static
/// `Text`.
pub fn value(name: &str) -> Option<String> {
    with_input(|i| i.values.get(name).cloned())
}

/// Set field `name`'s value (prefill, or reset). Shown at once, the caret goes to the end; setting the value the
/// field already holds changes nothing, so an app may echo each `OnTextChanged` back without moving the caret.
pub fn set_value(name: &str, value: &str) {
    let same = with_input(|i| {
        let same = i.values.get(name).is_some_and(|v| v == value);
        if !same {
            i.values.insert(name.to_string(), value.to_string());
            i.carets.remove(name);
            i.goal_x.remove(name);
        }
        same
    });
    bump();
    if !same {
        bump_layout();
    }
}

/// The caret of multiline field `name` (character index) and its first visible line, for the painter. `None` when the
/// caret is at the end of the text.
pub(crate) fn view_state(name: &str) -> (Option<usize>, usize) {
    with_input(|i| (i.carets.get(name).copied(), i.first_line.get(name).copied().unwrap_or(0)))
}

/// Forget every typed value and drop the focus (e.g. once a sign-in form has been sent, so no password stays in memory).
pub fn clear() {
    with_input(|i| {
        i.values.clear();
        i.carets.clear();
        i.goal_x.clear();
        i.first_line.clear();
        i.focused = None;
    });
    bump();
    bump_layout();
}

// ── Caret geometry ──────────────────────────────────────────────────────────────────────────────────────────────

/// The index of the line holding `caret`: the last line that starts at or before it.
fn line_of(lines: &[LineSpan], caret: usize) -> usize {
    lines.iter().rposition(|l| l.start <= caret).unwrap_or(0)
}

/// The furthest caret position of line `i`: its end, or one before it when a soft wrap continues the text on the next
/// line (the position at the end belongs to that next line).
fn max_caret(lines: &[LineSpan], i: usize) -> usize {
    let l = lines[i];
    match lines.get(i + 1) {
        Some(next) if next.start == l.end && l.end > l.start => l.end - 1,
        _ => l.end,
    }
}

/// Advances of the characters of `chars[from..to]`.
fn advances_of(font: Option<&FontHandle>, chars: &[char], from: usize, to: usize, px: f32) -> Vec<f32> {
    let s: String = chars[from..to].iter().collect();
    char_advances(font, &s, px, false)
}

/// The caret position of line `line` whose x (from the line start) is the closest to `x`.
fn column_at(font: Option<&FontHandle>, chars: &[char], lines: &[LineSpan], line: usize, x: f32, px: f32) -> usize {
    let start = lines[line].start;
    let max = max_caret(lines, line);
    let mut best = start;
    let mut best_d = x.abs();
    let mut acc = 0.0f32;
    for (k, a) in advances_of(font, chars, start, max, px).into_iter().enumerate() {
        acc += a;
        let d = (x - acc).abs();
        if d < best_d {
            best = start + k + 1;
            best_d = d;
        }
    }
    best
}

/// The x (from the line start) of `caret` on its line.
fn x_of(font: Option<&FontHandle>, chars: &[char], lines: &[LineSpan], caret: usize, px: f32) -> f32 {
    let start = lines[line_of(lines, caret)].start;
    advances_of(font, chars, start, caret.max(start), px).iter().sum()
}

impl Input {
    fn field(&self, name: &str) -> Option<ViewField> {
        self.fields.iter().find(|f| f.name == name).cloned()
    }

    fn text_of(&self, field: &ViewField) -> String {
        self.values.get(&field.name).cloned().unwrap_or_else(|| field.initial.clone())
    }

    /// The wrapped lines of `text` in `field`, as the painter wraps them.
    fn lines(&self, field: &ViewField, text: &str) -> Vec<LineSpan> {
        let (px, limit) = field.geometry.map_or((13.5, None), |g| (g.px, g.wrap.then_some(g.width)));
        edit_lines(self.font.as_ref(), text, px, limit)
    }

    /// Scroll `field` just enough to show the line holding `caret`.
    fn ensure_visible(&mut self, field: &ViewField, text: &str, caret: usize) {
        let Some(g) = field.geometry else { return };
        let lines = self.lines(field, text);
        let line = line_of(&lines, caret);
        let visible = g.visible_lines.max(1);
        let mut first = self.first_line.get(&field.name).copied().unwrap_or(0);
        if line < first {
            first = line;
        } else if line >= first + visible {
            first = line + 1 - visible;
        }
        first = first.min(lines.len().saturating_sub(visible));
        if first == 0 {
            self.first_line.remove(&field.name);
        } else {
            self.first_line.insert(field.name.clone(), first);
        }
    }

    /// Move the caret of `field` by `key`; returns the new caret (character index).
    fn move_caret(&mut self, field: &ViewField, text: &str, caret: usize, key: &Key) -> usize {
        let chars: Vec<char> = text.chars().collect();
        let lines = self.lines(field, text);
        let px = field.geometry.map_or(13.5, |g| g.px);
        let font = self.font.as_ref();
        let line = line_of(&lines, caret);
        let mut keep_goal = false;
        let moved = match key {
            Key::Left => caret.saturating_sub(1),
            Key::Right => (caret + 1).min(chars.len()),
            Key::Home => lines[line].start,
            Key::End => max_caret(&lines, line),
            Key::Up | Key::Down => {
                keep_goal = true;
                let goal = self.goal_x.get(&field.name).copied().unwrap_or_else(|| x_of(font, &chars, &lines, caret, px));
                self.goal_x.insert(field.name.clone(), goal);
                if matches!(key, Key::Up) {
                    if line == 0 {
                        0
                    } else {
                        column_at(font, &chars, &lines, line - 1, goal, px)
                    }
                } else if line + 1 >= lines.len() {
                    chars.len()
                } else {
                    column_at(font, &chars, &lines, line + 1, goal, px)
                }
            }
            _ => caret,
        };
        if !keep_goal {
            self.goal_x.remove(&field.name);
        }
        moved
    }
}

/// Put the caret of multiline field `name` under a touch at `(dx, dy)` from the top-left of its text (physical px,
/// the first visible line being the top). Does nothing for a field without recorded geometry.
pub(crate) fn place_caret(name: &str, dx: f32, dy: f32) {
    let moved = with_input(|i| {
        let field = i.field(name)?;
        let g = field.geometry?;
        let text = i.text_of(&field);
        let chars: Vec<char> = text.chars().collect();
        let lines = i.lines(&field, &text);
        let first = i.first_line.get(name).copied().unwrap_or(0);
        let row = (dy / g.line_height()).floor().max(0.0) as usize;
        let line = (first + row).min(lines.len() - 1);
        let caret = column_at(i.font.as_ref(), &chars, &lines, line, dx.max(0.0), g.px);
        i.carets.insert(name.to_string(), caret);
        i.goal_x.remove(name);
        Some(())
    });
    if moved.is_some() {
        bump();
    }
}

/// Insert `s` into `text` at character index `*caret`, honouring `max_len`; returns whether something was inserted.
/// Line breaks (`\n`, `\r\n`, `\r`) are kept only in a multiline field; other control characters are dropped.
fn insert_at(text: &mut String, caret: &mut usize, s: &str, max_len: Option<usize>, multiline: bool) -> bool {
    let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
    let room = max_len.map_or(usize::MAX, |m| m.saturating_sub(text.chars().count()));
    let add: String = normalized.chars().filter(|c| (*c == '\n' && multiline) || !c.is_control()).take(room).collect();
    if add.is_empty() {
        return false;
    }
    let at = text.char_indices().nth(*caret).map_or(text.len(), |(b, _)| b);
    text.insert_str(at, &add);
    *caret += add.chars().count();
    true
}

/// Remove the character at index `at`; returns whether there was one.
fn remove_at(text: &mut String, at: usize) -> bool {
    match text.char_indices().nth(at) {
        Some((b, c)) => {
            text.replace_range(b..b + c.len_utf8(), "");
            true
        }
        None => false,
    }
}

/// Apply a key to the focused field and return the events the view declared for what happened, in order, for the
/// shell to hand to the app. Nothing happens (and no event is returned) when no field is focused.
pub fn handle_key(key: Key) -> Vec<TapEvent> {
    let mut events = Vec::new();
    let (changed, relayout) = with_input(|i| {
        let Some(name) = i.focused.clone() else { return (false, false) };
        // The focused field's declaration (a field focused before its view was laid out behaves as a plain TextField).
        let field = i.field(&name).unwrap_or_else(|| ViewField {
            name: name.clone(),
            spec: FieldSpec::single_line("TextField"),
            initial: String::new(),
            events: Vec::new(),
            geometry: None,
        });
        let multi = field.spec.multiline;
        let event = |handler: String, text: &str, key: Option<&str>| TapEvent {
            name: Some(name.clone()),
            handler,
            x: 0.0,
            y: 0.0,
            text: Some(text.to_string()),
            key: key.map(str::to_string),
            item: None,
        };
        let mut text = i.text_of(&field);
        let len = text.chars().count();
        // A single-line field keeps its caret at the end.
        let mut caret = if multi { i.carets.get(&name).copied().unwrap_or(len).min(len) } else { len };
        // Whether the text changed, and whether only the caret moved.
        let (mut edited, mut moved) = (false, false);
        match key {
            Key::Text(ref s) => edited = insert_at(&mut text, &mut caret, s, field.spec.max_len, multi),
            Key::Backspace => {
                if caret > 0 {
                    caret -= 1;
                    edited = remove_at(&mut text, caret);
                }
            }
            Key::Delete => {
                if multi {
                    edited = remove_at(&mut text, caret);
                }
            }
            Key::Enter => {
                if multi && field.spec.accepts_return {
                    edited = insert_at(&mut text, &mut caret, "\n", field.spec.max_len, true);
                } else if field.spec.control == "SearchField" {
                    if let Some(h) = field.handler("Search") {
                        events.push(event(h, &text, Some("Enter")));
                    }
                    i.focused = None;
                    return (true, false);
                } else {
                    if let Some(h) = field.handler("KeyDown") {
                        events.push(event(h, &text, Some("Enter")));
                    }
                    // Move on to the next field of the view, or close the keyboard after the last one.
                    let pos = i.fields.iter().position(|f| f.name == name);
                    i.focused = pos.and_then(|p| i.fields.get(p + 1)).map(|f| f.name.clone());
                    return (true, false);
                }
            }
            Key::Escape => {
                i.focused = None;
                return (true, false);
            }
            Key::Left | Key::Right | Key::Up | Key::Down | Key::Home | Key::End => {
                if multi {
                    let to = i.move_caret(&field, &text, caret, &key);
                    moved = to != caret;
                    caret = to;
                }
            }
        }
        if edited {
            if multi {
                i.carets.insert(name.clone(), caret);
                i.goal_x.remove(&name);
            }
            i.values.insert(name.clone(), text.clone());
            if let Some(h) = field.handler("TextChanged") {
                events.push(event(h, &text, None));
            }
        } else if moved {
            i.carets.insert(name.clone(), caret);
        }
        if multi && (edited || moved) {
            i.ensure_visible(&field, &text, caret);
        }
        (edited || moved, edited && multi)
    });
    if changed {
        bump();
    }
    if relayout {
        bump_layout();
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(name: &str, control: &str, events: &[(&str, &str)], tab: Option<i32>) -> ViewField {
        let mut spec = FieldSpec::single_line(control);
        spec.tab_index = tab;
        ViewField {
            name: name.into(),
            spec,
            initial: String::new(),
            events: events.iter().map(|(e, h)| (e.to_string(), h.to_string())).collect(),
            geometry: None,
        }
    }

    /// A multiline field wrapping at 10 characters (5 px a character without a font) and showing 3 lines.
    fn area(name: &str, events: &[(&str, &str)]) -> ViewField {
        let mut f = field(name, "TextArea", events, None);
        f.spec.multiline = true;
        f.spec.accepts_return = true;
        f.geometry = Some(FieldGeometry { px: 10.0, text_x: 0.0, text_y: 0.0, width: 50.0, wrap: true, visible_lines: 3 });
        f
    }

    fn type_text(s: &str) {
        handle_key(Key::Text(s.into()));
    }

    #[test]
    fn typing_edits_the_focused_field_and_raises_text_changed() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_view_fields(vec![field("query", "SearchField", &[("TextChanged", "typed"), ("Search", "run")], None)]);
        assert!(handle_key(Key::Text("x".into())).is_empty(), "no focus: keys are ignored");
        focus("query");
        let ev = handle_key(Key::Text("musé".into()));
        assert_eq!(ev[0].handler, "typed");
        assert_eq!(ev[0].text.as_deref(), Some("musé"));
        handle_key(Key::Text("e".into()));
        handle_key(Key::Backspace);
        assert_eq!(value("query").as_deref(), Some("musé"));
        let v = version();
        handle_key(Key::Text("e".into()));
        assert!(version() > v, "an edit re-rasterises");
        // Enter on a SearchField raises OnSearch with the text and closes the keyboard; the value stays in the field.
        let ev = handle_key(Key::Enter);
        assert_eq!((ev[0].handler.as_str(), ev[0].text.as_deref(), ev[0].key.as_deref()), ("run", Some("musée"), Some("Enter")));
        assert!(focused().is_none());
        assert_eq!(value("query").as_deref(), Some("musée"));
    }

    #[test]
    fn enter_walks_the_form_in_tab_order_then_raises_key_down_on_the_last_field() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_view_fields(vec![
            field("password", "TextField", &[("KeyDown", "sign_in")], Some(2)),
            field("login", "TextField", &[], Some(1)),
        ]);
        focus("login");
        handle_key(Key::Text("zoe".into()));
        assert!(handle_key(Key::Enter).is_empty());
        assert_eq!(focused().as_deref(), Some("password"), "Enter moves to the next field by TabIndex");
        handle_key(Key::Text("secret".into()));
        let ev = handle_key(Key::Enter);
        assert_eq!((ev[0].handler.as_str(), ev[0].key.as_deref()), ("sign_in", Some("Enter")));
        assert!(focused().is_none(), "after the last field the keyboard closes");
        assert_eq!((value("login").as_deref(), value("password").as_deref()), (Some("zoe"), Some("secret")));
        clear();
        assert!(value("password").is_none(), "clear forgets every value");
    }

    #[test]
    fn max_length_caps_the_value_and_a_vanished_field_loses_the_focus() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        let mut code = field("code", "TextField", &[], None);
        code.spec.max_len = Some(6);
        set_view_fields(vec![code]);
        focus("code");
        handle_key(Key::Text("12345678".into()));
        assert_eq!(value("code").as_deref(), Some("123456"));
        set_view_fields(Vec::new());
        assert!(focused().is_none());
    }

    #[test]
    fn enter_inserts_a_line_break_in_a_multiline_field_and_raises_text_changed() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_view_fields(vec![area("doc", &[("TextChanged", "edited"), ("KeyDown", "submit")])]);
        focus("doc");
        type_text("ab");
        let ev = handle_key(Key::Enter);
        assert_eq!((ev.len(), ev[0].handler.as_str(), ev[0].text.as_deref()), (1, "edited", Some("ab\n")));
        type_text("cd");
        assert_eq!(value("doc").as_deref(), Some("ab\ncd"));
        assert_eq!(focused().as_deref(), Some("doc"), "Enter does not leave a multiline field");
        // Pasted line breaks are kept (and normalised); a single-line field would drop them.
        type_text("\r\nx\ry");
        assert_eq!(value("doc").as_deref(), Some("ab\ncd\nx\ny"));
        let before = layout_version();
        type_text("z");
        assert!(layout_version() > before, "a multiline edit lays the view out again (its height follows the text)");
    }

    #[test]
    fn accepts_return_false_makes_enter_submit() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        let mut f = area("note", &[("KeyDown", "submit")]);
        f.spec.accepts_return = false;
        set_view_fields(vec![f]);
        focus("note");
        type_text("hi");
        let ev = handle_key(Key::Enter);
        assert_eq!((ev[0].handler.as_str(), ev[0].key.as_deref()), ("submit", Some("Enter")));
        assert_eq!(value("note").as_deref(), Some("hi"));
        assert!(focused().is_none());
    }

    #[test]
    fn a_single_line_field_drops_line_breaks() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_view_fields(vec![field("one", "TextField", &[], None)]);
        focus("one");
        type_text("a\nb");
        assert_eq!(value("one").as_deref(), Some("ab"));
    }

    #[test]
    fn the_caret_moves_and_edits_happen_at_it() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_view_fields(vec![area("doc", &[])]);
        focus("doc");
        type_text("hello");
        handle_key(Key::Left);
        handle_key(Key::Left);
        type_text("X");
        assert_eq!(value("doc").as_deref(), Some("helXlo"));
        handle_key(Key::Backspace);
        assert_eq!(value("doc").as_deref(), Some("hello"));
        handle_key(Key::Delete);
        assert_eq!(value("doc").as_deref(), Some("helo"));
        handle_key(Key::Home);
        type_text(">");
        handle_key(Key::End);
        type_text("<");
        assert_eq!(value("doc").as_deref(), Some(">helo<"));
        // The caret stops at both ends.
        for _ in 0..20 {
            handle_key(Key::Right);
        }
        type_text("!");
        assert_eq!(value("doc").as_deref(), Some(">helo<!"));
    }

    #[test]
    fn up_and_down_move_across_wrapped_lines_keeping_the_column() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_view_fields(vec![area("doc", &[])]);
        focus("doc");
        // Wraps at 10 characters: "aaaa bbbb " / "cccccc", then a hard break, then "ddddddd".
        set_value("doc", "aaaa bbbb cccccc
ddddddd");
        // The caret is at the end (column 7); Up goes to the end of the shorter line above.
        handle_key(Key::Up);
        type_text("|");
        assert_eq!(value("doc").as_deref(), Some("aaaa bbbb cccccc|
ddddddd"));
        handle_key(Key::Backspace);
        // Up onto the wrapped first line, at column 6 (the caret may not sit after the space that wrapped).
        handle_key(Key::Up);
        type_text("|");
        assert_eq!(value("doc").as_deref(), Some("aaaa b|bbb cccccc
ddddddd"));
        handle_key(Key::Backspace);
        handle_key(Key::Down);
        handle_key(Key::Down);
        type_text("|");
        assert_eq!(value("doc").as_deref(), Some("aaaa bbbb cccccc
dddddd|d"));

        // The column survives a short line in between: 8 -> 2 (clamped) -> 8.
        set_value("doc", "aaaaaaaa
bb
cccccccc");
        handle_key(Key::Up);
        handle_key(Key::Up);
        type_text("|");
        assert_eq!(value("doc").as_deref(), Some("aaaaaaaa|
bb
cccccccc"));

        // Up on the first line goes to the start, Down on the last to the end.
        handle_key(Key::Up);
        type_text("^");
        assert!(value("doc").is_some_and(|v| v.starts_with('^')));
        handle_key(Key::Down);
        handle_key(Key::Down);
        handle_key(Key::Down);
        handle_key(Key::Down);
        type_text("$");
        assert!(value("doc").is_some_and(|v| v.ends_with("cccccccc$")));
    }

    #[test]
    fn the_field_scrolls_whole_lines_to_keep_the_caret_visible() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_view_fields(vec![area("doc", &[])]);
        focus("doc");
        set_value("doc", "1\n2\n3\n4\n5\n6");
        handle_key(Key::Down); // already on the last line: stays
        type_text("");
        // Typing a line break puts the caret on line 7: the 3 visible lines are 5..7.
        handle_key(Key::Enter);
        assert_eq!(view_state("doc").1, 4);
        for _ in 0..6 {
            handle_key(Key::Up);
        }
        assert_eq!(view_state("doc").1, 0, "moving up scrolls back");
    }

    #[test]
    fn a_tap_puts_the_caret_under_the_finger() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_view_fields(vec![area("doc", &[])]);
        focus("doc");
        set_value("doc", "abcdef\nghij");
        // Line height is 14 px, a character 5 px: (12, 16) is line 2, between the 2nd and 3rd character.
        place_caret("doc", 12.0, 16.0);
        type_text("-");
        assert_eq!(value("doc").as_deref(), Some("abcdef\ngh-ij"));
        place_caret("doc", 1000.0, 2.0);
        type_text("+");
        assert_eq!(value("doc").as_deref(), Some("abcdef+\ngh-ij"));
    }

    #[test]
    fn setting_the_same_value_keeps_the_caret() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        set_view_fields(vec![area("doc", &[])]);
        focus("doc");
        type_text("abc");
        handle_key(Key::Left);
        // A two-way binding echoes the text back: the caret stays where it is.
        set_value("doc", "abc");
        type_text("X");
        assert_eq!(value("doc").as_deref(), Some("abXc"));
        // A different value moves the caret to the end.
        set_value("doc", "new");
        type_text("!");
        assert_eq!(value("doc").as_deref(), Some("new!"));
    }

    #[test]
    fn max_length_applies_to_a_multiline_field() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        let mut f = area("doc", &[]);
        f.spec.max_len = Some(4);
        set_view_fields(vec![f]);
        focus("doc");
        type_text("ab");
        handle_key(Key::Enter);
        type_text("cdef");
        assert_eq!(value("doc").as_deref(), Some("ab\nc"));
        handle_key(Key::Enter);
        assert_eq!(value("doc").as_deref(), Some("ab\nc"));
    }
}
