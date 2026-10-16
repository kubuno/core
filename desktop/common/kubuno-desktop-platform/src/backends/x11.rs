//! The X11 backend, on x11rb (pure Rust protocol, no Xlib).
//!
//! * Windows without WM decorations (`_MOTIF_WM_HINTS`); the page's title bar asks the window
//!   manager to move/resize through `_NET_WM_MOVERESIZE`, maximise through `_NET_WM_STATE`, and to
//!   show its window menu through `_GTK_SHOW_WINDOW_MENU` (mutter, KWin and xfwm4 implement it).
//! * Owned dialogs: `WM_TRANSIENT_FOR` + `_NET_WM_STATE_MODAL` + dialog window type.
//! * Popups: override-redirect windows placed in root coordinates (`place_popup` against the
//!   `_NET_WORKAREA`); no pointer grab - the platform dismisses them on a press elsewhere in the
//!   app or when the app loses focus (a grab that goes wrong freezes the session).
//! * Presenter: MIT-SHM (`memfd` segment, `ShmPutImage`), `PutImage` in strips as the fallback.
//! * Keyboard: the server's live core mapping (`GetKeyboardMapping`, `MappingNotify`), the
//!   xkbcommon compose table of the locale for dead keys;
//!   IME through XIM (the `xim` crate over x11rb, on-the-spot pre-edit callbacks) when
//!   `XMODIFIERS` names a running server (IBus, Fcitx).
//! * Scale: `Xft.dpi` / 96 from the resource database (GNOME on Xorg exposes one global scale).
//! * Wake: a pipe polled together with the X connection.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::properties::{WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ButtonPressEvent, ChangeWindowAttributesAux, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux,
    EventMask, ImageFormat, KeyPressEvent, NotifyMode, PropMode, WindowClass,
};
use x11rb::protocol::Event as XEvent;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::CURRENT_TIME;
use xim::x11rb::X11rbClient;
use xim::{AttributeName, Client as _, ClientError, ClientHandler, InputStyle, Point};
use xkbcommon::xkb;

use crate::keys::vk_from_keysym;
use crate::{place_popup, Backend, Capabilities, Cursor, Edge, Event, Modifiers, MouseButton, PopupSpec, RectD, WindowId, WindowSpec};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        WM_CHANGE_STATE,
        UTF8_STRING,
        _NET_WM_NAME,
        _NET_WM_PING,
        _NET_WM_STATE,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_MODAL,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_WINDOW_TYPE_POPUP_MENU,
        _NET_WM_MOVERESIZE,
        _NET_WORKAREA,
        _MOTIF_WM_HINTS,
        _GTK_SHOW_WINDOW_MENU,
        _XKB_RULES_NAMES,
    }
}

type Xim = X11rbClient<Rc<RustConnection>>;

/// The core keyboard mapping: `per` keysyms for each keycode from `min`.
#[derive(Default)]
struct CoreKeymap {
    min: u8,
    per: u8,
    syms: Vec<u32>,
}

/// A shared-memory segment the server reads frames from.
struct Shm {
    seg: u32,
    ptr: *mut u8,
    len: usize,
    width: u32,
    height: u32,
}

impl Drop for Shm {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr as *mut _, self.len);
        }
    }
}

struct XWin {
    xid: u32,
    gc: u32,
    _popup: bool,
    size: Cell<(u32, u32)>,
    maximized: Cell<bool>,
    shm: RefCell<Option<Shm>>,
    /// The last frame for the fallback path (and exposes without SHM), BGRX.
    frame: RefCell<(u32, u32, Vec<u8>)>,
    cursor: Cell<Cursor>,
    ime_area: Cell<Option<RectD>>,
    /// The XIM input context of this window, once created.
    ic: Cell<Option<u16>>,
    preedit: RefCell<Vec<char>>,
}

#[derive(Default)]
struct XimState {
    im: Option<u16>,
    ready: bool,
    /// Windows waiting for an input context, in request order (replies come in order).
    pending_ic: VecDeque<WindowId>,
    wanted: Vec<WindowId>,
}

pub struct X11Backend {
    conn: Rc<RustConnection>,
    screen: usize,
    root: u32,
    root_depth: u8,
    root_visual: u32,
    atoms: Atoms,
    scale: f32,
    has_shm: bool,
    windows: RefCell<HashMap<WindowId, Rc<XWin>>>,
    by_xid: RefCell<HashMap<u32, WindowId>>,
    queue: RefCell<VecDeque<Event>>,
    wake_read: OwnedFd,
    wake_write: Arc<OwnedFd>,
    cursors: RefCell<HashMap<&'static str, u32>>,
    cursor_handle: Option<x11rb::cursor::Handle>,
    keymap: RefCell<CoreKeymap>,
    compose: RefCell<Option<xkb::compose::State>>,
    mods: Cell<Modifiers>,
    /// Root coordinates of the last button press (move/resize/window menu start there).
    last_press_root: Cell<(i16, i16)>,
    xim: RefCell<Option<Xim>>,
    xim_state: RefCell<XimState>,
    xim_lost: Cell<u32>,
}

fn xkb_names(conn: &RustConnection, root: u32, atom: u32) -> Vec<String> {
    let value = conn
        .get_property(false, root, atom, AtomEnum::STRING, 0, 1024)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.value)
        .unwrap_or_default();
    value.split(|b| *b == 0).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
}

