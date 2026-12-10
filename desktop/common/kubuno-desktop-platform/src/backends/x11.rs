//! The X11 backend, on x11rb (pure Rust protocol, no Xlib).
//!
//! * Windows without WM decorations (`_MOTIF_WM_HINTS`); the page's title bar asks the window
//!   manager to move/resize through `_NET_WM_MOVERESIZE`, maximise and full screen through
//!   `_NET_WM_STATE`, activation through `_NET_ACTIVE_WINDOW`, and its window menu through
//!   `_GTK_SHOW_WINDOW_MENU` (mutter, KWin and xfwm4 implement it).
//! * Owned dialogs: `WM_TRANSIENT_FOR` + `_NET_WM_STATE_MODAL` + dialog window type.
//! * Popups: override-redirect windows placed in root coordinates (`place_popup` against the work
//!   area of the monitor the parent is on); no pointer grab - the platform dismisses menus on a
//!   press elsewhere in the app or when the app loses focus (a grab that goes wrong freezes the
//!   session). Tooltips (`grab: false`) select no input and have an empty input shape (SHAPE), so
//!   the pointer goes through them to the window underneath.
//! * **Visual**: a 32-bit ARGB visual with its own colormap when a compositing manager runs
//!   (`_NET_CM_S<screen>` has an owner): transparent pixels show what is behind (rounded corners,
//!   shadows). Without a compositor, the root visual (24-bit): the server ignores the alpha byte
//!   and a transparent pixel shows as its premultiplied colour, black for fully transparent - a
//!   page must then draw square, opaque windows (the framework's defined fallback).
//! * **Presenter: one frame buffer per window**. With MIT-SHM (1.2, `memfd`), the shared segment
//!   IS the frame buffer [`Backend::draw`] lends (BGRA bytes of a 32 bpp ZPixmap); the segment is
//!   recreated only when the size changes (then `fresh`). Each dirty rectangle is copied by
//!   `ShmPutImage`; the last one of a frame asks for a `ShmCompletion` event, and the next
//!   `draw` waits for it before letting the page write into the segment again (the server reads
//!   the segment asynchronously; a round trip is the fallback after 100 ms). Without MIT-SHM
//!   (remote displays) the frame is kept in process memory and sent with `PutImage` per dirty
//!   rectangle, in strips under the maximum request length. Exposures copy the kept frame without
//!   asking the page (the `WM_PAINT` of Win32); a window is mapped with its first frame.
//! * Keyboard: the server's live core mapping (`GetKeyboardMapping`, `MappingNotify`) for keysyms,
//!   virtual keys from `keys::vk_for_key`, the xkbcommon compose table of the locale for dead keys
//!   and compose sequences; autorepeat detected like Xlib (a release followed by a press of the
//!   same key at the same time).
//! * IME: an IBus input context over D-Bus ([`ibus`]; GNOME on Xorg, Fcitx 5's IBus frontend):
//!   keys go through `ProcessKeyEvent` while a window with an IME area has the focus, commits and
//!   pre-edit come back as signals. Without IBus (or `KUBUNO_IME=none`) keys are handled locally
//!   (xkbcommon compose). XIM is not used.
//! * Wheel: XInput 2.1 smooth scrolling (scroll valuators, fractional notches) where available,
//!   else the core buttons 4-7; 100 DIP per notch, `dy > 0` scrolls down (web convention).
//! * Scale and double-click time: XSETTINGS (`Xft/DPI`, `Net/DoubleClickTime`, followed live),
//!   else `Xft.dpi` from the resource database, else 96 DPI; `KUBUNO_SCALE` overrides.
//! * Wake: a pipe polled together with the X connection (and the IBus socket).
//!
//! `KUBUNO_PRESENT_STATS=1` prints present timings (put, completion latency, waits) at exit.

mod clipboard;
mod ibus;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::properties::{WmHints, WmHintsState, WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ButtonPressEvent, ChangeWindowAttributesAux, ClientMessageEvent, ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _,
    CreateGCAux, CreateWindowAux, EventMask, Gravity, ImageFormat, ImageOrder, KeyPressEvent, NotifyMode, PropMode, StackMode, UnmapNotifyEvent,
    VisualClass, WindowClass, UNMAP_NOTIFY_EVENT,
};
use x11rb::protocol::Event as XEvent;
use x11rb::reexports::x11rb_protocol::xauth::get_auth;
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::wrapper::ConnectionExt as _;
use x11rb::CURRENT_TIME;
use xkbcommon::xkb;

use crate::keys::vk_for_key;
use crate::{
    place_popup, Backend, Capabilities, Cursor, Edge, Event, FrameBuffer, Modifiers, MouseButton, PixelRect, PopupSpec, RectD, ScreenGeometry, WindowId,
    WindowSpec,
};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        WM_CHANGE_STATE,
        UTF8_STRING,
        _NET_WM_NAME,
        _NET_WM_PING,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_MODAL,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_WINDOW_TYPE_POPUP_MENU,
        _NET_WM_WINDOW_TYPE_TOOLTIP,
        _NET_WM_MOVERESIZE,
        _NET_WM_USER_TIME,
        _NET_ACTIVE_WINDOW,
        _NET_WORKAREA,
        _NET_CURRENT_DESKTOP,
        _MOTIF_WM_HINTS,
        _GTK_SHOW_WINDOW_MENU,
        _XSETTINGS_SETTINGS,
        CLIPBOARD,
        TARGETS,
        INCR,
        TIMESTAMP,
        MULTIPLE,
        _KUBUNO_CLIPBOARD,
    }
}

/// A log line that also goes to stderr under `KUBUNO_PLATFORM_DEBUG` (applications without a
/// tracing subscriber, test runs).
macro_rules! note {
    ($($t:tt)*) => {{
        let line = format!($($t)*);
        if std::env::var_os("KUBUNO_PLATFORM_DEBUG").is_some() {
            eprintln!("{line}");
        }
        tracing::info!("{line}");
    }};
}

/// One wheel notch in DIP (the host's `WHEEL_NOTCH_DIP`).
const NOTCH_DIP: f32 = 100.0;
/// How long `draw` waits for the server to finish reading the segment before a round trip.
const COMPLETION_TIMEOUT: Duration = Duration::from_millis(100);
/// The largest `PutImage` request the fallback presenter sends.
const PUT_STRIP_BYTES: usize = 256 * 1024;

/// The core keyboard mapping: `per` keysyms for each keycode from `min`.
#[derive(Default)]
struct CoreKeymap {
    min: u8,
    per: u8,
    syms: Vec<u32>,
}

/// The visual windows and popups are created with.
#[derive(Clone, Copy, Debug)]
struct Visual {
    id: u32,
    depth: u8,
    colormap: u32,
    /// Per-pixel alpha is honoured (32-bit visual under a compositing manager).
    argb: bool,
}

/// A shared-memory segment: the frame buffer of one window.
struct Shm {
    seg: u32,
    ptr: *mut u8,
    len: usize,
    width: u32,
    height: u32,
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: `ptr`/`len` come from the `mmap` in `create_shm`; the server keeps its own
        // mapping until the segment is detached.
        unsafe {
            libc::munmap(self.ptr as *mut _, self.len);
        }
    }
}

/// The frame buffer of a window.
enum Pixels {
    None,
    Shm(Shm),
    /// Kept in process memory (no MIT-SHM): sent with `PutImage`.
    Mem { width: u32, height: u32, data: Vec<u8> },
}

impl Pixels {
    fn size(&self) -> Option<(u32, u32)> {
        match self {
            Pixels::None => None,
            Pixels::Shm(s) => Some((s.width, s.height)),
            Pixels::Mem { width, height, .. } => Some((*width, *height)),
        }
    }

    fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        match self {
            Pixels::None => None,
            // SAFETY: the mapping is `len` bytes, alive as long as the segment, and the server is
            // done reading it (`wait_puts` ran before any write).
            Pixels::Shm(s) => Some(unsafe { std::slice::from_raw_parts_mut(s.ptr, s.len) }),
            Pixels::Mem { data, .. } => Some(data),
        }
    }
}

struct XWin {
    xid: u32,
    gc: u32,
    popup: bool,
    size: Cell<(u32, u32)>,
    maximized: Cell<bool>,
    fullscreen: Cell<bool>,
    modal: bool,
    /// The application wants the window shown; it is mapped with its first frame.
    want_visible: Cell<bool>,
    mapped: Cell<bool>,
    pixels: RefCell<Pixels>,
    /// `ShmPutImage` requests whose completion has not arrived: the segment is still being read.
    puts_pending: Cell<u32>,
    put_issued: Cell<Option<Instant>>,
    /// Minimum client size, and the fixed size of a window that is not resizable (DIP).
    min_dip: Cell<(f32, f32)>,
    fixed_dip: Cell<Option<(f32, f32)>>,
    cursor: Cell<Cursor>,
    ime_area: Cell<Option<RectD>>,
    /// Root coordinates of the client origin, while known (reset by a move).
    root_origin: Cell<Option<(i32, i32)>>,
    last_motion: Cell<Option<(f32, f32)>>,
}

/// A scroll valuator of an XInput 2 device.
struct ScrollAxis {
    number: u16,
    horizontal: bool,
    increment: f64,
    last: Option<f64>,
}

/// XInput 2.1 smooth scrolling.
struct Xi2 {
    /// Scroll valuators per source device.
    devices: RefCell<HashMap<u16, Vec<ScrollAxis>>>,
    /// The device of the last motion: its wheel presses are emulated from its valuators.
    last_source: Cell<u16>,
}

/// Present timings (`KUBUNO_PRESENT_STATS`).
#[derive(Default)]
struct Stats {
    frames: Cell<u64>,
    fresh: Cell<u64>,
    rects: Cell<u64>,
    pixels: Cell<u64>,
    paint_ns: Cell<u64>,
    put_ns: Cell<u64>,
    waits: Cell<u64>,
    wait_ns: Cell<u64>,
    wait_max_ns: Cell<u64>,
    sync_fallbacks: Cell<u64>,
    completions: Cell<u64>,
    completion_ns: Cell<u64>,
}

