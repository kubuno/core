//! The renderer a shell keeps for its window: it lays a view out only when the view (or its data) changed, says which
//! rows of the frame a change dirtied, and paints those rows straight into the frame buffer the shell hands it -
//! ideally the platform's own window buffer, so no frame-sized copy of the screen exists besides it.

use kubuno_render_core::bands;

use crate::canvas::{Canvas, SCRATCH};
use crate::view::{hit_test, lay_out, Hit, Layout, ScrollTarget};
use crate::{FontHandle, Tap, TapEvent};

/// Lets the band workers share a `&T` the caller has shown holds only thread-safe data.
///
/// The one non-`Sync` thing reachable from a laid-out view is a host control's AST element (`rowan`,
/// `Rc`-based), and it sits ONLY in `Draw::Host`; a host-control-free view has no such node, so its
/// whole reachable tree is `String`/`f32`/colours/booleans - safe to read from several threads at
/// once. The parallel paint builds this wrapper only in the host-free branch, which the borrow
/// checker cannot prove, hence the `unsafe` assertions.
struct Shared<T>(T);
// SAFETY: constructed only around a host-control-free layout, whose reachable data is all `Sync`.
unsafe impl<T> Send for Shared<T> {}
unsafe impl<T> Sync for Shared<T> {}

/// A frame buffer the renderer paints into: `height` rows of `stride` pixels (premultiplied RGBA, 4 bytes a pixel),
/// of which the first `width` are shown. Android's `ANativeWindow_lock` buffers (`RGBA_8888`) are this layout.
pub struct Frame<'a> {
    pub data: &'a mut [u8],
    pub width: u32,
    pub height: u32,
    /// Pixels from one row to the next (at least `width`).
    pub stride: u32,
}

/// What must be repainted since the last [`ViewRenderer::paint`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Damage {
    /// Nothing changed: the frame on screen is current.
    None,
    /// The whole frame (another view, another size, new data, a host control's new state).
    Full,
    /// Only these rows, `[top, bottom)` - the text fields, after a key or a focus change.
    Rows { top: u32, bottom: u32 },
}

/// What the laid-out view depends on: when any of it changes, the view is laid out again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LayoutKey {
    src: (usize, usize),
    width: u32,
    height: u32,
    insets: u64,
    data: u64,
    /// The scroll offsets (a drag moves the content, so the view is laid out again) and the image registry (an image
    /// that arrived or was released changes what an `Image` box shows).
    scroll: u64,
    images: u64,
    font: usize,
    /// The text of the multiline fields (their height follows it).
    fields: u64,
}

/// What the painted frame depends on besides the layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PaintKey {
    layout: LayoutKey,
    input: u64,
    hosts: u64,
}

/// The CPU renderer of one window (see the module doc).
#[derive(Default)]
pub struct ViewRenderer {
    layout: Option<Layout>,
    layout_key: Option<LayoutKey>,
    /// What the frame on screen shows, once painted.
    painted: Option<PaintKey>,
    /// What the last [`Self::prepare`] found current: recorded as painted by [`Self::paint`].
    pending: Option<PaintKey>,
    safe_area: Option<(f32, f32)>,
}

