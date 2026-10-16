//! The Win32 backend: top-level windows without the standard frame (`WM_NCCALCSIZE`), the page's
//! title bar answering `WM_NCHITTEST` (so moving, Aero Snap, double-click maximise and the system
//! menu are the system's own), owned popups that never take activation, `EnableWindow` modality,
//! IMM32 composition as pre-edit events, GDI presentation (`SetDIBitsToDevice`) of the CPU frame.
//!
//! The window procedure only queues [`Event`]s; [`Backend::wait`] pumps messages and returns them.
//! While Windows runs its own move/size loop (`DefWindowProc` does not return until the mouse is
//! released), `WM_SIZE`/`WM_PAINT` are handed to the live pump so the content follows the frame.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, EndPaint, GetDC, GetMonitorInfoW, MonitorFromWindow, ReleaseDC, SetDIBitsToDevice, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HDC, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::Ime::{
    ImmAssociateContextEx, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, ImmSetCandidateWindow, ImmSetCompositionWindow, CANDIDATEFORM,
    CFS_EXCLUDE, CFS_POINT, COMPOSITIONFORM, GCS_COMPSTR, GCS_CURSORPOS, GCS_RESULTSTR, IACE_DEFAULT, IME_COMPOSITION_STRING, ISC_SHOWUICOMPOSITIONWINDOW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetDoubleClickTime, IsWindowEnabled, GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::{chrome_hit, place_popup, Backend, Capabilities, Chrome, ChromeHit, Cursor, Edge, Event, Modifiers, MouseButton, PopupSpec, RectD, WindowId, WindowSpec};

const WM_KUBUNO_WAKE: u32 = WM_APP + 1;
const WM_MOUSELEAVE_: u32 = 0x02A3;
const CLASS_TOP: PCWSTR = w!("KubunoPlatformWindow");
const CLASS_POPUP: PCWSTR = w!("KubunoPlatformPopup");
const CLASS_WAKE: PCWSTR = w!("KubunoPlatformWake");

struct Win {
    hwnd: HWND,
    popup: bool,
    resizable: bool,
    min: (f32, f32),
    chrome: RefCell<Chrome>,
    cursor: Cell<Cursor>,
    tracking: Cell<bool>,
    maximized: Cell<bool>,
    /// The last presented frame (BGRA, top-down), repainted on WM_PAINT without the app: a window
    /// under a modal dialog keeps its last frame.
    frame: RefCell<(u32, u32, Vec<u8>)>,
    ime_area: Cell<Option<RectD>>,
}

#[derive(Default)]
struct Shared {
    windows: RefCell<HashMap<WindowId, Rc<Win>>>,
    by_hwnd: RefCell<HashMap<isize, WindowId>>,
    queue: RefCell<VecDeque<Event>>,
    live: RefCell<Option<Rc<dyn Fn(&mut VecDeque<Event>)>>>,
    in_size_move: Cell<bool>,
}

thread_local! {
    static SHARED: RefCell<Option<Rc<Shared>>> = const { RefCell::new(None) };
}

fn shared() -> Option<Rc<Shared>> {
    SHARED.with(|s| s.borrow().clone())
}

pub struct Win32Backend {
    shared: Rc<Shared>,
    wake_hwnd: isize,
}

fn scale_of(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        1.0
    } else {
        dpi as f32 / 96.0
    }
}

fn lparam_xy(l: LPARAM) -> (i32, i32) {
    ((l.0 & 0xffff) as i16 as i32, ((l.0 >> 16) & 0xffff) as i16 as i32)
}

fn modifiers() -> Modifiers {
    let down = |vk: u16| unsafe { GetKeyState(vk as i32) } < 0;
    Modifiers { shift: down(VK_SHIFT.0), ctrl: down(VK_CONTROL.0), alt: down(VK_MENU.0), meta: down(VK_LWIN.0) || down(VK_RWIN.0) }
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    ((rc.right - rc.left).max(0) as u32, (rc.bottom - rc.top).max(0) as u32)
}

/// The monitor's work area in screen pixels.
fn work_area(hwnd: HWND) -> RECT {
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let _ = GetMonitorInfoW(mon, &mut info);
    }
    info.rcWork
}

