//! canvas-viewer: the parity sheet in a live window (winit + softbuffer), painted every frame by the
//! portable canvas, with hover.
//!
//! ```text
//! canvas-viewer [--seconds N] [--demo] [--dark] [--capture FRAME.png] [--log STATS.txt]
//! canvas-viewer --image RENDER.png [--title TITLE] [--seconds N] [--capture FRAME.png]
//! ```
//! `--image` shows a PNG (an offscreen render of a framework screen) 1:1 in the window instead of
//! the sheet - how a render made on Linux or macOS is shown in that OS's own session.
//! `--demo` moves a synthetic pointer over the sheet (hover states change by themselves while
//! nobody touches the mouse); `T` toggles light/dark; `Esc` closes. `--capture` saves the frame
//! the viewer presents (its own pixels, no OS screenshot tool) after 3 s; `--log` writes the frame
//! times on exit. The window is a plain winit window: no Tauri, no WebView.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[path = "../common/sheet.rs"]
mod sheet;

use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use kubuno_desktop_raster::tiny_skia::Pixmap;
use kubuno_desktop_raster::{encode_png, RasterCanvas, RasterContext};
use kubuno_drive_desktop_app_controls::{TextFormats, Theme};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

struct Options {
    seconds: Option<f64>,
    demo: bool,
    dark: bool,
    capture: Option<PathBuf>,
    log: Option<PathBuf>,
    /// A PNG shown 1:1 instead of the sheet (straight RGBA), and the window title.
    image: Option<kubuno_desktop_raster::compare::Rgba>,
    title: Option<String>,
}

struct App {
    options: Options,
    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    ctx: RasterContext,
    formats: TextFormats,
    dark: bool,
    /// The pointer in DIP: the real mouse, or the demo's synthetic one.
    hover: Option<(f32, f32)>,
    mouse_seen: Option<Instant>,
    pixmap: Option<Pixmap>,
    start: Instant,
    frames: Vec<(f64, f64)>,
    captured: bool,
    error: Option<String>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let options = Options {
        seconds: value("--seconds").and_then(|s| s.parse().ok()),
        demo: args.iter().any(|a| a == "--demo"),
        dark: args.iter().any(|a| a == "--dark"),
        capture: value("--capture").map(PathBuf::from),
        log: value("--log").map(PathBuf::from),
        image: match value("--image") {
            Some(p) => match kubuno_desktop_raster::compare::load_png(std::path::Path::new(&p)) {
                Ok(img) => Some(img),
                Err(e) => {
                    eprintln!("canvas-viewer: {e}");
                    std::process::exit(1);
                }
            },
            None => None,
        },
        title: value("--title"),
    };
    let event_loop = match EventLoop::new() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("canvas-viewer: no event loop: {e}");
            std::process::exit(1);
        }
    };
    let mut app = App {
        dark: options.dark,
        options,
        window: None,
        surface: None,
        ctx: RasterContext::new(),
        formats: TextFormats::new(None),
        hover: None,
        mouse_seen: None,
        pixmap: None,
        start: Instant::now(),
        frames: Vec::new(),
        captured: false,
        error: None,
    };
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("canvas-viewer: {e}");
    }
    app.write_log();
    if let Some(e) = app.error {
        eprintln!("canvas-viewer: {e}");
        std::process::exit(1);
    }
}

impl App {
    fn theme(&self) -> Theme {
        if self.dark {
            Theme::dark()
        } else {
            Theme::light()
        }
    }

    /// The demo pointer: a slow tour over the button grid, the toolbar and the sidebar.
    fn demo_pointer(&self) -> (f32, f32) {
        let t = self.start.elapsed().as_secs_f32();
        let stops: [(f32, f32); 8] = [
            (188.0, 96.0),
            (188.0, 222.0),
            (360.0, 398.0),
            (700.0, 78.0),
            (900.0, 78.0),
            (760.0, 400.0),
            (760.0, 520.0),
            (1180.0, 228.0),
        ];
        let seg = t / 1.2;
        let i = seg.floor() as usize % stops.len();
        let j = (i + 1) % stops.len();
        let k = seg.fract();
        let k = k * k * (3.0 - 2.0 * k);
        (stops[i].0 + (stops[j].0 - stops[i].0) * k, stops[i].1 + (stops[j].1 - stops[i].1) * k)
    }

