//! The portable (OS-neutral) Kubuno mobile renderer.
//!
//! It lays out and paints a `.kbview`/`.kbcontrol` (parsed with the shared Kubuno grammar) into a CPU pixmap -
//! [`taffy`] flexbox layout, [`tiny_skia`] rasterisation (see `view`) - then shows it on a `wgpu` surface with a
//! plain textured full-screen draw. It knows nothing about a window system: the OS shell (`android/`, `ios/`)
//! creates the window, the wgpu device and the surface, loads a font, and calls [`Painter::paint_view`].
//!
//! The presentation step only needs a basic render pipeline (no compute shaders), so it runs on any GPU the
//! shells meet - including the iOS Simulator, whose Metal lacks the indirect compute dispatch a GPU vector
//! renderer needs. The view is re-rasterised only when it (or the surface size) changes.
//!
//! This crate is the *shared* engine every Kubuno mobile app runs on; it holds no module's app. A module ships its
//! mobile app in its own repository (`<module>/mobile`): its screens, its [`App`] descriptor and any control of its
//! own as a [`HostControl`] (e.g. Maps' `MapView`) and the images its screens show ([`register_image`], e.g. the
//! Photos sample photos), handed to the Android / iOS shell by a thin entry point.

mod data;
mod host;
mod icons;
mod images;
mod scroll;
mod tasks;
mod text_input;
mod view;
pub use data::{set_data, Scope, Value};
pub use tasks::{post_ui, run_ui_tasks, set_waker};
/// Gesture scrolling: the shell turns a one-finger drag over a `ScrollArea` into [`scroll_by`] on the id it got from
/// [`Painter::resolve_drag`]. The engine clamps the offset and re-rasterises; a drag over no scroll area pans the
/// host controls (a map) as before. An app may also jump an area to its newest content with [`scroll_to_end`] on the
/// id [`scroll_area_id`] gives it (the complement to authoring `ScrollArea Anchor="End"`).
pub use scroll::{scroll_by, scroll_to_end};
pub use view::scroll_area_id;
/// Text input of the general input controls: the shells translate keys into [`InputKey`] and pass them to
/// [`input_key`]; apps read and set field values ([`input_value`], [`input_set_value`]) and may move the focus.
pub use text_input::{
    blur as input_blur, clear as input_clear, focus as input_focus, focused as input_focused, handle_key as input_key,
    set_value as input_set_value, value as input_value, FieldSpec, Key as InputKey,
};
pub use host::{register_host_control, HostCanvas, HostControl, HostElement, HostRect};
/// Images an `Image="…"` box shows: [`register_image`] for an app's embedded ('static) JPEG, and
/// [`register_dynamic_image`] for bytes fetched at runtime (a server thumbnail / avatar / photo), bound per repeater
/// row with `Image="{Bind key}"`. The dynamic set is byte-capped and LRU-evicted; [`release_images`] frees it when
/// the app is hidden, and [`unregister_dynamic_image`] drops one key.
pub use images::{decode_jpeg, register_dynamic_image, register_image, release_images, unregister_dynamic_image};
pub use view::{hit_test, render_view, view_hits, view_targets, Hit, Rgba, ScrollTarget};

/// The rasteriser the renderer paints with, re-exported so an app's host controls use the very same version.
pub use tiny_skia;

/// Gesture API for the shells: a one-finger drag (`gesture_pan`), a two-finger pinch (`gesture_zoom`) and a reset
/// (`gesture_reset`), routed to the app's host controls. Deltas and focus are in physical pixels; `w`,`h` is the
/// surface size.
pub use host::{pan as gesture_pan, reset as gesture_reset, zoom as gesture_zoom};