fn blit(hwnd: HWND, hdc: HDC, frame: &(u32, u32, Vec<u8>)) {
    let (w, h, ref bgra) = *frame;
    if w == 0 || h == 0 || bgra.len() < (w * h * 4) as usize {
        return;
    }
    let _ = hwnd;
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        SetDIBitsToDevice(hdc, 0, 0, w, h, 0, 0, 0, h, bgra.as_ptr() as *const _, &info, DIB_RGB_COLORS);
    }
}

impl Win32Backend {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let arrow = LoadCursorW(None, IDC_ARROW).map_err(|e| e.to_string())?;
            for (name, style) in [(CLASS_TOP, CS_HREDRAW | CS_VREDRAW), (CLASS_POPUP, CS_DROPSHADOW), (CLASS_WAKE, WNDCLASS_STYLES(0))] {
                let class = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style,
                    lpfnWndProc: Some(wndproc),
                    hInstance: instance.into(),
                    hCursor: arrow,
                    lpszClassName: name,
                    ..Default::default()
                };
                RegisterClassExW(&class);
            }
            let shared = Rc::new(Shared::default());
            SHARED.with(|s| *s.borrow_mut() = Some(shared.clone()));
            let wake = CreateWindowExW(WINDOW_EX_STYLE(0), CLASS_WAKE, w!(""), WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(instance.into()), None)
                .map_err(|e| e.to_string())?;
            Ok(Self { shared, wake_hwnd: wake.0 as isize })
        }
    }

    fn win(&self, id: WindowId) -> Option<Rc<Win>> {
        self.shared.windows.borrow().get(&id).cloned()
    }

    fn register(&self, id: WindowId, win: Win) -> Rc<Win> {
        let win = Rc::new(win);
        self.shared.by_hwnd.borrow_mut().insert(win.hwnd.0 as isize, id);
        self.shared.windows.borrow_mut().insert(id, win.clone());
        win
    }

    fn configured(&self, id: WindowId, hwnd: HWND) {
        let (w, h) = client_size(hwnd);
        self.shared.queue.borrow_mut().push_back(Event::Configured { window: id, width: w, height: h, scale: scale_of(hwnd) });
    }
}

