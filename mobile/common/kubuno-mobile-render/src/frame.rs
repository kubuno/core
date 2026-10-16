//! The renderer a shell keeps for its window: it lays a view out only when the view (or its data) changed, says which
//! rows of the frame a change dirtied, and paints those rows straight into the frame buffer the shell hands it -
//! ideally the platform's own window buffer, so no frame-sized copy of the screen exists besides it.

use crate::canvas::{Canvas, SCRATCH};
use crate::view::{hit_test, lay_out, Hit, Layout};
use crate::{FontHandle, Tap, TapEvent};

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
    font: usize,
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
            font: font.map_or(0, FontHandle::id),
        };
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
    pub fn paint(&mut self, frame: &mut Frame<'_>, top: u32, bottom: u32, font: Option<&FontHandle>) {
        let bottom = bottom.min(frame.height);
        if top >= bottom || frame.stride < frame.width {
            return;
        }
        let row = frame.stride as usize * 4;
        let Some(band) = frame.data.get_mut(top as usize * row..bottom as usize * row) else { return };
        let Some(mut cv) = Canvas::new(band, frame.stride, bottom - top, top, frame.width, frame.height) else { return };
        match &self.layout {
            Some(layout) => layout.paint(&mut cv, font),
            None => cv.fill_all(crate::Rgba::WHITE),
        }
        SCRATCH.with(|s| s.borrow_mut().trim(false));
        if top == 0 && bottom == frame.height {
            self.painted = self.pending;
        } else if self.painted.is_some() {
            // A partial repaint brings the frame up to date only if it was current apart from those rows.
            self.painted = self.pending;
        }
    }

    /// Free the renderer's reusable working memory (shadow buffers): for a window that went idle or hidden.
    pub fn trim(&mut self) {
        SCRATCH.with(|s| s.borrow_mut().trim(true));
    }

    /// The tappable targets of the view on screen (same geometry as painted).
    pub fn hits(&self) -> &[Hit] {
        self.layout.as_ref().map_or(&[], Layout::hits)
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
            return Tap::Focused;
        }
        crate::text_input::blur();
        let handler = hit.events.iter().find(|(e, _)| e == "Click").map(|(_, h)| h.clone()).unwrap_or_default();
        Tap::Event(TapEvent { name: hit.name.clone(), handler, x, y, text: None, key: None })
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
}
