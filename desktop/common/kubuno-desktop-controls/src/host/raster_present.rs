//! A window painted by the portable renderer (the default; `KUBUNO_RENDERER=d2d` or
//! `host::prefer_direct2d` bring Direct2D back): the frame is rasterised on the CPU by
//! [`crate::raster::RasterPainter`], straight in the BGRA order Windows wants, into ONE buffer per
//! window, and only the tiles that changed since the last frame are rasterised and presented
//! (PORTABLE-DESKTOP.md 4.4 and M7).
//!
//! Three presenters:
//!
//! * **GDI** (the usual window, redirected by DWM): the buffer IS a DIB section; presenting is a
//!   `BitBlt` of the damaged rectangles into the window. No device, no swap chain, no GPU copy: the
//!   only full-frame memory of the process is the DIB.
//! * **Composition** (a floating panel or a host-rounded window, `WS_EX_NOREDIRECTIONBITMAP`, which
//!   need per-pixel transparency): the damaged rectangles are copied into a Direct2D bitmap kept
//!   between frames, then drawn into the window's swap chain.
//! * **Layered** ([`LayeredSurface`], a menu, a tooltip, a popover): the popup's own DIB section
//!   handed to its layered window with `UpdateLayeredWindowIndirect`; the system keeps the pixels.
//!
//! Everything else about the window (chrome, input) is unchanged.

use kubuno_desktop_raster::{Damage, IRect, RasterContext, Surface};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, ID2D1DeviceContext, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetClipBox, GetDC, ReleaseDC, SelectObject,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, SIMPLEREGION, SRCCOPY,
};

/// A top-down 32-bit DIB section selected into a memory DC.
struct Dib {
    bitmap: HBITMAP,
    dc: HDC,
    old: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
}

impl Dib {
    fn new(width: u32, height: u32) -> Option<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative: top-down rows, as the renderer writes them.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: a DIB section of the given size; `bits` receives its pixel memory, owned by the
        // bitmap until `DeleteObject`. The memory DC is ours and released in `Drop`.
        unsafe {
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                return None;
            }
            let dc = CreateCompatibleDC(None);
            let old = SelectObject(dc, bitmap.into());
            Some(Self { bitmap, dc, old, bits: bits.cast(), width, height })
        }
    }

    fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: the DIB's pixel memory is `width * height * 4` bytes (32 bpp rows need no padding),
        // alive as long as `self`; `&mut self` makes this the only access from Rust, and `GdiFlush`
        // (called before) guarantees GDI no longer reads it.
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.width as usize * self.height as usize * 4) }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        // SAFETY: undoes `new`: the bitmap is deselected before both GDI objects are deleted.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

/// The portable renderer's state for one window.
pub(super) struct RasterSurface {
    pub ctx: RasterContext,
    /// What the last frame rasterised (the tiles' hashes) and must present.
    pub damage: Damage,
    /// The window's frame for the GDI presenter.
    dib: Option<Dib>,
    /// The window's frame for the composition presenter (BGRA rows), and its uploaded copy.
    buffer: Vec<u8>,
    size: (u32, u32),
    bitmap: Option<(ID2D1Bitmap1, u32, u32, usize)>,
    /// Presents with GDI (see the module docs); decided when the renderer is built.
    pub gdi: bool,
    /// The whole frame must be presented (a new size, an exposed window), not only the damage.
    present_all: bool,
    /// The last frame's times (ms): from the page's paint to the end of the present, and the
    /// present alone.
    pub frame_ms: f64,
    pub present_ms: f64,
}

/// Whether windows paint with the portable renderer: the default. `KUBUNO_RENDERER=d2d` (or
/// `direct2d`) brings Direct2D back for this release, as does an application that asks for it
/// ([`super::prefer_direct2d`]) - the environment wins over the application.
pub(super) fn raster_wanted() -> bool {
    match std::env::var("KUBUNO_RENDERER").ok().map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if v == "d2d" || v == "direct2d" => false,
        Some(v) if v == "raster" || v == "portable" => true,
        _ => !super::direct2d_preferred(),
    }
}

impl RasterSurface {
    /// A surface unless the window paints with Direct2D (see [`raster_wanted`]).
    pub fn from_env() -> Option<Self> {
        raster_wanted().then(|| Self {
            ctx: RasterContext::new(),
            damage: Damage::new(),
            dib: None,
            buffer: Vec::new(),
            size: (0, 0),
            bitmap: None,
            gdi: false,
            present_all: true,
            frame_ms: 0.0,
            present_ms: 0.0,
        })
    }