/// A mobile app the shells run: a module's app, described by the module itself (e.g.
/// `kubuno_maps_mobile_common::APP` in `maps/mobile`) and handed to the Android / iOS shell by the module's own
/// entry point.
#[derive(Clone, Copy)]
pub struct App {
    /// The lowercase module id (`"maps"`).
    pub id: &'static str,
    /// The display name (`"Kubuno Maps"`).
    pub label: &'static str,
    /// The screens the app shows (the home screen first). Without [`Self::view_index`] the shell cycles through them
    /// on tap (the demo); with it, the app chooses which one is shown from its own state.
    pub views: &'static [&'static str],
    /// Called once on the UI thread before the first frame: registers the app's host controls and seeds its state.
    pub setup: fn(),
    /// Handle a resolved tap - the top-most `x:Name`/evented element under the touch (see [`TapEvent`]) - by mutating
    /// the app's own state. `None` keeps the shell's tap-to-advance demo (for an app not wired yet).
    pub on_event: Option<fn(&TapEvent)>,
    /// The index into [`Self::views`] to show now, read from the app's state after each event. `None` keeps the
    /// shell's own cycling index.
    pub view_index: Option<fn() -> usize>,
}

/// An event a view raised for the app: a tap on an element (its `OnClick`), or a text field's event (`OnTextChanged`,
/// `OnSearch`, `OnKeyDown`). The shells hand it to [`App::on_event`]; the engine runs no app logic itself.
#[derive(Clone, Debug, PartialEq)]
pub struct TapEvent {
    /// The element's `x:Name`, if any.
    pub name: Option<String>,
    /// The handler the view named for this event (`OnClick="…"`, `OnSearch="…"`…), or empty.
    pub handler: String,
    /// The touch point (physical px); 0 for a keyboard event.
    pub x: f32,
    pub y: f32,
    /// A text field's value, for its events; `None` for a tap.
    pub text: Option<String>,
    /// The key behind an `OnKeyDown` / `OnSearch` (`"Enter"`); `None` otherwise.
    pub key: Option<String>,
    /// The `Repeater` item index of the tapped element (the innermost repeater when nested), so the app knows which
    /// row of a bound list was tapped; `None` for an element outside any repeater or for a keyboard event.
    pub item: Option<usize>,
}

/// Tell the text input which editable fields the view on screen has (from its [`view_hits`]): their declarations,
/// static text, events and tab order, for Enter's next-field and the fields' events. [`Painter::paint_view`] does it
/// each time it lays a view out; a tool or a test that lays views out without a GPU calls it itself.
pub fn register_input_fields(hits: &[Hit]) {
    text_input::set_view_fields(
        hits.iter()
            .filter_map(|h| {
                Some(text_input::ViewField {
                    name: h.name.clone()?,
                    spec: h.field.clone()?,
                    initial: h.text.clone().unwrap_or_default(),
                    events: h.events.clone(),
                })
            })
            .collect(),
    );
}

/// What a resolved tap asks of the shell, so it can manage the soft keyboard. The engine has already updated the
/// keyboard focus (focusing a text field, or blurring on any other tap), so the shell may simply show the keyboard
/// while [`input_focused`] is `Some` and hide it otherwise; the variant spells out the common cases.
#[derive(Clone, Debug, PartialEq)]
pub enum Tap {
    /// The touch hit nothing tappable: focus was dropped, the shell hides the keyboard.
    Ignored,
    /// The touch focused a text field: the shell shows the soft keyboard.
    Focused,
    /// The touch fired an app handler: the shell runs it ([`App::on_event`]) and hides the keyboard.
    Event(TapEvent),
}

use std::borrow::Cow;
use std::sync::Arc;

/// A loaded font: the regular weight, and optionally a bold weight (read with skrifa for metrics and glyph
/// outlines). The shell reads the files from the device (e.g. Android's `/system/fonts`); when no bold file is
/// given, the renderer synthesises bold by stroking the glyphs.
pub struct FontHandle {
    regular: Arc<Vec<u8>>,
    bold: Option<Arc<Vec<u8>>>,
}

