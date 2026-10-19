//! A minimal IBus client: the IBus input-context protocol over a small synchronous D-Bus client
//! of its own (no D-Bus library, no runtime, no thread).
//!
//! IBus is what GNOME on Xorg runs (and what GTK and Qt talk to on X11); Fcitx 5 serves the same
//! protocol through its IBus frontend. The X11 backend creates one input context, gives it the
//! focus while a window with an IME area has the keyboard focus, hands it every key event
//! (`ProcessKeyEvent`, synchronous: the answer says whether the IME consumed the key) and turns
//! its signals into pre-edit and commit events. Signals that arrive before the reply of a call are
//! queued in arrival order, so a commit always comes before the key that followed it.
//!
//! The D-Bus part is the subset IBus needs: EXTERNAL authentication, method calls with basic
//! arguments, replies and signals, and a generic skipper for values whose types are only known
//! from their signature (the `IBusText` / `IBusAttrList` serialisations inside variants).

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const DBUS_SERVICE: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const IBUS_SERVICE: &str = "org.freedesktop.IBus";
const IBUS_PATH: &str = "/org/freedesktop/IBus";
const IC_IFACE: &str = "org.freedesktop.IBus.InputContext";

/// Capability bits of an input context (`IBusCapabilite`): the client draws the pre-edit
/// itself and reports focus changes; the candidate list stays the IME's own window.
const CAP_PREEDIT_TEXT: u32 = 1 << 0;
const CAP_FOCUS: u32 = 1 << 3;
/// The key-release bit of `ProcessKeyEvent`'s state (`IBUS_RELEASE_MASK`).
pub const RELEASE_MASK: u32 = 1 << 30;

const METHOD_CALL: u8 = 1;
const METHOD_RETURN: u8 = 2;
const ERROR: u8 = 3;
const SIGNAL: u8 = 4;
const NO_REPLY_EXPECTED: u8 = 1;

/// How long a synchronous call may take before the key is handled without the IME. It bounds the
/// handshake at connect time too, so a daemon that accepts but does not answer cannot stall
/// start-up for long.
const CALL_TIMEOUT: Duration = Duration::from_millis(600);

/// What the input context tells the application.
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    /// Text to insert (a composition finished, a dead key resolved, a candidate picked).
    Commit(String),
    /// The composition string, its caret in characters, and whether it is shown.
    Preedit { text: String, cursor_chars: u32, visible: bool },
    ShowPreedit,
    HidePreedit,
    /// A key the IME hands back to the application (keysym, evdev code, state).
    ForwardKey { keyval: u32, keycode: u32, state: u32 },
}

/// One D-Bus message as far as this client reads it.
struct Message {
    kind: u8,
    reply_serial: u32,
    interface: String,
    member: String,
    signature: String,
    body: Vec<u8>,
    big_endian: bool,
}

/// A connection to the IBus daemon with one input context.
pub struct IBus {
    stream: UnixStream,
    serial: u32,
    input: Vec<u8>,
    ic: String,
    signals: VecDeque<Signal>,
    /// The bus address, for the log.
    pub address: String,
    dead: bool,
}

// ---------------------------------------------------------------------------------------------
// Address discovery
// ---------------------------------------------------------------------------------------------

/// The IBus bus address: `IBUS_ADDRESS`, else the file the daemon writes for this display
/// (`$XDG_CONFIG_HOME/ibus/bus/<machine-id>-<host>-<display>`, the lookup of `ibus_get_address`),
/// provided the daemon it names is alive.
fn bus_address() -> Result<String, String> {
    if let Ok(a) = std::env::var("IBUS_ADDRESS") {
        if !a.is_empty() {
            return Ok(a);
        }
    }
    let machine = ["/var/lib/dbus/machine-id", "/etc/machine-id"]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or("no machine id")?;
    let display = std::env::var("DISPLAY").map_err(|_| "DISPLAY is not set")?;
    let (host, rest) = display.split_once(':').ok_or("malformed DISPLAY")?;
    let host = if host.is_empty() { "unix" } else { host };
    let number = rest.split('.').next().unwrap_or("0");
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".config")))
        .ok_or("no config directory")?;
    let path = config.join("ibus").join("bus").join(format!("{machine}-{host}-{number}"));
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut address = None;
    let mut pid = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("IBUS_ADDRESS=") {
            address = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("IBUS_DAEMON_PID=") {
            pid = v.trim().parse::<i32>().ok();
        }
    }
    if let Some(pid) = pid {
        // SAFETY: signal 0 only checks that the process exists.
        if pid <= 0 || unsafe { libc::kill(pid, 0) } != 0 {
            return Err(format!("the IBus daemon {pid} named by {} is not running", path.display()));
        }
    }
    address.filter(|a| !a.is_empty()).ok_or_else(|| format!("no IBUS_ADDRESS in {}", path.display()))
}

