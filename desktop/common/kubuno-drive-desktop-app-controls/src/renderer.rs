//! Rendering pipeline of the Direct2D backend (Windows only): D3D11 device → DXGI composition
//! swapchain → Direct2D context, presented through DirectComposition so transparent pixels let the
//! DWM's Mica backdrop show through behind the window.
//!
//! Since spike S1 the controls paint with portable values ([`kubuno_desktop_gfx`]): this renderer is
//! where they meet Direct2D. It resolves a [`TextFormat`] value to its `IDWriteTextFormat`, an
//! [`Image`] to an uploaded `ID2D1Bitmap1`, and a vector icon layer to an `ID2D1PathGeometry`, each
//! created once and cached. It can also render offscreen (no window, no swap chain) and read the
//! pixels back - the Direct2D reference of the parity tests.

use std::cell::RefCell;
use std::collections::HashMap;

use kubuno_desktop_gfx::{Color, FillRule, FontStyle, Image, ReadingDirection, TextFormat, WordWrap};
use windows::core::{Interface, Result, HSTRING};
use windows::Win32::Foundation::{E_FAIL, HWND};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use crate::text_formats::{Images, TextFormats};
use crate::themed_icon::IconLayer;

/// Whether every UI family (Segoe UI and its Variable sizes, the WinForms message fonts...) is set in
/// the bundled UI font, as the portable backend sets it: 0 = not decided yet (`KUBUNO_UI_FONT=bundled`
/// decides), 1 = system fonts, 2 = bundled.
static BUNDLED_UI_FONTS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Sets every UI family in the bundled UI font (owner decision D1) - what the parity tests compare the
/// portable backend against - or back in the system's own fonts. Process-wide; affects formats
/// created afterwards.
pub fn set_bundled_ui_fonts(on: bool) {
    BUNDLED_UI_FONTS.store(if on { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
}

/// See [`set_bundled_ui_fonts`].
pub fn bundled_ui_fonts() -> bool {
    match BUNDLED_UI_FONTS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => {
            let on = std::env::var("KUBUNO_UI_FONT").is_ok_and(|v| v.trim().eq_ignore_ascii_case("bundled"));
            set_bundled_ui_fonts(on);
            on
        }
        v => v == 2,
    }
}

/// Whether `family` is set in the bundled UI font by Direct2D: the bundled family itself, and every
/// UI family when [`bundled_ui_fonts`] is on.
pub fn uses_bundled_font(family: &str) -> bool {
    family == kubuno_desktop_fonts::UI_FAMILY || (bundled_ui_fonts() && kubuno_desktop_fonts::is_ui_family(family))
}

/// Which device the renderer draws with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    /// The GPU, falling back to WARP when there is none (the windowed default).
    Hardware,
    /// Always WARP (software): deterministic across GPUs, what the parity tests use.
    Warp,
}

pub struct Renderer {
    pub d2d_context: ID2D1DeviceContext,
    pub d2d_factory: ID2D1Factory1,
    pub dwrite: IDWriteFactory,
    pub formats: TextFormats,
    pub images: Images,
    /// Original ThemedIcon paths, parsed lazily (portable).
    pub vector_icons: RefCell<crate::VectorIcons>,
    /// The DirectWrite format of each [`TextFormat`] value used so far.
    dwrite_formats: RefCell<HashMap<TextFormat, IDWriteTextFormat>>,
    /// Uploaded copies of the [`Image`]s drawn so far, by image id.
    bitmaps: RefCell<HashMap<u64, (kubuno_desktop_gfx::WeakImage, ID2D1Bitmap1)>>,
    /// The Direct2D geometry of each icon layer drawn so far, by (icon name, layer index).
    icon_geometries: RefCell<HashMap<(&'static str, usize), ID2D1PathGeometry>>,
    /// Round caps and joins - how Lucide draws every icon.
    round_stroke: RefCell<Option<ID2D1StrokeStyle>>,
    /// The bundled UI font (Selawik) as an in-memory collection, built on first use.
    bundled_fonts: RefCell<Option<IDWriteFontCollection>>,
    swapchain: Option<IDXGISwapChain1>,
    /// Kept so the visual tree can be committed again after the swap chain is resized.
    dcomp_device: Option<IDCompositionDevice>,
    _dcomp_target: Option<IDCompositionTarget>,
    _dcomp_visual: Option<IDCompositionVisual>,
    dpi: f32,
}

impl Renderer {
    pub fn new(hwnd: HWND, width_px: u32, height_px: u32, dpi: f32, font_override: Option<&str>) -> Result<Self> {
        Self::build(Some(Some(hwnd)), width_px, height_px, dpi, font_override, Device::Hardware)
    }