impl X11Backend {
    pub fn new() -> Result<Self, String> {
        let (conn, screen) = RustConnection::connect(None).map_err(|e| e.to_string())?;
        let conn = Rc::new(conn);
        let (root, root_depth, root_visual) = {
            let s = &conn.setup().roots[screen];
            (s.root, s.root_depth, s.root_visual)
        };
        let atoms = Atoms::new(&*conn).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        let db = x11rb::resource_manager::new_from_default(&*conn).map_err(|e| e.to_string())?;
        let dpi: f32 = db.get_value::<u32>("Xft.dpi", "").ok().flatten().map(|d| d as f32).unwrap_or(96.0);
        let scale = (dpi / 96.0).max(1.0);
        let cursor_handle = x11rb::cursor::Handle::new(&*conn, screen, &db).ok().and_then(|c| c.reply().ok());
        let has_shm = conn.shm_query_version().ok().and_then(|c| c.reply().ok()).is_some_and(|v| v.major_version > 1 || v.minor_version >= 2);

        // Keysyms come from the server's live core mapping (see `load_keymap`); xkbcommon only
        // provides the compose table of the locale (dead keys, Multi_key sequences).
        let names = xkb_names(&conn, root, atoms._XKB_RULES_NAMES);
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let locale = std::env::var("LC_ALL").or_else(|_| std::env::var("LC_CTYPE")).or_else(|_| std::env::var("LANG")).unwrap_or_else(|_| "C".into());
        let compose = xkb::compose::Table::new_from_locale(&ctx, std::ffi::OsStr::new(&locale), xkb::compose::COMPILE_NO_FLAGS)
            .ok()
            .map(|t| xkb::compose::State::new(&t, xkb::compose::STATE_NO_FLAGS));

        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err("pipe2 failed".into());
        }
        let (wake_read, wake_write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };

        let this = Self {
            conn: conn.clone(),
            screen,
            root,
            root_depth,
            root_visual,
            atoms,
            scale,
            has_shm,
            windows: RefCell::new(HashMap::new()),
            by_xid: RefCell::new(HashMap::new()),
            queue: RefCell::new(VecDeque::new()),
            wake_read,
            wake_write: Arc::new(wake_write),
            cursors: RefCell::new(HashMap::new()),
            cursor_handle,
            keymap: RefCell::new(CoreKeymap::default()),
            compose: RefCell::new(compose),
            mods: Cell::new(Modifiers::default()),
            last_press_root: Cell::new((0, 0)),
            xim: RefCell::new(None),
            xim_state: RefCell::new(XimState::default()),
            xim_lost: Cell::new(0),
        };
        this.load_keymap();
        // XIM: only when XMODIFIERS names a server that is running.
        if std::env::var_os("XMODIFIERS").is_some() {
            match X11rbClient::init(conn, screen, None) {
                Ok(c) => *this.xim.borrow_mut() = Some(c),
                Err(e) => tracing::warn!("x11: no XIM server: {e}"),
            }
        }
        tracing::info!("x11: scale {scale} (Xft.dpi {dpi}), MIT-SHM {has_shm}, keymap {names:?}, compose {}", this.compose.borrow().is_some());
        Ok(this)
    }

    fn win(&self, id: WindowId) -> Option<Rc<XWin>> {
        self.windows.borrow().get(&id).cloned()
    }

    fn push(&self, e: Event) {
        self.queue.borrow_mut().push_back(e);
    }

    fn new_window(&self, x: i16, y: i16, w: u16, h: u16, override_redirect: bool) -> Result<(u32, u32), String> {
        let c = &*self.conn;
        let xid = c.generate_id().map_err(|e| e.to_string())?;
        let mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::POINTER_MOTION
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE
            | EventMask::PROPERTY_CHANGE;
        let aux = CreateWindowAux::new().event_mask(mask).background_pixel(0xfafafa).override_redirect(u32::from(override_redirect)).bit_gravity(x11rb::protocol::xproto::Gravity::NORTH_WEST);
        c.create_window(self.root_depth, xid, self.root, x, y, w.max(1), h.max(1), 0, WindowClass::INPUT_OUTPUT, self.root_visual, &aux).map_err(|e| e.to_string())?;
        let gc = c.generate_id().map_err(|e| e.to_string())?;
        c.create_gc(gc, xid, &CreateGCAux::new().graphics_exposures(0)).map_err(|e| e.to_string())?;
        Ok((xid, gc))
    }

    fn register(&self, id: WindowId, xid: u32, gc: u32, popup: bool, size: (u32, u32)) -> Rc<XWin> {
        let w = Rc::new(XWin {
            xid,
            gc,
            _popup: popup,
            size: Cell::new(size),
            maximized: Cell::new(false),
            shm: RefCell::new(None),
            frame: RefCell::new((0, 0, Vec::new())),
            cursor: Cell::new(Cursor::Arrow),
            ime_area: Cell::new(None),
            ic: Cell::new(None),
            preedit: RefCell::new(Vec::new()),
        });
        self.windows.borrow_mut().insert(id, w.clone());
        self.by_xid.borrow_mut().insert(xid, id);
        w
    }

    /// Root coordinates of a window's client origin.
    fn origin(&self, xid: u32) -> (i16, i16) {
        self.conn.translate_coordinates(xid, self.root, 0, 0).ok().and_then(|c| c.reply().ok()).map(|r| (r.dst_x, r.dst_y)).unwrap_or((0, 0))
    }

    /// The work area (EWMH) in root pixels, else the root size.
    fn work_area(&self) -> (i32, i32, i32, i32) {
        let r = self.conn.get_property(false, self.root, self.atoms._NET_WORKAREA, AtomEnum::CARDINAL, 0, 4).ok().and_then(|c| c.reply().ok());
        if let Some(v) = r.and_then(|r| r.value32().map(|v| v.collect::<Vec<u32>>())) {
            if v.len() >= 4 {
                return (v[0] as i32, v[1] as i32, v[2] as i32, v[3] as i32);
            }
        }
        let s = &self.conn.setup().roots[self.screen];
        (0, 0, s.width_in_pixels as i32, s.height_in_pixels as i32)
    }

    fn client_message(&self, window: u32, type_: u32, data: [u32; 5]) {
        let ev = ClientMessageEvent::new(32, window, type_, data);
        let _ = self.conn.send_event(false, self.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ev);
        let _ = self.conn.flush();
    }

    fn net_wm_state(&self, xid: u32) -> Vec<u32> {
        self.conn
            .get_property(false, xid, self.atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 64)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    fn cursor_id(&self, cursor: Cursor) -> u32 {
        let name = match cursor {
            Cursor::Arrow => "left_ptr",
            Cursor::IBeam => "xterm",
            Cursor::Hand => "hand2",
            Cursor::SizeNS => "sb_v_double_arrow",
            Cursor::SizeWE => "sb_h_double_arrow",
            Cursor::SizeNWSE => "bottom_right_corner",
            Cursor::SizeNESW => "bottom_left_corner",
            Cursor::Move => "fleur",
            Cursor::Wait => "watch",
            Cursor::NotAllowed => "crossed_circle",
            Cursor::Crosshair => "crosshair",
        };
        if let Some(c) = self.cursors.borrow().get(name) {
            return *c;
        }
        let id = self.cursor_handle.as_ref().and_then(|h| h.load_cursor(&*self.conn, name).ok()).unwrap_or(0);
        self.cursors.borrow_mut().insert(name, id);
        id
    }

    fn put_frame(&self, win: &XWin) {
        let c = &*self.conn;
        if let Some(shm) = win.shm.borrow().as_ref() {
            let _ = c.shm_put_image(
                win.xid,
                win.gc,
                shm.width as u16,
                shm.height as u16,
                0,
                0,
                shm.width as u16,
                shm.height as u16,
                0,
                0,
                self.root_depth,
                ImageFormat::Z_PIXMAP.into(),
                false,
                shm.seg,
                0,
            );
            // The segment is rewritten by the next frame: wait for the server to have read it.
            let _ = c.get_input_focus().map(|c| c.reply());
            return;
        }
        let frame = win.frame.borrow();
        let (w, h, ref data) = *frame;
        if w == 0 || h == 0 {
            return;
        }
        // PutImage in strips under the maximum request length.
        let max = (c.maximum_request_bytes().saturating_sub(64)).max(4096);
        let rows = (max / (w as usize * 4)).max(1) as u32;
        let mut y = 0;
        while y < h {
            let n = rows.min(h - y);
            let start = (y * w * 4) as usize;
            let end = ((y + n) * w * 4) as usize;
            let _ = c.put_image(ImageFormat::Z_PIXMAP, win.xid, win.gc, w as u16, n as u16, 0, y as i16, 0, self.root_depth, &data[start..end]);
            y += n;
        }
    }

    fn ensure_shm(&self, win: &XWin, width: u32, height: u32) -> bool {
        if !self.has_shm {
            return false;
        }
        if win.shm.borrow().as_ref().is_some_and(|s| s.width == width && s.height == height) {
            return true;
        }
        if let Some(old) = win.shm.borrow_mut().take() {
            let _ = self.conn.shm_detach(old.seg);
        }
        let len = (width * height * 4) as usize;
        unsafe {
            let fd = libc::memfd_create(c"kubuno-frame".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return false;
            }
            if libc::ftruncate(fd, len as i64) != 0 {
                libc::close(fd);
                return false;
            }
            let ptr = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
            if ptr == libc::MAP_FAILED {
                libc::close(fd);
                return false;
            }
            let Ok(seg) = self.conn.generate_id() else {
                libc::munmap(ptr, len);
                libc::close(fd);
                return false;
            };
            let owned = OwnedFd::from_raw_fd(fd);
            if self.conn.shm_attach_fd(seg, owned, false).is_err() {
                libc::munmap(ptr, len);
                return false;
            }
            *win.shm.borrow_mut() = Some(Shm { seg, ptr: ptr as *mut u8, len, width, height });
        }
        true
    }

    // -----------------------------------------------------------------------------------------
    // Keyboard
    // -----------------------------------------------------------------------------------------

    /// Reads the server's live keyboard mapping (it changes at runtime: layout switches by the
    /// desktop or IBus, `setxkbmap`, xdotool's temporary remaps), refreshed on `MappingNotify`.
    fn load_keymap(&self) {
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        if let Some(r) = self.conn.get_keyboard_mapping(min, max - min + 1).ok().and_then(|c| c.reply().ok()) {
            *self.keymap.borrow_mut() = CoreKeymap { min, per: r.keysyms_per_keycode, syms: r.keysyms };
        }
    }

    /// The keysym of `keycode` for the modifier `state` of the event: group from the XKB group
    /// bits, level from Shift/Lock and Mod5 (AltGr) - what `XLookupKeysym` does.
    fn keysym(&self, keycode: u8, state: u16) -> u32 {
        let map = self.keymap.borrow();
        if map.per == 0 || keycode < map.min {
            return 0;
        }
        let row = &map.syms[(keycode - map.min) as usize * map.per as usize..][..map.per as usize];
        let group = ((state >> 13) & 3) as usize;
        let shift = state & 1 != 0;
        let lock = state & 2 != 0;
        let level3 = state & 0x80 != 0;
        // Core layout of an XKB keymap: [G1L1 G1L2 G2L1 G2L2 G1L3 G1L4 ...].
        let base = if level3 { 4 } else { group.min(1) * 2 };
        let pick = |i: usize| row.get(i).copied().unwrap_or(0);
        let lower = pick(base);
        let upper = match pick(base + 1) {
            0 => lower,
            s => s,
        };
        let sym = if shift { upper } else { lower };
        // Caps Lock: upper case for letters only.
        if lock && !shift && (0x61..=0x7a).contains(&lower) {
            return lower - 0x20;
        }
        if sym == 0 {
            pick(0)
        } else {
            sym
        }
    }

    /// A key event after the IME (or directly): keysym, compose, key + text events.
    fn process_key(&self, id: WindowId, ev: &KeyPressEvent, pressed: bool) {
        let sym = xkb::Keysym::new(self.keysym(ev.detail, u16::from(ev.state)));
        let utf8 = if pressed { xkb::keysym_to_utf8(sym).trim_end_matches('\0').to_string() } else { String::new() };
        let st = u16::from(ev.state);
        let mods = Modifiers { shift: st & 1 != 0, ctrl: st & 4 != 0, alt: st & 8 != 0, meta: st & 0x40 != 0 };
        self.mods.set(mods);
        if std::env::var_os("KUBUNO_X11_DEBUG_KEYS").is_some() {
            eprintln!("x11 key {} pressed={pressed} sym=0x{:x} utf8={utf8:?} compose={}", ev.detail, sym.raw(), self.compose.borrow().is_some());
        }
        let vk = vk_from_keysym(sym.raw());
        if vk != 0 {
            self.push(Event::Key { window: id, vk, pressed, repeat: false, mods });
        }
        if !pressed {
            return;
        }
        // Dead keys and compose sequences.
        let mut text = Some(utf8);
        if let Some(compose) = self.compose.borrow_mut().as_mut() {
            if compose.feed(sym) == xkb::compose::FeedResult::Accepted {
                match compose.status() {
                    xkb::compose::Status::Composing => text = None,
                    xkb::compose::Status::Composed => {
                        text = compose.utf8();
                        compose.reset();
                    }
                    xkb::compose::Status::Cancelled => {
                        text = None;
                        compose.reset();
                    }
                    xkb::compose::Status::Nothing => {}
                }
            }
        }
        if let Some(t) = text.filter(|t| !t.is_empty() && !t.chars().all(char::is_control)) {
            if !mods.ctrl || mods.alt {
                self.push(Event::Text { window: id, text: t });
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // XIM
    // -----------------------------------------------------------------------------------------

    fn create_ic(&self, client: &mut Xim, im: u16, id: WindowId) {
        let Some(win) = self.win(id) else { return };
        if win.ic.get().is_some() {
            return;
        }
        let spot = win.ime_area.get().map(|a| Point { x: (a.x * self.scale) as i16, y: ((a.y + a.h) * self.scale) as i16 }).unwrap_or(Point { x: 0, y: 0 });
        let attrs = client
            .build_ic_attributes()
            .push(AttributeName::InputStyle, InputStyle::PREEDIT_CALLBACKS | InputStyle::STATUS_NOTHING)
            .push(AttributeName::ClientWindow, win.xid)
            .push(AttributeName::FocusWindow, win.xid)
            .nested_list(AttributeName::PreeditAttributes, |b| {
                b.push(AttributeName::SpotLocation, spot);
            })
            .build();
        if client.create_ic(im, attrs).is_ok() {
            self.xim_state.borrow_mut().pending_ic.push_back(id);
        }
    }

    fn ic_window(&self, ic: u16) -> Option<WindowId> {
        self.windows.borrow().iter().find(|(_, w)| w.ic.get() == Some(ic)).map(|(k, _)| *k)
    }

    fn handle(&self, ev: XEvent) {
        // The IME sees its protocol messages first.
        {
            let mut xim = self.xim.borrow_mut();
            if let Some(client) = xim.as_mut() {
                let mut h = XimHandler { b: self };
                // xim 0.4 panics on compound text it cannot decode (xim-ctext 0.3 reads unescaped
                // Latin-1, the compound-text default for accented letters, as UTF-8): the event
                // is lost, the application survives.
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| client.filter_event(&ev, &mut h)));
                match r {
                    Ok(Ok(true)) => return,
                    Ok(Ok(false)) => {}
                    Ok(Err(e)) => tracing::warn!("x11: XIM: {e}"),
                    Err(_) => {
                        self.xim_lost.set(self.xim_lost.get() + 1);
                        eprintln!("x11: XIM message lost (undecodable compound text), {} so far", self.xim_lost.get());
                        return;
                    }
                }
            }
        }
        let id_of = |xid: u32| self.by_xid.borrow().get(&xid).copied();
        match ev {
            XEvent::Expose(e) if e.count == 0 => {
                if let Some(id) = id_of(e.window) {
                    if let Some(win) = self.win(id) {
                        if win.shm.borrow().is_some() || win.frame.borrow().0 > 0 {
                            self.put_frame(&win);
                        } else {
                            self.push(Event::Redraw { window: id });
                        }
                    }
                }
            }
            XEvent::ConfigureNotify(e) => {
                if let Some(id) = id_of(e.window) {
                    if let Some(win) = self.win(id) {
                        let size = (e.width as u32, e.height as u32);
                        if size != win.size.get() {
                            win.size.set(size);
                            self.push(Event::Configured { window: id, width: size.0, height: size.1, scale: self.scale });
                        }
                    }
                }
            }
            XEvent::PropertyNotify(e) if e.atom == self.atoms._NET_WM_STATE => {
                if let Some(id) = id_of(e.window) {
                    if let Some(win) = self.win(id) {
                        let st = self.net_wm_state(e.window);
                        let m = st.contains(&self.atoms._NET_WM_STATE_MAXIMIZED_VERT) && st.contains(&self.atoms._NET_WM_STATE_MAXIMIZED_HORZ);
                        if m != win.maximized.get() {
                            win.maximized.set(m);
                            self.push(Event::Maximized { window: id, maximized: m });
                        }
                    }
                }
            }
            XEvent::MappingNotify(e) if e.request == x11rb::protocol::xproto::Mapping::KEYBOARD => self.load_keymap(),
            XEvent::MotionNotify(e) => {
                if let Some(id) = id_of(e.event) {
                    self.push(Event::PointerMove { window: id, x: e.event_x as f32 / self.scale, y: e.event_y as f32 / self.scale });
                }
            }
            XEvent::LeaveNotify(e) if e.mode == NotifyMode::NORMAL => {
                if let Some(id) = id_of(e.event) {
                    self.push(Event::PointerLeave { window: id });
                }
            }
            XEvent::ButtonPress(e) | XEvent::ButtonRelease(e) => {
                let pressed = e.response_type & 0x7f == x11rb::protocol::xproto::BUTTON_PRESS_EVENT;
                self.button(e, pressed);
            }
            XEvent::KeyPress(e) | XEvent::KeyRelease(e) => {
                let pressed = e.response_type & 0x7f == x11rb::protocol::xproto::KEY_PRESS_EVENT;
                let Some(id) = id_of(e.event) else { return };
                let ic = self.win(id).and_then(|w| w.ime_area.get().and(w.ic.get()));
                let im = self.xim_state.borrow().im;
                if let (Some(ic), Some(im)) = (ic, im) {
                    let mut xim = self.xim.borrow_mut();
                    if let Some(client) = xim.as_mut() {
                        if client.forward_event(im, ic, xim::ForwardEventFlag::empty(), &e).is_ok() {
                            let _ = self.conn.flush();
                            return;
                        }
                    }
                }
                self.process_key(id, &e, pressed);
            }
            XEvent::FocusIn(e) if e.mode == NotifyMode::NORMAL || e.mode == NotifyMode::WHILE_GRABBED => {
                if let Some(id) = id_of(e.event) {
                    self.push(Event::Focus { window: id, focused: true });
                    self.ime_focus(id, true);
                }
            }
            XEvent::FocusOut(e) if e.mode == NotifyMode::NORMAL || e.mode == NotifyMode::WHILE_GRABBED => {
                if let Some(id) = id_of(e.event) {
                    self.push(Event::Focus { window: id, focused: false });
                    self.ime_focus(id, false);
                }
            }
            XEvent::ClientMessage(e) if e.type_ == self.atoms.WM_PROTOCOLS => {
                let data = e.data.as_data32();
                if data[0] == self.atoms.WM_DELETE_WINDOW {
                    if let Some(id) = id_of(e.window) {
                        self.push(Event::CloseRequested { window: id });
                    }
                } else if data[0] == self.atoms._NET_WM_PING {
                    let mut reply = e;
                    reply.window = self.root;
                    let _ = self.conn.send_event(false, self.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, reply);
                }
            }
            _ => {}
        }
    }

    fn button(&self, e: ButtonPressEvent, pressed: bool) {
        let Some(id) = self.by_xid.borrow().get(&e.event).copied() else { return };
        let (x, y) = (e.event_x as f32 / self.scale, e.event_y as f32 / self.scale);
        if pressed {
            self.last_press_root.set((e.root_x, e.root_y));
        }
        let button = match e.detail {
            1 => MouseButton::Left,
            2 => MouseButton::Middle,
            3 => MouseButton::Right,
            4..=7 if pressed => {
                let (dx, dy) = match e.detail {
                    4 => (0.0, 100.0),
                    5 => (0.0, -100.0),
                    6 => (100.0, 0.0),
                    _ => (-100.0, 0.0),
                };
                self.push(Event::Wheel { window: id, dx, dy });
                return;
            }
            _ => return,
        };
        self.push(Event::PointerButton { window: id, x, y, button, pressed, clicks: 1 });
    }

    fn ime_focus(&self, id: WindowId, focused: bool) {
        let (Some(ic), Some(im)) = (self.win(id).and_then(|w| w.ic.get()), self.xim_state.borrow().im) else { return };
        if let Ok(mut xim) = self.xim.try_borrow_mut() {
            if let Some(client) = xim.as_mut() {
                let _ = if focused { client.set_focus(im, ic) } else { client.unset_focus(im, ic) };
            }
        }
    }

    fn drain(&self, out: &mut VecDeque<Event>) {
        out.extend(self.queue.borrow_mut().drain(..));
    }
}

struct XimHandler<'a> {
    b: &'a X11Backend,
}