    /// The next present shows the whole frame (the window was exposed, resized, recreated).
    pub fn present_everything(&mut self) {
        self.present_all = true;
    }

    /// Gives back the memory a hidden or minimised window does not need: the caches (the frame is
    /// kept, so showing the window again costs no full repaint).
    pub fn trim(&mut self) {
        self.ctx.trim();
    }

    /// The frame to paint, `w` x `h` device pixels (BGRA), the context and the damage tracking,
    /// borrowed together. A new size starts a new frame (everything is rasterised).
    pub fn frame(&mut self, w: u32, h: u32) -> Option<(&RasterContext, &mut Damage, Surface<'_>)> {
        let (w, h) = (w.max(1), h.max(1));
        if self.size != (w, h) || (self.gdi && self.dib.is_none()) || (!self.gdi && self.buffer.len() != w as usize * h as usize * 4) {
            self.size = (w, h);
            self.damage.invalidate();
            self.present_all = true;
            if self.gdi {
                self.dib = None;
                self.dib = Dib::new(w, h);
                self.buffer = Vec::new();
            } else {
                self.dib = None;
                self.buffer = vec![0; w as usize * h as usize * 4];
            }
        }
        let data: &mut [u8] = if self.gdi {
            // SAFETY: plain call; makes sure GDI is done reading the DIB before it is written.
            unsafe {
                let _ = GdiFlush();
            }
            self.dib.as_mut()?.pixels()
        } else {
            &mut self.buffer
        };
        let surface = Surface { data, width: w, height: h, stride: w as usize * 4, bgra: true };
        Some((&self.ctx, &mut self.damage, surface))
    }

    /// GDI presenter: copies the damaged rectangles (or everything after a resize or an expose)
    /// into the window.
    pub fn present_gdi(&mut self, hwnd: HWND) {
        let Some(dib) = self.dib.as_ref() else { return };
        let full = [IRect::new(0, 0, dib.width as i32, dib.height as i32)];
        let rects: &[IRect] = if std::mem::take(&mut self.present_all) { &full } else { &self.damage.dirty };
        if rects.is_empty() {
            return;
        }
        if let Some(path) = std::env::var_os("KUBUNO_RASTER_PRESENT_LOG") {
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                let _ = writeln!(f, "dib {}x{} rects {:?}", dib.width, dib.height, rects);
            }
            // SAFETY: as `Dib::pixels`, read-only.
            let px = unsafe { std::slice::from_raw_parts(dib.bits, dib.width as usize * dib.height as usize * 4) };
            let rgba: Vec<u8> = px.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
            if let Ok(png) = kubuno_desktop_raster::encode_png(dib.width, dib.height, &rgba) {
                let _ = std::fs::write(std::path::PathBuf::from(path).with_extension("png"), png);
            }
        }
        let (w, h) = (dib.width as i32, dib.height as i32);
        // SAFETY: the window's own DC, released below; the source is our memory DC.
        let whole = unsafe {
            let dc = GetDC(Some(hwnd));
            for r in rects {
                let _ = BitBlt(dc, r.x0, r.y0, r.x1 - r.x0, r.y1 - r.y0, Some(dib.dc), r.x0, r.y0, SRCCOPY);
            }
            // Windows cuts a window's drawing to the screen (a hidden window's to nothing). What
            // was cut off is lost, and when it shows again the paint Windows asks for brings no
            // damage: while anything is cut off, every present copies the whole frame.
            let mut clip = RECT::default();
            let kind = GetClipBox(dc, &mut clip);
            ReleaseDC(Some(hwnd), dc);
            kind == SIMPLEREGION && clip.left <= 0 && clip.top <= 0 && clip.right >= w && clip.bottom >= h
        };
        if !whole {
            self.present_all = true;
        }
    }

    /// Composition presenter: refreshes the damaged rectangles of the kept bitmap, then draws it 1:1
    /// over the whole target of `ctx` (inside its `BeginDraw`), `dpi` being the target's.
    pub fn present_composition(&mut self, ctx: &ID2D1DeviceContext, dpi: f32) {
        let (w, h) = self.size;
        if self.buffer.len() != w as usize * h as usize * 4 {
            return;
        }
        let device = windows::core::Interface::as_raw(ctx) as usize;
        let reuse = matches!(&self.bitmap, Some((_, bw, bh, d)) if (*bw, *bh, *d) == (w, h, device));
        if !reuse {
            self.bitmap = create_bitmap(ctx, w, h, dpi).map(|b| (b, w, h, device));
            self.present_all = true;
        }
        let Some((bitmap, _, _, _)) = self.bitmap.as_ref() else { return };
        let stride = w * 4;
        // SAFETY: each copy reads a rectangle of `buffer` (rows of `stride` bytes) into the same
        // rectangle of a bitmap of the buffer's size; the draw happens inside the caller's BeginDraw.
        unsafe {
            if std::mem::take(&mut self.present_all) {
                let _ = bitmap.CopyFromMemory(None, self.buffer.as_ptr().cast(), stride);
            } else {
                for r in &self.damage.dirty {
                    let dst = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_U { left: r.x0 as u32, top: r.y0 as u32, right: r.x1 as u32, bottom: r.y1 as u32 };
                    let offset = r.y0 as usize * stride as usize + r.x0 as usize * 4;
                    let _ = bitmap.CopyFromMemory(Some(&dst), self.buffer[offset..].as_ptr().cast(), stride);
                }
            }
            draw_bitmap(ctx, bitmap, w, h, dpi);
        }
    }
}