impl Backend for Win32Backend {
    fn name(&self) -> &'static str {
        "win32"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { native_hit_test: true, native_popup_grab: false, popup_positioning: true, owned_windows: true, os_modal: true }
    }

    fn create_window(&self, id: WindowId, spec: &WindowSpec) -> Result<(), String> {
        let owner = spec.owner.and_then(|o| self.win(o)).map(|w| w.hwnd);
        let mut style = WS_OVERLAPPEDWINDOW;
        if !spec.resizable {
            style &= !(WS_THICKFRAME | WS_MAXIMIZEBOX);
            // Keep a frame (and thus the DWM shadow) without making the border resizable.
            style |= WS_DLGFRAME;
        }
        let title: Vec<u16> = spec.title.encode_utf16().chain(std::iter::once(0)).collect();
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CLASS_TOP,
                PCWSTR(title.as_ptr()),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                100,
                100,
                owner,
                None,
                GetModuleHandleW(None).ok().map(|m| m.into()),
                None,
            )
        }
        .map_err(|e| e.to_string())?;
        self.register(
            id,
            Win {
                hwnd,
                popup: false,
                resizable: spec.resizable,
                min: (spec.min_width, spec.min_height),
                chrome: RefCell::new(Chrome::default()),
                cursor: Cell::new(Cursor::Arrow),
                tracking: Cell::new(false),
                maximized: Cell::new(false),
                frame: RefCell::new((0, 0, Vec::new())),
                ime_area: Cell::new(None),
            },
        );
        unsafe {
            // The shadow and snap animations stay the system's: one DIP of frame extended.
            let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 1, cyBottomHeight: 0 });
            let pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, std::mem::size_of_val(&pref) as u32);
            let s = scale_of(hwnd);
            let (w, h) = ((spec.width * s).round() as i32, (spec.height * s).round() as i32);
            // Centre on the owner, else on the work area.
            let (x, y) = match owner {
                Some(o) => {
                    let mut rc = RECT::default();
                    let _ = GetWindowRect(o, &mut rc);
                    ((rc.left + rc.right - w) / 2, (rc.top + rc.bottom - h) / 2)
                }
                None => {
                    let wa = work_area(hwnd);
                    ((wa.left + wa.right - w) / 2, (wa.top + wa.bottom - h) / 2)
                }
            };
            // SWP_FRAMECHANGED: WM_NCCALCSIZE runs again with the frame removed.
            let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_FRAMECHANGED);
            let _ = ShowWindow(hwnd, SW_SHOW);
            // Best effort: Windows only grants it when this process may take the foreground.
            let _ = SetForegroundWindow(hwnd);
        }
        self.configured(id, hwnd);
        Ok(())
    }

    fn create_popup(&self, id: WindowId, spec: &PopupSpec) -> Result<(), String> {
        let parent = self.win(spec.parent).ok_or("no parent window")?;
        let s = scale_of(parent.hwnd);
        let mut origin = POINT { x: 0, y: 0 };
        let _ = unsafe { ClientToScreen(parent.hwnd, &mut origin) };
        let wa = work_area(parent.hwnd);
        let work = RectD::new(wa.left as f32 / s, wa.top as f32 / s, (wa.right - wa.left) as f32 / s, (wa.bottom - wa.top) as f32 / s);
        let (ox, oy) = (origin.x as f32 / s, origin.y as f32 / s);
        let (x, y) = place_popup(spec.anchor.offset(ox, oy), spec.width, spec.height, spec.placement, work);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                CLASS_POPUP,
                w!(""),
                WS_POPUP,
                (x * s).round() as i32,
                (y * s).round() as i32,
                (spec.width * s).round() as i32,
                (spec.height * s).round() as i32,
                Some(parent.hwnd),
                None,
                GetModuleHandleW(None).ok().map(|m| m.into()),
                None,
            )
        }
        .map_err(|e| e.to_string())?;
        self.register(
            id,
            Win {
                hwnd,
                popup: true,
                resizable: false,
                min: (0.0, 0.0),
                chrome: RefCell::new(Chrome::default()),
                cursor: Cell::new(Cursor::Arrow),
                tracking: Cell::new(false),
                maximized: Cell::new(false),
                frame: RefCell::new((0, 0, Vec::new())),
                ime_area: Cell::new(None),
            },
        );
        unsafe {
            let pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, std::mem::size_of_val(&pref) as u32);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        self.shared.queue.borrow_mut().push_back(Event::PopupPlaced { window: id, x: x - ox, y: y - oy });
        self.configured(id, hwnd);
        Ok(())
    }

    fn destroy(&self, id: WindowId) {
        let win = self.shared.windows.borrow_mut().remove(&id);
        if let Some(win) = win {
            self.shared.by_hwnd.borrow_mut().remove(&(win.hwnd.0 as isize));
            unsafe {
                // A closing dialog hands the activation back to its (re-enabled) owner; otherwise
                // Windows may activate another application's window.
                if !win.popup && GetForegroundWindow() == win.hwnd {
                    if let Ok(owner) = GetWindow(win.hwnd, GW_OWNER) {
                        if !owner.is_invalid() && IsWindowEnabled(owner).as_bool() {
                            let _ = SetForegroundWindow(owner);
                        }
                    }
                }
                let _ = DestroyWindow(win.hwnd);
            }
        }
    }

    fn present(&self, id: WindowId, width: u32, height: u32, rgba: &[u8]) {
        let Some(win) = self.win(id) else { return };
        {
            let mut frame = win.frame.borrow_mut();
            frame.0 = width;
            frame.1 = height;
            frame.2.resize(rgba.len(), 0);
            for (d, s) in frame.2.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            }
        }
        unsafe {
            let hdc = GetDC(Some(win.hwnd));
            blit(win.hwnd, hdc, &win.frame.borrow());
            ReleaseDC(Some(win.hwnd), hdc);
        }
    }

    fn set_title(&self, id: WindowId, title: &str) {
        if let Some(win) = self.win(id) {
            let t: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let _ = unsafe { SetWindowTextW(win.hwnd, PCWSTR(t.as_ptr())) };
        }
    }

    fn begin_move(&self, id: WindowId) {
        if let Some(win) = self.win(id) {
            unsafe {
                let _ = ReleaseCapture();
                let _ = PostMessageW(Some(win.hwnd), WM_SYSCOMMAND, WPARAM((SC_MOVE | 2) as usize), LPARAM(0));
            }
        }
    }

    fn begin_resize(&self, id: WindowId, edge: Edge) {
        let wmsz = match edge {
            Edge::Left => 1,
            Edge::Right => 2,
            Edge::Top => 3,
            Edge::TopLeft => 4,
            Edge::TopRight => 5,
            Edge::Bottom => 6,
            Edge::BottomLeft => 7,
            Edge::BottomRight => 8,
        };
        if let Some(win) = self.win(id) {
            unsafe {
                let _ = ReleaseCapture();
                let _ = PostMessageW(Some(win.hwnd), WM_SYSCOMMAND, WPARAM((SC_SIZE + wmsz) as usize), LPARAM(0));
            }
        }
    }

    fn set_maximized(&self, id: WindowId, maximized: bool) {
        if let Some(win) = self.win(id) {
            let _ = unsafe { ShowWindow(win.hwnd, if maximized { SW_MAXIMIZE } else { SW_RESTORE }) };
        }
    }

    fn is_maximized(&self, id: WindowId) -> bool {
        self.win(id).is_some_and(|w| unsafe { IsZoomed(w.hwnd) }.as_bool())
    }

    fn minimize(&self, id: WindowId) {
        if let Some(win) = self.win(id) {
            let _ = unsafe { ShowWindow(win.hwnd, SW_MINIMIZE) };
        }
    }

    fn show_window_menu(&self, id: WindowId, x: f32, y: f32) {
        let Some(win) = self.win(id) else { return };
        let s = scale_of(win.hwnd);
        let mut pt = POINT { x: (x * s) as i32, y: (y * s) as i32 };
        unsafe {
            let _ = ClientToScreen(win.hwnd, &mut pt);
            let menu = GetSystemMenu(win.hwnd, false);
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, Some(0), win.hwnd, None);
            if cmd.0 != 0 {
                let _ = PostMessageW(Some(win.hwnd), WM_SYSCOMMAND, WPARAM(cmd.0 as usize), LPARAM(0));
            }
        }
    }

    fn set_enabled(&self, id: WindowId, enabled: bool) {
        if let Some(win) = self.win(id) {
            let _ = unsafe { EnableWindow(win.hwnd, enabled) };
        }
    }

    fn set_cursor(&self, id: WindowId, cursor: Cursor) {
        if let Some(win) = self.win(id) {
            win.cursor.set(cursor);
            apply_cursor(cursor);
        }
    }

    fn set_ime_area(&self, id: WindowId, area: Option<RectD>) {
        let Some(win) = self.win(id) else { return };
        let was = win.ime_area.replace(area);
        unsafe {
            match (was, area) {
                (None, Some(_)) => {
                    let _ = ImmAssociateContextEx(win.hwnd, Default::default(), IACE_DEFAULT);
                }
                (Some(_), None) => {
                    let _ = ImmAssociateContextEx(win.hwnd, Default::default(), 0);
                }
                _ => {}
            }
        }
        if let Some(a) = area {
            place_ime(win.hwnd, a);
        }
    }

    fn set_chrome(&self, id: WindowId, chrome: &Chrome) {
        if let Some(win) = self.win(id) {
            *win.chrome.borrow_mut() = chrome.clone();
        }
    }

    fn double_click_time(&self) -> Duration {
        Duration::from_millis(unsafe { GetDoubleClickTime() } as u64)
    }

    fn wait(&self, deadline: Option<Instant>, out: &mut VecDeque<Event>) {
        loop {
            let mut msg = MSG::default();
            // No borrow is held across DispatchMessage: the window procedure re-enters `Shared`.
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if msg.message == WM_KUBUNO_WAKE {
                    break;
                }
            }
            let woke = msg.message == WM_KUBUNO_WAKE;
            out.extend(self.shared.queue.borrow_mut().drain(..));
            if !out.is_empty() || woke {
                return;
            }
            let timeout = match deadline {
                Some(d) => {
                    let now = Instant::now();
                    if d <= now {
                        return;
                    }
                    (d - now).as_millis().min(u32::MAX as u128 - 1) as u32
                }
                None => u32::MAX, // INFINITE
            };
            let r = unsafe { MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
            if r.0 == 258 {
                // WAIT_TIMEOUT
                return;
            }
        }
    }

    fn wake_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        let hwnd = self.wake_hwnd;
        Arc::new(move || unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_KUBUNO_WAKE, WPARAM(0), LPARAM(0));
        })
    }

    fn set_live_pump(&self, pump: Rc<dyn Fn(&mut VecDeque<Event>)>) {
        *self.shared.live.borrow_mut() = Some(pump);
    }
}