impl FontHandle {
    /// Wrap the regular TTF/OTF bytes. The shell reads them from the device (e.g. Android's /system/fonts).
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self { regular: Arc::new(bytes), bold: None }
    }

    /// Add the bold TTF/OTF bytes, so `FontWeight="SemiBold"`/`"Bold"` uses a real bold face.
    pub fn with_bold(mut self, bold: Vec<u8>) -> Self {
        self.bold = Some(Arc::new(bold));
        self
    }

    /// The font bytes for a weight: the bold face when `bold` and one was given, else the regular face.
    pub(crate) fn data(&self, bold: bool) -> &[u8] {
        match (bold, &self.bold) {
            (true, Some(b)) => b,
            _ => &self.regular,
        }
    }

    /// Whether a real bold face is loaded (otherwise bold is faked by stroking the outlines).
    pub(crate) fn has_bold(&self) -> bool {
        self.bold.is_some()
    }
}

/// The full-screen textured triangle that copies the rasterised view onto the surface.
const BLIT_WGSL: &str = r#"
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VOut {
    var p = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
    var o: VOut;
    o.pos = vec4<f32>(p[i], 0.0, 1.0);
    o.uv = vec2<f32>((p[i].x + 1.0) * 0.5, (1.0 - p[i].y) * 0.5);
    return o;
}

@fragment
fn fs(v: VOut) -> @location(0) vec4<f32> {
    return textureSample(tex, samp, v.uv);
}
"#;

/// The texture holding the last rasterised view, and its bind group.
struct Target {
    texture: wgpu::Texture,
    bind: wgpu::BindGroup,
    width: u32,
    height: u32,
}

/// Rasterises views on the CPU and presents them on a wgpu surface. One per device/surface-format.
pub struct Painter {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    tex_format: wgpu::TextureFormat,
    target: Option<Target>,
    /// The safe-area insets (top, bottom) in physical px given by the shell; `None` uses a phone default.
    safe_area: Option<(f32, f32)>,
    /// What the target currently holds: (view source pointer, length, width, height, insets bits, host version).
    key: Option<(usize, usize, u32, u32, u64, u64)>,
    /// The tappable targets of the view currently in the target, for [`Self::resolve_tap`] (same geometry as drawn).
    hits: Vec<Hit>,
    /// The scrollable areas of the view currently in the target, for [`Self::resolve_drag`] (same geometry as drawn).
    scrolls: Vec<ScrollTarget>,
}