    /// A renderer whose swap chain the CALLER attaches to its own composition
    /// tree (Windows.UI.Composition), so no DirectComposition target is created
    /// here: a window can only have one, and the caller's tree is what carries
    /// the backdrop and the rounded clip.
    pub fn new_detached(width_px: u32, height_px: u32, dpi: f32, font_override: Option<&str>) -> Result<Self> {
        Self::build(Some(None), width_px, height_px, dpi, font_override, Device::Hardware)
    }

    /// A renderer with no swap chain at all: it draws into bitmaps made by
    /// [`Renderer::create_target`] and reads them back ([`Renderer::read_back`]).
    pub fn new_offscreen(dpi: f32, font_override: Option<&str>, device: Device) -> Result<Self> {
        Self::build(None, 1, 1, dpi, font_override, device)
    }

    /// The swap chain, for a caller that composes it itself (`None` offscreen).
    pub fn swapchain(&self) -> Option<&IDXGISwapChain1> {
        self.swapchain.as_ref()
    }

    /// `window`: `None` = offscreen, `Some(None)` = detached swap chain, `Some(Some(hwnd))` = owned
    /// composition target.
    fn build(
        window: Option<Option<HWND>>,
        width_px: u32,
        height_px: u32,
        dpi: f32,
        font_override: Option<&str>,
        device: Device,
    ) -> Result<Self> {
        unsafe {
            let d3d_device = create_d3d_device(device)?;
            let dxgi_device: IDXGIDevice = d3d_device.cast()?;

            let d2d_factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d_device = d2d_factory.CreateDevice(&dxgi_device)?;
            let d2d_context = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;

            let (swapchain, dcomp_device, dcomp_target, dcomp_visual) = match window {
                None => {
                    d2d_context.SetDpi(dpi, dpi);
                    (None, None, None, None)
                }
                Some(hwnd) => {
                    let adapter = dxgi_device.GetAdapter()?;
                    let factory: IDXGIFactory2 = adapter.GetParent()?;
                    let desc = DXGI_SWAP_CHAIN_DESC1 {
                        Width: width_px.max(1),
                        Height: height_px.max(1),
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                        BufferCount: 2,
                        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                        Scaling: DXGI_SCALING_STRETCH,
                        ..Default::default()
                    };
                    let swapchain = factory.CreateSwapChainForComposition(&d3d_device, &desc, None)?;
                    bind_target(&d2d_context, &swapchain, dpi)?;
                    let dcomp_device: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)?;
                    // Only when this renderer owns the window's composition. A detached
                    // one leaves the tree to its caller.
                    let (target, visual) = match hwnd {
                        Some(hwnd) => {
                            let target = dcomp_device.CreateTargetForHwnd(hwnd, true)?;
                            let visual = dcomp_device.CreateVisual()?;
                            visual.SetContent(&swapchain)?;
                            target.SetRoot(&visual)?;
                            dcomp_device.Commit()?;
                            (Some(target), Some(visual))
                        }
                        None => (None, None),
                    };
                    (Some(swapchain), Some(dcomp_device), target, visual)
                }
            };

            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;

            Ok(Self {
                d2d_context,
                d2d_factory,
                dwrite,
                formats: TextFormats::new(font_override),
                images: Images::embedded().clone(),
                vector_icons: RefCell::new(Default::default()),
                dwrite_formats: RefCell::new(HashMap::new()),
                bitmaps: RefCell::new(HashMap::new()),
                icon_geometries: RefCell::new(HashMap::new()),
                round_stroke: RefCell::new(None),
                bundled_fonts: RefCell::new(None),
                swapchain,
                dcomp_device,
                _dcomp_target: dcomp_target,
                _dcomp_visual: dcomp_visual,
                dpi,
            })
        }
    }