/// Connects to the first usable `unix:` transport of a D-Bus address list, with a bounded,
/// non-blocking connect so a wedged daemon never hangs start-up (the connection then falls back
/// to the no-IME path).
fn connect_address(address: &str) -> Result<UnixStream, String> {
    let timeout = Duration::from_millis(300);
    let mut last = String::from("no unix transport in the address");
    for transport in address.split(';') {
        let Some(params) = transport.strip_prefix("unix:") else { continue };
        let mut path = None;
        let mut abstract_name = None;
        for kv in params.split(',') {
            match kv.split_once('=') {
                Some(("path", v)) => path = Some(unescape(v)),
                Some(("abstract", v)) => abstract_name = Some(unescape(v)),
                _ => {}
            }
        }
        let r = if let Some(p) = &path {
            super::connect_unix_bounded(p.as_bytes(), false, timeout)
        } else if let Some(name) = &abstract_name {
            super::connect_unix_bounded(name.as_bytes(), true, timeout)
        } else {
            continue;
        };
        match r {
            // The handshake does blocking reads with a read timeout: clear O_NONBLOCK first.
            Ok(s) => match s.set_nonblocking(false) {
                Ok(()) => return Ok(s),
                Err(e) => last = e.to_string(),
            },
            Err(e) => last = e.to_string(),
        }
    }
    Err(last)
}