impl Painter {
    /// Build the presentation pipeline for a device and the surface's texture format.
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Result<Self, String> {
        // Upload the (sRGB-encoded) pixels so that sampling then writing the surface round-trips them unchanged.
        let tex_format =
            if format.is_srgb() { wgpu::TextureFormat::Rgba8UnormSrgb } else { wgpu::TextureFormat::Rgba8Unorm };
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("kubuno-blit"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(BLIT_WGSL)),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("kubuno-blit"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("kubuno-blit"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("kubuno-blit"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vs",
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: "fs",
                targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("kubuno-blit"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        Ok(Self {
            pipeline,
            layout,
            sampler,
            tex_format,
            target: None,
            safe_area: None,
            key: None,
            hits: Vec::new(),
            scrolls: Vec::new(),
        })
    }

    /// Resolve a touch at `(x, y)` (physical px) against the view currently on screen, updating the keyboard focus and
    /// telling the shell what to do about the soft keyboard. The top-most element under the touch wins: an editable
    /// text field with an `x:Name` takes the focus ([`Tap::Focused`]); any other named / handler element fires its
    /// `OnClick` ([`Tap::Event`]) and drops the focus; empty space drops the focus ([`Tap::Ignored`]).
    pub fn resolve_tap(&self, x: f32, y: f32) -> Tap {
        let Some(hit) = hit_test(&self.hits, x, y) else {
            text_input::blur();
            return Tap::Ignored;
        };
        if let (Some(_), Some(name)) = (&hit.field, &hit.name) {
            text_input::focus(name);
            return Tap::Focused;
        }
        text_input::blur();
        let handler = hit.events.iter().find(|(e, _)| e == "Click").map(|(_, h)| h.clone()).unwrap_or_default();
        Tap::Event(TapEvent { name: hit.name.clone(), handler, x, y, text: None, key: None, item: hit.item })
    }

    /// Resolve where a one-finger drag starting at `(x, y)` (physical px) should go: the id of the innermost
    /// scrollable `ScrollArea` under the finger (so the shell scrolls THAT area with [`scroll_by`]), or `None` when
    /// nothing scrollable is under the finger (so the shell pans the host controls - a map - as before). The scrolls
    /// are in paint order, so the last match is the innermost.
    pub fn resolve_drag(&self, x: f32, y: f32) -> Option<u64> {
        self.scrolls
            .iter()
            .rev()
            .find(|s| s.rect.contains(x, y) && scroll::is_scrollable(s.id))
            .map(|s| s.id)
    }

    /// Set the safe-area insets (top: status bar / notch / Dynamic Island, bottom: home indicator / gesture bar)
    /// in physical pixels, as the OS reports them. The content is laid out between them; the screen background
    /// still fills the whole surface.
    pub fn set_safe_area(&mut self, top: f32, bottom: f32) {
        self.safe_area = Some((top.max(0.0), bottom.max(0.0)));
    }

    /// Parse a real `.kbview`/`.kbcontrol` with the shared grammar, lay it out, rasterise it (only when it or the
    /// size changed) and present it onto the surface texture.
    #[allow(clippy::too_many_arguments)]
    pub fn paint_view(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface: &wgpu::SurfaceTexture,
        width: u32,
        height: u32,
        font: Option<&FontHandle>,
        src: &str,
    ) -> Result<(), String> {
        let insets = self.safe_area.map_or(0, |(t, b)| ((t.to_bits() as u64) << 32) | b.to_bits() as u64);
        // The data context contributes to the key, so a changed binding / repeater list re-rasterises.
        let state_version = crate::host::version()
            .wrapping_add(crate::data::version().wrapping_mul(1_000_003))
            .wrapping_add(crate::text_input::version().wrapping_mul(1_000_033))
            .wrapping_add(crate::scroll::version().wrapping_mul(1_000_037))
            .wrapping_add(crate::images::version().wrapping_mul(1_000_039));
        let key = (src.as_ptr() as usize, src.len(), width, height, insets, state_version);
        if self.key != Some(key) || self.target.is_none() {
            let pixmap =
                render_view(src, width, height, font, self.safe_area).ok_or("cannot allocate the view pixmap")?;
            // Capture the tappable targets and scrollable areas of this frame (same layout), for resolve_tap /
            // resolve_drag between frames, and tell the text input which editable fields this view has (for Enter's
            // next-field and the fields' events).
            let (hits, scrolls) = view_targets(src, width, height, font, self.safe_area);
            self.hits = hits;
            self.scrolls = scrolls;
            register_input_fields(&self.hits);
            let stale = self.target.as_ref().is_none_or(|t| t.width != width || t.height != height);
            if stale {
                self.target = Some(self.make_target(device, width, height));
            }
            let target = self.target.as_ref().ok_or("no view texture")?;
            queue.write_texture(
                wgpu::ImageCopyTexture {
                    texture: &target.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                pixmap.data(),
                wgpu::ImageDataLayout { offset: 0, bytes_per_row: Some(4 * width), rows_per_image: Some(height) },
                wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            );
            self.key = Some(key);
        }
        let target = self.target.as_ref().ok_or("no view texture")?;
        let view = surface.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder =
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("kubuno-blit") });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("kubuno-blit"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::WHITE), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &target.bind, &[]);
            pass.draw(0..3, 0..1);
        }
        queue.submit(std::iter::once(encoder.finish()));
        Ok(())
    }

    fn make_target(&self, device: &wgpu::Device, width: u32, height: u32) -> Target {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("kubuno-view"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.tex_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let tview = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("kubuno-view"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&tview) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        });
        Target { texture, bind, width, height }
    }
}