    pub fn resize(&mut self, width_px: u32, height_px: u32, dpi: f32) -> Result<()> {
        self.dpi = dpi;
        let Some(swapchain) = &self.swapchain else {
            unsafe { self.d2d_context.SetDpi(dpi, dpi) };
            return Ok(());
        };
        unsafe {
            self.d2d_context.SetTarget(None);
            if let Err(e) = swapchain.ResizeBuffers(
                2,
                width_px.max(1),
                height_px.max(1),
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            ) {
                // The buffers keep their old size: draw into them again rather than into no target
                // at all (the window would never paint again).
                let _ = bind_target(&self.d2d_context, swapchain, dpi);
                return Err(e);
            }
            bind_target(&self.d2d_context, swapchain, dpi)?;
            // Commit the tree again so the composition picks up the resized
            // buffer rather than the one it last saw.
            if let Some(dcomp) = &self.dcomp_device {
                dcomp.Commit()?;
            }
        }
        Ok(())
    }

    pub fn present(&self) -> Result<()> {
        match &self.swapchain {
            Some(swapchain) => unsafe { swapchain.Present(1, DXGI_PRESENT(0)).ok() },
            None => Ok(()),
        }
    }

    // ── Offscreen rendering (parity tests) ──────────────────────────────────

    /// A render target bitmap of `width_px` x `height_px` device pixels, premultiplied BGRA, at the
    /// renderer's DPI. Make it the context's target with `SetTarget` before drawing.
    pub fn create_target(&self, width_px: u32, height_px: u32) -> Result<ID2D1Bitmap1> {
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: self.dpi,
            dpiY: self.dpi,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        unsafe {
            self.d2d_context.CreateBitmap(
                D2D_SIZE_U { width: width_px.max(1), height: height_px.max(1) },
                None,
                0,
                &props,
            )
        }
    }

    /// The pixels of `target` (drawn and `EndDraw`n), as premultiplied RGBA8, row-major, no padding.
    pub fn read_back(&self, target: &ID2D1Bitmap1) -> Result<(u32, u32, Vec<u8>)> {
        unsafe {
            let size = target.GetPixelSize();
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: self.dpi,
                dpiY: self.dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            let staging = self.d2d_context.CreateBitmap(size, None, 0, &props)?;
            staging.CopyFromBitmap(None, target, None)?;
            let mapped = staging.Map(D2D1_MAP_OPTIONS_READ)?;
            let (w, h) = (size.width as usize, size.height as usize);
            let mut out = vec![0u8; w * h * 4];
            for y in 0..h {
                let row = std::slice::from_raw_parts(mapped.bits.add(y * mapped.pitch as usize), w * 4);
                for (dst, src) in out[y * w * 4..(y + 1) * w * 4].as_chunks_mut::<4>().0.iter_mut().zip(row.as_chunks::<4>().0) {
                    dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
                }
            }
            staging.Unmap()?;
            Ok((size.width, size.height, out))
        }
    }

    // ── Portable values → Direct2D / DirectWrite objects ────────────────────

