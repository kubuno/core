//! Offscreen renders: a page painted without a window, by the portable raster backend (every OS)
//! or by Direct2D (Windows), to premultiplied RGBA pixels or a PNG file (PORTABLE-DESKTOP.md
//! 4.11, milestone M2).
//!
//! The frame is driven like the window host drives it - the same `Frame`, the same per-frame input
//! reset, the Kubuno title band painted by the same code - with what an offscreen frame cannot
//! have fixed to a neutral value: the pointer is away, no button is down, no input arrives, the
//! window has the focus, its client origin is (0, 0) and the "monitor" is the frame itself. The
//! clock ([`super::now_ms`]) is set per frame (`CLOCK_BASE_MS + frame x CLOCK_STEP_MS`), so carets,
//! spinners and transitions are in the same phase on every run, every OS and every backend.
//!
//! The floating surfaces the last frame asks for (menus, tooltips, popovers) are painted in place,
//! over the frame, where the window host would have put their popup windows.
//!
//! Any application reaches it without code: when `KUBUNO_OFFSCREEN` names a PNG file, the window
//! host renders the first window there instead of opening it (see [`from_env`]).

use std::time::Instant;

use kubuno_desktop_gfx::Color;
use kubuno_drive_desktop_app_controls::{Rect, Theme};

use super::{input, Chrome, Frame, FormOptions, POINTER_AWAY};
use crate::control::ControlCanvas;

/// The clock of the first offscreen frame, in ms (far from 0, so "time since" stays positive).
pub const CLOCK_BASE_MS: u64 = 100_000;
/// How far the clock moves between two offscreen frames (every transition has ended after one).
pub const CLOCK_STEP_MS: u64 = 1_000;

/// Which renderer paints the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// The portable CPU renderer (`kubuno-desktop-raster`): the same pixels on every OS.
    Raster,
    /// Direct2D on WARP (software, deterministic across GPUs), the reference of the parity tests.
    #[cfg(windows)]
    Direct2D,
    /// Direct2D on the GPU, as a window draws (for timings).
    #[cfg(windows)]
    Direct2DHardware,
}

impl Backend {
    /// `raster`, `d2d` (WARP) or `d2d-gpu`.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "raster" | "portable" => Some(Self::Raster),
            #[cfg(windows)]
            "d2d" | "direct2d" | "d2d-warp" => Some(Self::Direct2D),
            #[cfg(windows)]
            "d2d-gpu" | "d2d-hardware" => Some(Self::Direct2DHardware),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Raster => "raster",
            #[cfg(windows)]
            Self::Direct2D => "d2d",
            #[cfg(windows)]
            Self::Direct2DHardware => "d2d-gpu",
        }
    }
}

/// What to render.
#[derive(Clone)]
pub struct Options {
    /// The client area, in DIP.
    pub size: (f32, f32),
    /// Device pixels per DIP.
    pub scale: f32,
    pub theme: Theme,
    pub backend: Backend,
    /// Frames painted (at least 1); the last one is kept. Several let a page settle (a layout
    /// measured on one frame and used on the next, a scroll extent).
    pub frames: usize,
    /// `Chrome::Kubuno` paints the Kubuno title band as the window host does.
    pub chrome: Chrome,
    pub title: String,
    pub form: FormOptions,
    /// The application's UI font family (`HostOptions::font_override`).
    pub font_override: Option<String>,
    /// Paints the floating surfaces of the last frame in place.
    pub overlays: bool,
    /// Raster only: frames after the first redraw only the tiles that changed (as a window does).
    pub damage: bool,
}

impl Options {
    pub fn new(size: (f32, f32), scale: f32, theme: Theme, backend: Backend) -> Self {
        Self {
            size,
            scale,
            theme,
            backend,
            frames: 4,
            chrome: Chrome::System,
            title: String::new(),
            form: FormOptions::default(),
            font_override: None,
            overlays: true,
            damage: false,
        }
    }
}