fn apply_cursor(cursor: Cursor) {
    let id = match cursor {
        Cursor::Arrow => IDC_ARROW,
        Cursor::IBeam => IDC_IBEAM,
        Cursor::Hand => IDC_HAND,
        Cursor::SizeNS => IDC_SIZENS,
        Cursor::SizeWE => IDC_SIZEWE,
        Cursor::SizeNWSE => IDC_SIZENWSE,
        Cursor::SizeNESW => IDC_SIZENESW,
        Cursor::Move => IDC_SIZEALL,
        Cursor::Wait => IDC_WAIT,
    };
    unsafe {
        if let Ok(c) = LoadCursorW(None, id) {
            SetCursor(Some(c));
        }
    }
}

/// Puts the IME's composition and candidate windows at the caret.
fn place_ime(hwnd: HWND, a: RectD) {
    let s = scale_of(hwnd);
    unsafe {
        let himc = ImmGetContext(hwnd);
        if himc.is_invalid() {
            return;
        }
        let pt = POINT { x: (a.x * s) as i32, y: (a.y * s) as i32 };
        let area = RECT { left: pt.x, top: pt.y, right: pt.x + (a.w * s).max(1.0) as i32, bottom: pt.y + (a.h * s) as i32 };
        let comp = COMPOSITIONFORM { dwStyle: CFS_POINT, ptCurrentPos: pt, rcArea: area };
        let _ = ImmSetCompositionWindow(himc, &comp);
        let cand = CANDIDATEFORM { dwIndex: 0, dwStyle: CFS_EXCLUDE, ptCurrentPos: POINT { x: pt.x, y: area.bottom }, rcArea: area };
        let _ = ImmSetCandidateWindow(himc, &cand);
        let _ = ImmReleaseContext(hwnd, himc);
    }
}