    /// The DirectWrite format of `format`, created on first use. A bundled family (the UI font,
    /// `kubuno_desktop_fonts::UI_FAMILY`) resolves from the in-memory collection, any other from the
    /// system collection (what DirectWrite always did).
    pub fn dwrite_format(&self, format: &TextFormat) -> Option<IDWriteTextFormat> {
        if let Some(f) = self.dwrite_formats.borrow().get(format) {
            return Some(f.clone());
        }
        let created = match self.create_dwrite_format(format) {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("CreateTextFormat({}) failed: {e}", format.family);
                return None;
            }
        };
        self.dwrite_formats.borrow_mut().insert(format.clone(), created.clone());
        Some(created)
    }

    fn create_dwrite_format(&self, format: &TextFormat) -> Result<IDWriteTextFormat> {
        let (family, weight, collection) = if uses_bundled_font(&format.family) {
            // Pick the face as the portable backend does (`ui_face_for_weight`: a medium takes the
            // Semibold face), then ask DirectWrite for exactly its weight. DirectWrite's font set
            // groups the five files under one WWS family "Selawik" (it parses "Semibold"/"Light"
            // out of the name-table family), so the bundled family name with the face's weight
            // resolves to that very face - asking for "Selawik Semibold" would miss and fall back
            // to a simulated weight.
            let face = kubuno_desktop_fonts::ui_face_for_weight(format.weight);
            (kubuno_desktop_fonts::UI_FAMILY.to_string(), face.weight, self.bundled_collection())
        } else {
            (format.family.to_string(), format.weight, None)
        };
        let style = match format.style {
            FontStyle::Normal => DWRITE_FONT_STYLE_NORMAL,
            FontStyle::Italic => DWRITE_FONT_STYLE_ITALIC,
            FontStyle::Oblique => DWRITE_FONT_STYLE_OBLIQUE,
        };
        unsafe {
            let f = self.dwrite.CreateTextFormat(
                &HSTRING::from(family),
                collection.as_ref(),
                DWRITE_FONT_WEIGHT(weight as i32),
                style,
                DWRITE_FONT_STRETCH(format.stretch as i32),
                format.size,
                &HSTRING::from(&*format.locale),
            )?;
            f.SetWordWrapping(match format.wrap {
                WordWrap::NoWrap => DWRITE_WORD_WRAPPING_NO_WRAP,
                WordWrap::Wrap => DWRITE_WORD_WRAPPING_WRAP,
                WordWrap::EmergencyBreak => DWRITE_WORD_WRAPPING_EMERGENCY_BREAK,
            })?;
            if format.direction == ReadingDirection::RightToLeft {
                f.SetReadingDirection(DWRITE_READING_DIRECTION_RIGHT_TO_LEFT)?;
            }
            Ok(f)
        }
    }

    /// The bundled UI faces (Selawik) as a DirectWrite collection loaded from memory, built once.
    pub fn bundled_font_collection(&self) -> Option<IDWriteFontCollection> {
        self.bundled_collection()
    }

    /// The bundled UI faces as a DirectWrite collection loaded from memory (never installed).
    fn bundled_collection(&self) -> Option<IDWriteFontCollection> {
        if let Some(c) = self.bundled_fonts.borrow().as_ref() {
            return Some(c.clone());
        }
        let built = unsafe { build_bundled_collection(&self.dwrite) };
        match built {
            Ok(c) => {
                *self.bundled_fonts.borrow_mut() = Some(c.clone());
                Some(c)
            }
            Err(e) => {
                tracing::error!("loading the bundled UI font into DirectWrite failed: {e}");
                None
            }
        }
    }

    /// The uploaded copy of `image` (premultiplied BGRA), created on first use.
    pub fn bitmap(&self, image: &Image) -> Option<ID2D1Bitmap1> {
        if let Some((_, b)) = self.bitmaps.borrow().get(&image.id()) {
            return Some(b.clone());
        }
        let bgra: Vec<u8> = image.pixels().as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            // The image's own resolution (96 unless its file said otherwise), as WIC-decoded
            // bitmaps always had: their size in DIP stays what it was.
            dpiX: image.dpi().0,
            dpiY: image.dpi().1,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let created = unsafe {
            self.d2d_context.CreateBitmap(
                D2D_SIZE_U { width: image.width(), height: image.height() },
                Some(bgra.as_ptr() as *const _),
                image.width() * 4,
                &props,
            )
        };
        match created {
            Ok(b) => {
                let mut bitmaps = self.bitmaps.borrow_mut();
                // Drop the uploads of images nobody holds any more (a closed preview, a replaced
                // picture), checked as the cache grows so it stays proportional to what is live.
                if bitmaps.len() >= 64 && bitmaps.len().is_power_of_two() {
                    bitmaps.retain(|_, (weak, _)| weak.is_alive());
                }
                bitmaps.insert(image.id(), (image.downgrade(), b.clone()));
                Some(b)
            }
            Err(e) => {
                tracing::error!("CreateBitmap({}x{}) failed: {e}", image.width(), image.height());
                None
            }
        }
    }

    /// The Direct2D geometry of layer `index` of icon `name`, built from its portable path on first use.
    pub fn icon_geometry(&self, name: &'static str, index: usize, layer: &IconLayer) -> Option<ID2D1PathGeometry> {
        if let Some(g) = self.icon_geometries.borrow().get(&(name, index)) {
            return Some(g.clone());
        }
        // From the source data with the sink parser the icons were always drawn with (arcs as
        // `AddArc`), not from the portable path: the Direct2D pixels stay those of before.
        let factory: ID2D1Factory = self.d2d_factory.cast().ok()?;
        let built = crate::d2d_path::build_geometry(&factory, layer.source)?;
        self.icon_geometries.borrow_mut().insert((name, index), built.clone());
        Some(built)
    }

    /// Round caps and joins (Lucide's strokes), created once.
    pub fn round_stroke_style(&self) -> Option<ID2D1StrokeStyle> {
        if let Some(s) = self.round_stroke.borrow().as_ref() {
            return Some(s.clone());
        }
        let props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            dashCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            miterLimit: 10.0,
            ..Default::default()
        };
        let factory: ID2D1Factory = self.d2d_factory.cast().ok()?;
        let style = unsafe { factory.CreateStrokeStyle(&props, None).ok() }?;
        *self.round_stroke.borrow_mut() = Some(style.clone());
        Some(style)
    }

    /// Exact text width via DirectWrite (like `Painter::measure`, but
    /// available outside a draw pass - used to size breadcrumb segments
    /// tightly before `Layout::compute`).
    pub fn measure_width(&self, text: &str, format: &TextFormat) -> f32 {
        let Some(format) = self.dwrite_format(format) else { return 0.0 };
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            match self.dwrite.CreateTextLayout(&wide, &format, 65536.0, 65536.0) {
                Ok(layout) => {
                    let mut m = Default::default();
                    if layout.GetMetrics(&mut m).is_ok() {
                        m.widthIncludingTrailingWhitespace
                    } else {
                        0.0
                    }
                }
                Err(_) => 0.0,
            }
        }
    }

    pub fn solid_brush(&self, color: &Color) -> Result<ID2D1SolidColorBrush> {
        unsafe { self.d2d_context.CreateSolidColorBrush(&D2D1_COLOR_F::from(*color), None) }
    }

    /// Rebuilds the text formats after `AppThemeFontFamily` changed.
    pub fn rebuild_text_formats(&mut self, font_override: Option<&str>) -> Result<()> {
        self.formats = TextFormats::new(font_override);
        Ok(())
    }

    /// Loads a user image file (AppThemeBackgroundImageSource) through WIC, as a portable image.
    pub fn load_image_file(&self, path: &str) -> Result<Image> {
        Self::decode_image_file(path)
    }

    /// Decodes an image file with WIC (any format it reads), its resolution kept - no device needed
    /// (what the portable canvas draws a `Graphics` image file with on Windows).
    pub fn decode_image_file(path: &str) -> Result<Image> {
        unsafe {
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let decoder = wic.CreateDecoderFromFilename(
                &HSTRING::from(path),
                None,
                windows::Win32::Foundation::GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?;
            let frame = decoder.GetFrame(0)?;
            image_from_wic(&wic, &frame)
        }
    }

    /// Installed font family names (AppearanceViewModel's font options).
    pub fn system_font_families(&self) -> Vec<String> {
        font_families_of(&self.dwrite)
    }
}