/// The renderer's sample screen, authored as a real `.kbview` file edited in Visual Studio and embedded so the exact
/// file the developer edits is the one parsed and rendered - one source of truth across designer and device. It
/// exercises the shared control vocabulary; no module's app lives here (each ships its own in `<module>/mobile`).
pub const SAMPLE_KBVIEW: &str = include_str!("views/home.kbview");

/// A second sample screen: a long list inside a `ScrollArea`, authored in the same shared vocabulary. A fixed header
/// stays put while the finger drags the Repeater-driven list; tapping a row logs its index to prove the hit-testing
/// follows the scroll offset.
pub const SCROLL_DEMO_KBVIEW: &str = include_str!("views/scroll_demo.kbview");

/// The binding-primitives sample screen, authored in the shared vocabulary: a `Repeater` of rows each with a bound
/// server image (`Image="{Bind thumb}"`), a bound colour (`BackColor`/`ForeColor`), and a conditional element
/// (`Icon Visible="{Bind starred}"`), inside a `ScrollArea Anchor="End"` that opens on the newest row. The standalone
/// demo shows it so the four foundational primitives can be tried without any module.
pub const PRIMITIVES_DEMO_KBVIEW: &str = include_str!("views/primitives_demo.kbview");

/// A small JPEG the primitives demo registers as its rows' (dynamic) images, standing in for the server thumbnails a
/// real app downloads. Reused across rows under distinct keys to exercise the per-row `Image="{Bind …}"` binding and
/// the dynamic image registry.
const DEMO_JPEG: &[u8] = include_bytes!("../tests/fixtures/sample.jpg");

/// The renderer's own sample as an [`App`]: what the shells' standalone demo build runs, to try the engine and a
/// shell without any module. It shows the binding-primitives sample, seeding its rows and registering their images.
pub const SAMPLE_APP: App = App {
    id: "sample",
    label: "Kubuno",
    views: &[PRIMITIVES_DEMO_KBVIEW],
    setup: seed_primitives_demo,
    on_event: Some(log_tapped_row),
    view_index: None,
};

/// Seed the primitives demo with 24 rows and register their images, so the standalone demo exercises every binding
/// primitive at once: a per-row dynamic image, a per-row bound colour, a conditional star, and an end-anchored
/// scroll area long enough to drag.
fn seed_primitives_demo() {
    let rows = (1..=24)
        .map(|i| {
            let key = format!("thumb{i}");
            // Every row but each fifth registers an image; the others leave the box showing its background colour,
            // which also proves an unresolved image key falls back cleanly.
            let has_image = i % 5 != 0;
            if has_image {
                register_dynamic_image(&key, DEMO_JPEG);
            }
            let starred = i % 3 == 0; // a conditional star on every third row
            Scope::new()
                .set("thumb", if has_image { key } else { String::new() })
                .set("title", format!("Élément {i}"))
                .set("detail", format!("Ligne {i} - image, couleur et visibilité liées"))
                .set("starred", if starred { "true" } else { "false" })
                .set("row_bg", if starred { "#fff7e0" } else { "#ffffff" })
                .set("title_color", if i % 4 == 0 { "#1a73e8" } else { "#202124" })
        })
        .collect();
    set_data(Scope::new().list("rows", rows));
}

/// The sample's only event: log which row was tapped. A tap after scrolling then shows that the hit-testing used the
/// scroll offset (the correct `item` is reported).
fn log_tapped_row(ev: &TapEvent) {
    log::info!("KUBUNO: sample tap -> {:?} item={:?}", ev.name, ev.item);
}