impl ViewRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the safe-area insets (top: status bar / notch / Dynamic Island, bottom: home indicator / gesture bar)
    /// in physical pixels, as the OS reports them. The content is laid out between them; the screen background
    /// still fills the whole surface.
    pub fn set_safe_area(&mut self, top: f32, bottom: f32) {
        self.safe_area = Some((top.max(0.0), bottom.max(0.0)));
    }

    /// Forget what the frame shows (the platform lost or replaced its buffer): the next [`Self::prepare`] says
    /// [`Damage::Full`].
    pub fn invalidate(&mut self) {
        self.painted = None;
    }

    /// Bring the layout of `src` on a `width`×`height` surface up to date (laying it out again only if the view, the
    /// size, the insets, the font or the data changed) and say what must be repainted since the last [`Self::paint`].
    pub fn prepare(&mut self, src: &str, width: u32, height: u32, font: Option<&FontHandle>) -> Damage {
        let insets = self.safe_area.map_or(0, |(t, b)| ((t.to_bits() as u64) << 32) | b.to_bits() as u64);
        let key = LayoutKey {
            src: (src.as_ptr() as usize, src.len()),
            width,
            height,
            insets,
            data: crate::data::version(),
            scroll: crate::scroll::version(),
            images: crate::images::version(),
            font: font.map_or(0, FontHandle::id),
            fields: crate::text_input::layout_version(),
        };
        crate::text_input::set_font(font);
        if self.layout_key != Some(key) || self.layout.is_none() {
            self.layout = if width == 0 || height == 0 { None } else { lay_out(src, width, height, font, self.safe_area) };
            self.layout_key = Some(key);
            self.painted = None;
            if let Some(layout) = &self.layout {
                // Tell the text input which editable fields this view has (for Enter's next-field and the fields'
                // events), and decode the images it shows, several at once.
                crate::register_input_fields(layout.hits());
                crate::images::prefetch(layout.images());
            }
        }
        let now = PaintKey { layout: key, input: crate::text_input::version(), hosts: crate::host::version() };
        self.pending = Some(now);
        match self.painted {
            Some(p) if p == now => Damage::None,
            // Only the text input changed (a key, the focus): only the fields show it.
            Some(p) if p.layout == now.layout && p.hosts == now.hosts => {
                match self.layout.as_ref().and_then(Layout::field_rows) {
                    // A margin for anti-aliasing; the caret and the text stay inside the field.
                    Some((a, b)) => {
                        let top = (a - 2.0).floor().max(0.0) as u32;
                        let bottom = ((b + 2.0).ceil().max(0.0) as u32).min(height);
                        if top < bottom {
                            Damage::Rows { top, bottom }
                        } else {
                            Damage::None
                        }
                    }
                    None => Damage::None,
                }
            }
            _ => Damage::Full,
        }
    }

    /// Paint rows `[top, bottom)` of the prepared view into `frame` (the rows [`Self::prepare`] reported, or more - a
    /// platform may hand back a buffer that needs more). The frame's other rows are left as they are.
    ///
    /// A host-control-free repaint large enough to be worth it is rasterised across every core: the rows are cut
    /// into fixed-height bands (boundaries on multiples of the band height, so the same bytes come out whatever the
    /// thread count), and each band is a disjoint slice of this one frame buffer that a worker paints from global
    /// coordinates - no per-thread copy of the frame. A view with a host control (its `Rc<dyn HostControl>` lives on
    /// the UI thread), a small repaint (a caret, a typed key) and the blank frame stay on the calling thread.
    pub fn paint(&mut self, frame: &mut Frame<'_>, top: u32, bottom: u32, font: Option<&FontHandle>) {
        let bottom = bottom.min(frame.height);
        if top >= bottom || frame.stride < frame.width {
            return;
        }
        let row = frame.stride as usize * 4;
        let Some(band) = frame.data.get_mut(top as usize * row..bottom as usize * row) else { return };
        let (width, height, stride) = (frame.width, frame.height, frame.stride);
        match &self.layout {
            None => {
                if let Some(mut cv) = Canvas::new(band, stride, bottom - top, top, width, height) {
                    cv.fill_all(crate::Rgba::WHITE);
                }
                SCRATCH.with(|s| s.borrow_mut().trim(false));
            }
            Some(layout) => {
                let host_free = layout.hosts().is_empty();
                let big = (bottom - top) as usize * width as usize > bands::INLINE_PIXELS;
                if host_free && big {
                    // Paint the frame by fixed-height bands: with more than one core they run in parallel, each core
                    // painting its own bands straight into their rows of this one buffer (no per-thread frame copy);
                    // with one core they run in order. Either way the bands fall on the same rows, so the frame gets
                    // the same bytes whatever the core count. The glyph, image and icon caches are shared (one
                    // process-wide cache each); a worker keeps its shadow scratch across its bands (capped, freed when
                    // the window goes idle), so the pass holds no per-thread frame memory.
                    let shared = Shared((layout, font));
                    bands::paint_fixed_bands(band, row, top as i32, bottom as i32, width as usize, bands::thread_count(), |b| {
                        // Capture `shared` as a whole (not its fields: 2021 disjoint capture would reach past the
                        // `Shared` wrapper and demand the layout itself be `Sync`).
                        let _ = &shared;
                        let (layout, font) = shared.0;
                        if let Some(mut cv) = Canvas::new(b.data, stride, b.rows as u32, b.y0 as u32, width, height) {
                            layout.paint(&mut cv, font);
                        }
                        SCRATCH.with(|s| s.borrow_mut().trim(false));
                    });
                } else if let Some(mut cv) = Canvas::new(band, stride, bottom - top, top, width, height) {
                    layout.paint(&mut cv, font);
                    SCRATCH.with(|s| s.borrow_mut().trim(false));
                }
            }
        }
        if top == 0 && bottom == frame.height {
            self.painted = self.pending;
        } else if self.painted.is_some() {
            // A partial repaint brings the frame up to date only if it was current apart from those rows.
            self.painted = self.pending;
        }
    }

    /// Free the renderer's reusable working memory (shadow buffers and the glyph-outline cache): for a window that
    /// went idle or hidden.
    pub fn trim(&mut self) {
        SCRATCH.with(|s| s.borrow_mut().trim(true));
        crate::text::clear_cache();
    }

    /// The tappable targets of the view on screen (same geometry as painted).
    pub fn hits(&self) -> &[Hit] {
        self.layout.as_ref().map_or(&[], Layout::hits)
    }

    /// The scrollable areas of the view on screen (same geometry as painted).
    pub fn scrolls(&self) -> &[ScrollTarget] {
        self.layout.as_ref().map_or(&[], Layout::scrolls)
    }

    /// Resolve where a one-finger drag starting at `(x, y)` (physical px) should go: the id of the innermost
    /// scrollable `ScrollArea` under the finger (so the shell scrolls THAT area with [`crate::scroll_by`]), or `None`
    /// when nothing scrollable is under the finger (so the shell pans the host controls - a map - as before). The
    /// scrolls are in paint order, so the last match is the innermost.
    pub fn resolve_drag(&self, x: f32, y: f32) -> Option<u64> {
        self.scrolls().iter().rev().find(|s| s.rect.contains(x, y) && crate::scroll::is_scrollable(s.id)).map(|s| s.id)
    }

    /// Resolve a touch at `(x, y)` (physical px) against the view on screen, updating the keyboard focus and telling
    /// the shell what to do about the soft keyboard. The top-most element under the touch wins: an editable text field
    /// with an `x:Name` takes the focus ([`Tap::Focused`]); any other named / handler element fires its `OnClick`
    /// ([`Tap::Event`]) and drops the focus; empty space drops the focus ([`Tap::Ignored`]).
    pub fn resolve_tap(&self, x: f32, y: f32) -> Tap {
        let Some(hit) = hit_test(self.hits(), x, y) else {
            crate::text_input::blur();
            return Tap::Ignored;
        };
        if let (Some(_), Some(name)) = (&hit.field, &hit.name) {
            crate::text_input::focus(name);
            // A tap in a multiline field puts the caret under the finger.
            if let Some(g) = hit.geometry {
                crate::text_input::place_caret(name, x - g.text_x, y - g.text_y);
            }
            return Tap::Focused;
        }
        crate::text_input::blur();
        let handler = hit.events.iter().find(|(e, _)| e == "Click").map(|(_, h)| h.clone()).unwrap_or_default();
        Tap::Event(TapEvent { name: hit.name.clone(), handler, x, y, text: None, key: None, item: hit.item })
    }

    /// The long-press target under a finger held at `(x, y)` (physical px): the innermost element there that declares
    /// `OnLongPress="handler"`, as the [`TapEvent`] the shell passes to [`crate::App::on_event`] (its `handler` is the
    /// one named by `OnLongPress`, so an app tells it from the element's `OnClick` by name). `None` when nothing under
    /// the finger handles a long press - the shell then lets the touch end as an ordinary tap. A long press does not
    /// move the keyboard focus.
    pub fn resolve_long_press(&self, x: f32, y: f32) -> Option<TapEvent> {
        let hit = self.hits().iter().rev().find(|h| h.rect.contains(x, y) && h.events.iter().any(|(e, _)| e == "LongPress"))?;
        let handler = hit.events.iter().find(|(e, _)| e == "LongPress").map(|(_, h)| h.clone())?;
        Some(TapEvent { name: hit.name.clone(), handler, x, y, text: None, key: None, item: hit.item })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORM: &str = r##"<Panel xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x" BackColor="#F8F9FA">
        <Stack Dock="Top" Padding="16" Gap="12">
          <Label Text="Connexion" Role="Title"/>
          <Stack BackColor="#FFFFFF" CornerRadius="12" Elevation="Md" Padding="16" Gap="10">
            <TextField x:Name="user" Label="Identifiant" Placeholder="vous@exemple.com"/>
            <TextField x:Name="pass" Label="Mot de passe" InputType="Password"/>
          </Stack>
          <Button Text="Se connecter"/>
        </Stack>
      </Panel>"##;

    fn frame_of(r: &mut ViewRenderer, src: &str, w: u32, h: u32, stride: u32, buf: &mut [u8]) -> Damage {
        let damage = r.prepare(src, w, h, None);
        let mut f = Frame { data: buf, width: w, height: h, stride };
        match damage {
            Damage::Full => r.paint(&mut f, 0, h, None),
            Damage::Rows { top, bottom } => r.paint(&mut f, top, bottom, None),
            Damage::None => {}
        }
        damage
    }

    /// The visible pixels of a strided frame.
    fn visible(buf: &[u8], w: u32, h: u32, stride: u32) -> Vec<u8> {
        buf.chunks(stride as usize * 4).take(h as usize).flat_map(|r| r[..w as usize * 4].to_vec()).collect()
    }

    #[test]
    fn a_frame_matches_render_view_whatever_its_stride() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = (390u32, 640u32);
        let expected = crate::render_view(FORM, w, h, None, None).expect("render");
        for stride in [w, w + 13] {
            let mut buf = vec![0u8; stride as usize * h as usize * 4];
            let mut r = ViewRenderer::new();
            assert_eq!(frame_of(&mut r, FORM, w, h, stride, &mut buf), Damage::Full);
            assert_eq!(visible(&buf, w, h, stride), expected.data(), "stride {stride}");
            // Nothing changed: nothing to repaint.
            assert_eq!(r.prepare(FORM, w, h, None), Damage::None);
        }
    }

    /// The band-parallel paint gives the same bytes whatever the thread count: the bands tile the frame on
    /// boundaries that do not depend on the thread count, and each band is painted from global coordinates, so
    /// the result is independent of how the bands are shared out.
    #[test]
    fn the_parallel_paint_is_byte_identical_whatever_the_thread_count() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::text_input::clear();
        let (w, h) = (390u32, 1200u32); // tall enough to span several fixed bands
        let row = w as usize * 4;
        let mut r = ViewRenderer::new();
        r.prepare(FORM, w, h, None);
        let shared = Shared(r.layout.as_ref().expect("layout"));
        let paint_with = |threads: usize| {
            let mut buf = vec![0u8; row * h as usize];
            bands::paint_fixed_bands(&mut buf, row, 0, h as i32, w as usize, threads, |b| {
                let _ = &shared;
                if let Some(mut cv) = Canvas::new(b.data, w, b.rows as u32, b.y0 as u32, w, h) {
                    shared.0.paint(&mut cv, None);
                }
                SCRATCH.with(|s| s.borrow_mut().trim(true));
            });
            buf
        };
        let one = paint_with(1);
        for t in [2usize, 3, 4, 8, 16] {
            let many = paint_with(t);
            let first = (0..one.len()).find(|&k| one[k] != many[k]);
            assert!(first.is_none(), "{t} threads differ from 1 at byte {:?} (row {:?})", first, first.map(|k| k / row));
        }
    }

    #[test]
    fn a_typed_key_repaints_only_the_fields_and_matches_a_full_paint() {
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = (390u32, 640u32);
        let mut buf = vec![0u8; w as usize * h as usize * 4];
        let mut r = ViewRenderer::new();
        frame_of(&mut r, FORM, w, h, w, &mut buf);
        crate::text_input::focus("user");
        let _ = crate::text_input::handle_key(crate::InputKey::Text("z".into()));
        // Poison the frame: only the repainted rows may change.
        buf.fill(7);
        let damage = frame_of(&mut r, FORM, w, h, w, &mut buf);
        let Damage::Rows { top, bottom } = damage else { panic!("expected rows, got {damage:?}") };
        assert!(top > 0 && bottom < h, "only the fields' rows: {top}..{bottom}");
        let full = crate::render_view(FORM, w, h, None, None).expect("render");
        let row = w as usize * 4;
        let (a, b) = (top as usize * row, bottom as usize * row);
        // The repainted rows are what a full paint gives, the others were not touched.
        assert_eq!(&buf[a..b], &full.data()[a..b]);
        assert!(buf[..a].iter().chain(&buf[b..]).all(|v| *v == 7));
        crate::text_input::clear();
    }

    #[test]
    fn a_long_press_resolves_to_the_innermost_element_that_declares_it() {
        const LP: &str = r##"<Stack xmlns="https://kubuno.com/views" xmlns:x="https://kubuno.com/views/x">
            <Stack x:Name="row" OnClick="open" OnLongPress="menu" Width="300" Height="100">
              <Stack x:Name="inner" OnClick="inner_click" Width="100" Height="100"/>
            </Stack>
            <Stack x:Name="plain" OnClick="plain_click" Width="300" Height="100"/>
          </Stack>"##;
        let _lock = crate::INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = (390u32, 640u32);
        let mut buf = vec![0u8; w as usize * h as usize * 4];
        let mut r = ViewRenderer::new();
        frame_of(&mut r, LP, w, h, w, &mut buf);
        // On the inner element, which has no long press: the row (an ancestor) handles it.
        let ev = r.resolve_long_press(50.0, 50.0).expect("the row's long press");
        assert_eq!((ev.name.as_deref(), ev.handler.as_str()), (Some("row"), "menu"));
        let ev = r.resolve_long_press(200.0, 50.0).expect("the row itself");
        assert_eq!(ev.handler, "menu");
        // An element with only a click, and empty space, have none: the touch ends as a tap.
        assert!(r.resolve_long_press(100.0, 150.0).is_none());
        assert!(r.resolve_long_press(100.0, 500.0).is_none());
        // The long press leaves the click of the same element alone.
        match r.resolve_tap(200.0, 50.0) {
            Tap::Event(e) => assert_eq!(e.handler, "open"),
            other => panic!("expected the click, got {other:?}"),
        }
    }
}