/// D-Bus address values escape bytes as `%xx`.
fn unescape(v: &str) -> String {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(x) = u8::from_str_radix(&v[i + 1..i + 3], 16) {
                out.push(x);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------------------------
// Marshalling
// ---------------------------------------------------------------------------------------------

/// Little-endian D-Bus marshalling into a buffer whose offset 0 is 8-aligned in the message.
#[derive(Default)]
struct W {
    b: Vec<u8>,
}

impl W {
    fn pad(&mut self, align: usize) {
        while !self.b.len().is_multiple_of(align) {
            self.b.push(0);
        }
    }
    fn u8(&mut self, v: u8) {
        self.b.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.pad(4);
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.pad(4);
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.b.extend_from_slice(s.as_bytes());
        self.b.push(0);
    }
    fn sig(&mut self, s: &str) {
        self.u8(s.len() as u8);
        self.b.extend_from_slice(s.as_bytes());
        self.b.push(0);
    }
    /// A header field: struct (code, variant).
    fn field(&mut self, code: u8, ty: &str, value: &str) {
        self.pad(8);
        self.u8(code);
        self.sig(ty);
        if ty == "g" {
            self.sig(value);
        } else {
            self.str(value);
        }
    }
}

/// Reading of marshalled values, in either byte order.
struct R<'a> {
    b: &'a [u8],
    p: usize,
    be: bool,
}

impl<'a> R<'a> {
    fn align(&mut self, a: usize) {
        self.p = self.p.div_ceil(a) * a;
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.p..self.p.checked_add(n)?)?;
        self.p += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|s| s[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.align(4);
        let s: [u8; 4] = self.take(4)?.try_into().ok()?;
        Some(if self.be { u32::from_be_bytes(s) } else { u32::from_le_bytes(s) })
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        let s = self.take(n)?;
        self.p += 1;
        Some(String::from_utf8_lossy(s).into_owned())
    }
    fn sig(&mut self) -> Option<String> {
        let n = self.u8()? as usize;
        let s = self.take(n)?;
        self.p += 1;
        Some(String::from_utf8_lossy(s).into_owned())
    }

    /// Skips one complete value of the type starting at `sig[*i]`, advancing `*i` past it.
    fn skip(&mut self, sig: &[u8], i: &mut usize, depth: u32) -> Option<()> {
        if depth > 32 {
            return None;
        }
        let c = *sig.get(*i)?;
        *i += 1;
        match c {
            b'y' => self.p += 1,
            b'n' | b'q' => {
                self.align(2);
                self.p += 2;
            }
            b'b' | b'i' | b'u' | b'h' => {
                self.align(4);
                self.p += 4;
            }
            b'x' | b't' | b'd' => {
                self.align(8);
                self.p += 8;
            }
            b's' | b'o' => {
                self.str()?;
            }
            b'g' => {
                self.sig()?;
            }
            b'v' => {
                let s = self.sig()?;
                let mut j = 0;
                self.skip(s.as_bytes(), &mut j, depth + 1)?;
            }
            b'a' => {
                let n = self.u32()? as usize;
                self.align(type_alignment(*sig.get(*i)?));
                self.p = self.p.checked_add(n)?;
                *i = type_end(sig, *i)?;
            }
            b'(' | b'{' => {
                let close = if c == b'(' { b')' } else { b'}' };
                self.align(8);
                while *sig.get(*i)? != close {
                    self.skip(sig, i, depth + 1)?;
                }
                *i += 1;
            }
            _ => return None,
        }
        (self.p <= self.b.len()).then_some(())
    }
}

fn type_alignment(c: u8) -> usize {
    match c {
        b'y' | b'g' | b'v' => 1,
        b'n' | b'q' => 2,
        b'x' | b't' | b'd' | b'(' | b'{' => 8,
        _ => 4,
    }
}

/// The index after the complete type starting at `sig[i]`.
fn type_end(sig: &[u8], i: usize) -> Option<usize> {
    match *sig.get(i)? {
        b'a' => type_end(sig, i + 1),
        b'(' | b'{' => {
            let mut depth = 0i32;
            for (k, c) in sig.iter().enumerate().skip(i) {
                match c {
                    b'(' | b'{' => depth += 1,
                    b')' | b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(k + 1);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        _ => Some(i + 1),
    }
}

/// The text of a serialised `IBusText` (a variant holding `(sa{sv}sv)`), leaving the reader after
/// the variant.
fn ibus_text(r: &mut R<'_>) -> Option<String> {
    let s = r.sig()?;
    if !s.starts_with("(sa{sv}s") {
        let mut j = 0;
        r.skip(s.as_bytes(), &mut j, 0)?;
        return None;
    }
    r.align(8);
    let _type_name = r.str()?;
    let n = r.u32()? as usize;
    r.align(8);
    r.p = r.p.checked_add(n)?;
    let text = r.str()?;
    let attrs = r.sig()?;
    let mut j = 0;
    r.skip(attrs.as_bytes(), &mut j, 0)?;
    Some(text)
}

/// Parses one complete message at the start of `buf`; `Ok(None)` when more bytes are needed.
fn parse_message(buf: &[u8]) -> Result<Option<(Message, usize)>, String> {
    if buf.len() < 16 {
        return Ok(None);
    }
    let be = match buf[0] {
        b'l' => false,
        b'B' => true,
        other => return Err(format!("bad endianness byte {other}")),
    };
    let rd = |o: usize| {
        let s: [u8; 4] = [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]];
        if be {
            u32::from_be_bytes(s)
        } else {
            u32::from_le_bytes(s)
        }
    };
    let body_len = rd(4) as usize;
    let fields_len = rd(12) as usize;
    let header_end = (16 + fields_len).div_ceil(8) * 8;
    let total = header_end.checked_add(body_len).ok_or("message too large")?;
    if total > 64 << 20 {
        return Err("message too large".into());
    }
    if buf.len() < total {
        return Ok(None);
    }
    let mut msg = Message { kind: buf[1], reply_serial: 0, interface: String::new(), member: String::new(), signature: String::new(), body: Vec::new(), big_endian: be };
    let mut r = R { b: &buf[..16 + fields_len], p: 16, be };
    while r.p < 16 + fields_len {
        r.align(8);
        if r.p >= 16 + fields_len {
            break;
        }
        let code = r.u8().ok_or("truncated header")?;
        let ty = r.sig().ok_or("truncated header")?;
        match (code, ty.as_str()) {
            (2, "s") => msg.interface = r.str().ok_or("truncated header")?,
            (3, "s") => msg.member = r.str().ok_or("truncated header")?,
            (5, "u") => msg.reply_serial = r.u32().ok_or("truncated header")?,
            (8, "g") => msg.signature = r.sig().ok_or("truncated header")?,
            _ => {
                let mut j = 0;
                r.skip(ty.as_bytes(), &mut j, 0).ok_or("bad header field")?;
            }
        }
    }
    msg.body = buf[header_end..total].to_vec();
    Ok(Some((msg, total)))
}

// ---------------------------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------------------------

impl IBus {
    /// Connects to the IBus daemon of this session and creates the input context.
    pub fn connect() -> Result<Self, String> {
        let address = bus_address()?;
        let mut stream = connect_address(&address).map_err(|e| format!("{address}: {e}"))?;
        stream.set_read_timeout(Some(CALL_TIMEOUT)).map_err(|e| e.to_string())?;
        // SASL EXTERNAL with our uid, hex-encoded.
        // SAFETY: plain libc call without arguments.
        let uid = unsafe { libc::getuid() }.to_string();
        let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
        stream.write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes()).map_err(|e| e.to_string())?;
        let line = read_line(&mut stream)?;
        if !line.starts_with("OK ") {
            return Err(format!("authentication refused: {line}"));
        }
        stream.write_all(b"BEGIN\r\n").map_err(|e| e.to_string())?;
        stream.set_nonblocking(true).map_err(|e| e.to_string())?;
        let mut ib = IBus { stream, serial: 0, input: Vec::new(), ic: String::new(), signals: VecDeque::new(), address, dead: false };
        ib.call(DBUS_SERVICE, DBUS_PATH, "org.freedesktop.DBus", "Hello", "", &[])?;
        let mut w = W::default();
        w.str("Kubuno");
        let reply = ib.call(IBUS_SERVICE, IBUS_PATH, "org.freedesktop.IBus", "CreateInputContext", "s", &w.b)?;
        let mut r = R { b: &reply.body, p: 0, be: reply.big_endian };
        ib.ic = r.str().filter(|p| p.starts_with('/')).ok_or("CreateInputContext returned no path")?;
        // Signals of the input context: ibus-daemon addresses them to us; a shared bus (the
        // Fcitx 5 IBus frontend) needs the match rule.
        let mut w = W::default();
        w.str(&format!("type='signal',interface='{IC_IFACE}',path='{}'", ib.ic));
        ib.send(DBUS_SERVICE, DBUS_PATH, "org.freedesktop.DBus", "AddMatch", "s", &w.b, false)?;
        let mut w = W::default();
        w.u32(CAP_PREEDIT_TEXT | CAP_FOCUS);
        ib.ic_send("SetCapabilities", "u", &w.b)?;
        Ok(ib)
    }

    pub fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    /// The connection failed: the backend drops the client and handles keys itself.
    pub fn is_dead(&self) -> bool {
        self.dead
    }

    /// Hands a key to the IME: `Some(true)` when it consumed it. `keycode` is the evdev code (X
    /// keycode - 8), `state` the X modifier state, with [`RELEASE_MASK`] for a release.
    pub fn process_key(&mut self, keyval: u32, keycode: u32, state: u32) -> Option<bool> {
        let mut w = W::default();
        w.u32(keyval);
        w.u32(keycode);
        w.u32(state);
        let ic = self.ic.clone();
        match self.call(IBUS_SERVICE, &ic, IC_IFACE, "ProcessKeyEvent", "uuu", &w.b) {
            Ok(reply) => {
                let mut r = R { b: &reply.body, p: 0, be: reply.big_endian };
                r.u32().map(|v| v != 0)
            }
            Err(e) => {
                tracing::warn!("ibus: ProcessKeyEvent: {e}");
                None
            }
        }
    }

    pub fn focus_in(&mut self) {
        let _ = self.ic_send("FocusIn", "", &[]);
    }

    pub fn focus_out(&mut self) {
        let _ = self.ic_send("FocusOut", "", &[]);
    }

    /// Where the caret is, in root-window pixels: the IME's candidate window opens there.
    pub fn set_cursor_location(&mut self, x: i32, y: i32, w: i32, h: i32) {
        let mut m = W::default();
        m.i32(x);
        m.i32(y);
        m.i32(w);
        m.i32(h);
        let _ = self.ic_send("SetCursorLocation", "iiii", &m.b);
    }

    /// Reads what arrived without blocking (the backend polls [`IBus::fd`]).
    pub fn read_available(&mut self) {
        if let Err(e) = self.fill() {
            tracing::warn!("ibus: connection lost: {e}");
            self.dead = true;
        }
        if let Err(e) = self.parse_pending(None) {
            tracing::warn!("ibus: {e}");
            self.dead = true;
        }
    }

    /// The signals received so far, in order.
    pub fn take_signals(&mut self) -> impl Iterator<Item = Signal> + '_ {
        self.signals.drain(..)
    }

    fn ic_send(&mut self, member: &str, sig: &str, body: &[u8]) -> Result<(), String> {
        let ic = self.ic.clone();
        self.send(IBUS_SERVICE, &ic, IC_IFACE, member, sig, body, false).map(|_| ())
    }

    /// Sends a method call; returns its serial. `reply`: whether an answer is wanted.
    #[allow(clippy::too_many_arguments)]
    fn send(&mut self, dest: &str, path: &str, iface: &str, member: &str, sig: &str, body: &[u8], reply: bool) -> Result<u32, String> {
        if self.dead {
            return Err("connection lost".into());
        }
        self.serial = self.serial.wrapping_add(1).max(1);
        let mut h = W::default();
        h.u8(b'l');
        h.u8(METHOD_CALL);
        h.u8(if reply { 0 } else { NO_REPLY_EXPECTED });
        h.u8(1);
        h.u32(body.len() as u32);
        h.u32(self.serial);
        h.u32(0);
        let start = h.b.len();
        h.field(1, "o", path);
        h.field(2, "s", iface);
        h.field(3, "s", member);
        h.field(6, "s", dest);
        if !sig.is_empty() {
            h.field(8, "g", sig);
        }
        let len = (h.b.len() - start) as u32;
        h.b[12..16].copy_from_slice(&len.to_le_bytes());
        h.pad(8);
        h.b.extend_from_slice(body);
        if let Err(e) = self.write_all(&h.b) {
            self.dead = true;
            return Err(e);
        }
        Ok(self.serial)
    }

    /// A method call that waits for its reply (signals received meanwhile are queued).
    fn call(&mut self, dest: &str, path: &str, iface: &str, member: &str, sig: &str, body: &[u8]) -> Result<Message, String> {
        let serial = self.send(dest, path, iface, member, sig, body, true)?;
        let deadline = Instant::now() + CALL_TIMEOUT;
        loop {
            if let Some(reply) = self.parse_pending(Some(serial)).inspect_err(|_| self.dead = true)? {
                return if reply.kind == ERROR {
                    let mut r = R { b: &reply.body, p: 0, be: reply.big_endian };
                    Err(format!("{member}: error {}", r.str().unwrap_or_default()))
                } else {
                    Ok(reply)
                };
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("{member}: no reply within {} ms", CALL_TIMEOUT.as_millis()));
            }
            let mut fds = [libc::pollfd { fd: self.stream.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            let ms = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
            // SAFETY: one valid pollfd.
            unsafe { libc::poll(fds.as_mut_ptr(), 1, ms.max(1)) };
            self.fill().inspect_err(|_| self.dead = true)?;
        }
    }

    /// Reads all available bytes (non-blocking).
    fn fill(&mut self) -> Result<(), String> {
        let mut chunk = [0u8; 4096];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err("closed by the daemon".into()),
                Ok(n) => self.input.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    fn write_all(&mut self, mut data: &[u8]) -> Result<(), String> {
        let deadline = Instant::now() + CALL_TIMEOUT;
        while !data.is_empty() {
            match self.stream.write(data) {
                Ok(0) => return Err("closed by the daemon".into()),
                Ok(n) => data = &data[n..],
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err("the daemon does not read".into());
                    }
                    let mut fds = [libc::pollfd { fd: self.stream.as_raw_fd(), events: libc::POLLOUT, revents: 0 }];
                    // SAFETY: one valid pollfd.
                    unsafe { libc::poll(fds.as_mut_ptr(), 1, 50) };
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(())
    }

    /// Parses the complete messages received: signals are queued, the reply to `wanted` (if
    /// any) is returned, other replies are dropped.
    fn parse_pending(&mut self, wanted: Option<u32>) -> Result<Option<Message>, String> {
        let mut found = None;
        while found.is_none() {
            let Some((msg, used)) = parse_message(&self.input)? else { break };
            self.input.drain(..used);
            match msg.kind {
                SIGNAL if msg.interface == IC_IFACE => self.signal(&msg),
                METHOD_RETURN | ERROR if Some(msg.reply_serial) == wanted => found = Some(msg),
                _ => {}
            }
        }
        Ok(found)
    }

    fn signal(&mut self, msg: &Message) {
        let mut r = R { b: &msg.body, p: 0, be: msg.big_endian };
        let s = match msg.member.as_str() {
            "CommitText" if msg.signature == "v" => ibus_text(&mut r).map(Signal::Commit),
            "UpdatePreeditText" | "UpdatePreeditTextWithMode" if msg.signature.starts_with("vub") => {
                (|| {
                    let text = ibus_text(&mut r)?;
                    let cursor_chars = r.u32()?;
                    let visible = r.u32()? != 0;
                    Some(Signal::Preedit { text, cursor_chars, visible })
                })()
            }
            "ShowPreeditText" => Some(Signal::ShowPreedit),
            "HidePreeditText" => Some(Signal::HidePreedit),
            "ForwardKeyEvent" if msg.signature == "uuu" => (|| Some(Signal::ForwardKey { keyval: r.u32()?, keycode: r.u32()?, state: r.u32()? }))(),
            _ => None,
        };
        if let Some(s) = s {
            self.signals.push_back(s);
        }
    }
}

fn read_line(stream: &mut UnixStream) -> Result<String, String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\r\n") {
        match stream.read(&mut byte) {
            Ok(0) => return Err("closed during authentication".into()),
            Ok(_) => line.push(byte[0]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
        if line.len() > 512 {
            return Err("authentication line too long".into());
        }
    }
    Ok(String::from_utf8_lossy(&line).trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a signal message the way GDBus does (little-endian).
    fn signal(member: &str, sig: &str, body: &[u8]) -> Vec<u8> {
        let mut h = W::default();
        h.u8(b'l');
        h.u8(SIGNAL);
        h.u8(0);
        h.u8(1);
        h.u32(body.len() as u32);
        h.u32(7);
        h.u32(0);
        let start = h.b.len();
        h.field(1, "o", "/org/freedesktop/IBus/InputContext_1");
        h.field(2, "s", IC_IFACE);
        h.field(3, "s", member);
        h.field(8, "g", sig);
        let len = (h.b.len() - start) as u32;
        h.b[12..16].copy_from_slice(&len.to_le_bytes());
        h.pad(8);
        h.b.extend_from_slice(body);
        h.b
    }

    /// An `IBusText` variant with one underline attribute.
    fn text_variant(w: &mut W, text: &str) {
        w.sig("(sa{sv}sv)");
        w.pad(8);
        w.str("IBusText");
        w.u32(0); // empty a{sv}
        w.pad(8);
        w.str(text);
        w.sig("(sa{sv}av)");
        w.pad(8);
        w.str("IBusAttrList");
        w.u32(0);
        w.pad(8);
        // av with one IBusAttribute (sa{sv}uuuu).
        let len_at = w.b.len();
        w.u32(0);
        let start = w.b.len();
        w.sig("(sa{sv}uuuu)");
        w.pad(8);
        w.str("IBusAttribute");
        w.u32(0);
        w.pad(8);
        w.u32(1);
        w.u32(1);
        w.u32(0);
        w.u32(3);
        let n = (w.b.len() - start) as u32;
        w.b[len_at..len_at + 4].copy_from_slice(&n.to_le_bytes());
    }

    #[test]
    fn parses_commit_and_preedit() {
        let mut ib_signals = VecDeque::new();
        let mut body = W::default();
        text_variant(&mut body, "\u{65E5}\u{672C}");
        let commit = signal("CommitText", "v", &body.b);
        let mut body = W::default();
        text_variant(&mut body, "\u{306B}\u{307B}");
        body.u32(2);
        body.u32(1);
        let preedit = signal("UpdatePreeditText", "vub", &body.b);
        let mut stream = commit.clone();
        stream.extend_from_slice(&preedit);
        let mut used_total = 0;
        while let Some((msg, used)) = parse_message(&stream[used_total..]).expect("valid") {
            used_total += used;
            let mut r = R { b: &msg.body, p: 0, be: false };
            match msg.member.as_str() {
                "CommitText" => ib_signals.push_back(Signal::Commit(ibus_text(&mut r).expect("text"))),
                _ => {
                    let text = ibus_text(&mut r).expect("text");
                    ib_signals.push_back(Signal::Preedit { text, cursor_chars: r.u32().expect("u"), visible: r.u32().expect("b") != 0 });
                }
            }
        }
        assert_eq!(used_total, stream.len());
        assert_eq!(ib_signals.pop_front(), Some(Signal::Commit("\u{65E5}\u{672C}".into())));
        assert_eq!(ib_signals.pop_front(), Some(Signal::Preedit { text: "\u{306B}\u{307B}".into(), cursor_chars: 2, visible: true }));
        // An incomplete message waits for more bytes.
        assert!(parse_message(&commit[..commit.len() - 1]).expect("valid").is_none());
    }

    #[test]
    fn unescapes_addresses() {
        assert_eq!(unescape("/tmp/ibus%2dsocket"), "/tmp/ibus-socket");
        assert_eq!(type_end(b"a{sv}u", 0), Some(5));
        assert_eq!(type_end(b"(sa{sv}sv)b", 0), Some(10));
    }
}