/// A floating surface's frame (a menu, a tooltip, a popover) painted by the portable renderer: a
/// layered window (`WS_EX_LAYERED`) updated with `UpdateLayeredWindowIndirect` from its own DIB
/// section (premultiplied BGRA, per-pixel alpha). Like the main window, only the tiles that changed
/// are rasterised and handed over; the system keeps the window's pixels, so a popup shows its first
/// frame the moment it is shown, without a swap chain or a wait for the compositor.
pub(super) struct LayeredSurface {
    dib: Option<Dib>,
    damage: Damage,
    /// Where the window was last placed (screen px) and at which size: a move or a resize hands
    /// the whole frame over.
    placed: Option<(i32, i32, u32, u32)>,
}

impl LayeredSurface {
    pub fn new() -> Self {
        Self { dib: None, damage: Damage::new(), placed: None }
    }

    /// The frame to paint, `w` x `h` device pixels (BGRA), with its damage tracking.
    pub fn frame(&mut self, w: u32, h: u32) -> Option<(&mut Damage, Surface<'_>)> {
        let (w, h) = (w.max(1), h.max(1));
        if self.dib.as_ref().is_none_or(|d| (d.width, d.height) != (w, h)) {
            self.dib = None;
            self.dib = Some(Dib::new(w, h)?);
            self.damage.invalidate();
            self.placed = None;
        }
        // SAFETY: plain call; makes sure GDI is done reading the DIB before it is written.
        unsafe {
            let _ = GdiFlush();
        }
        let dib = self.dib.as_mut()?;
        let surface = Surface { data: dib.pixels(), width: w, height: h, stride: w as usize * 4, bgra: true };
        Some((&mut self.damage, surface))
    }

    /// Hands the frame to the layered window `hwnd` at screen pixel `(x, y)`: the dirty tiles only
    /// when the window neither moved nor changed size, else everything. Returns whether it worked.
    pub fn present(&mut self, hwnd: HWND, x: i32, y: i32) -> bool {
        use windows::Win32::Foundation::{POINT, SIZE};
        use windows::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION};
        use windows::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindowIndirect, UPDATELAYEREDWINDOWINFO, ULW_ALPHA};
        let Some(dib) = self.dib.as_ref() else { return false };
        let place = (x, y, dib.width, dib.height);
        let same_place = self.placed == Some(place);
        let dirty = same_place.then(|| {
            self.damage.dirty.iter().fold(None::<RECT>, |acc, r| {
                let r = RECT { left: r.x0, top: r.y0, right: r.x1, bottom: r.y1 };
                Some(match acc {
                    None => r,
                    Some(a) => RECT { left: a.left.min(r.left), top: a.top.min(r.top), right: a.right.max(r.right), bottom: a.bottom.max(r.bottom) },
                })
            })
        });
        // Nothing changed and nothing moved: nothing to hand over.
        if matches!(dirty, Some(None)) {
            return true;
        }
        let dst = POINT { x, y };
        let size = SIZE { cx: dib.width as i32, cy: dib.height as i32 };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
        let dirty_rect = dirty.flatten();
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: HDC::default(),
            pptDst: &dst,
            psize: &size,
            hdcSrc: dib.dc,
            pptSrc: &src,
            crKey: windows::Win32::Foundation::COLORREF(0),
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: dirty_rect.as_ref().map_or(std::ptr::null(), |r| r as *const RECT),
        };
        // SAFETY: every pointer in `info` points at a local that outlives the call; the source DC
        // holds the DIB of the window's size.
        let ok = unsafe { UpdateLayeredWindowIndirect(hwnd, &info) }.as_bool();
        self.placed = ok.then_some(place);
        ok
    }

    /// Gives back the frame (a popup hidden for a while, or dropped).
    pub fn release(&mut self) {
        self.dib = None;
        self.damage.invalidate();
        self.placed = None;
    }
}