/// The installed font family names, sorted, without a device: a DirectWrite factory is all it
/// takes (what a font picker lists under the portable renderer, which has no Direct2D device).
pub fn installed_font_families() -> Vec<String> {
    // SAFETY: plain factory creation.
    match unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) } {
        Ok(dwrite) => font_families_of(&dwrite),
        Err(_) => Vec::new(),
    }
}

fn font_families_of(dwrite: &IDWriteFactory) -> Vec<String> {
    {
        let mut names = Vec::new();
        unsafe {
            let mut collection = None;
            if dwrite.GetSystemFontCollection(&mut collection, false).is_err() {
                return names;
            }
            let Some(collection) = collection else { return names };
            for i in 0..collection.GetFontFamilyCount() {
                let Ok(family) = collection.GetFontFamily(i) else { continue };
                let Ok(family_names) = family.GetFamilyNames() else { continue };
                let mut index = 0u32;
                let mut exists = windows::core::BOOL::default();
                let _ = family_names.FindLocaleName(windows::core::w!("en-us"), &mut index, &mut exists);
                if !exists.as_bool() {
                    index = 0;
                }
                let Ok(len) = family_names.GetStringLength(index) else { continue };
                let mut buf = vec![0u16; len as usize + 1];
                if family_names.GetString(index, &mut buf).is_ok() {
                    buf.pop();
                    names.push(String::from_utf16_lossy(&buf));
                }
            }
        }
        names.sort_unstable_by_key(|a| a.to_lowercase());
        names.dedup();
        names
    }
}

