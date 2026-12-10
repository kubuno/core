//! The Wayland clipboard: `wl_data_device` / `wl_data_source` / `wl_data_offer` on the backend's own connection.
//!
//! * Owning: a data source offering every MIME type of the content is set as the selection with the serial of the
//!   last key or button press (the compositor ignores a serial that is not recent: without any input yet the write
//!   is refused and reported as `false`). When another client reads, the compositor asks `send(mime, fd)`: the bytes
//!   are written to the descriptor on a short-lived thread so a slow reader never blocks the UI.
//! * Reading: the selection offer's MIME types are collected as the compositor announces them; a read asks the
//!   owner to write into a pipe and reads it (2 s without data ends the read). The shortcut when this process owns
//!   the selection does not go through the compositor.
//!
//! It cannot be tested live without a compositor (the test machine has none): the transport is compile-checked and
//! the format logic is unit-tested in [`crate::clipboard`].

use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use smithay_client_toolkit::reexports::client::protocol::wl_data_device::{self, WlDataDevice};
use smithay_client_toolkit::reexports::client::protocol::wl_data_device_manager::WlDataDeviceManager;
use smithay_client_toolkit::reexports::client::protocol::wl_data_offer::{self, WlDataOffer};
use smithay_client_toolkit::reexports::client::protocol::wl_data_source::{self, WlDataSource};
use smithay_client_toolkit::reexports::client::{delegate_noop, event_created_child, Connection, Dispatch, Proxy, QueueHandle};

use super::{WaylandBackend, WlState};
use crate::clipboard::{self, ClipboardItem};

/// How long a read waits for the owner to write.
const READ_IDLE: Duration = Duration::from_secs(2);

/// The MIME types an offer announced (filled by its `offer` events).
#[derive(Default)]
pub(super) struct OfferData {
    mimes: Mutex<Vec<String>>,
}

/// The backend's clipboard bookkeeping.
#[derive(Default)]
pub(super) struct ClipState {
    pub manager: Option<WlDataDeviceManager>,
    pub device: Option<WlDataDevice>,
    /// The content this process owns, and the source it was offered with.
    items: Arc<Vec<ClipboardItem>>,
    source: Option<WlDataSource>,
    owned: bool,
    /// The selection offer of another client.
    offer: Option<WlDataOffer>,
}

delegate_noop!(WlState: WlDataDeviceManager);

impl Dispatch<WlDataDevice, ()> for WlState {
    fn event(state: &mut Self, _: &WlDataDevice, event: wl_data_device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_data_device::Event::Selection { id } = event {
            if let Some(old) = state.clip.offer.take() {
                old.destroy();
            }
            state.clip.offer = id;
        }
    }

    event_created_child!(WlState, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, OfferData::default()),
    ]);
}

impl Dispatch<WlDataOffer, OfferData> for WlState {
    fn event(_: &mut Self, _: &WlDataOffer, event: wl_data_offer::Event, data: &OfferData, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            if let Ok(mut m) = data.mimes.lock() {
                m.push(mime_type);
            }
        }
    }
}

impl Dispatch<WlDataSource, ()> for WlState {
    fn event(state: &mut Self, source: &WlDataSource, event: wl_data_source::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                let payload = clipboard::find_item(&state.clip.items, &mime_type).map(|i| i.data.clone());
                std::thread::spawn(move || {
                    let mut file = std::fs::File::from(fd);
                    if let Some(bytes) = payload {
                        // A reader that went away is not an error worth reporting.
                        let _ = file.write_all(&bytes);
                    }
                });
            }
            wl_data_source::Event::Cancelled => {
                source.destroy();
                if state.clip.source.as_ref().is_some_and(|s| s.id() == source.id()) {
                    state.clip.source = None;
                    state.clip.owned = false;
                    state.clip.items = Arc::default();
                }
            }
            _ => {}
        }
    }
}

/// The MIME types offered for one clipboard format (Wayland clients ask for either spelling of text).
fn wayland_mimes_for(mime: &str) -> Vec<String> {
    let mime = clipboard::canonical_mime(mime);
    if mime == clipboard::TEXT {
        ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "TEXT", "STRING"].iter().map(|s| (*s).to_string()).collect()
    } else {
        vec![mime]
    }
}

impl WlState {
    /// Binds the data device of the seat (once the seat is known).
    pub(super) fn init_clipboard(&mut self, qh: &QueueHandle<WlState>) {
        if self.clip.device.is_some() {
            return;
        }
        if let (Some(manager), Some(seat)) = (&self.clip.manager, &self.seat) {
            self.clip.device = Some(manager.get_data_device(seat, qh, ()));
        }
    }
}