    fn redraw(&mut self) -> Result<(), String> {
        let Some(window) = self.window.clone() else { return Ok(()) };
        let size = window.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));
        let scale = window.scale_factor() as f32;
        let theme = self.theme();
        let hover = match (self.options.demo, self.mouse_seen) {
            (true, None) => Some(self.demo_pointer()),
            (true, Some(seen)) if seen.elapsed() > Duration::from_secs(3) => Some(self.demo_pointer()),
            _ => self.hover,
        };
        let Some(surface) = self.surface.as_mut() else { return Ok(()) };
        surface
            .resize(NonZeroU32::new(w).ok_or("width")?, NonZeroU32::new(h).ok_or("height")?)
            .map_err(|e| e.to_string())?;
        if let Some(img) = &self.options.image {
            // A render shown 1:1 (cropped to the window, the rest left grey).
            let mut buffer = surface.buffer_mut().map_err(|e| e.to_string())?;
            for y in 0..h {
                for x in 0..w {
                    let i = (y * w + x) as usize;
                    buffer[i] = if x < img.width && y < img.height {
                        let p = img.px(x, y);
                        (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32
                    } else {
                        0x00C0_C0C0
                    };
                }
            }
            buffer.present().map_err(|e| e.to_string())?;
            if !self.captured && self.start.elapsed() > Duration::from_secs(3) {
                self.captured = true;
            }
            return Ok(());
        }
        if self.pixmap.as_ref().is_none_or(|p| p.width() != w || p.height() != h) {
            self.pixmap = Some(Pixmap::new(w, h).ok_or("pixmap")?);
        }
        let start = Instant::now();
        let pixmap = self.pixmap.as_mut().ok_or("pixmap")?;
        {
            let canvas = RasterCanvas::new(&self.ctx, pixmap, scale, &theme, &self.formats);
            canvas.clear(theme.window_background);
            sheet::paint(&canvas, hover);
            if let Some((x, y)) = hover.filter(|_| self.mouse_seen.is_none_or(|s| s.elapsed() > Duration::from_secs(3))) {
                // The demo pointer itself, so a watcher sees what is hovered.
                use kubuno_drive_desktop_app_controls::{Canvas, Rect};
                canvas.fill_rounded(&Rect::new(x - 5.0, y - 5.0, x + 5.0, y + 5.0), 5.0, &theme.danger.faded(0.8));
            }
        }
        let paint_ms = start.elapsed().as_secs_f64() * 1000.0;
        let mut buffer = surface.buffer_mut().map_err(|e| e.to_string())?;
        for (dst, src) in buffer.iter_mut().zip(pixmap.data().as_chunks::<4>().0) {
            // The sheet is opaque: premultiplied = straight.
            *dst = (src[0] as u32) << 16 | (src[1] as u32) << 8 | src[2] as u32;
        }
        buffer.present().map_err(|e| e.to_string())?;
        let total_ms = start.elapsed().as_secs_f64() * 1000.0;
        self.frames.push((paint_ms, total_ms));

        if !self.captured && self.start.elapsed() > Duration::from_secs(3) {
            if let Some(path) = &self.options.capture {
                let png = encode_png(w, h, pixmap.data())?;
                std::fs::write(path, png).map_err(|e| e.to_string())?;
            }
            self.captured = true;
        }
        Ok(())
    }

    fn write_log(&self) {
        let Some(path) = &self.options.log else { return };
        let mut s = String::new();
        let os = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
        let (w, h, scale) = self
            .window
            .as_ref()
            .map(|win| (win.inner_size().width, win.inner_size().height, win.scale_factor()))
            .unwrap_or((0, 0, 0.0));
        let _ = writeln!(s, "canvas-viewer {os}: window {w}x{h} px, scale {scale}, {} frames", self.frames.len());
        let mut paint: Vec<f64> = self.frames.iter().skip(1).map(|f| f.0).collect();
        let mut total: Vec<f64> = self.frames.iter().skip(1).map(|f| f.1).collect();
        paint.sort_by(|a, b| a.total_cmp(b));
        total.sort_by(|a, b| a.total_cmp(b));
        if !paint.is_empty() {
            let _ = writeln!(
                s,
                "paint (raster) median {:.2} ms, p90 {:.2} ms; paint + present median {:.2} ms, p90 {:.2} ms; first frame {:.2} ms",
                paint[paint.len() / 2],
                paint[paint.len() * 9 / 10],
                total[total.len() / 2],
                total[total.len() * 9 / 10],
                self.frames[0].1
            );
        }
        let _ = std::fs::write(path, s);
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let title = self.options.title.clone().unwrap_or_else(|| "Kubuno - canvas parity (portable renderer: tiny-skia + parley, Selawik)".to_string());
        let attrs = match &self.options.image {
            Some(img) => Window::default_attributes()
                .with_title(title)
                .with_inner_size(winit::dpi::PhysicalSize::new(img.width, img.height)),
            None => Window::default_attributes().with_title(title).with_inner_size(LogicalSize::new(sheet::WIDTH as f64, sheet::HEIGHT as f64)),
        };
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Rc::new(w),
            Err(e) => {
                self.error = Some(e.to_string());
                event_loop.exit();
                return;
            }
        };
        let context = match softbuffer::Context::new(window.clone()) {
            Ok(c) => c,
            Err(e) => {
                self.error = Some(e.to_string());
                event_loop.exit();
                return;
            }
        };
        match softbuffer::Surface::new(&context, window.clone()) {
            Ok(s) => self.surface = Some(s),
            Err(e) => {
                self.error = Some(e.to_string());
                event_loop.exit();
                return;
            }
        }
        self.window = Some(window.clone());
        self.start = Instant::now();
        window.request_redraw();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(w) = &self.window {
                    let s = w.scale_factor();
                    self.hover = Some(((position.x / s) as f32, (position.y / s) as f32));
                    self.mouse_seen = Some(Instant::now());
                    w.request_redraw();
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.hover = None;
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => match event.logical_key {
                Key::Named(NamedKey::Escape) => event_loop.exit(),
                Key::Character(c) if c.eq_ignore_ascii_case("t") => {
                    self.dark = !self.dark;
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
                _ => {}
            },
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.redraw() {
                    self.error = Some(e);
                    event_loop.exit();
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(limit) = self.options.seconds {
            if self.start.elapsed().as_secs_f64() >= limit {
                event_loop.exit();
                return;
            }
        }
        // The demo animates at ~30 frames per second; otherwise the viewer only paints on input.
        if self.options.demo || (self.options.capture.is_some() && !self.captured) {
            if let Some(w) = &self.window {
                w.request_redraw();
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(33)));
        } else if let Some(limit) = self.options.seconds {
            // Wake up at the time limit even when no input arrives.
            event_loop.set_control_flow(ControlFlow::WaitUntil(self.start + Duration::from_secs_f64(limit.max(0.0))));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}