fn create_d3d_device(device: Device) -> Result<ID3D11Device> {
    unsafe {
        let mut out: Option<ID3D11Device> = None;
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let hardware = device == Device::Hardware
            && D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut out),
                None,
                None,
            )
            .is_ok();
        if !hardware {
            // WARP (software) - keeps the app usable in VMs, and is what the parity tests use.
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                Default::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut out),
                None,
                None,
            )?;
        }
        out.ok_or_else(|| windows::core::Error::from(E_FAIL))
    }
}

fn bind_target(ctx: &ID2D1DeviceContext, swapchain: &IDXGISwapChain1, dpi: f32) -> Result<()> {
    unsafe {
        let surface: IDXGISurface = swapchain.GetBuffer(0)?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: dpi,
            dpiY: dpi,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let bitmap = ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
        ctx.SetTarget(&bitmap);
        ctx.SetDpi(dpi, dpi);
    }
    Ok(())
}

/// The bundled UI faces as a DirectWrite font collection read from memory.
unsafe fn build_bundled_collection(dwrite: &IDWriteFactory) -> Result<IDWriteFontCollection> {
    let factory: IDWriteFactory5 = dwrite.cast()?;
    let loader = factory.CreateInMemoryFontFileLoader()?;
    factory.RegisterFontFileLoader(&loader)?;
    let builder = factory.CreateFontSetBuilder()?;
    for face in kubuno_desktop_fonts::UI_FACES {
        // The bytes are 'static (embedded), so no owner object needs to keep them alive.
        let file = loader.CreateInMemoryFontFileReference(
            &factory,
            face.data.as_ptr() as *const _,
            face.data.len() as u32,
            None,
        )?;
        builder.AddFontFile(&file)?;
    }
    let set = builder.CreateFontSet()?;
    let collection = factory.CreateFontCollectionFromFontSet(&set)?;
    collection.cast()
}