impl WaylandBackend {
    pub(super) fn clip_write(&self, items: &[ClipboardItem]) -> bool {
        let mut st = self.state.borrow_mut();
        let (Some(manager), Some(device)) = (st.clip.manager.clone(), st.clip.device.clone()) else { return false };
        let Some((serial, _)) = st.last_press else {
            tracing::warn!("wayland: the clipboard cannot be set before any key or button press (no input serial)");
            return false;
        };
        let source = manager.create_data_source(&self.qh, ());
        let items: Vec<ClipboardItem> = items.iter().map(|i| ClipboardItem::new(&i.mime, i.data.clone())).collect();
        for item in &items {
            for mime in wayland_mimes_for(&item.mime) {
                source.offer(mime);
            }
        }
        device.set_selection(Some(&source), serial);
        if let Some(old) = st.clip.source.replace(source) {
            old.destroy();
        }
        st.clip.items = Arc::new(items);
        st.clip.owned = true;
        drop(st);
        self.flush();
        true
    }

    /// Applies the events already received (a selection change may be waiting).
    fn clip_sync(&self) {
        let mut q = self.queue.borrow_mut();
        let mut st = self.state.borrow_mut();
        let _ = q.dispatch_pending(&mut *st);
    }

    pub(super) fn clip_formats(&self) -> Vec<String> {
        self.clip_sync();
        let st = self.state.borrow();
        if st.clip.owned {
            return st.clip.items.iter().map(|i| clipboard::canonical_mime(&i.mime)).collect();
        }
        let Some(offer) = &st.clip.offer else { return Vec::new() };
        let Some(data) = offer.data::<OfferData>() else { return Vec::new() };
        let mut out: Vec<String> = Vec::new();
        for m in data.mimes.lock().map(|m| m.clone()).unwrap_or_default() {
            let c = clipboard::canonical_mime(&m);
            if !out.contains(&c) {
                out.push(c);
            }
        }
        out
    }

    pub(super) fn clip_read(&self, mime: &str) -> Option<Vec<u8>> {
        self.clip_sync();
        let (offer, mimes) = {
            let st = self.state.borrow();
            if st.clip.owned {
                return clipboard::find_item(&st.clip.items, mime).map(|i| i.data.clone());
            }
            let offer = st.clip.offer.clone()?;
            let mimes = offer.data::<OfferData>().and_then(|d| d.mimes.lock().ok().map(|m| m.clone()))?;
            (offer, mimes)
        };
        let wanted = wayland_mimes_for(mime);
        let chosen = wanted.iter().find(|w| mimes.iter().any(|m| m == *w))?.clone();
        let mut fds = [0i32; 2];
        // SAFETY: plain pipe creation into a local array.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return None;
        }
        // SAFETY: both descriptors were just created and are owned here.
        let (read_end, write_end) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        offer.receive(chosen, write_end.as_fd());
        self.flush();
        drop(write_end);
        read_pipe(read_end)
    }
}

/// Reads `fd` until end of file (the owner closed its end), up to the read limit; a pause of [`READ_IDLE`] with no
/// data gives up.
fn read_pipe(fd: OwnedFd) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut file = std::fs::File::from(fd);
    loop {
        let mut pfd = [libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        // SAFETY: one valid pollfd on a descriptor owned by `file`.
        let r = unsafe { libc::poll(pfd.as_mut_ptr(), 1, READ_IDLE.as_millis() as i32) };
        if r <= 0 {
            return None;
        }
        match file.read(&mut buf) {
            Ok(0) => return Some(out),
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > clipboard::MAX_READ_BYTES {
                    return None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_offered_under_every_wayland_spelling() {
        let m = wayland_mimes_for("text/plain");
        assert_eq!(m[0], "text/plain;charset=utf-8");
        assert!(m.contains(&"UTF8_STRING".to_string()));
        assert_eq!(wayland_mimes_for("image/PNG"), vec!["image/png".to_string()]);
    }

    #[test]
    fn a_pipe_is_read_to_its_end() {
        let mut fds = [0i32; 2];
        // SAFETY: plain pipe creation into a local array.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: both descriptors were just created and are owned here.
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let writer = std::thread::spawn(move || {
            let mut f = std::fs::File::from(w);
            f.write_all(&vec![7u8; 200_000]).expect("write");
        });
        let got = read_pipe(r).expect("read");
        writer.join().expect("join");
        assert_eq!(got.len(), 200_000);
    }

}