/// A rendered frame.
pub struct Rendered {
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA8, row-major, no padding.
    pub pixels: Vec<u8>,
    /// The time of each frame (page paint + rasterisation, and for Direct2D the `EndDraw`), ms.
    pub frame_ms: Vec<f64>,
    /// Raster only, with `KUBUNO_RASTER_PROFILE` set: (primitive kind, calls, ms) over all frames.
    pub profile: Vec<(&'static str, u64, f64)>,
    /// Raster only: what each frame's rasterisation did (record and raster times, tiles redrawn).
    pub raster: Vec<kubuno_desktop_raster::FrameStats>,
    /// Raster only: the context's caches after the last frame (name, bytes, entries).
    pub caches: Vec<(&'static str, usize, usize)>,
}

impl Rendered {
    /// The frame as a PNG file (the same bytes for the same pixels on every OS).
    pub fn write_png(&self, path: &std::path::Path) -> Result<(), String> {
        let png = kubuno_desktop_raster::encode_png(self.width, self.height, &self.pixels)?;
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        std::fs::write(path, png).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// The system visuals at `dpi`: the live ones on Windows, the frozen table elsewhere.
fn visuals(dpi: f32) -> crate::system::Visuals {
    crate::system::Visuals::current(dpi)
}

/// Renders `paint` offscreen (see the module docs).
pub fn render(opts: &Options, paint: &mut dyn FnMut(&dyn ControlCanvas, &Frame)) -> Result<Rendered, String> {
    let scale = opts.scale.max(0.1);
    let (w, h) = ((opts.size.0 * scale).round().max(1.0) as u32, (opts.size.1 * scale).round().max(1.0) as u32);
    let result = match opts.backend {
        Backend::Raster => render_raster(opts, scale, w, h, paint),
        #[cfg(windows)]
        Backend::Direct2D => render_d2d(opts, scale, w, h, paint, kubuno_drive_desktop_app_controls::renderer::Device::Warp),
        #[cfg(windows)]
        Backend::Direct2DHardware => render_d2d(opts, scale, w, h, paint, kubuno_drive_desktop_app_controls::renderer::Device::Hardware),
    };
    input::set_clock_override(None);
    result
}

/// The `Frame` of an offscreen frame of `size` DIP.
fn frame(opts: &Options, scale: f32, chrome_top: f32) -> Frame {
    let (w, h) = opts.size;
    Frame {
        size: (w, h),
        mouse: (POINTER_AWAY, POINTER_AWAY),
        mouse_down: false,
        right_down: false,
        middle_down: false,
        dismiss: false,
        scale,
        client_origin: (0.0, 0.0),
        work_area: (0.0, 0.0, w, h),
        chrome_top,
        mods: super::Modifiers::NONE,
        wheel: (0.0, 0.0),
        click_count: 0,
        window_focused: true,
    }
}

/// The Kubuno band of this frame, when it shows.
fn band(opts: &Options, form: &FormOptions) -> Option<super::chrome::ChromeContext> {
    let shows = opts.chrome == Chrome::Kubuno && form.border_style.has_caption() && !form.full_screen;
    shows.then(|| super::chrome::ChromeContext {
        style: form.effective_chrome(),
        bounds: Rect::new(0.0, 0.0, opts.size.0, opts.size.1),
        has_icon: form.icon.is_some() && form.chrome.show_icon,
        buttons: form.system_buttons(),
    })
}

/// One frame through `painter`: the per-frame resets, the band, the page, the caption, the
/// floating surfaces. `ground` is what the surface was cleared to.
fn paint_frame(opts: &Options, index: usize, painter: &dyn ControlCanvas, paint: &mut dyn FnMut(&dyn ControlCanvas, &Frame), form: &mut FormOptions) {
    input::set_clock_override(Some(CLOCK_BASE_MS + index as u64 * CLOCK_STEP_MS));
    input::begin_frame();
    super::CONTENT_OFFSET.with(|c| c.set((0.0, 0.0)));
    super::TITLE_BAR.with(|t| *t.borrow_mut() = super::TitleBar::default());
    let band = band(opts, form);
    let chrome_top = match &band {
        Some(b) if !b.style.extend_content => b.style.band_height(),
        _ => 0.0,
    };
    super::chrome::begin_frame(band.clone());
    input::set_band_ink(form.chrome.foreground);
    if let Some(c) = &band {
        let l = crate::window_chrome::layout(&c.style, c.bounds, c.has_icon, c.buttons, Default::default());
        crate::window_chrome::paint_band(painter, &c.style, &l);
    }
    let f = frame(opts, painter.scale(), chrome_top);
    paint(painter, &f);
    if let Some(c) = &band {
        let mut style = c.style.clone();
        if let Some((b, ink)) = input::frame_caption_colors() {
            style.background = Some(b);
            style.foreground = Some(ink);
        }
        let layout = crate::window_chrome::layout(&style, c.bounds, c.has_icon, c.buttons, super::chrome::declared_slots());
        let icon = match form.icon.as_deref().and_then(kubuno_drive_desktop_app_controls::icon_name) {
            Some(glyph) => crate::window_chrome::ChromeIcon::Glyph(glyph),
            None => crate::window_chrome::ChromeIcon::None,
        };
        let state = crate::window_chrome::ChromeState { hot: None, pressed: None, maximized: false };
        crate::window_chrome::paint_caption(painter, &style, &layout, &opts.title, icon, state);
    }
    // The floating surfaces, in request order, where their windows would have been.
    let reqs: Vec<super::OverlayReq> = super::OVERLAYS.with(|o| o.borrow_mut().drain(..).collect());
    super::LAST_POPUPS.with(|l| *l.borrow_mut() = reqs.iter().filter(|r| r.interactive).map(|r| r.bounds).collect());
    if opts.overlays {
        for req in reqs {
            let b = req.bounds;
            painter.push_offset(b.left, b.top);
            painter.push_clip(&Rect::new(0.0, 0.0, b.right - b.left, b.bottom - b.top));
            // A popup window is cleared to transparent: its unpushed ground is too.
            painter.push_bg(Color::TRANSPARENT);
            (req.paint)(painter);
            painter.pop_bg();
            painter.pop_clip();
            painter.pop_offset();
        }
    }
    // What the frame asked of the window: a new `Form` (title, chrome) applies to the next frame.
    if let Some(next) = super::form::take_pending() {
        *form = next;
    }
}

/// The ground the window host clears a frame to.
fn ground(opts: &Options, visuals: &crate::system::Visuals) -> Color {
    match opts.chrome {
        Chrome::System => visuals.colors.control,
        Chrome::Kubuno | Chrome::Custom => opts.theme.window_background,
    }
}

fn render_raster(opts: &Options, scale: f32, w: u32, h: u32, paint: &mut dyn FnMut(&dyn ControlCanvas, &Frame)) -> Result<Rendered, String> {
    use kubuno_desktop_raster::tiny_skia::Pixmap;
    let ctx = kubuno_desktop_raster::RasterContext::new();
    let formats = kubuno_drive_desktop_app_controls::TextFormats::new(opts.font_override.as_deref());
    let visuals = visuals(96.0 * scale);
    #[cfg(windows)]
    let parts = {
        let p = crate::theme::ThemeRenderer::new();
        p.set_dpi(96.0 * scale);
        p
    };
    let ground = ground(opts, &visuals);
    let mut pixmap = Pixmap::new(w, h).ok_or_else(|| format!("no memory for a {w} x {h} frame"))?;
    let mut form = opts.form.clone();
    let mut frame_ms = Vec::new();
    let mut raster = Vec::new();
    let mut damage = kubuno_desktop_raster::Damage::new();
    for index in 0..opts.frames.max(1) {
        let start = Instant::now();
        {
            let painter = crate::raster::RasterPainter::new(&ctx, &mut pixmap, scale, &opts.theme, &formats, &visuals);
            let painter = if opts.damage { painter.with_damage(&mut damage) } else { painter };
            #[cfg(windows)]
            let painter = painter.with_parts(&parts);
            painter.clear(ground);
            painter.set_ground(ground);
            paint_frame(opts, index, &painter, paint, &mut form);
        }
        frame_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        raster.push(ctx.last_frame());
    }
    Ok(Rendered { width: w, height: h, pixels: pixmap.data().to_vec(), frame_ms, profile: ctx.take_profile(), raster, caches: ctx.cache_report() })
}

#[cfg(windows)]
fn render_d2d(
    opts: &Options,
    scale: f32,
    w: u32,
    h: u32,
    paint: &mut dyn FnMut(&dyn ControlCanvas, &Frame),
    device: kubuno_drive_desktop_app_controls::renderer::Device,
) -> Result<Rendered, String> {
    use kubuno_drive_desktop_app_controls::Renderer;
    use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
    use windows::Win32::Graphics::Direct2D::D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE;
    let dpi = 96.0 * scale;
    let renderer = Renderer::new_offscreen(dpi, opts.font_override.as_deref(), device).map_err(|e| e.to_string())?;
    let target = renderer.create_target(w, h).map_err(|e| e.to_string())?;
    let visuals = visuals(dpi);
    let parts = crate::theme::ThemeRenderer::new();
    parts.set_dpi(dpi);
    let ground = ground(opts, &visuals);
    let ctx = &renderer.d2d_context;
    // SAFETY: plain Direct2D calls on the renderer's own context and target.
    unsafe {
        ctx.SetTarget(&target);
        // What the window's premultiplied composition swap chain gives in practice: grayscale text.
        ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    }
    let mut form = opts.form.clone();
    let mut frame_ms = Vec::new();
    for index in 0..opts.frames.max(1) {
        let start = Instant::now();
        // SAFETY: one BeginDraw/EndDraw pair on the context set up above.
        unsafe {
            ctx.BeginDraw();
            ctx.Clear(Some(&D2D1_COLOR_F::from(ground)));
        }
        if let Ok(painter) = super::Painter::new(&renderer, &opts.theme, &visuals, &parts) {
            painter.set_scale(scale);
            painter.set_ground(ground);
            paint_frame(opts, index, &painter, paint, &mut form);
        }
        // SAFETY: closes the BeginDraw above.
        unsafe { ctx.EndDraw(None, None) }.map_err(|e| e.to_string())?;
        frame_ms.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let (width, height, pixels) = renderer.read_back(&target).map_err(|e| e.to_string())?;
    Ok(Rendered { width, height, pixels, frame_ms, profile: Vec::new(), raster: Vec::new(), caches: Vec::new() })
}

/// The offscreen render an environment asks for instead of a window: `KUBUNO_OFFSCREEN` names
/// the PNG file; `KUBUNO_OFFSCREEN_SIZE` (`1280x800`, DIP; default the window's size),
/// `KUBUNO_OFFSCREEN_SCALE` (default 1), `KUBUNO_OFFSCREEN_BACKEND` (`raster`, `d2d`, `d2d-gpu`;
/// default `raster`) and `KUBUNO_OFFSCREEN_FRAMES` (default 4) shape it.
pub struct EnvRequest {
    pub path: std::path::PathBuf,
    pub size: Option<(f32, f32)>,
    pub scale: f32,
    pub backend: Backend,
    pub frames: usize,
    /// `KUBUNO_OFFSCREEN_DAMAGE=1`: frames after the first redraw only what changed (raster).
    pub damage: bool,
}

/// Reads [`EnvRequest`] from the environment (`None` when `KUBUNO_OFFSCREEN` is not set).
pub fn from_env() -> Option<EnvRequest> {
    let path = std::env::var_os("KUBUNO_OFFSCREEN").filter(|p| !p.is_empty())?;
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let size = var("KUBUNO_OFFSCREEN_SIZE").and_then(|s| {
        let (a, b) = s.split_once(['x', 'X'])?;
        Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
    });
    let scale = var("KUBUNO_OFFSCREEN_SCALE").and_then(|s| s.parse().ok()).filter(|s: &f32| *s > 0.0).unwrap_or(1.0);
    let backend = var("KUBUNO_OFFSCREEN_BACKEND").and_then(|b| Backend::parse(&b)).unwrap_or(Backend::Raster);
    let frames = var("KUBUNO_OFFSCREEN_FRAMES").and_then(|s| s.parse().ok()).unwrap_or(4);
    let damage = var("KUBUNO_OFFSCREEN_DAMAGE").is_some_and(|v| v.trim() == "1");
    Some(EnvRequest { path: path.into(), size, scale, backend, frames, damage })
}