impl ClientHandler<Xim> for XimHandler<'_> {
    fn handle_connect(&mut self, client: &mut Xim) -> Result<(), ClientError> {
        client.open("en_US")
    }

    fn handle_open(&mut self, client: &mut Xim, input_method_id: u16) -> Result<(), ClientError> {
        self.b.xim_state.borrow_mut().im = Some(input_method_id);
        client.get_im_values(input_method_id, &[AttributeName::QueryInputStyle])
    }

    fn handle_get_im_values(&mut self, client: &mut Xim, input_method_id: u16, _attributes: xim::AHashMap<AttributeName, Vec<u8>>) -> Result<(), ClientError> {
        let wanted: Vec<WindowId> = {
            let mut st = self.b.xim_state.borrow_mut();
            st.ready = true;
            std::mem::take(&mut st.wanted)
        };
        tracing::info!("x11: XIM ready (im {input_method_id}), {} window(s) waiting", wanted.len());
        for id in wanted {
            self.b.create_ic(client, input_method_id, id);
        }
        Ok(())
    }

    fn handle_create_ic(&mut self, client: &mut Xim, input_method_id: u16, input_context_id: u16) -> Result<(), ClientError> {
        let id = self.b.xim_state.borrow_mut().pending_ic.pop_front();
        if let Some(win) = id.and_then(|id| self.b.win(id)) {
            win.ic.set(Some(input_context_id));
            tracing::info!("x11: XIM input context {input_context_id} for window {:?}", id);
            client.set_focus(input_method_id, input_context_id)?;
        }
        Ok(())
    }

    fn handle_commit(&mut self, _client: &mut Xim, _im: u16, ic: u16, text: &str) -> Result<(), ClientError> {
        if let Some(id) = self.b.ic_window(ic) {
            self.b.push(Event::Text { window: id, text: text.to_string() });
        }
        Ok(())
    }

    fn handle_forward_event(&mut self, _client: &mut Xim, _im: u16, ic: u16, _flag: xim::ForwardEventFlag, xev: KeyPressEvent) -> Result<(), ClientError> {
        // A key the IME did not consume: handled as if it came from the server.
        if let Some(id) = self.b.ic_window(ic) {
            let pressed = xev.response_type & 0x7f == x11rb::protocol::xproto::KEY_PRESS_EVENT;
            self.b.process_key(id, &xev, pressed);
        }
        Ok(())
    }

    fn handle_preedit_draw(
        &mut self,
        _client: &mut Xim,
        _im: u16,
        ic: u16,
        caret: i32,
        chg_first: i32,
        chg_len: i32,
        _status: xim::PreeditDrawStatus,
        preedit_string: &str,
        _feedbacks: Vec<xim::Feedback>,
    ) -> Result<(), ClientError> {
        let Some(id) = self.b.ic_window(ic) else { return Ok(()) };
        let Some(win) = self.b.win(id) else { return Ok(()) };
        if std::env::var_os("KUBUNO_X11_DEBUG_KEYS").is_some() {
            eprintln!("xim draw caret={caret} first={chg_first} len={chg_len} status={_status:?} text={preedit_string:?} old={:?}", win.preedit.borrow().iter().collect::<String>());
        }
        let text: String = {
            let mut p = win.preedit.borrow_mut();
            let first = (chg_first.max(0) as usize).min(p.len());
            let end = (first + chg_len.max(0) as usize).min(p.len());
            p.splice(first..end, preedit_string.chars());
            p.iter().collect()
        };
        let cursor = text.char_indices().nth(caret.max(0) as usize).map(|(i, _)| i).unwrap_or(text.len());
        self.b.push(Event::Preedit { window: id, text, cursor: Some(cursor) });
        Ok(())
    }

    fn handle_preedit_done(&mut self, _client: &mut Xim, _im: u16, ic: u16) -> Result<(), ClientError> {
        if let Some(id) = self.b.ic_window(ic) {
            if let Some(win) = self.b.win(id) {
                win.preedit.borrow_mut().clear();
            }
            self.b.push(Event::Preedit { window: id, text: String::new(), cursor: None });
        }
        Ok(())
    }
}

