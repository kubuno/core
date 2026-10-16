//! A window painted by the portable renderer (`KUBUNO_RENDERER=raster`, milestone M2): the frame is
//! rasterised on the CPU by [`crate::raster::RasterPainter`] into a pixmap of the client's size,
//! then uploaded into a Direct2D bitmap and drawn 1:1 into the window's swap chain - the simplest
//! Windows presenter (PORTABLE-DESKTOP.md 4.4; damage tracking and a direct DXGI upload come with
//! milestone M7). Everything else about the window (chrome, input, popups) is unchanged.

use kubuno_desktop_raster::tiny_skia::Pixmap;
use kubuno_desktop_raster::RasterContext;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U};
use windows::Win32::Graphics::Direct2D::{ID2D1Bitmap1, ID2D1DeviceContext, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

/// The portable renderer's state for one window.
pub(super) struct RasterSurface {
    pub ctx: RasterContext,
    pixmap: Option<Pixmap>,
    /// The frame swizzled to BGRA for the upload (kept to avoid an allocation per frame).
    bgra: Vec<u8>,
    /// The uploaded frame, reused while the size and the device do not change.
    bitmap: Option<(ID2D1Bitmap1, u32, u32, usize)>,
}

impl RasterSurface {
    /// A surface when the environment asks for the portable renderer (`KUBUNO_RENDERER=raster`).
    pub fn from_env() -> Option<Self> {
        let wanted = std::env::var("KUBUNO_RENDERER").is_ok_and(|v| v.trim().eq_ignore_ascii_case("raster"));
        wanted.then(|| Self { ctx: RasterContext::new(), pixmap: None, bgra: Vec::new(), bitmap: None })
    }

    /// The frame's pixmap, `w` x `h` device pixels (reused across frames of the same size).
    pub fn take_pixmap(&mut self, w: u32, h: u32) -> Option<Pixmap> {
        match self.pixmap.take() {
            Some(p) if p.width() == w.max(1) && p.height() == h.max(1) => Some(p),
            _ => Pixmap::new(w.max(1), h.max(1)),
        }
    }

    pub fn put_back(&mut self, pixmap: Pixmap) {
        self.pixmap = Some(pixmap);
    }

    /// Draws `pixmap` 1:1 over the whole target of `ctx` (inside its `BeginDraw`), `dpi` being the
    /// target's.
    pub fn present(&mut self, ctx: &ID2D1DeviceContext, pixmap: &Pixmap, dpi: f32) {
        upload_and_draw(ctx, pixmap, dpi, &mut self.bgra, &mut self.bitmap);
    }
}

/// Draws `pixmap` 1:1 over the target of `ctx` with a bitmap made for this draw (a popup's frame).
pub(super) fn draw_pixmap(ctx: &ID2D1DeviceContext, pixmap: &Pixmap, dpi: f32) {
    upload_and_draw(ctx, pixmap, dpi, &mut Vec::new(), &mut None);
}

/// An uploaded frame: the bitmap, its size and the device context it belongs to.
type Uploaded = Option<(ID2D1Bitmap1, u32, u32, usize)>;

fn upload_and_draw(ctx: &ID2D1DeviceContext, pixmap: &Pixmap, dpi: f32, bgra: &mut Vec<u8>, cache: &mut Uploaded) {
    {
        let (w, h) = (pixmap.width(), pixmap.height());
        bgra.clear();
        bgra.extend(pixmap.data().as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]));
        let device = windows::core::Interface::as_raw(ctx) as usize;
        let reuse = matches!(cache, Some((_, bw, bh, d)) if (*bw, *bh, *d) == (w, h, device));
        if !reuse {
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            // SAFETY: a bitmap of the frame's size on the window's own device context.
            let created = unsafe { ctx.CreateBitmap(D2D_SIZE_U { width: w, height: h }, None, 0, &props) };
            *cache = created.ok().map(|b| (b, w, h, device));
        }
        let Some((bitmap, _, _, _)) = cache.as_ref() else { return };
        let scale = dpi / 96.0;
        // SAFETY: the buffer holds `w * h * 4` bytes with that pitch; the draw happens inside the
        // caller's BeginDraw, with the identity transform restored afterwards by the caller's frame.
        unsafe {
            if bitmap.CopyFromMemory(None, bgra.as_ptr().cast(), w * 4).is_err() {
                return;
            }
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
}