fn composition_string(hwnd: HWND, kind: IME_COMPOSITION_STRING) -> Option<String> {
    unsafe {
        let himc = ImmGetContext(hwnd);
        if himc.is_invalid() {
            return None;
        }
        let bytes = ImmGetCompositionStringW(himc, kind, None, 0);
        let s = if bytes > 0 {
            let mut buf = vec![0u16; bytes as usize / 2];
            ImmGetCompositionStringW(himc, kind, Some(buf.as_mut_ptr() as *mut _), bytes as u32);
            Some(String::from_utf16_lossy(&buf))
        } else {
            Some(String::new())
        };
        let _ = ImmReleaseContext(hwnd, himc);
        s
    }
}

fn composition_cursor(hwnd: HWND, text: &str) -> Option<usize> {
    unsafe {
        let himc = ImmGetContext(hwnd);
        if himc.is_invalid() {
            return None;
        }
        let pos = ImmGetCompositionStringW(himc, GCS_CURSORPOS, None, 0);
        let _ = ImmReleaseContext(hwnd, himc);
        // UTF-16 units to a byte offset.
        let mut units = 0;
        for (i, c) in text.char_indices() {
            if units >= pos.max(0) as usize {
                return Some(i);
            }
            units += c.len_utf16();
        }
        Some(text.len())
    }
}