impl Backend for X11Backend {
    fn name(&self) -> &'static str {
        "x11"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { native_hit_test: false, native_popup_grab: false, popup_positioning: true, owned_windows: true, os_modal: false }
    }

    fn create_window(&self, id: WindowId, spec: &WindowSpec) -> Result<(), String> {
        let s = self.scale;
        let (w, h) = ((spec.width * s).round() as u32, (spec.height * s).round() as u32);
        let owner = spec.owner.and_then(|o| self.win(o));
        // Centre on the owner, else on the work area.
        let (x, y) = match &owner {
            Some(o) => {
                let (ox, oy) = self.origin(o.xid);
                let (ow, oh) = o.size.get();
                (ox as i32 + (ow as i32 - w as i32) / 2, oy as i32 + (oh as i32 - h as i32) / 2)
            }
            None => {
                let (wx, wy, ww, wh) = self.work_area();
                (wx + (ww - w as i32) / 2, wy + (wh - h as i32) / 2)
            }
        };
        let (xid, gc) = self.new_window(x as i16, y as i16, w as u16, h as u16, false)?;
        let c = &*self.conn;
        let a = &self.atoms;
        let err = |e: x11rb::errors::ConnectionError| e.to_string();
        c.change_property8(PropMode::REPLACE, xid, AtomEnum::WM_NAME, AtomEnum::STRING, spec.title.as_bytes()).map_err(err)?;
        c.change_property8(PropMode::REPLACE, xid, a._NET_WM_NAME, a.UTF8_STRING, spec.title.as_bytes()).map_err(err)?;
        c.change_property8(PropMode::REPLACE, xid, AtomEnum::WM_CLASS, AtomEnum::STRING, b"s2-demo\0Kubuno\0").map_err(err)?;
        c.change_property32(PropMode::REPLACE, xid, a.WM_PROTOCOLS, AtomEnum::ATOM, &[a.WM_DELETE_WINDOW, a._NET_WM_PING]).map_err(err)?;
        // No WM decorations: the page draws its own title bar.
        c.change_property32(PropMode::REPLACE, xid, a._MOTIF_WM_HINTS, a._MOTIF_WM_HINTS, &[2, 0, 0, 0, 0]).map_err(err)?;
        let kind = if owner.is_some() { a._NET_WM_WINDOW_TYPE_DIALOG } else { a._NET_WM_WINDOW_TYPE_NORMAL };
        c.change_property32(PropMode::REPLACE, xid, a._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, &[kind]).map_err(err)?;
        if let Some(o) = &owner {
            c.change_property32(PropMode::REPLACE, xid, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[o.xid]).map_err(err)?;
            if spec.modal {
                c.change_property32(PropMode::REPLACE, xid, a._NET_WM_STATE, AtomEnum::ATOM, &[a._NET_WM_STATE_MODAL]).map_err(err)?;
            }
        }
        let mut hints = WmSizeHints::new();
        hints.position = Some((WmSizeHintsSpecification::ProgramSpecified, x, y));
        hints.size = Some((WmSizeHintsSpecification::ProgramSpecified, w as i32, h as i32));
        let min = ((spec.min_width * s) as i32, (spec.min_height * s) as i32);
        hints.min_size = Some(if spec.resizable { min } else { (w as i32, h as i32) });
        if !spec.resizable {
            hints.max_size = Some((w as i32, h as i32));
        }
        hints.set_normal_hints(c, xid).map_err(err)?;
        let win = self.register(id, xid, gc, false, (w, h));
        let _ = c.change_window_attributes(xid, &ChangeWindowAttributesAux::new().cursor(self.cursor_id(Cursor::Arrow)));
        c.map_window(xid).map_err(err)?;
        c.flush().map_err(err)?;
        let _ = win;
        self.push(Event::Configured { window: id, width: w, height: h, scale: s });
        Ok(())
    }

    fn create_popup(&self, id: WindowId, spec: &PopupSpec) -> Result<(), String> {
        let parent = self.win(spec.parent).ok_or("no parent window")?;
        let s = self.scale;
        let (ox, oy) = self.origin(parent.xid);
        let (wx, wy, ww, wh) = self.work_area();
        let work = RectD::new(wx as f32 / s, wy as f32 / s, ww as f32 / s, wh as f32 / s);
        let (odx, ody) = (ox as f32 / s, oy as f32 / s);
        let (x, y) = place_popup(spec.anchor.offset(odx, ody), spec.width, spec.height, spec.placement, work);
        let (w, h) = ((spec.width * s).round() as u32, (spec.height * s).round() as u32);
        let (xid, gc) = self.new_window((x * s).round() as i16, (y * s).round() as i16, w as u16, h as u16, true)?;
        let c = &*self.conn;
        let a = &self.atoms;
        let _ = c.change_property32(PropMode::REPLACE, xid, a._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, &[a._NET_WM_WINDOW_TYPE_POPUP_MENU]);
        let _ = c.change_property32(PropMode::REPLACE, xid, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[parent.xid]);
        self.register(id, xid, gc, true, (w, h));
        let _ = c.change_window_attributes(xid, &ChangeWindowAttributesAux::new().cursor(self.cursor_id(Cursor::Arrow)));
        c.map_window(xid).map_err(|e| e.to_string())?;
        let _ = c.configure_window(xid, &ConfigureWindowAux::new().stack_mode(x11rb::protocol::xproto::StackMode::ABOVE));
        c.flush().map_err(|e| e.to_string())?;
        self.push(Event::PopupPlaced { window: id, x: x - odx, y: y - ody });
        self.push(Event::Configured { window: id, width: w, height: h, scale: s });
        Ok(())
    }

    fn destroy(&self, id: WindowId) {
        let win = self.windows.borrow_mut().remove(&id);
        if let Some(win) = win {
            self.by_xid.borrow_mut().remove(&win.xid);
            if let (Some(ic), Some(im)) = (win.ic.get(), self.xim_state.borrow().im) {
                if let Ok(mut xim) = self.xim.try_borrow_mut() {
                    if let Some(client) = xim.as_mut() {
                        let _ = client.destroy_ic(im, ic);
                    }
                }
            }
            if let Some(shm) = win.shm.borrow_mut().take() {
                let _ = self.conn.shm_detach(shm.seg);
            }
            let _ = self.conn.free_gc(win.gc);
            let _ = self.conn.destroy_window(win.xid);
            let _ = self.conn.flush();
        }
    }

    fn present(&self, id: WindowId, width: u32, height: u32, rgba: &[u8]) {
        let Some(win) = self.win(id) else { return };
        let n = (width * height) as usize;
        if rgba.len() < n * 4 {
            return;
        }
        if self.ensure_shm(&win, width, height) {
            if let Some(shm) = win.shm.borrow().as_ref() {
                let dst = unsafe { std::slice::from_raw_parts_mut(shm.ptr, shm.len) };
                for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(rgba.as_chunks::<4>().0) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
        } else {
            let mut frame = win.frame.borrow_mut();
            frame.0 = width;
            frame.1 = height;
            frame.2.resize(n * 4, 0);
            for (d, s) in frame.2.as_chunks_mut::<4>().0.iter_mut().zip(rgba.as_chunks::<4>().0) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            }
        }
        self.put_frame(&win);
        let _ = self.conn.flush();
    }

    fn set_title(&self, id: WindowId, title: &str) {
        if let Some(win) = self.win(id) {
            let _ = self.conn.change_property8(PropMode::REPLACE, win.xid, self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING, title.as_bytes());
            let _ = self.conn.flush();
        }
    }

    fn begin_move(&self, id: WindowId) {
        self.move_resize(id, 8);
    }

    fn begin_resize(&self, id: WindowId, edge: Edge) {
        let dir = match edge {
            Edge::TopLeft => 0,
            Edge::Top => 1,
            Edge::TopRight => 2,
            Edge::Right => 3,
            Edge::BottomRight => 4,
            Edge::Bottom => 5,
            Edge::BottomLeft => 6,
            Edge::Left => 7,
        };
        self.move_resize(id, dir);
    }

    fn set_maximized(&self, id: WindowId, maximized: bool) {
        if let Some(win) = self.win(id) {
            let a = &self.atoms;
            self.client_message(win.xid, a._NET_WM_STATE, [u32::from(maximized), a._NET_WM_STATE_MAXIMIZED_VERT, a._NET_WM_STATE_MAXIMIZED_HORZ, 1, 0]);
        }
    }

    fn is_maximized(&self, id: WindowId) -> bool {
        self.win(id).is_some_and(|w| w.maximized.get())
    }

    fn minimize(&self, id: WindowId) {
        if let Some(win) = self.win(id) {
            // ICCCM IconicState.
            self.client_message(win.xid, self.atoms.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
        }
    }

    fn show_window_menu(&self, id: WindowId, _x: f32, _y: f32) {
        if let Some(win) = self.win(id) {
            let (rx, ry) = self.last_press_root.get();
            let _ = self.conn.ungrab_pointer(CURRENT_TIME);
            // Device 2 = the virtual core pointer.
            self.client_message(win.xid, self.atoms._GTK_SHOW_WINDOW_MENU, [2, rx as u32, ry as u32, 0, 0]);
        }
    }

    fn set_cursor(&self, id: WindowId, cursor: Cursor) {
        let Some(win) = self.win(id) else { return };
        if win.cursor.replace(cursor) == cursor {
            return;
        }
        let cid = self.cursor_id(cursor);
        let _ = self.conn.change_window_attributes(win.xid, &ChangeWindowAttributesAux::new().cursor(cid));
        let _ = self.conn.flush();
    }

    fn set_ime_area(&self, id: WindowId, area: Option<RectD>) {
        let Some(win) = self.win(id) else { return };
        let was = win.ime_area.replace(area);
        if area.is_none() || self.xim.borrow().is_none() {
            return;
        }
        let im = self.xim_state.borrow().im;
        let ready = self.xim_state.borrow().ready;
        match (win.ic.get(), im) {
            (None, Some(im)) if ready => {
                if !self.xim_state.borrow().pending_ic.contains(&id) {
                    let mut xim = self.xim.borrow_mut();
                    if let Some(client) = xim.as_mut() {
                        self.create_ic(client, im, id);
                    }
                }
            }
            (None, _) => {
                let mut st = self.xim_state.borrow_mut();
                if !st.wanted.contains(&id) {
                    st.wanted.push(id);
                }
            }
            (Some(ic), Some(im)) if was != area => {
                let a = area.unwrap_or_default();
                let spot = Point { x: (a.x * self.scale) as i16, y: ((a.y + a.h) * self.scale) as i16 };
                let mut xim = self.xim.borrow_mut();
                if let Some(client) = xim.as_mut() {
                    let attrs = client.build_ic_attributes().nested_list(AttributeName::PreeditAttributes, |b| {
                        b.push(AttributeName::SpotLocation, spot);
                    });
                    let _ = client.set_ic_values(im, ic, attrs.build());
                }
            }
            _ => {}
        }
        let _ = self.conn.flush();
    }

    fn wait(&self, deadline: Option<Instant>, out: &mut VecDeque<Event>) {
        loop {
            // Whatever the connection already buffered first: poll() would not see it.
            loop {
                match self.conn.poll_for_event() {
                    Ok(Some(ev)) => self.handle(ev),
                    Ok(None) => break,
                    Err(e) => {
                        tracing::error!("x11: connection lost: {e}");
                        for id in self.windows.borrow().keys() {
                            self.queue.borrow_mut().push_back(Event::CloseRequested { window: *id });
                        }
                        self.drain(out);
                        return;
                    }
                }
            }
            self.drain(out);
            if !out.is_empty() {
                return;
            }
            let _ = self.conn.flush();
            let timeout_ms = match deadline {
                Some(d) => {
                    let now = Instant::now();
                    if d <= now {
                        return;
                    }
                    (d - now).as_millis().min(i32::MAX as u128) as i32
                }
                None => -1,
            };
            let mut fds = [
                libc::pollfd { fd: self.conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: self.wake_read.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
            if r == 0 {
                return;
            }
            if fds[1].revents & libc::POLLIN != 0 {
                let mut buf = [0u8; 64];
                while unsafe { libc::read(self.wake_read.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len()) } > 0 {}
                // Events that arrived together are still handled on the next call.
                return;
            }
        }
    }

    fn wake_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        let fd = self.wake_write.clone();
        Arc::new(move || unsafe {
            libc::write(fd.as_raw_fd(), [1u8].as_ptr() as *const _, 1);
        })
    }

    fn double_click_time(&self) -> Duration {
        Duration::from_millis(400)
    }
}

impl X11Backend {
    /// `_NET_WM_MOVERESIZE` from the last press: the window manager takes the pointer from here.
    fn move_resize(&self, id: WindowId, direction: u32) {
        let Some(win) = self.win(id) else { return };
        let (rx, ry) = self.last_press_root.get();
        // The implicit grab of the button press must end before the WM can grab.
        let _ = self.conn.ungrab_pointer(CURRENT_TIME);
        self.client_message(win.xid, self.atoms._NET_WM_MOVERESIZE, [rx as u32, ry as u32, direction, 1, 1]);
    }
}