/// A portable path as a Direct2D geometry (the sink takes the path's points as they are).
pub fn geometry_from_path(factory: &ID2D1Factory1, path: &kubuno_desktop_gfx::Path, fill_rule: FillRule) -> Option<ID2D1PathGeometry> {
    use kubuno_desktop_gfx::PathEl;
    let v = |p: kurbo::Point| windows_numerics::Vector2 { X: p.x as f32, Y: p.y as f32 };
    let factory: ID2D1Factory = factory.cast().ok()?;
    unsafe {
        let geometry = factory.CreatePathGeometry().ok()?;
        let sink = geometry.Open().ok()?;
        sink.SetFillMode(match fill_rule {
            FillRule::EvenOdd => D2D1_FILL_MODE_ALTERNATE,
            FillRule::NonZero => D2D1_FILL_MODE_WINDING,
        });
        let mut in_figure = false;
        let mut last = kurbo::Point::ZERO;
        let mut start = kurbo::Point::ZERO;
        for el in path.elements() {
            match *el {
                PathEl::MoveTo(p) => {
                    if in_figure {
                        sink.EndFigure(D2D1_FIGURE_END_OPEN);
                    }
                    sink.BeginFigure(v(p), D2D1_FIGURE_BEGIN_FILLED);
                    in_figure = true;
                    start = p;
                    last = p;
                }
                PathEl::LineTo(p) => {
                    if !in_figure {
                        sink.BeginFigure(v(last), D2D1_FIGURE_BEGIN_FILLED);
                        in_figure = true;
                    }
                    sink.AddLine(v(p));
                    last = p;
                }
                PathEl::QuadTo(p1, p2) => {
                    if !in_figure {
                        sink.BeginFigure(v(last), D2D1_FIGURE_BEGIN_FILLED);
                        in_figure = true;
                    }
                    sink.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT { point1: v(p1), point2: v(p2) });
                    last = p2;
                }
                PathEl::CurveTo(p1, p2, p3) => {
                    if !in_figure {
                        sink.BeginFigure(v(last), D2D1_FIGURE_BEGIN_FILLED);
                        in_figure = true;
                    }
                    sink.AddBezier(&D2D1_BEZIER_SEGMENT { point1: v(p1), point2: v(p2), point3: v(p3) });
                    last = p3;
                }
                PathEl::ClosePath => {
                    if in_figure {
                        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                        in_figure = false;
                    }
                    last = start;
                }
            }
        }
        if in_figure {
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
        }
        sink.Close().ok()?;
        Some(geometry)
    }
}

/// A WIC frame as a portable image: converted to premultiplied BGRA by WIC (exactly the pixels a
/// `CreateBitmapFromWicBitmap` of the converter held), channels swapped to RGBA, with the frame's
/// resolution so its size in DIP is unchanged.
pub fn image_from_wic<P: windows::core::Param<windows::Win32::Graphics::Imaging::IWICBitmapSource>>(wic: &IWICImagingFactory, frame: P) -> Result<Image> {
    unsafe {
        let converter = wic.CreateFormatConverter()?;
        converter.Initialize(frame, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let (mut w, mut h) = (0u32, 0u32);
        converter.GetSize(&mut w, &mut h)?;
        let (mut dx, mut dy) = (96.0f64, 96.0f64);
        let _ = converter.GetResolution(&mut dx, &mut dy);
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        converter.CopyPixels(std::ptr::null(), w * 4, &mut bgra)?;
        let rgba: Vec<u8> = bgra.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        Image::from_premultiplied_rgba(w, h, rgba)
            .map(|i| i.with_dpi((dx as f32, dy as f32)))
            .ok_or_else(|| windows::core::Error::from(E_FAIL))
    }
}
