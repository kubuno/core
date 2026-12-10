//! The X11 clipboard: the `CLIPBOARD` selection (ICCCM 2.6), served and read on the backend's own connection.
//!
//! * Owning: [`X11Backend::clip_write`] takes the selection with a small hidden window; requests arrive as
//!   `SelectionRequest` events in the backend's loop ([`X11Backend::clip_serve`]): `TARGETS`, `TIMESTAMP`, and every
//!   format of the content (text under `UTF8_STRING`, `text/plain;charset=utf-8`, `text/plain`, `STRING`, `TEXT`).
//!   A payload above [`clipboard::incr_threshold`] is sent with the `INCR` protocol, one chunk per `PropertyNotify`
//!   delete of the requestor. `MULTIPLE` is refused.
//! * Reading: [`X11Backend::clip_read`] converts the selection into a property of that window and waits for the
//!   `SelectionNotify` (2 s), handling the events that arrive meanwhile; an `INCR` answer is reassembled.
//!
//! The content is also dropped when another client takes the selection (`SelectionClear`).

use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, PropertyNotifyEvent, SelectionClearEvent, SelectionNotifyEvent,
    SelectionRequestEvent, WindowClass, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event as XEvent;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_FROM_PARENT, CURRENT_TIME, NONE};

use super::{intern, X11Backend};
use crate::clipboard::{self, ClipboardItem, IncrChunks, IncrReader};

/// How long a read waits for the owner of the selection.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// An `INCR` transfer in progress towards `requestor`.
pub(super) struct IncrSend {
    requestor: u32,
    property: u32,
    type_atom: u32,
    chunks: IncrChunks,
}

/// What the backend knows about the clipboard.
#[derive(Default)]
pub(super) struct ClipState {
    /// The hidden window that owns the selection and receives the answers (0 until the first use).
    win: u32,
    /// The content this process owns (empty when another client owns the selection).
    items: Vec<ClipboardItem>,
    owned: bool,
    time: u32,
    incr: Vec<IncrSend>,
}

impl X11Backend {
    /// The hidden clipboard window, created on first use.
    fn clip_window(&self) -> Option<u32> {
        let existing = self.clip.borrow().win;
        if existing != 0 {
            return Some(existing);
        }
        let xid = self.conn.generate_id().ok()?;
        let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        self.conn.create_window(COPY_FROM_PARENT as u8, xid, self.root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, COPY_FROM_PARENT, &aux).ok()?;
        self.clip.borrow_mut().win = xid;
        Some(xid)
    }

    fn atom_name(&self, atom: u32) -> String {
        self.conn.get_atom_name(atom).ok().and_then(|c| c.reply().ok()).map(|r| String::from_utf8_lossy(&r.name).into_owned()).unwrap_or_default()
    }

    fn max_request_bytes(&self) -> usize {
        self.conn.maximum_request_bytes()
    }

    pub(super) fn clip_write(&self, items: &[ClipboardItem]) -> bool {
        let Some(win) = self.clip_window() else { return false };
        let clipboard = self.atoms.CLIPBOARD;
        if self.conn.set_selection_owner(win, clipboard, CURRENT_TIME).is_err() {
            return false;
        }
        let owner = self.conn.get_selection_owner(clipboard).ok().and_then(|c| c.reply().ok()).map(|r| r.owner);
        if owner != Some(win) {
            return false;
        }
        let mut st = self.clip.borrow_mut();
        st.items = items.iter().map(|i| ClipboardItem::new(&i.mime, i.data.clone())).collect();
        st.owned = true;
        st.time = self.last_time.get();
        st.incr.clear();
        true
    }