pub struct X11Backend {
    conn: RustConnection,
    screen: usize,
    root: u32,
    atoms: Atoms,
    visual: Visual,
    /// The frame's bytes are B, G, R, A (little-endian ZPixmap with the usual masks).
    bgra: bool,
    scale: Cell<f32>,
    scale_fixed: bool,
    double_click: Cell<Duration>,
    xsettings_owner: Cell<u32>,
    xsettings_atom: u32,
    shm: Cell<bool>,
    shm_checked: Cell<bool>,
    has_shape: bool,
    has_randr: bool,
    xi2: Option<Xi2>,
    windows: RefCell<HashMap<WindowId, std::rc::Rc<XWin>>>,
    by_xid: RefCell<HashMap<u32, WindowId>>,
    queue: RefCell<VecDeque<Event>>,
    /// An event read ahead (autorepeat detection) and not handled yet.
    lookahead: RefCell<Option<XEvent>>,
    wake_read: OwnedFd,
    wake_write: Arc<OwnedFd>,
    cursors: RefCell<HashMap<&'static str, u32>>,
    cursor_handle: Option<x11rb::cursor::Handle>,
    keymap: RefCell<CoreKeymap>,
    compose: RefCell<Option<xkb::compose::State>>,
    mods: Cell<Modifiers>,
    /// Root coordinates of the last button press (move/resize/window menu start there).
    last_press_root: Cell<(i16, i16)>,
    /// Server time of the last user input (activation, focus-stealing prevention).
    last_time: Cell<u32>,
    focus: Cell<Option<WindowId>>,
    ime: RefCell<Option<ibus::IBus>>,
    /// The window the IME context is focused on (keyboard focus + an IME area).
    ime_window: Cell<Option<WindowId>>,
    ime_spot: Cell<Option<(i32, i32, i32, i32)>>,
    preedit: RefCell<(String, usize)>,
    stats: Option<Stats>,
    clip: RefCell<clipboard::ClipState>,
}

fn xkb_names(conn: &RustConnection, root: u32) -> Vec<String> {
    let atom = conn.intern_atom(true, b"_XKB_RULES_NAMES").ok().and_then(|c| c.reply().ok()).map(|r| r.atom).unwrap_or(0);
    if atom == 0 {
        return Vec::new();
    }
    let value = conn.get_property(false, root, atom, AtomEnum::STRING, 0, 1024).ok().and_then(|c| c.reply().ok()).map(|r| r.value).unwrap_or_default();
    value.split(|b| *b == 0).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
}

fn intern(conn: &RustConnection, name: &str) -> u32 {
    conn.intern_atom(false, name.as_bytes()).ok().and_then(|c| c.reply().ok()).map(|r| r.atom).unwrap_or(0)
}

/// The settings of an XSETTINGS manager that matter here.
#[derive(Default, Debug, PartialEq)]
struct XSettings {
    /// `Xft/DPI`, in DPI.
    dpi: Option<f32>,
    double_click_ms: Option<u32>,
}

/// Parses the `_XSETTINGS_SETTINGS` property (the XSETTINGS specification, version 0.5).
fn parse_xsettings(data: &[u8]) -> XSettings {
    let mut out = XSettings::default();
    if data.len() < 12 {
        return out;
    }
    let be = data[0] != 0;
    let u16_at = |o: usize| data.get(o..o + 2).map(|s| if be { u16::from_be_bytes([s[0], s[1]]) } else { u16::from_le_bytes([s[0], s[1]]) });
    let u32_at = |o: usize| data.get(o..o + 4).map(|s| if be { u32::from_be_bytes([s[0], s[1], s[2], s[3]]) } else { u32::from_le_bytes([s[0], s[1], s[2], s[3]]) });
    let Some(count) = u32_at(8) else { return out };
    let mut p = 12;
    for _ in 0..count.min(4096) {
        let Some(&kind) = data.get(p) else { break };
        let Some(name_len) = u16_at(p + 2).map(usize::from) else { break };
        let Some(name) = data.get(p + 4..p + 4 + name_len) else { break };
        p += 4 + name_len.div_ceil(4) * 4 + 4;
        match kind {
            0 => {
                let Some(v) = u32_at(p) else { break };
                let v = v as i32;
                match name {
                    b"Xft/DPI" if v > 0 => out.dpi = Some(v as f32 / 1024.0),
                    b"Net/DoubleClickTime" if v > 0 => out.double_click_ms = Some(v as u32),
                    _ => {}
                }
                p += 4;
            }
            1 => {
                let Some(len) = u32_at(p) else { break };
                p += 4 + (len as usize).div_ceil(4) * 4;
            }
            2 => p += 8,
            _ => break,
        }
    }
    out
}

/// Fixed-point helpers of XInput 2.
fn fp1616(v: i32) -> f64 {
    v as f64 / 65536.0
}

fn fp3232(v: xinput::Fp3232) -> f64 {
    v.integral as f64 + v.frac as f64 / 4_294_967_296.0
}

/// Connects a unix stream socket with a bounded, non-blocking connect, so a non-accepting peer
/// can never hang the caller. `abstract_name` true: the Linux abstract namespace (a leading NUL);
/// false: a filesystem path. x11rb and the D-Bus client both reach the server over such sockets,
/// and x11rb's own abstract-socket connect blocks forever when the listener does not accept
/// (some GNOME sessions keep a non-accepting abstract `@/tmp/.X11-unix/Xn` while the usable
/// socket is the filesystem one), so this is used instead of their blocking connects.
pub(crate) fn connect_unix_bounded(name: &[u8], abstract_name: bool, timeout: Duration) -> std::io::Result<UnixStream> {
    use std::io::{Error, ErrorKind};
    // SAFETY: a fresh non-blocking AF_UNIX socket; the fd is owned (closed on every error path),
    // the sockaddr lives on the stack for the whole connect call.
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let mut addr: libc::sockaddr_un = std::mem::zeroed();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let start = usize::from(abstract_name);
        if name.len() + start > addr.sun_path.len() {
            return Err(Error::new(ErrorKind::InvalidInput, "socket name too long"));
        }
        for (dst, b) in addr.sun_path[start..start + name.len()].iter_mut().zip(name) {
            *dst = *b as libc::c_char;
        }
        let base = std::mem::size_of::<libc::sa_family_t>();
        // Abstract: family + NUL + name. Filesystem: family + path + trailing NUL.
        let addrlen = (base + start + name.len() + usize::from(!abstract_name)) as libc::socklen_t;
        if libc::connect(fd, &addr as *const _ as *const libc::sockaddr, addrlen) != 0 {
            let err = Error::last_os_error();
            // EINPROGRESS: the connect is pending (wait for it). EAGAIN on a unix socket means the
            // listener's backlog is full and cannot be waited on - treat it as a failure so the
            // caller falls back at once.
            if err.raw_os_error() != Some(libc::EINPROGRESS) {
                return Err(err);
            }
            let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
            let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
            if libc::poll(&mut pfd, 1, ms) <= 0 {
                return Err(Error::new(ErrorKind::TimedOut, "connect timed out"));
            }
            let mut soerr: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            if libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_ERROR, &mut soerr as *mut _ as *mut _, &mut len) != 0 {
                return Err(Error::last_os_error());
            }
            if soerr != 0 {
                return Err(Error::from_raw_os_error(soerr));
            }
        }
        Ok(UnixStream::from(owned))
    }
}

/// Connects to the X server of `$DISPLAY`. For a unix display the connection is made with
/// [`connect_unix_bounded`] (abstract socket first, filesystem socket as the fallback) so a
/// non-accepting abstract socket cannot hang start-up; TCP displays use x11rb's own connect.
fn connect_display() -> Result<(RustConnection, usize), String> {
    let display = std::env::var("DISPLAY").map_err(|_| "DISPLAY is not set".to_string())?;
    let (host, tail) = display.rsplit_once(':').ok_or_else(|| format!("malformed DISPLAY {display:?}"))?;
    let is_unix = host.is_empty() || host == "unix" || host.ends_with("/unix");
    let number: u16 = tail.split('.').next().unwrap_or("0").parse().map_err(|_| format!("malformed DISPLAY {display:?}"))?;
    let screen: usize = tail.split('.').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    if !is_unix {
        return RustConnection::connect(Some(&display)).map_err(|e| e.to_string());
    }
    let name = format!("/tmp/.X11-unix/X{number}");
    let stream = connect_unix_bounded(name.as_bytes(), true, Duration::from_millis(250))
        .or_else(|_| connect_unix_bounded(name.as_bytes(), false, Duration::from_millis(2000)))
        .map_err(|e| format!("cannot connect to the X socket {name}: {e}"))?;
    let (ds, (family, address)) = DefaultStream::from_unix_stream(stream).map_err(|e| e.to_string())?;
    let (auth_name, auth_data) = get_auth(family, &address, number).ok().flatten().unwrap_or_default();
    let conn = RustConnection::connect_to_stream_with_auth_info(ds, screen, auth_name, auth_data).map_err(|e| e.to_string())?;
    Ok((conn, screen))
}

impl X11Backend {
    pub fn new() -> Result<Self, String> {
        let (conn, screen) = connect_display()?;
        let (root, root_depth, root_visual, default_colormap) = {
            let s = &conn.setup().roots[screen];
            (s.root, s.root_depth, s.root_visual, s.default_colormap)
        };
        let atoms = Atoms::new(&conn).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        let db = x11rb::resource_manager::new_from_default(&conn).map_err(|e| e.to_string())?;
        let cursor_handle = x11rb::cursor::Handle::new(&conn, screen, &db).ok().and_then(|c| c.reply().ok());
        let has_shm = conn.shm_query_version().ok().and_then(|c| c.reply().ok()).is_some_and(|v| v.major_version > 1 || v.minor_version >= 2);
        let has_ext = |name: &'static str| conn.extension_information(name).ok().flatten().is_some();
        let has_shape = has_ext(x11rb::protocol::shape::X11_EXTENSION_NAME);
        let has_randr = has_ext(x11rb::protocol::randr::X11_EXTENSION_NAME)
            && conn.randr_query_version(1, 5).ok().and_then(|c| c.reply().ok()).is_some_and(|v| v.major_version > 1 || v.minor_version >= 5);

        // The visual: 32-bit ARGB under a compositing manager, else the root visual.
        let cm_atom = intern(&conn, &format!("_NET_CM_S{screen}"));
        let compositor = cm_atom != 0 && conn.get_selection_owner(cm_atom).ok().and_then(|c| c.reply().ok()).is_some_and(|r| r.owner != 0);
        let argb_visual = conn.setup().roots[screen]
            .allowed_depths
            .iter()
            .filter(|d| d.depth == 32)
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.class == VisualClass::TRUE_COLOR && v.red_mask == 0xff0000 && v.green_mask == 0xff00 && v.blue_mask == 0xff)
            .map(|v| v.visual_id);
        let mut visual = Visual { id: root_visual, depth: root_depth, colormap: default_colormap, argb: false };
        if let (true, Some(id)) = (compositor && std::env::var_os("KUBUNO_X11_OPAQUE").is_none(), argb_visual) {
            let cmap = conn.generate_id().map_err(|e| e.to_string())?;
            if conn.create_colormap(ColormapAlloc::NONE, cmap, root, id).is_ok() {
                visual = Visual { id, depth: 32, colormap: cmap, argb: true };
            }
        }
        // 32 bits per pixel and the byte order of the masks.
        let bpp = conn.setup().pixmap_formats.iter().find(|f| f.depth == visual.depth).map(|f| f.bits_per_pixel).unwrap_or(0);
        if bpp != 32 {
            return Err(format!("x11: depth {} has {bpp} bits per pixel; only 32 is supported", visual.depth));
        }
        let red_mask = conn.setup().roots[screen].allowed_depths.iter().flat_map(|d| d.visuals.iter()).find(|v| v.visual_id == visual.id).map(|v| v.red_mask).unwrap_or(0xff0000);
        let lsb = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
        if !lsb {
            tracing::warn!("x11: the server's image byte order is MSB first: colours will be wrong");
        }
        let bgra = red_mask != 0xff;