thread_local! {
    /// High surrogate of a WM_CHAR pair waiting for its low half.
    static HIGH_SURROGATE: Cell<Option<u16>> = const { Cell::new(None) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(sh) = shared() else { return DefWindowProcW(hwnd, msg, wparam, lparam) };
    let id = sh.by_hwnd.borrow().get(&(hwnd.0 as isize)).copied();
    let win = id.and_then(|id| sh.windows.borrow().get(&id).cloned());
    let (Some(id), Some(win)) = (id, win) else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    let push = |e: Event| sh.queue.borrow_mut().push_back(e);
    let live = || {
        if sh.in_size_move.get() {
            let pump = sh.live.borrow().clone();
            if let Some(pump) = pump {
                let mut events: VecDeque<Event> = sh.queue.borrow_mut().drain(..).collect();
                pump(&mut events);
                sh.queue.borrow_mut().extend(events);
            }
        }
    };
    let s = scale_of(hwnd);
    let pos = || {
        let (x, y) = lparam_xy(lparam);
        (x as f32 / s, y as f32 / s)
    };
    match msg {
        WM_NCCALCSIZE if wparam.0 != 0 && !win.popup => {
            // The whole window is client area; maximised, the frame that hangs off the monitor
            // is cut so the content is not clipped.
            if IsZoomed(hwnd).as_bool() {
                let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                let dpi = GetDpiForWindow(hwnd);
                let frame = GetSystemMetricsForDpi(SM_CXFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                params.rgrc[0].left += frame;
                params.rgrc[0].right -= frame;
                params.rgrc[0].top += frame;
                params.rgrc[0].bottom -= frame;
            }
            LRESULT(0)
        }
        WM_NCHITTEST if !win.popup => {
            let mut pt = POINT { x: lparam_xy(lparam).0, y: lparam_xy(lparam).1 };
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            let (cw, ch) = client_size(hwnd);
            let chrome = win.chrome.borrow().clone();
            let hit = chrome_hit(&chrome, cw as f32 / s, ch as f32 / s, pt.x as f32 / s, pt.y as f32 / s, win.resizable, IsZoomed(hwnd).as_bool());
            LRESULT(match hit {
                ChromeHit::Client => HTCLIENT,
                ChromeHit::Caption => HTCAPTION,
                ChromeHit::Border(e) => match e {
                    Edge::Top => HTTOP,
                    Edge::Bottom => HTBOTTOM,
                    Edge::Left => HTLEFT,
                    Edge::Right => HTRIGHT,
                    Edge::TopLeft => HTTOPLEFT,
                    Edge::TopRight => HTTOPRIGHT,
                    Edge::BottomLeft => HTBOTTOMLEFT,
                    Edge::BottomRight => HTBOTTOMRIGHT,
                },
            } as isize)
        }
        WM_MOUSEACTIVATE if win.popup => LRESULT(MA_NOACTIVATE as isize),
        WM_GETMINMAXINFO => {
            let info = &mut *(lparam.0 as *mut MINMAXINFO);
            info.ptMinTrackSize.x = (win.min.0 * s) as i32;
            info.ptMinTrackSize.y = (win.min.1 * s) as i32;
            LRESULT(0)
        }
        WM_SIZE => {
            let (w, h) = ((lparam.0 & 0xffff) as u32, ((lparam.0 >> 16) & 0xffff) as u32);
            let m = wparam.0 as u32 == SIZE_MAXIMIZED;
            if wparam.0 as u32 != SIZE_MINIMIZED {
                if m != win.maximized.get() {
                    win.maximized.set(m);
                    push(Event::Maximized { window: id, maximized: m });
                }
                push(Event::Configured { window: id, width: w, height: h, scale: s });
                live();
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let rc = &*(lparam.0 as *const RECT);
            let _ = SetWindowPos(hwnd, None, rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top, SWP_NOZORDER | SWP_NOACTIVATE);
            let (w, h) = client_size(hwnd);
            push(Event::Configured { window: id, width: w, height: h, scale: (wparam.0 & 0xffff) as f32 / 96.0 });
            LRESULT(0)
        }
        WM_ENTERSIZEMOVE => {
            sh.in_size_move.set(true);
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            sh.in_size_move.set(false);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            blit(hwnd, hdc, &win.frame.borrow());
            let _ = EndPaint(hwnd, &ps);
            if win.frame.borrow().0 == 0 {
                push(Event::Redraw { window: id });
            }
            live();
            LRESULT(0)
        }
        WM_CLOSE => {
            push(Event::CloseRequested { window: id });
            LRESULT(0)
        }
        WM_ACTIVATE => {
            push(Event::Focus { window: id, focused: (wparam.0 & 0xffff) != 0 });
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETCURSOR => {
            if (lparam.0 & 0xffff) as u32 == HTCLIENT {
                apply_cursor(win.cursor.get());
                LRESULT(1)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_MOUSEMOVE => {
            if !win.tracking.get() {
                let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut tme);
                win.tracking.set(true);
            }
            let (x, y) = pos();
            push(Event::PointerMove { window: id, x, y });
            LRESULT(0)
        }
        WM_MOUSELEAVE_ => {
            win.tracking.set(false);
            push(Event::PointerLeave { window: id });
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONDBLCLK | WM_MBUTTONDOWN | WM_MBUTTONDBLCLK | WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
            let button = match msg {
                WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP => MouseButton::Left,
                WM_RBUTTONDOWN | WM_RBUTTONDBLCLK | WM_RBUTTONUP => MouseButton::Right,
                _ => MouseButton::Middle,
            };
            let pressed = !matches!(msg, WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP);
            if pressed {
                SetCapture(hwnd);
            } else {
                let _ = ReleaseCapture();
            }
            let (x, y) = pos();
            push(Event::PointerButton { window: id, x, y, button, pressed, clicks: 1 });
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xffff) as i16 as f32 / 120.0 * 100.0;
            let (dx, dy) = if msg == WM_MOUSEWHEEL { (0.0, delta) } else { (delta, 0.0) };
            push(Event::Wheel { window: id, dx, dy });
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            push(Event::Key { window: id, vk: wparam.0 as u16, pressed, repeat: pressed && (lparam.0 >> 30) & 1 == 1, mods: modifiers() });
            if matches!(msg, WM_SYSKEYDOWN | WM_SYSKEYUP) {
                // Alt+F4, Alt+Space and the menu keys stay the system's.
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            LRESULT(0)
        }
        WM_CHAR => {
            let unit = wparam.0 as u16;
            let text = if (0xD800..0xDC00).contains(&unit) {
                HIGH_SURROGATE.with(|h| h.set(Some(unit)));
                None
            } else if (0xDC00..0xE000).contains(&unit) {
                HIGH_SURROGATE.with(|h| h.take()).map(|hi| String::from_utf16_lossy(&[hi, unit]))
            } else {
                char::from_u32(unit as u32).filter(|c| !c.is_control()).map(|c| c.to_string())
            };
            if let Some(text) = text {
                push(Event::Text { window: id, text });
            }
            LRESULT(0)
        }
        WM_IME_SETCONTEXT => {
            // The application draws the composition string itself.
            let l = LPARAM(lparam.0 & !(ISC_SHOWUICOMPOSITIONWINDOW as isize));
            DefWindowProcW(hwnd, msg, wparam, l)
        }
        WM_IME_STARTCOMPOSITION => {
            if let Some(a) = win.ime_area.get() {
                place_ime(hwnd, a);
            }
            LRESULT(0)
        }
        WM_IME_COMPOSITION => {
            let flags = lparam.0 as u32;
            if flags & GCS_RESULTSTR.0 != 0 {
                if let Some(t) = composition_string(hwnd, GCS_RESULTSTR) {
                    push(Event::Preedit { window: id, text: String::new(), cursor: None });
                    if !t.is_empty() {
                        push(Event::Text { window: id, text: t });
                    }
                }
            }
            if flags & GCS_COMPSTR.0 != 0 {
                if let Some(t) = composition_string(hwnd, GCS_COMPSTR) {
                    let cursor = composition_cursor(hwnd, &t);
                    push(Event::Preedit { window: id, text: t, cursor });
                }
            }
            if let Some(a) = win.ime_area.get() {
                place_ime(hwnd, a);
            }
            LRESULT(0)
        }
        WM_IME_ENDCOMPOSITION => {
            push(Event::Preedit { window: id, text: String::new(), cursor: None });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