    /// The `SelectionRequest` of another client: answers it from the content we own.
    pub(super) fn clip_serve(&self, ev: SelectionRequestEvent) {
        let a = &self.atoms;
        let property = if ev.property == NONE { ev.target } else { ev.property };
        let target = self.atom_name(ev.target);
        let mut answered = NONE;
        {
            let mut st = self.clip.borrow_mut();
            if st.owned && ev.selection == a.CLIPBOARD {
                if ev.target == a.TARGETS {
                    let mut atoms = vec![a.TARGETS, a.TIMESTAMP];
                    for item in &st.items {
                        for name in clipboard::x11_targets_for(&item.mime) {
                            let atom = intern(&self.conn, &name);
                            if atom != 0 && !atoms.contains(&atom) {
                                atoms.push(atom);
                            }
                        }
                    }
                    if self.conn.change_property32(PropMode::REPLACE, ev.requestor, property, AtomEnum::ATOM, &atoms).is_ok() {
                        answered = property;
                    }
                } else if ev.target == a.TIMESTAMP {
                    if self.conn.change_property32(PropMode::REPLACE, ev.requestor, property, AtomEnum::INTEGER, &[st.time]).is_ok() {
                        answered = property;
                    }
                } else if ev.target != a.MULTIPLE {
                    if let Some(data) = clipboard::x11_payload(&st.items, &target) {
                        let threshold = clipboard::incr_threshold(self.max_request_bytes());
                        if data.len() > threshold {
                            // INCR: announce the size, then one chunk each time the requestor deletes the property.
                            let size = u32::try_from(data.len()).unwrap_or(u32::MAX);
                            let ok = self.conn.change_window_attributes(ev.requestor, &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE)).is_ok()
                                && self.conn.change_property32(PropMode::REPLACE, ev.requestor, property, a.INCR, &[size]).is_ok();
                            if ok {
                                st.incr.push(IncrSend {
                                    requestor: ev.requestor,
                                    property,
                                    type_atom: ev.target,
                                    chunks: IncrChunks::new(std::sync::Arc::new(data), clipboard::incr_chunk_size(self.max_request_bytes())),
                                });
                                answered = property;
                            }
                        } else if self.conn.change_property8(PropMode::REPLACE, ev.requestor, property, ev.target, &data).is_ok() {
                            answered = property;
                        }
                    }
                }
            }
        }
        let reply = SelectionNotifyEvent { response_type: SELECTION_NOTIFY_EVENT, sequence: 0, time: ev.time, requestor: ev.requestor, selection: ev.selection, target: ev.target, property: answered };
        let _ = self.conn.send_event(false, ev.requestor, EventMask::NO_EVENT, reply);
        let _ = self.conn.flush();
    }

    /// Another client took the selection: our content is no longer the clipboard's.
    pub(super) fn clip_cleared(&self, ev: SelectionClearEvent) {
        let mut st = self.clip.borrow_mut();
        if ev.selection == self.atoms.CLIPBOARD && ev.owner == st.win {
            st.owned = false;
            st.items.clear();
            st.incr.clear();
        }
    }

    /// A `PropertyNotify` of an `INCR` requestor that deleted the property: sends the next chunk. `true` when the
    /// event belonged to a transfer.
    pub(super) fn clip_incr_property(&self, ev: &PropertyNotifyEvent) -> bool {
        use x11rb::protocol::xproto::Property;
        if ev.state != Property::DELETE {
            return false;
        }
        let mut st = self.clip.borrow_mut();
        let Some(index) = st.incr.iter().position(|t| t.requestor == ev.window && t.property == ev.atom) else { return false };
        let transfer = &mut st.incr[index];
        let (requestor, property, type_atom) = (transfer.requestor, transfer.property, transfer.type_atom);
        let sent = transfer.chunks.next_chunk().map(|c| self.conn.change_property8(PropMode::REPLACE, requestor, property, type_atom, c).is_ok());
        if transfer.chunks.is_finished() || sent != Some(true) {
            st.incr.remove(index);
        }
        let _ = self.conn.flush();
        true
    }

    /// Runs the connection's events until `found` accepts one (returned) or `timeout` passes; every other event is
    /// handled as usual.
    fn clip_wait(&self, timeout: Duration, mut found: impl FnMut(&XEvent) -> bool) -> Option<XEvent> {
        use std::os::fd::AsRawFd;
        let deadline = Instant::now() + timeout;
        loop {
            while let Ok(Some(ev)) = self.next_event() {
                if found(&ev) {
                    return Some(ev);
                }
                self.handle(ev);
            }
            let _ = self.conn.flush();
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let ms = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
            let mut fds = [libc::pollfd { fd: self.conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            // SAFETY: one valid pollfd on the connection's descriptor.
            let r = unsafe { libc::poll(fds.as_mut_ptr(), 1, ms) };
            if r <= 0 {
                return None;
            }
        }
    }

    /// The whole value of `property` of our window (deleted afterwards), with its type.
    fn clip_property(&self, win: u32, property: u32) -> Option<(u32, u32, Vec<u8>)> {
        let probe = self.conn.get_property(false, win, property, AtomEnum::ANY, 0, 0).ok()?.reply().ok()?;
        if probe.type_ == NONE {
            return None;
        }
        let total = probe.bytes_after as usize;
        if total > clipboard::MAX_READ_BYTES {
            let _ = self.conn.delete_property(win, property);
            return None;
        }
        let reply = self.conn.get_property(true, win, property, AtomEnum::ANY, 0, (total as u32).div_ceil(4)).ok()?.reply().ok()?;
        Some((reply.type_, u32::from(reply.format), reply.value))
    }

    /// Converts the selection to `target` and returns the bytes (INCR reassembled).
    fn clip_convert(&self, win: u32, target: u32) -> Option<Vec<u8>> {
        let prop = self.atoms._KUBUNO_CLIPBOARD;
        let _ = self.conn.delete_property(win, prop);
        self.conn.convert_selection(win, self.atoms.CLIPBOARD, target, prop, CURRENT_TIME).ok()?;
        let _ = self.conn.flush();
        let selection = self.atoms.CLIPBOARD;
        let notify = self.clip_wait(READ_TIMEOUT, |e| matches!(e, XEvent::SelectionNotify(n) if n.requestor == win && n.selection == selection && n.target == target))?;
        let XEvent::SelectionNotify(n) = notify else { return None };
        if n.property == NONE {
            return None;
        }
        let (type_, _, value) = self.clip_property(win, prop)?;
        if type_ != self.atoms.INCR {
            return Some(value);
        }
        // INCR: the property was deleted by the read above, which asks the owner for the first chunk.
        let mut reader = IncrReader::new(clipboard::MAX_READ_BYTES);
        loop {
            self.clip_wait(READ_TIMEOUT, |e| matches!(e, XEvent::PropertyNotify(p) if p.window == win && p.atom == prop && p.state == x11rb::protocol::xproto::Property::NEW_VALUE))?;
            let (_, _, chunk) = self.clip_property(win, prop)?;
            if reader.push(&chunk) {
                return reader.finish();
            }
            if reader.overflowed() {
                return None;
            }
        }
    }

    /// The target names the selection's owner offers.
    fn clip_targets(&self, win: u32) -> Vec<String> {
        let Some(bytes) = self.clip_convert(win, self.atoms.TARGETS) else { return Vec::new() };
        bytes.chunks(4).filter(|c| c.len() == 4).map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]])).map(|atom| self.atom_name(atom)).collect()
    }

    pub(super) fn clip_formats(&self) -> Vec<String> {
        {
            let st = self.clip.borrow();
            if st.owned {
                return st.items.iter().map(|i| clipboard::canonical_mime(&i.mime)).collect();
            }
        }
        let Some(win) = self.clip_window() else { return Vec::new() };
        let mut out: Vec<String> = Vec::new();
        for name in self.clip_targets(win) {
            let m = clipboard::canonical_mime(&name);
            if !matches!(name.as_str(), "TARGETS" | "TIMESTAMP" | "MULTIPLE" | "SAVE_TARGETS") && !out.contains(&m) {
                out.push(m);
            }
        }
        out
    }

    pub(super) fn clip_read(&self, mime: &str) -> Option<Vec<u8>> {
        {
            let st = self.clip.borrow();
            if st.owned {
                return clipboard::find_item(&st.items, mime).map(|i| i.data.clone());
            }
        }
        let win = self.clip_window()?;
        let offered = self.clip_targets(win);
        let wanted = clipboard::canonical_mime(mime);
        // The owner's own spellings of the format, the best first.
        let candidates: Vec<String> = clipboard::x11_targets_for(&wanted).into_iter().filter(|c| offered.iter().any(|o| o == c)).collect();
        for name in candidates {
            let atom = intern(&self.conn, &name);
            if atom == 0 {
                continue;
            }
            if let Some(bytes) = self.clip_convert(win, atom) {
                return Some(clipboard::decode_x11_payload(&name, bytes));
            }
        }
        None
    }
}