        // Keysyms come from the server's live core mapping (see `load_keymap`); xkbcommon only
        // provides the compose table of the locale (dead keys, Multi_key sequences).
        let names = xkb_names(&conn, root);
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let locale = std::env::var("LC_ALL").or_else(|_| std::env::var("LC_CTYPE")).or_else(|_| std::env::var("LANG")).unwrap_or_else(|_| "C".into());
        let compose = xkb::compose::Table::new_from_locale(&ctx, std::ffi::OsStr::new(&locale), xkb::compose::COMPILE_NO_FLAGS)
            .ok()
            .map(|t| xkb::compose::State::new(&t, xkb::compose::STATE_NO_FLAGS));

        let mut fds = [0i32; 2];
        // SAFETY: plain pipe creation into a local array.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err("pipe2 failed".into());
        }
        // SAFETY: both descriptors were just created and are owned here.
        let (wake_read, wake_write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };

        let xi2 = Self::init_xi2(&conn, root);
        let xsettings_atom = intern(&conn, &format!("_XSETTINGS_S{screen}"));
        let scale_env = std::env::var("KUBUNO_SCALE").ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|s| *s >= 0.5 && *s <= 8.0);
        let resource_dpi: Option<f32> = db.get_value::<u32>("Xft.dpi", "").ok().flatten().map(|d| d as f32);

        let this = Self {
            conn,
            screen,
            root,
            atoms,
            visual,
            bgra,
            scale: Cell::new(scale_env.unwrap_or_else(|| resource_dpi.map_or(1.0, |d| (d / 96.0).max(1.0)))),
            scale_fixed: scale_env.is_some(),
            double_click: Cell::new(Duration::from_millis(400)),
            xsettings_owner: Cell::new(0),
            xsettings_atom,
            shm: Cell::new(has_shm && std::env::var_os("KUBUNO_X11_NO_SHM").is_none()),
            shm_checked: Cell::new(false),
            has_shape,
            has_randr,
            xi2,
            windows: RefCell::new(HashMap::new()),
            by_xid: RefCell::new(HashMap::new()),
            queue: RefCell::new(VecDeque::new()),
            lookahead: RefCell::new(None),
            wake_read,
            wake_write: Arc::new(wake_write),
            cursors: RefCell::new(HashMap::new()),
            cursor_handle,
            keymap: RefCell::new(CoreKeymap::default()),
            compose: RefCell::new(compose),
            mods: Cell::new(Modifiers::default()),
            last_press_root: Cell::new((0, 0)),
            last_time: Cell::new(0),
            focus: Cell::new(None),
            ime: RefCell::new(None),
            ime_window: Cell::new(None),
            ime_spot: Cell::new(None),
            preedit: RefCell::new((String::new(), 0)),
            stats: std::env::var_os("KUBUNO_PRESENT_STATS").map(|_| Stats::default()),
            clip: RefCell::new(clipboard::ClipState::default()),
        };
        this.load_keymap();
        this.load_xsettings();
        // Root: a new XSETTINGS manager announces itself there (MANAGER client message).
        let _ = this.conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY));
        let ime_wanted = std::env::var("KUBUNO_IME").map(|v| v != "none").unwrap_or(true);
        if ime_wanted {
            match ibus::IBus::connect() {
                Ok(ib) => {
                    tracing::info!("x11: IME through IBus at {}", ib.address);
                    *this.ime.borrow_mut() = Some(ib);
                }
                Err(e) => tracing::info!("x11: no IBus ({e}); keys are composed locally"),
            }
        }
        note!(
            "x11: scale {} (fixed {}), visual 0x{:x} depth {} argb {} (compositor {compositor}), {} bytes, MIT-SHM {}, SHAPE {has_shape}, RandR 1.5 {has_randr}, XI 2.1 {}, keymap {names:?}, compose {}, IBus {}",
            this.scale.get(),
            this.scale_fixed,
            visual.id,
            visual.depth,
            visual.argb,
            if bgra { "BGRA" } else { "RGBA" },
            this.shm.get(),
            this.xi2.is_some(),
            this.compose.borrow().is_some(),
            this.ime.borrow().is_some(),
        );
        let _ = this.conn.flush();
        Ok(this)
    }

    fn init_xi2(conn: &RustConnection, root: u32) -> Option<Xi2> {
        if std::env::var_os("KUBUNO_X11_NO_XI2").is_some() {
            return None;
        }
        conn.extension_information(xinput::X11_EXTENSION_NAME).ok().flatten()?;
        let v = conn.xinput_xi_query_version(2, 2).ok()?.reply().ok()?;
        if v.major_version < 2 || (v.major_version == 2 && v.minor_version < 1) {
            return None;
        }
        let xi = Xi2 { devices: RefCell::new(HashMap::new()), last_source: Cell::new(0) };
        Self::xi2_refresh(conn, &xi);
        // Device changes (a mouse plugged in, the master's classes switching) are announced on the root.
        let mask = xinput::EventMask { deviceid: 0, mask: vec![xinput::XIEventMask::HIERARCHY | xinput::XIEventMask::DEVICE_CHANGED] };
        let _ = conn.xinput_xi_select_events(root, &[mask]);
        Some(xi)
    }

    fn xi2_refresh(conn: &RustConnection, xi: &Xi2) {
        let Some(reply) = conn.xinput_xi_query_device(0u16).ok().and_then(|c| c.reply().ok()) else { return };
        let mut devices = xi.devices.borrow_mut();
        devices.clear();
        for info in reply.infos {
            let axes: Vec<ScrollAxis> = info
                .classes
                .iter()
                .filter_map(|c| match &c.data {
                    xinput::DeviceClassData::Scroll(s) => Some(ScrollAxis {
                        number: s.number,
                        horizontal: s.scroll_type == xinput::ScrollType::HORIZONTAL,
                        increment: fp3232(s.increment).abs().max(1e-6),
                        last: None,
                    }),
                    _ => None,
                })
                .collect();
            if !axes.is_empty() {
                devices.insert(info.deviceid, axes);
            }
        }
    }

    fn win(&self, id: WindowId) -> Option<std::rc::Rc<XWin>> {
        self.windows.borrow().get(&id).cloned()
    }

    fn id_of(&self, xid: u32) -> Option<WindowId> {
        self.by_xid.borrow().get(&xid).copied()
    }

    fn push(&self, e: Event) {
        self.queue.borrow_mut().push_back(e);
    }

    fn new_window(&self, x: i32, y: i32, w: u32, h: u32, override_redirect: bool, input: bool) -> Result<(u32, u32), String> {
        let c = &self.conn;
        let xid = c.generate_id().map_err(|e| e.to_string())?;
        let mut mask = EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
        if input {
            mask = mask
                | EventMask::POINTER_MOTION
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::KEY_PRESS
                | EventMask::KEY_RELEASE
                | EventMask::ENTER_WINDOW
                | EventMask::LEAVE_WINDOW
                | EventMask::FOCUS_CHANGE;
        }
        let v = self.visual;
        let mut aux = CreateWindowAux::new()
            .event_mask(mask)
            .border_pixel(0)
            .colormap(v.colormap)
            .override_redirect(u32::from(override_redirect))
            .bit_gravity(Gravity::NORTH_WEST);
        if v.argb {
            // Transparent until the first frame (an ARGB window has no meaningful "None").
            aux = aux.background_pixel(0);
        }
        let clamp16 = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        c.create_window(v.depth, xid, self.root, clamp16(x), clamp16(y), w.clamp(1, 32767) as u16, h.clamp(1, 32767) as u16, 0, WindowClass::INPUT_OUTPUT, v.id, &aux)
            .map_err(|e| e.to_string())?;
        let gc = c.generate_id().map_err(|e| e.to_string())?;
        c.create_gc(gc, xid, &CreateGCAux::new().graphics_exposures(0)).map_err(|e| e.to_string())?;
        if input {
            if self.xi2.is_some() {
                // XI2 motion (smooth-scroll valuators, sub-pixel positions) replaces core motion.
                let m = xinput::EventMask { deviceid: 1, mask: vec![xinput::XIEventMask::MOTION] };
                let _ = c.xinput_xi_select_events(xid, &[m]);
            }
            let _ = c.change_window_attributes(xid, &ChangeWindowAttributesAux::new().cursor(self.cursor_id(Cursor::Arrow)));
        } else if self.has_shape {
            // Click-through: an empty input shape.
            let _ = c.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, xid, 0, 0, &[]);
        }
        Ok((xid, gc))
    }

    fn register(&self, id: WindowId, xid: u32, gc: u32, popup: bool, modal: bool, size: (u32, u32)) -> std::rc::Rc<XWin> {
        let w = std::rc::Rc::new(XWin {
            xid,
            gc,
            popup,
            size: Cell::new(size),
            maximized: Cell::new(false),
            fullscreen: Cell::new(false),
            modal,
            want_visible: Cell::new(false),
            mapped: Cell::new(false),
            pixels: RefCell::new(Pixels::None),
            puts_pending: Cell::new(0),
            put_issued: Cell::new(None),
            min_dip: Cell::new((0.0, 0.0)),
            fixed_dip: Cell::new(None),
            cursor: Cell::new(Cursor::Arrow),
            ime_area: Cell::new(None),
            root_origin: Cell::new(None),
            last_motion: Cell::new(None),
        });
        self.windows.borrow_mut().insert(id, w.clone());
        self.by_xid.borrow_mut().insert(xid, id);
        w
    }

    /// Root coordinates of a window's client origin.
    fn origin(&self, win: &XWin) -> (i32, i32) {
        if let Some(o) = win.root_origin.get() {
            return o;
        }
        let o = self.conn.translate_coordinates(win.xid, self.root, 0, 0).ok().and_then(|c| c.reply().ok()).map(|r| (r.dst_x as i32, r.dst_y as i32));
        win.root_origin.set(o);
        o.unwrap_or((0, 0))
    }

    /// The monitors (RandR 1.5), else the whole screen, in root pixels.
    fn monitors(&self) -> Vec<(i32, i32, i32, i32, bool)> {
        if self.has_randr {
            if let Some(r) = self.conn.randr_get_monitors(self.root, true).ok().and_then(|c| c.reply().ok()) {
                let v: Vec<_> = r.monitors.iter().map(|m| (m.x as i32, m.y as i32, m.width as i32, m.height as i32, m.primary)).collect();
                if !v.is_empty() {
                    return v;
                }
            }
        }
        let s = &self.conn.setup().roots[self.screen];
        vec![(0, 0, s.width_in_pixels as i32, s.height_in_pixels as i32, true)]
    }

    /// `_NET_WORKAREA` of the current desktop (spans all monitors), root pixels.
    fn net_workarea(&self) -> Option<(i32, i32, i32, i32)> {
        let desk = self
            .conn
            .get_property(false, self.root, self.atoms._NET_CURRENT_DESKTOP, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
            .unwrap_or(0);
        let r = self.conn.get_property(false, self.root, self.atoms._NET_WORKAREA, AtomEnum::CARDINAL, desk * 4, 4).ok().and_then(|c| c.reply().ok())?;
        let v: Vec<u32> = r.value32()?.collect();
        (v.len() >= 4).then(|| (v[0] as i32, v[1] as i32, v[2] as i32, v[3] as i32))
    }

    /// The work area of the monitor holding root point (x, y) (or the primary monitor).
    fn work_area_at(&self, at: Option<(i32, i32)>) -> (i32, i32, i32, i32) {
        let mons = self.monitors();
        let pick = at
            .and_then(|(x, y)| mons.iter().find(|m| x >= m.0 && y >= m.1 && x < m.0 + m.2 && y < m.1 + m.3))
            .or_else(|| mons.iter().find(|m| m.4))
            .or(mons.first())
            .copied()
            .unwrap_or((0, 0, 1920, 1080, true));
        let (mx, my, mw, mh, _) = pick;
        match self.net_workarea() {
            Some((wx, wy, ww, wh)) => {
                let (x0, y0) = (mx.max(wx), my.max(wy));
                let (x1, y1) = ((mx + mw).min(wx + ww), (my + mh).min(wy + wh));
                if x1 > x0 && y1 > y0 {
                    (x0, y0, x1 - x0, y1 - y0)
                } else {
                    (mx, my, mw, mh)
                }
            }
            None => (mx, my, mw, mh),
        }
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
        let id = self.cursor_handle.as_ref().and_then(|h| h.load_cursor(&self.conn, name).ok()).unwrap_or(0);
        self.cursors.borrow_mut().insert(name, id);
        id
    }

    /// WM_NORMAL_HINTS from the window's minimum / fixed size at the current scale.
    fn apply_size_hints(&self, win: &XWin, position: Option<(i32, i32)>) {
        let s = self.scale.get();
        let px = |v: f32| (v * s).round() as i32;
        let mut hints = WmSizeHints::new();
        if let Some((x, y)) = position {
            let (w, h) = win.size.get();
            hints.position = Some((WmSizeHintsSpecification::ProgramSpecified, x, y));
            hints.size = Some((WmSizeHintsSpecification::ProgramSpecified, w as i32, h as i32));
        }
        match win.fixed_dip.get() {
            Some((w, h)) => {
                hints.min_size = Some((px(w), px(h)));
                hints.max_size = Some((px(w), px(h)));
            }
            None => {
                let (w, h) = win.min_dip.get();
                hints.min_size = Some((px(w).max(1), px(h).max(1)));
            }
        }
        let _ = hints.set_normal_hints(&self.conn, win.xid);
    }

    fn map(&self, win: &XWin) {
        if win.mapped.get() {
            return;
        }
        note!("x11: map xid {} popup {}", win.xid, win.popup);
        win.mapped.set(true);
        let _ = self.conn.map_window(win.xid);
        if win.popup {
            let _ = self.conn.configure_window(win.xid, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        }
    }

    // -----------------------------------------------------------------------------------------
    // Presenter
    // -----------------------------------------------------------------------------------------

    /// A MIT-SHM segment of `width` x `height` BGRA pixels, attached to the server.
    fn create_shm(&self, width: u32, height: u32) -> Result<Shm, String> {
        /// Unmaps the mapping if `create_shm` returns early (an error after the `mmap`); on success
        /// the mapping is handed to the returned [`Shm`], whose own `Drop` unmaps it later.
        struct MapGuard(*mut u8, usize);
        impl Drop for MapGuard {
            fn drop(&mut self) {
                // SAFETY: `0`/`1` are the pointer and length of a live `mmap`.
                unsafe {
                    libc::munmap(self.0 as *mut _, self.1);
                }
            }
        }
        let len = width as usize * height as usize * 4;
        // SAFETY: plain libc calls; `owned` closes the fd on every path, `MapGuard` unmaps on the
        // early returns, and the mapping is not freed and re-copied (every field of `Shm` is
        // `Copy`, so a struct-update tail would leave a second owner that unmaps the live mapping).
        unsafe {
            let fd = libc::memfd_create(c"kubuno-frame".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err("memfd_create failed".into());
            }
            let owned = OwnedFd::from_raw_fd(fd);
            if libc::ftruncate(fd, len as i64) != 0 {
                return Err("ftruncate failed".into());
            }
            let ptr = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
            if ptr == libc::MAP_FAILED {
                return Err("mmap failed".into());
            }
            let guard = MapGuard(ptr as *mut u8, len);
            let seg = self.conn.generate_id().map_err(|e| e.to_string())?;
            let cookie = self.conn.shm_attach_fd(seg, owned, false).map_err(|e| e.to_string())?;
            if !self.shm_checked.get() {
                // The first attach is checked (a remote display refuses it).
                cookie.check().map_err(|e| format!("ShmAttachFd refused: {e}"))?;
                self.shm_checked.set(true);
            }
            std::mem::forget(guard);
            Ok(Shm { seg, ptr: ptr as *mut u8, len, width, height })
        }
    }

    fn alloc_pixels(&self, width: u32, height: u32) -> Pixels {
        if self.shm.get() {
            match self.create_shm(width, height) {
                Ok(s) => return Pixels::Shm(s),
                Err(e) => {
                    tracing::warn!("x11: MIT-SHM unusable ({e}): frames go through PutImage");
                    self.shm.set(false);
                }
            }
        }
        Pixels::Mem { width, height, data: vec![0u8; width as usize * height as usize * 4] }
    }

    /// Releases a window's frame buffer (the server is done reading it).
    fn free_pixels(&self, win: &XWin) {
        let old = std::mem::replace(&mut *win.pixels.borrow_mut(), Pixels::None);
        if let Pixels::Shm(s) = &old {
            let _ = self.conn.shm_detach(s.seg);
        }
        drop(old);
    }

    /// Sends the rectangles `rects` of the window's frame to the window.
    fn put(&self, win: &XWin, rects: &[PixelRect]) {
        let px = win.pixels.borrow();
        let Some((fw, fh)) = px.size() else { return };
        let rects: Vec<PixelRect> = rects.iter().map(|r| r.clamped(fw, fh)).filter(|r| !r.is_empty()).collect();
        if rects.is_empty() {
            return;
        }
        let depth = self.visual.depth;
        match &*px {
            Pixels::Shm(shm) => {
                let last = rects.len() - 1;
                for (i, r) in rects.iter().enumerate() {
                    let _ = self.conn.shm_put_image(
                        win.xid,
                        win.gc,
                        shm.width as u16,
                        shm.height as u16,
                        r.x0 as u16,
                        r.y0 as u16,
                        (r.x1 - r.x0) as u16,
                        (r.y1 - r.y0) as u16,
                        r.x0 as i16,
                        r.y0 as i16,
                        depth,
                        ImageFormat::Z_PIXMAP.into(),
                        i == last,
                        shm.seg,
                        0,
                    );
                }
                win.puts_pending.set(win.puts_pending.get() + 1);
                win.put_issued.set(Some(Instant::now()));
            }
            Pixels::Mem { width, data, .. } => {
                let stride = *width as usize * 4;
                let max = self.conn.maximum_request_bytes().saturating_sub(64).clamp(4096, PUT_STRIP_BYTES);
                let mut scratch = Vec::new();
                for r in &rects {
                    let row_bytes = (r.x1 - r.x0) as usize * 4;
                    let rows_per = (max / row_bytes).max(1) as i32;
                    let mut y = r.y0;
                    while y < r.y1 {
                        let n = rows_per.min(r.y1 - y);
                        let bytes: &[u8] = if r.x0 == 0 && r.x1 as usize * 4 == stride {
                            &data[y as usize * stride..(y + n) as usize * stride]
                        } else {
                            scratch.clear();
                            for row in y..y + n {
                                let start = row as usize * stride + r.x0 as usize * 4;
                                scratch.extend_from_slice(&data[start..start + row_bytes]);
                            }
                            &scratch
                        };
                        let _ = self.conn.put_image(ImageFormat::Z_PIXMAP, win.xid, win.gc, (r.x1 - r.x0) as u16, n as u16, r.x0 as i16, y as i16, 0, depth, bytes);
                        y += n;
                    }
                }
            }
            Pixels::None => {}
        }
    }

    /// Waits until the server has read every frame sent from the window's segment.
    fn wait_puts(&self, win: &XWin) {
        if win.puts_pending.get() == 0 {
            return;
        }
        let start = Instant::now();
        let _ = self.conn.flush();
        let deadline = start + COMPLETION_TIMEOUT;
        let mut synced = false;
        while win.puts_pending.get() > 0 {
            match self.next_event() {
                Ok(Some(ev)) => {
                    self.handle(ev);
                    continue;
                }
                Ok(None) => {}
                Err(_) => {
                    win.puts_pending.set(0);
                    break;
                }
            }
            let now = Instant::now();
            if now >= deadline {
                // After a round trip every earlier request has been executed.
                let _ = self.conn.get_input_focus().map(|c| c.reply());
                win.puts_pending.set(0);
                synced = true;
                break;
            }
            let mut fds = [libc::pollfd { fd: self.conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            let ms = (deadline - now).as_millis().clamp(1, i32::MAX as u128) as i32;
            // SAFETY: one valid pollfd.
            unsafe { libc::poll(fds.as_mut_ptr(), 1, ms) };
        }
        if let Some(st) = &self.stats {
            let ns = start.elapsed().as_nanos() as u64;
            st.waits.set(st.waits.get() + 1);
            st.wait_ns.set(st.wait_ns.get() + ns);
            st.wait_max_ns.set(st.wait_max_ns.get().max(ns));
            if synced {
                st.sync_fallbacks.set(st.sync_fallbacks.get() + 1);
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Settings
    // -----------------------------------------------------------------------------------------

    /// Reads the XSETTINGS manager's settings (scale, double-click time) and follows them.
    fn load_xsettings(&self) {
        if self.xsettings_atom == 0 {
            return;
        }
        let owner = self.conn.get_selection_owner(self.xsettings_atom).ok().and_then(|c| c.reply().ok()).map(|r| r.owner).unwrap_or(0);
        if owner != self.xsettings_owner.get() {
            self.xsettings_owner.set(owner);
            if owner != 0 {
                let _ = self.conn.change_window_attributes(owner, &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY));
            }
        }
        if owner == 0 {
            return;
        }
        let Some(r) = self
            .conn
            .get_property(false, owner, self.atoms._XSETTINGS_SETTINGS, AtomEnum::ANY, 0, 1 << 20)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let st = parse_xsettings(&r.value);
        if let Some(ms) = st.double_click_ms {
            self.double_click.set(Duration::from_millis(ms as u64));
        }
        if let (Some(dpi), false) = (st.dpi, self.scale_fixed) {
            self.set_scale((dpi / 96.0).max(1.0));
        }
    }

    /// A new global scale: every window is reconfigured (same pixels, new scale).
    fn set_scale(&self, scale: f32) {
        if (scale - self.scale.get()).abs() < 0.001 {
            return;
        }
        tracing::info!("x11: scale {} -> {scale}", self.scale.get());
        self.scale.set(scale);
        let wins: Vec<(WindowId, std::rc::Rc<XWin>)> = self.windows.borrow().iter().map(|(k, v)| (*k, v.clone())).collect();
        for (id, win) in wins {
            let (w, h) = win.size.get();
            self.push(Event::Configured { window: id, width: w, height: h, scale });
            if !win.popup {
                self.apply_size_hints(&win, None);
            }
        }
        self.ime_spot.set(None);
    }

    // -----------------------------------------------------------------------------------------
    // Keyboard
    // -----------------------------------------------------------------------------------------

    /// Reads the server's live keyboard mapping (it changes at runtime: layout switches by the
    /// desktop, `setxkbmap`, xdotool's temporary remaps), refreshed on `MappingNotify`.
    fn load_keymap(&self) {
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        if let Some(r) = self.conn.get_keyboard_mapping(min, max - min + 1).ok().and_then(|c| c.reply().ok()) {
            *self.keymap.borrow_mut() = CoreKeymap { min, per: r.keysyms_per_keycode, syms: r.keysyms };
        }
    }

    /// The keysyms of `keycode` at levels 1 and 2 (unshifted, shifted) of `group`; a level-2
    /// entry of 0 repeats level 1 (letters list their lower case only).
    fn levels(&self, keycode: u8, group: usize, level3: bool) -> (u32, u32) {
        let map = self.keymap.borrow();
        if map.per == 0 || keycode < map.min {
            return (0, 0);
        }
        let Some(row) = map.syms.get((keycode - map.min) as usize * map.per as usize..).and_then(|r| r.get(..map.per as usize)) else { return (0, 0) };
        // Core layout of an XKB keymap: [G1L1 G1L2 G2L1 G2L2 G1L3 G1L4 ...].
        let base = if level3 { 4 } else { group.min(1) * 2 };
        let pick = |i: usize| row.get(i).copied().unwrap_or(0);
        let lower = pick(base);
        let upper = match pick(base + 1) {
            0 => lower,
            s => s,
        };
        if lower == 0 {
            (pick(0), pick(1))
        } else {
            (lower, upper)
        }
    }

    /// The keysym of `keycode` for the modifier `state`: group from the XKB group bits, level
    /// from Shift/Lock and Mod5 (AltGr) - what `XLookupKeysym` does.
    fn keysym(&self, keycode: u8, state: u16) -> u32 {
        let group = ((state >> 13) & 3) as usize;
        let (lower, upper) = self.levels(keycode, group, state & 0x80 != 0);
        let shift = state & 1 != 0;
        let lock = state & 2 != 0;
        // Caps Lock: upper case for letters only.
        if lock && !shift && (0x61..=0x7a).contains(&lower) {
            return lower - 0x20;
        }
        if shift {
            upper
        } else {
            lower
        }
    }

    fn key_event(&self, ev: &KeyPressEvent, pressed: bool, repeat: bool) {
        let Some(id) = self.id_of(ev.event) else { return };
        self.last_time.set(ev.time);
        let state = u16::from(ev.state);
        let sym = self.keysym(ev.detail, state);
        if self.ime_window.get() == Some(id) {
            let r = {
                let mut ime = self.ime.borrow_mut();
                ime.as_mut().map(|ib| ib.process_key(sym, (ev.detail as u32).saturating_sub(8), state as u32 | if pressed { 0 } else { ibus::RELEASE_MASK }))
            };
            if std::env::var_os("KUBUNO_X11_DEBUG_KEYS").is_some() {
                eprintln!("x11 key {} pressed={pressed} sym=0x{sym:x} ibus={r:?}", ev.detail);
            }
            // Commits of the composition this key ended come before the key itself.
            self.pump_ime();
            if r == Some(Some(true)) {
                return;
            }
        }
        self.process_key(id, sym, ev.detail, state, pressed, repeat);
    }

    /// A key outside the IME (or handed back by it): virtual key, then text through compose.
    fn process_key(&self, id: WindowId, sym: u32, keycode: u8, state: u16, pressed: bool, repeat: bool) {
        let mods = Modifiers { shift: state & 1 != 0, ctrl: state & 4 != 0, alt: state & 8 != 0, meta: state & 0x40 != 0 };
        self.mods.set(mods);
        let group = ((state >> 13) & 3) as usize;
        let (base, shifted) = self.levels(keycode, group, false);
        let vk = vk_for_key(sym, base, shifted, keycode.saturating_sub(8) as u32);
        if std::env::var_os("KUBUNO_X11_DEBUG_KEYS").is_some() {
            eprintln!("x11 key {keycode} pressed={pressed} repeat={repeat} sym=0x{sym:x} base=0x{base:x} vk=0x{vk:02x}");
        }
        if vk != 0 {
            self.push(Event::Key { window: id, vk, pressed, repeat, mods });
        }
        if !pressed {
            return;
        }
        let keysym = xkb::Keysym::new(sym);
        let mut text = Some(xkb::keysym_to_utf8(keysym).trim_end_matches('\0').to_string());
        // Dead keys and compose sequences.
        if let Some(compose) = self.compose.borrow_mut().as_mut() {
            if compose.feed(keysym) == xkb::compose::FeedResult::Accepted {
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
    // IME (IBus)
    // -----------------------------------------------------------------------------------------

    /// Turns what the IME sent into events of the window it is focused on.
    fn pump_ime(&self) {
        let (signals, dead) = {
            let mut ime = self.ime.borrow_mut();
            let Some(ib) = ime.as_mut() else { return };
            ib.read_available();
            let signals: Vec<ibus::Signal> = ib.take_signals().collect();
            let dead = ib.is_dead();
            if dead {
                *ime = None;
            }
            (signals, dead)
        };
        for s in signals {
            self.ime_signal(s);
        }
        if dead {
            tracing::warn!("x11: the IBus connection was lost: keys are composed locally from now on");
            self.end_preedit();
            self.ime_window.set(None);
        }
    }

    fn end_preedit(&self) {
        let had = !self.preedit.borrow().0.is_empty();
        *self.preedit.borrow_mut() = (String::new(), 0);
        if had {
            if let Some(id) = self.ime_window.get() {
                self.push(Event::Preedit { window: id, text: String::new(), cursor: None });
            }
        }
    }

    fn ime_signal(&self, s: ibus::Signal) {
        let Some(id) = self.ime_window.get() else { return };
        match s {
            ibus::Signal::Commit(text) => {
                self.end_preedit();
                if !text.is_empty() {
                    self.push(Event::Text { window: id, text });
                }
            }
            ibus::Signal::Preedit { text, cursor_chars, visible } => {
                let cursor = text.char_indices().nth(cursor_chars as usize).map(|(i, _)| i).unwrap_or(text.len());
                *self.preedit.borrow_mut() = (text.clone(), cursor);
                let shown = if visible { text } else { String::new() };
                let cursor = (!shown.is_empty()).then_some(cursor);
                self.push(Event::Preedit { window: id, text: shown, cursor });
            }
            ibus::Signal::ShowPreedit => {
                let (text, cursor) = self.preedit.borrow().clone();
                if !text.is_empty() {
                    self.push(Event::Preedit { window: id, text, cursor: Some(cursor) });
                }
            }
            ibus::Signal::HidePreedit => self.push(Event::Preedit { window: id, text: String::new(), cursor: None }),
            ibus::Signal::ForwardKey { keyval, keycode, state } => {
                let pressed = state & ibus::RELEASE_MASK == 0;
                self.process_key(id, keyval, (keycode + 8).min(255) as u8, (state & 0xffff) as u16, pressed, false);
            }
        }
    }

    /// The IME follows the keyboard focus, for windows that declared an IME area.
    fn update_ime(&self) {
        if self.ime.borrow().is_none() {
            return;
        }
        let want = self.focus.get().filter(|id| self.win(*id).is_some_and(|w| w.ime_area.get().is_some()));
        let cur = self.ime_window.get();
        if want != cur {
            self.end_preedit();
            {
                let mut ime = self.ime.borrow_mut();
                let Some(ib) = ime.as_mut() else { return };
                if cur.is_some() {
                    ib.focus_out();
                }
                if want.is_some() {
                    ib.focus_in();
                }
            }
            self.ime_window.set(want);
            self.ime_spot.set(None);
        }
        if let Some(id) = want {
            self.update_ime_spot(id);
        }
    }

    /// Tells the IME where the caret is (root pixels): its candidate window opens there.
    fn update_ime_spot(&self, id: WindowId) {
        let Some(win) = self.win(id) else { return };
        let Some(a) = win.ime_area.get() else { return };
        let (ox, oy) = self.origin(&win);
        let s = self.scale.get();
        let spot = (ox + (a.x * s).round() as i32, oy + (a.y * s).round() as i32, ((a.w * s).round() as i32).max(1), ((a.h * s).round() as i32).max(1));
        if self.ime_spot.get() != Some(spot) {
            self.ime_spot.set(Some(spot));
            if let Some(ib) = self.ime.borrow_mut().as_mut() {
                ib.set_cursor_location(spot.0, spot.1, spot.2, spot.3);
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Events
    // -----------------------------------------------------------------------------------------

    fn next_event(&self) -> Result<Option<XEvent>, x11rb::errors::ConnectionError> {
        if let Some(e) = self.lookahead.borrow_mut().take() {
            return Ok(Some(e));
        }
        self.conn.poll_for_event()
    }

    fn handle(&self, ev: XEvent) {
        match ev {
            XEvent::Expose(e) => {
                let Some(id) = self.id_of(e.window) else { return };
                let Some(win) = self.win(id) else { return };
                if win.pixels.borrow().size().is_some() {
                    // The kept frame, without asking the page.
                    let r = PixelRect::new(e.x as i32, e.y as i32, e.x as i32 + e.width as i32, e.y as i32 + e.height as i32);
                    self.put(&win, &[r]);
                } else {
                    self.push(Event::Redraw { window: id });
                }
            }
            XEvent::ShmCompletion(e) => {
                let Some(win) = self.id_of(e.drawable).and_then(|id| self.win(id)) else { return };
                win.puts_pending.set(win.puts_pending.get().saturating_sub(1));
                if let (Some(st), Some(t)) = (&self.stats, win.put_issued.take()) {
                    st.completions.set(st.completions.get() + 1);
                    st.completion_ns.set(st.completion_ns.get() + t.elapsed().as_nanos() as u64);
                }
            }
            XEvent::ConfigureNotify(e) => {
                let Some(id) = self.id_of(e.window) else { return };
                let Some(win) = self.win(id) else { return };
                // A synthetic ConfigureNotify (from the window manager) has root coordinates.
                win.root_origin.set((e.response_type & 0x80 != 0).then_some((e.x as i32, e.y as i32)));
                let size = (e.width as u32, e.height as u32);
                if size != win.size.get() {
                    win.size.set(size);
                    self.push(Event::Configured { window: id, width: size.0, height: size.1, scale: self.scale.get() });
                }
                if self.ime_window.get() == Some(id) {
                    self.update_ime_spot(id);
                }
            }
            XEvent::MapNotify(e) => {
                if let Some(win) = self.id_of(e.window).and_then(|id| self.win(id)) {
                    win.root_origin.set(None);
                    // The window is now viewable (a managed top-level was just mapped by the WM):
                    // show the frame already drawn, without asking the page again.
                    let size = { win.pixels.borrow().size() };
                    if let Some((w, h)) = size {
                        self.put(&win, &[PixelRect::new(0, 0, w as i32, h as i32)]);
                        let _ = self.conn.flush();
                    }
                }
            }
            XEvent::PropertyNotify(e) => {
                if self.clip_incr_property(&e) {
                    return;
                }
                if e.window == self.xsettings_owner.get() && e.atom == self.atoms._XSETTINGS_SETTINGS {
                    self.load_xsettings();
                    return;
                }
                if e.atom != self.atoms._NET_WM_STATE {
                    return;
                }
                let Some(id) = self.id_of(e.window) else { return };
                let Some(win) = self.win(id) else { return };
                let st = self.net_wm_state(e.window);
                let a = &self.atoms;
                let m = st.contains(&a._NET_WM_STATE_MAXIMIZED_VERT) && st.contains(&a._NET_WM_STATE_MAXIMIZED_HORZ);
                win.fullscreen.set(st.contains(&a._NET_WM_STATE_FULLSCREEN));
                if m != win.maximized.get() {
                    win.maximized.set(m);
                    self.push(Event::Maximized { window: id, maximized: m });
                }
            }
            XEvent::DestroyNotify(e) if e.window == self.xsettings_owner.get() => {
                self.xsettings_owner.set(0);
            }
            XEvent::ClientMessage(e) if e.window == self.root => {
                // A new XSETTINGS manager announces itself (MANAGER) on the root.
                self.load_xsettings();
            }
            XEvent::MappingNotify(e) if e.request == x11rb::protocol::xproto::Mapping::KEYBOARD => self.load_keymap(),
            XEvent::MotionNotify(e) => {
                if let Some(id) = self.id_of(e.event) {
                    self.motion(id, e.event_x as f32, e.event_y as f32);
                }
            }
            XEvent::XinputMotion(e) => {
                let Some(id) = self.id_of(e.event) else { return };
                self.motion(id, fp1616(e.event_x) as f32, fp1616(e.event_y) as f32);
                self.smooth_scroll(id, &e);
            }
            XEvent::XinputHierarchy(_) | XEvent::XinputDeviceChanged(_) => {
                if let Some(xi) = &self.xi2 {
                    Self::xi2_refresh(&self.conn, xi);
                }
            }
            XEvent::EnterNotify(_) => {
                // Valuators may have moved while the pointer was elsewhere: new baselines.
                if let Some(xi) = &self.xi2 {
                    for axes in xi.devices.borrow_mut().values_mut() {
                        for a in axes {
                            a.last = None;
                        }
                    }
                }
            }
            XEvent::LeaveNotify(e) if e.mode == NotifyMode::NORMAL => {
                if let Some(id) = self.id_of(e.event) {
                    if let Some(win) = self.win(id) {
                        win.last_motion.set(None);
                    }
                    self.push(Event::PointerLeave { window: id });
                }
            }
            XEvent::ButtonPress(e) | XEvent::ButtonRelease(e) => {
                let pressed = e.response_type & 0x7f == x11rb::protocol::xproto::BUTTON_PRESS_EVENT;
                self.button(e, pressed);
            }
            XEvent::KeyPress(e) => self.key_event(&e, true, false),
            XEvent::KeyRelease(e) => {
                // Autorepeat: a release followed at once by a press of the same key at the same time.
                if let Ok(Some(next)) = self.conn.poll_for_event() {
                    if let XEvent::KeyPress(p) = &next {
                        if p.detail == e.detail && p.time == e.time && p.event == e.event {
                            self.key_event(p, true, true);
                            return;
                        }
                    }
                    *self.lookahead.borrow_mut() = Some(next);
                }
                self.key_event(&e, false, false);
            }
            XEvent::FocusIn(e) if e.mode == NotifyMode::NORMAL || e.mode == NotifyMode::WHILE_GRABBED => {
                if let Some(id) = self.id_of(e.event) {
                    self.focus.set(Some(id));
                    self.push(Event::Focus { window: id, focused: true });
                    self.update_ime();
                }
            }
            XEvent::FocusOut(e) if e.mode == NotifyMode::NORMAL || e.mode == NotifyMode::WHILE_GRABBED => {
                if let Some(id) = self.id_of(e.event) {
                    if self.focus.get() == Some(id) {
                        self.focus.set(None);
                    }
                    self.push(Event::Focus { window: id, focused: false });
                    self.update_ime();
                }
            }
            XEvent::ClientMessage(e) if e.type_ == self.atoms.WM_PROTOCOLS => {
                let data = e.data.as_data32();
                if data[0] == self.atoms.WM_DELETE_WINDOW {
                    if let Some(id) = self.id_of(e.window) {
                        self.push(Event::CloseRequested { window: id });
                    }
                } else if data[0] == self.atoms._NET_WM_PING {
                    let mut reply = e;
                    reply.window = self.root;
                    let _ = self.conn.send_event(false, self.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, reply);
                }
            }
            XEvent::SelectionRequest(e) => self.clip_serve(e),
            XEvent::SelectionClear(e) => self.clip_cleared(e),
            XEvent::Error(e) => tracing::debug!("x11: {e:?}"),
            _ => {}
        }
    }

    fn motion(&self, id: WindowId, x: f32, y: f32) {
        let s = self.scale.get();
        let (x, y) = (x / s, y / s);
        let Some(win) = self.win(id) else { return };
        // Scroll-only XI2 motion repeats the position: no move then.
        if win.last_motion.replace(Some((x, y))) != Some((x, y)) {
            self.push(Event::PointerMove { window: id, x, y });
        }
    }

    /// Smooth scrolling from the scroll valuators of the event's source device.
    fn smooth_scroll(&self, id: WindowId, e: &xinput::ButtonPressEvent) {
        let Some(xi) = &self.xi2 else { return };
        xi.last_source.set(e.sourceid);
        let mut devices = xi.devices.borrow_mut();
        let Some(axes) = devices.get_mut(&e.sourceid) else { return };
        let (mut dx, mut dy) = (0.0f64, 0.0f64);
        let mut k = 0usize;
        for (word, bits) in e.valuator_mask.iter().enumerate() {
            for bit in 0..32 {
                if bits & (1 << bit) == 0 {
                    continue;
                }
                let number = (word * 32 + bit) as u16;
                let Some(value) = e.axisvalues.get(k).copied().map(fp3232) else { return };
                k += 1;
                if let Some(a) = axes.iter_mut().find(|a| a.number == number) {
                    if let Some(last) = a.last {
                        let notches = (value - last) / a.increment;
                        if a.horizontal {
                            dx += notches;
                        } else {
                            dy += notches;
                        }
                    }
                    a.last = Some(value);
                }
            }
        }
        if dx != 0.0 || dy != 0.0 {
            self.push(Event::Wheel { window: id, dx: dx as f32 * NOTCH_DIP, dy: dy as f32 * NOTCH_DIP });
        }
    }

    fn button(&self, e: ButtonPressEvent, pressed: bool) {
        let Some(id) = self.id_of(e.event) else { return };
        self.last_time.set(e.time);
        let s = self.scale.get();
        let (x, y) = (e.event_x as f32 / s, e.event_y as f32 / s);
        if pressed {
            self.last_press_root.set((e.root_x, e.root_y));
        }
        let button = match e.detail {
            1 => MouseButton::Left,
            2 => MouseButton::Middle,
            3 => MouseButton::Right,
            4..=7 => {
                // Emulated from the valuators of a smooth-scrolling device: already reported.
                let smooth = self.xi2.as_ref().is_some_and(|xi| xi.devices.borrow().contains_key(&xi.last_source.get()));
                if pressed && !smooth {
                    // Web convention: dy > 0 scrolls down, dx > 0 scrolls right.
                    let (dx, dy) = match e.detail {
                        4 => (0.0, -NOTCH_DIP),
                        5 => (0.0, NOTCH_DIP),
                        6 => (-NOTCH_DIP, 0.0),
                        _ => (NOTCH_DIP, 0.0),
                    };
                    self.push(Event::Wheel { window: id, dx, dy });
                }
                return;
            }
            _ => return,
        };
        self.push(Event::PointerButton { window: id, x, y, button, pressed, clicks: 1 });
    }

    fn drain(&self, out: &mut VecDeque<Event>) {
        out.extend(self.queue.borrow_mut().drain(..));
    }

    /// `_NET_WM_MOVERESIZE` from the last press: the window manager takes the pointer from here.
    fn move_resize(&self, id: WindowId, direction: u32) {
        let Some(win) = self.win(id) else { return };
        let (rx, ry) = self.last_press_root.get();
        // The implicit grab of the button press must end before the WM can grab.
        let _ = self.conn.ungrab_pointer(CURRENT_TIME);
        self.client_message(win.xid, self.atoms._NET_WM_MOVERESIZE, [rx as u32, ry as u32, direction, 1, 1]);
    }

    fn print_stats(&self) {
        let Some(st) = &self.stats else { return };
        let f = st.frames.get().max(1) as f64;
        let rects = st.rects.get().max(1) as f64;
        let us = |ns: u64| ns as f64 / 1000.0;
        eprintln!(
            "x11 present stats: {} frames ({} fresh), {:.2} rects/frame, {:.0} px/frame; paint {:.1} us/frame; put {:.1} us/frame = {:.1} us/rect; \
             completion latency {:.1} us avg over {}; waits {} ({:.1} us avg, {:.1} us max), round-trip fallbacks {}; transport {}",
            st.frames.get(),
            st.fresh.get(),
            st.rects.get() as f64 / f,
            st.pixels.get() as f64 / f,
            us(st.paint_ns.get()) / f,
            us(st.put_ns.get()) / f,
            us(st.put_ns.get()) / rects,
            us(st.completion_ns.get()) / st.completions.get().max(1) as f64,
            st.completions.get(),
            st.waits.get(),
            us(st.wait_ns.get()) / st.waits.get().max(1) as f64,
            us(st.wait_max_ns.get()),
            st.sync_fallbacks.get(),
            if self.shm.get() { "MIT-SHM" } else { "PutImage" },
        );
    }
}

impl Drop for X11Backend {
    fn drop(&mut self) {
        self.print_stats();
    }
}

impl Backend for X11Backend {
    fn name(&self) -> &'static str {
        "x11"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { native_hit_test: false, native_popup_grab: false, popup_positioning: true, owned_windows: true, os_modal: false, native_caption_buttons: false, transparent_windows: self.visual.argb }
    }

    fn create_window(&self, id: WindowId, spec: &WindowSpec) -> Result<(), String> {
        let s = self.scale.get();
        let owner = spec.owner.and_then(|o| self.win(o));
        let at = owner.as_ref().map(|o| {
            let (ox, oy) = self.origin(o);
            let (ow, oh) = o.size.get();
            (ox + ow as i32 / 2, oy + oh as i32 / 2)
        });
        let (wx, wy, ww, wh) = self.work_area_at(at);
        // Never larger than the work area.
        let w = ((spec.width * s).round() as i32).clamp(1, ww.max(1)) as u32;
        let h = ((spec.height * s).round() as i32).clamp(1, wh.max(1)) as u32;
        // Centre on the owner, else on the work area.
        let (x, y) = match at {
            Some((cx, cy)) => (cx - w as i32 / 2, cy - h as i32 / 2),
            None => (wx + (ww - w as i32) / 2, wy + (wh - h as i32) / 2),
        };
        let (xid, gc) = self.new_window(x, y, w, h, false, true)?;
        let c = &self.conn;
        let a = &self.atoms;
        let err = |e: x11rb::errors::ConnectionError| e.to_string();
        c.change_property8(PropMode::REPLACE, xid, AtomEnum::WM_NAME, AtomEnum::STRING, spec.title.as_bytes()).map_err(err)?;
        c.change_property8(PropMode::REPLACE, xid, a._NET_WM_NAME, a.UTF8_STRING, spec.title.as_bytes()).map_err(err)?;
        let instance = std::env::current_exe().ok().and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned())).unwrap_or_else(|| "kubuno".into());
        c.change_property8(PropMode::REPLACE, xid, AtomEnum::WM_CLASS, AtomEnum::STRING, format!("{instance}\0Kubuno\0").as_bytes()).map_err(err)?;
        c.change_property32(PropMode::REPLACE, xid, a.WM_PROTOCOLS, AtomEnum::ATOM, &[a.WM_DELETE_WINDOW, a._NET_WM_PING]).map_err(err)?;
        c.change_property32(PropMode::REPLACE, xid, a._NET_WM_PID, AtomEnum::CARDINAL, &[std::process::id()]).map_err(err)?;
        let mut host = [0u8; 256];
        // SAFETY: the buffer is large enough for gethostname's result (truncated, NUL-terminated).
        if unsafe { libc::gethostname(host.as_mut_ptr() as *mut libc::c_char, host.len() - 1) } == 0 {
            let n = host.iter().position(|b| *b == 0).unwrap_or(0);
            let _ = c.change_property8(PropMode::REPLACE, xid, AtomEnum::WM_CLIENT_MACHINE, AtomEnum::STRING, &host[..n]);
        }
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
        if self.last_time.get() != 0 {
            // Focus-stealing prevention: the window comes from the user's last input.
            let _ = c.change_property32(PropMode::REPLACE, xid, a._NET_WM_USER_TIME, AtomEnum::CARDINAL, &[self.last_time.get()]);
        }
        let mut wm_hints = WmHints::new();
        wm_hints.input = Some(true);
        wm_hints.initial_state = Some(WmHintsState::Normal);
        let _ = wm_hints.set(c, xid);
        let win = self.register(id, xid, gc, false, spec.modal && owner.is_some(), (w, h));
        win.min_dip.set((spec.min_width, spec.min_height));
        if !spec.resizable {
            win.fixed_dip.set(Some((w as f32 / s, h as f32 / s)));
        }
        self.apply_size_hints(&win, Some((x, y)));
        // Mapped with its first frame (no empty window on screen).
        win.want_visible.set(spec.visible);
        c.flush().map_err(err)?;
        note!("x11: create_window {id:?} xid {xid} {w}x{h} visible={}", spec.visible);
        self.push(Event::Configured { window: id, width: w, height: h, scale: s });
        Ok(())
    }

    fn create_popup(&self, id: WindowId, spec: &PopupSpec) -> Result<(), String> {
        let parent = self.win(spec.parent).ok_or("no parent window")?;
        let s = self.scale.get();
        let (ox, oy) = self.origin(&parent);
        let (pw, ph) = parent.size.get();
        let (wx, wy, ww, wh) = self.work_area_at(Some((ox + pw as i32 / 2, oy + ph as i32 / 2)));
        let work = RectD::new(wx as f32 / s, wy as f32 / s, ww as f32 / s, wh as f32 / s);
        let (odx, ody) = (ox as f32 / s, oy as f32 / s);
        let (x, y) = place_popup(spec.anchor.offset(odx, ody), spec.width, spec.height, spec.placement, work);
        let (w, h) = ((spec.width * s).round().max(1.0) as u32, (spec.height * s).round().max(1.0) as u32);
        let (xid, gc) = self.new_window((x * s).round() as i32, (y * s).round() as i32, w, h, true, spec.grab)?;
        let c = &self.conn;
        let a = &self.atoms;
        let kind = if spec.grab { a._NET_WM_WINDOW_TYPE_POPUP_MENU } else { a._NET_WM_WINDOW_TYPE_TOOLTIP };
        let _ = c.change_property32(PropMode::REPLACE, xid, a._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, &[kind]);
        let _ = c.change_property32(PropMode::REPLACE, xid, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[parent.xid]);
        let win = self.register(id, xid, gc, true, false, (w, h));
        // A popup appears with its first frame.
        win.want_visible.set(true);
        c.flush().map_err(|e| e.to_string())?;
        self.push(Event::PopupPlaced { window: id, x: x - odx, y: y - ody });
        self.push(Event::Configured { window: id, width: w, height: h, scale: s });
        Ok(())
    }

    fn destroy(&self, id: WindowId) {
        let win = self.windows.borrow_mut().remove(&id);
        let Some(win) = win else { return };
        self.by_xid.borrow_mut().remove(&win.xid);
        if self.focus.get() == Some(id) {
            self.focus.set(None);
        }
        if self.ime_window.get() == Some(id) {
            *self.preedit.borrow_mut() = (String::new(), 0);
            if let Some(ib) = self.ime.borrow_mut().as_mut() {
                ib.focus_out();
            }
            self.ime_window.set(None);
        }
        // Requests run in order: the puts still pending finish before the window goes.
        self.free_pixels(&win);
        let _ = self.conn.free_gc(win.gc);
        let _ = self.conn.destroy_window(win.xid);
        let _ = self.conn.flush();
    }

    fn present(&self, id: WindowId, width: u32, height: u32, rgba: &[u8]) {
        let n = width as usize * height as usize * 4;
        if rgba.len() < n {
            return;
        }
        self.draw(id, width, height, &mut |fb| {
            for (row, src) in fb.data.chunks_mut(fb.stride).zip(rgba.chunks(width as usize * 4)) {
                if fb.bgra {
                    for (d, s) in row.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                        *d = [s[2], s[1], s[0], s[3]];
                    }
                } else {
                    row[..src.len()].copy_from_slice(src);
                }
            }
            vec![PixelRect::new(0, 0, width as i32, height as i32)]
        });
    }

    fn draw(&self, id: WindowId, width: u32, height: u32, paint: &mut dyn FnMut(FrameBuffer<'_>) -> Vec<PixelRect>) {
        let Some(win) = self.win(id) else { return };
        let (width, height) = (width.clamp(1, 32767), height.clamp(1, 32767));
        // The page must not write while the server still reads the segment.
        self.wait_puts(&win);
        let t_paint = Instant::now();
        let fresh = win.pixels.borrow().size() != Some((width, height));
        if fresh {
            self.free_pixels(&win);
            *win.pixels.borrow_mut() = self.alloc_pixels(width, height);
        }
        let dirty: Vec<PixelRect> = {
            let mut px = win.pixels.borrow_mut();
            let Some(data) = px.bytes_mut() else { return };
            let stride = width as usize * 4;
            let dirty = paint(FrameBuffer { data, width, height, stride, bgra: self.bgra, fresh });
            if fresh {
                vec![PixelRect::new(0, 0, width as i32, height as i32)]
            } else {
                dirty
            }
        };
        // Map before drawing: a managed top-level is really mapped by the window manager later
        // (its MapNotify / Expose re-puts the kept frame), but an override-redirect popup maps at
        // once and the put below then lands on the viewable window.
        if win.want_visible.get() && !win.mapped.get() {
            self.map(&win);
        }
        let t_put = Instant::now();
        self.put(&win, &dirty);
        let _ = self.conn.flush();
        if let Some(st) = &self.stats {
            let rects: Vec<PixelRect> = dirty.iter().map(|r| r.clamped(width, height)).filter(|r| !r.is_empty()).collect();
            st.frames.set(st.frames.get() + 1);
            st.fresh.set(st.fresh.get() + u64::from(fresh));
            st.rects.set(st.rects.get() + rects.len() as u64);
            st.pixels.set(st.pixels.get() + rects.iter().map(|r| ((r.x1 - r.x0) * (r.y1 - r.y0)) as u64).sum::<u64>());
            st.paint_ns.set(st.paint_ns.get() + (t_put - t_paint).as_nanos() as u64);
            st.put_ns.set(st.put_ns.get() + t_put.elapsed().as_nanos() as u64);
        }
    }

    fn set_visible(&self, id: WindowId, visible: bool) {
        let Some(win) = self.win(id) else { return };
        win.want_visible.set(visible);
        if visible {
            // With a frame already drawn it shows at once; otherwise with its first frame.
            if win.pixels.borrow().size().is_some() {
                self.map(&win);
            }
        } else if win.mapped.get() {
            win.mapped.set(false);
            let _ = self.conn.unmap_window(win.xid);
            if !win.popup {
                // ICCCM 4.1.4: withdrawing a top-level also sends a synthetic UnmapNotify.
                let ev = UnmapNotifyEvent { response_type: UNMAP_NOTIFY_EVENT, sequence: 0, event: self.root, window: win.xid, from_configure: false };
                let _ = self.conn.send_event(false, self.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ev);
            }
        }
        let _ = self.conn.flush();
    }

    fn activate(&self, id: WindowId) {
        let Some(win) = self.win(id) else { return };
        if !win.mapped.get() {
            self.set_visible(id, true);
        }
        // Source 1 = an application, with the time of the user's last input (mutter refuses
        // activation without a recent timestamp and marks the window urgent instead).
        let active = self.focus.get().and_then(|f| self.win(f)).map(|w| w.xid).unwrap_or(0);
        self.client_message(win.xid, self.atoms._NET_ACTIVE_WINDOW, [1, self.last_time.get(), active, 0, 0]);
    }

    fn set_size(&self, id: WindowId, width: f32, height: f32) {
        let Some(win) = self.win(id) else { return };
        let s = self.scale.get();
        if win.fixed_dip.get().is_some() {
            win.fixed_dip.set(Some((width, height)));
            self.apply_size_hints(&win, None);
        }
        let (w, h) = ((width * s).round().clamp(1.0, 32767.0) as u32, (height * s).round().clamp(1.0, 32767.0) as u32);
        let _ = self.conn.configure_window(win.xid, &ConfigureWindowAux::new().width(w).height(h));
        let _ = self.conn.flush();
    }

    fn set_min_size(&self, id: WindowId, width: f32, height: f32) {
        let Some(win) = self.win(id) else { return };
        win.min_dip.set((width, height));
        if !win.popup {
            self.apply_size_hints(&win, None);
            let _ = self.conn.flush();
        }
    }

    fn set_fullscreen(&self, id: WindowId, on: bool) {
        let Some(win) = self.win(id) else { return };
        let a = &self.atoms;
        if win.mapped.get() {
            self.client_message(win.xid, a._NET_WM_STATE, [u32::from(on), a._NET_WM_STATE_FULLSCREEN, 0, 1, 0]);
        } else {
            // Before mapping, the state is a property the window manager reads at map time.
            let mut st = Vec::new();
            if win.modal {
                st.push(a._NET_WM_STATE_MODAL);
            }
            if on {
                st.push(a._NET_WM_STATE_FULLSCREEN);
            }
            let _ = self.conn.change_property32(PropMode::REPLACE, win.xid, a._NET_WM_STATE, AtomEnum::ATOM, &st);
            win.fullscreen.set(on);
            let _ = self.conn.flush();
        }
    }

    fn screen_geometry(&self, id: WindowId) -> Option<ScreenGeometry> {
        let win = self.win(id)?;
        let s = self.scale.get();
        let (ox, oy) = self.origin(&win);
        let (w, h) = win.size.get();
        let (wx, wy, ww, wh) = self.work_area_at(Some((ox + w as i32 / 2, oy + h as i32 / 2)));
        Some(ScreenGeometry {
            client_origin: Some((ox as f32 / s, oy as f32 / s)),
            work_area: RectD::new(wx as f32 / s, wy as f32 / s, ww as f32 / s, wh as f32 / s),
        })
    }

    fn set_title(&self, id: WindowId, title: &str) {
        if let Some(win) = self.win(id) {
            let _ = self.conn.change_property8(PropMode::REPLACE, win.xid, self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING, title.as_bytes());
            let _ = self.conn.change_property8(PropMode::REPLACE, win.xid, AtomEnum::WM_NAME, AtomEnum::STRING, title.as_bytes());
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
        if was == area {
            return;
        }
        if was.is_some() != area.is_some() {
            self.update_ime();
        } else if self.ime_window.get() == Some(id) {
            self.update_ime_spot(id);
        }
    }

    fn double_click_time(&self) -> Duration {
        self.double_click.get()
    }

    fn wait(&self, deadline: Option<Instant>, out: &mut VecDeque<Event>) {
        loop {
            // Whatever the connection already buffered first: poll() would not see it.
            loop {
                match self.next_event() {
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
            self.pump_ime();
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
            let ime_fd = self.ime.borrow().as_ref().map(|ib| ib.fd()).unwrap_or(-1);
            let mut fds = [
                libc::pollfd { fd: self.conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: self.wake_read.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: ime_fd, events: libc::POLLIN, revents: 0 },
            ];
            // SAFETY: valid pollfds (a negative fd is ignored by poll).
            let r = unsafe { libc::poll(fds.as_mut_ptr(), 3, timeout_ms) };
            if r == 0 {
                return;
            }
            if fds[1].revents & libc::POLLIN != 0 {
                let mut buf = [0u8; 64];
                // SAFETY: reads into a local buffer from our own non-blocking pipe.
                while unsafe { libc::read(self.wake_read.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len()) } > 0 {}
                // Events that arrived together are still handled on the next call.
                return;
            }
        }
    }

    fn clipboard_write(&self, items: &[crate::ClipboardItem]) -> bool {
        self.clip_write(items)
    }

    fn clipboard_read(&self, mime: &str) -> Option<Vec<u8>> {
        self.clip_read(mime)
    }

    fn clipboard_formats(&self) -> Vec<String> {
        self.clip_formats()
    }

    fn wake_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        let fd = self.wake_write.clone();
        Arc::new(move || {
            // SAFETY: writes one byte to our own pipe; a full pipe already wakes the loop.
            unsafe {
                libc::write(fd.as_raw_fd(), [1u8].as_ptr() as *const _, 1);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xsettings_dpi_and_double_click() {
        // LSB first, serial 1, two settings: Xft/DPI = 120 * 1024, Net/DoubleClickTime = 250.
        let mut d = vec![0u8, 0, 0, 0];
        d.extend_from_slice(&1u32.to_le_bytes());
        d.extend_from_slice(&3u32.to_le_bytes());
        let mut int = |name: &str, v: i32| {
            d.push(0);
            d.push(0);
            d.extend_from_slice(&(name.len() as u16).to_le_bytes());
            d.extend_from_slice(name.as_bytes());
            while d.len() % 4 != 0 {
                d.push(0);
            }
            d.extend_from_slice(&0u32.to_le_bytes());
            d.extend_from_slice(&v.to_le_bytes());
        };
        int("Xft/DPI", 120 * 1024);
        // A string setting in between.
        d.push(1);
        d.push(0);
        d.extend_from_slice(&(13u16).to_le_bytes());
        d.extend_from_slice(b"Net/ThemeName\0\0\0");
        d.extend_from_slice(&0u32.to_le_bytes());
        d.extend_from_slice(&(5u32).to_le_bytes());
        d.extend_from_slice(b"Yaru-\0\0\0");
        let mut int2 = |name: &str, v: i32| {
            d.push(0);
            d.push(0);
            d.extend_from_slice(&(name.len() as u16).to_le_bytes());
            d.extend_from_slice(name.as_bytes());
            while d.len() % 4 != 0 {
                d.push(0);
            }
            d.extend_from_slice(&0u32.to_le_bytes());
            d.extend_from_slice(&v.to_le_bytes());
        };
        int2("Net/DoubleClickTime", 250);
        let s = parse_xsettings(&d);
        assert_eq!(s, XSettings { dpi: Some(120.0), double_click_ms: Some(250) });
    }
}