impl RasterSurface {
    /// Appends the last frame's numbers to the file `KUBUNO_RASTER_STATS` names (one line per
    /// frame: the time (Unix ms), total paint-to-present, record, raster and present ms, tiles
    /// redrawn, threads).
    pub fn record_stats(&mut self) {
        let Some(path) = stats_path() else { return };
        let s = self.ctx.last_frame();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let line = format!(
            "{now} {:.3} {:.3} {:.3} {:.3} {}/{} {}\n",
            self.frame_ms, s.record_ms, s.raster_ms, self.present_ms, s.dirty_tiles, s.tiles, s.threads
        );
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

fn stats_path() -> Option<&'static std::path::Path> {
    static PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| std::env::var_os("KUBUNO_RASTER_STATS").filter(|p| !p.is_empty()).map(Into::into)).as_deref()
}

/// The frame-time overlay's text (`KUBUNO_RASTER_OVERLAY=1`): the previous frame's
/// paint-to-present time, its rasterisation and present times and the tiles it redrew. `None` when
/// the overlay is off.
pub(super) fn overlay_text(r: &RasterSurface) -> Option<String> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("KUBUNO_RASTER_OVERLAY").is_ok_and(|v| v.trim() == "1")) {
        return None;
    }
    let s = r.ctx.last_frame();
    Some(format!(
        "frame {:.2} ms - raster {:.2} ms - present {:.2} ms - {}/{} tiles - {} thr",
        r.frame_ms, s.raster_ms, r.present_ms, s.dirty_tiles, s.tiles, s.threads
    ))
}

/// Paints the overlay `text` bottom right. It changes every frame, so its own tile is always
/// redrawn.
pub(super) fn paint_overlay(c: &dyn crate::control::ControlCanvas, text: &str, size: (f32, f32)) {
    let (w, h) = (380.0, 22.0);
    let rect = kubuno_drive_desktop_app_controls::Rect::new(size.0 - w - 8.0, size.1 - h - 8.0, size.0 - 8.0, size.1 - 8.0);
    let bg = kubuno_desktop_gfx::Color { r: 0.0, g: 0.0, b: 0.0, a: 0.72 };
    c.fill_rounded(&rect, 6.0, &bg);
    let inner = kubuno_drive_desktop_app_controls::Rect::new(rect.left + 8.0, rect.top, rect.right - 8.0, rect.bottom);
    c.text(text, &inner, &c.formats().caption, &kubuno_desktop_gfx::Color::WHITE, false);
}
fn create_bitmap(ctx: &ID2D1DeviceContext, w: u32, h: u32, dpi: f32) -> Option<ID2D1Bitmap1> {
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: dpi,
        dpiY: dpi,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        colorContext: std::mem::ManuallyDrop::new(None),
    };
    // SAFETY: a bitmap of the frame's size on the window's own device context.
    unsafe { ctx.CreateBitmap(D2D_SIZE_U { width: w, height: h }, None, 0, &props) }.ok()
}

/// Draws `bitmap` (`w` x `h` pixels) 1:1 over the target of `ctx`.
unsafe fn draw_bitmap(ctx: &ID2D1DeviceContext, bitmap: &ID2D1Bitmap1, w: u32, h: u32, dpi: f32) {
    let scale = dpi / 96.0;
    // SAFETY: inside the caller's BeginDraw; the identity transform is restored by the caller's frame.
    unsafe {
        ctx.SetTransform(&windows_numerics::Matrix3x2::identity());
        ctx.DrawBitmap(
            bitmap,
            Some(&D2D_RECT_F { left: 0.0, top: 0.0, right: w as f32 / scale, bottom: h as f32 / scale }),
            1.0,
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            None,
            None,
        );
    }
}
