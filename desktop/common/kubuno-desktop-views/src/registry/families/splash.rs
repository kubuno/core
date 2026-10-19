//! `<SplashArtwork>` - the artwork of a Kubuno splash screen (`kubuno_desktop_ui::splash`): the module's
//! procedural ground, motif and hero mark, the product name, tagline and version, the status line
//! and its progress bar, the legal and credits lines. Part of the `media` family.
//!
//! It is what the Visual Studio designer shows of a splash screen view (`WindowKind="Splash"`,
//! the « Kubuno Splash Screen » item template), and what `kubuno_desktop::SplashScreen::from_kbview`
//! reads its settings from: the same design draws the real splash window, on its own thread, at
//! start-up. The artwork keeps its 16:10 proportions, centred in the element's box.

#[allow(unused_imports)] // Used by the `component!` invocation below.
use crate::registry::macros::component;

use crate::binding::{PropSource, ViewModel};
use crate::node::{PaintCx, ViewNode};
use crate::props::{BuildError, Props};

use kubuno_desktop_ui::splash::{Artwork, SplashContent};
#[cfg(windows)]
use kubuno_desktop_ui::splash::Parts;
use kubuno_desktop_ui::{Canvas, Rect, Size};

/// The artworks, by their `.kbview` names.
pub const ARTWORKS: &[&str] = &["Kubuno", "Drive", "Chat", "Documents"];

component! {
    mod_name: splash_artwork,
    name: "SplashArtwork",
    doc: "The artwork of a splash screen: the module's procedural artwork and mark, the product name, version, status line, progress bar and legal lines.",
    ctor: kubuno_desktop_ui::splash::SplashContent::new(kubuno_desktop_ui::splash::Artwork::Kubuno),
    children: ChildrenModel::None,
    props: [
        PropertyMeta::new("Artwork", PropKind::Enum(crate::registry::families::media::splash::ARTWORKS), "Kubuno", "Which application's artwork: Kubuno (the shell), Drive, Chat or Documents.").category("Appearance"),
        PropertyMeta::new("Product", PropKind::String, "", "The product name, « Kubuno Drive » (empty: the artwork's).").category("Appearance").bindable(),
        PropertyMeta::new("Version", PropKind::String, "", "The version line, « Version 0.1.0 ».").category("Appearance").bindable(),
        PropertyMeta::new("Tagline", PropKind::String, "", "The line under the product name (empty: the artwork's).").category("Appearance").bindable(),
        PropertyMeta::new("Status", PropKind::String, "Initialisation des modules…", "The status line: the start-up step in progress.").category("Appearance").bindable(),
        PropertyMeta::new("Progress", PropKind::F32, "-1", "The progress of the start-up, 0 to 1; below 0, an indeterminate shimmer.").category("Behavior").bindable(),
        PropertyMeta::new("License", PropKind::String, "AGPL-3.0-or-later", "The licence named on the legal line.").category("Appearance"),
        PropertyMeta::new("Credits", PropKind::String, "", "The credits line (empty: the default one).").category("Appearance").bindable(),
    ],
    events: [],
    smoke: |content| {
        let _ = content.title_parts();
        content
    },
    build: |props, _cx| {
        Ok(Box::new(crate::registry::families::media::splash::SplashArtworkNode::read(props)?) as Box<dyn ViewNode>)
    },
}

/// `<SplashArtwork>`'s live node.
pub struct SplashArtworkNode {
    artwork: PropSource<String>,
    product: PropSource<String>,
    version: PropSource<String>,
    tagline: PropSource<String>,
    status: PropSource<String>,
    progress: PropSource<f32>,
    license: PropSource<String>,
    credits: PropSource<String>,
    /// The artwork rendered into pixels for a surface without Direct2D (the portable renderer): the
    /// key it was rendered for (scale and content) and the image.
    #[cfg_attr(not(windows), allow(dead_code))]
    still: Option<(String, kubuno_desktop_gfx::Image)>,
}

impl SplashArtworkNode {
    fn read(props: &Props<'_>) -> Result<Self, BuildError> {
        Ok(Self {
            artwork: props.enum_("Artwork", "Kubuno")?,
            product: props.str("Product", "")?,
            version: props.str("Version", "")?,
            tagline: props.str("Tagline", "")?,
            status: props.str("Status", "Initialisation des modules…")?,
            progress: props.f32("Progress", -1.0)?,
            license: props.str("License", "AGPL-3.0-or-later")?,
            credits: props.str("Credits", "")?,
            still: None,
        })
    }

    /// The artwork for a surface without Direct2D (the portable renderer): the splash rendered off
    /// screen at the device size (`render_still`, the same drawing the splash window shows), its
    /// shadow margin cut off, drawn as an image. Kept until the scale or the content changes.
    #[cfg(windows)]
    fn paint_still(&mut self, c: &dyn Canvas, origin: (f32, f32), scale: f32, content: &SplashContent) -> bool {
        if !c.has_canvas_v2() {
            return false;
        }
        let device = scale * c.scale().max(0.1);
        let key = format!("{device:.4}|{content:?}");
        if self.still.as_ref().is_none_or(|(k, _)| *k != key) {
            self.still = None;
            let Ok(still) = kubuno_desktop_ui::splash::render_still(content, device) else { return false };
            let m = still.margin as usize;
            let (w, h) = (still.width as usize, still.height as usize);
            let (cw, ch) = (w.saturating_sub(2 * m), h.saturating_sub(2 * m));
            let mut rgba = Vec::with_capacity(cw * ch * 4);
            for y in m..m + ch {
                let row = &still.pixels[(y * w + m) * 4..(y * w + m + cw) * 4];
                rgba.extend(row.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]));
            }
            let Some(image) = kubuno_desktop_gfx::Image::from_premultiplied_rgba(cw as u32, ch as u32, rgba) else { return false };
            self.still = Some((key, image));
        }
        let Some((_, image)) = self.still.as_ref() else { return false };
        let art = (kubuno_desktop_ui::splash::art::WIDTH, kubuno_desktop_ui::splash::art::HEIGHT);
        let dest = Rect::new(origin.0, origin.1, origin.0 + art.0 * scale, origin.1 + art.1 * scale);
        c.draw_image(image, &dest, None, 1.0, None);
        true
    }

    /// What the splash shows, from the element's properties.
    pub fn content(&self, vm: &dyn ViewModel) -> SplashContent {
        content_of(
            &self.artwork.resolve(vm),
            &self.product.resolve(vm),
            &self.version.resolve(vm),
            &self.tagline.resolve(vm),
            &self.status.resolve(vm),
            self.progress.resolve(vm),
            &self.license.resolve(vm),
            &self.credits.resolve(vm),
        )
    }
}

/// The splash content of a `<SplashArtwork>`'s property values (empty strings take the artwork's
/// defaults).
#[allow(clippy::too_many_arguments)]
pub fn content_of(artwork: &str, product: &str, version: &str, tagline: &str, status: &str, progress: f32, license: &str, credits: &str) -> SplashContent {
    let art = Artwork::from_name(artwork).unwrap_or(Artwork::Kubuno);
    let mut content = SplashContent::new(art);
    if !product.trim().is_empty() {
        content.product = product.trim().to_string();
    }
    content.version = version.to_string();
    if !tagline.is_empty() {
        content.tagline = tagline.to_string();
    }
    content.status = status.to_string();
    content.progress = (0.0..=1.0).contains(&progress).then_some(progress);
    content.legal = kubuno_desktop_ui::splash::legal_line(license);
    if !credits.is_empty() {
        content.credits = credits.to_string();
    }
    content
}

/// The design space scaled to fit `bounds`, centred: its origin and scale.
pub fn fit(bounds: Rect) -> ((f32, f32), f32) {
    let (w, h) = (bounds.right - bounds.left, bounds.bottom - bounds.top);
    let scale = (w / kubuno_desktop_ui::splash::art::WIDTH).min(h / kubuno_desktop_ui::splash::art::HEIGHT).max(0.0);
    let origin = (bounds.left + (w - kubuno_desktop_ui::splash::art::WIDTH * scale) / 2.0, bounds.top + (h - kubuno_desktop_ui::splash::art::HEIGHT * scale) / 2.0);
    (origin, scale)
}

impl ViewNode for SplashArtworkNode {
    fn measure(&self, _c: &dyn Canvas, _vm: &dyn ViewModel) -> Size {
        Size::new(kubuno_desktop_ui::splash::art::WIDTH, kubuno_desktop_ui::splash::art::HEIGHT)
    }

    fn paint(&mut self, cx: &mut PaintCx<'_>, bounds: Rect) {
        let vm: &dyn ViewModel = &*cx.vm;
        let c = cx.canvas;
        let content = self.content(vm);
        let (origin, scale) = fit(bounds);
        #[cfg(windows)]
        let painted = match c.graphics_renderer() {
            Some(renderer) if scale > 0.0 => {
                let rt: &windows::Win32::Graphics::Direct2D::ID2D1RenderTarget = &renderer.d2d_context;
                kubuno_desktop_ui::splash::art::paint(rt, origin, scale, &content, Parts::All { progress: content.progress, phase: 0.45 }).is_ok()
            }
            _ if scale > 0.0 => self.paint_still(c, origin, scale, &content),
            _ => false,
        };
        // Off Windows the artwork is not painted yet (Direct2D): the element says so where it stands.
        #[cfg(not(windows))]
        let painted = {
            let _ = (origin, scale, &content);
            false
        };
        if painted {
            c.note_drawn(&bounds);
        } else if cx.design.is_some() || cfg!(not(windows)) {
            crate::node::custom::paint_placeholder(c, bounds, "SplashArtwork", "The splash artwork is drawn with Direct2D");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_splash_artwork_compiles_and_takes_the_artwork_defaults() {
        let src = r#"<Panel WindowKind="Splash"><SplashArtwork Artwork="Drive" Version="Version 0.1.0" Progress="0.4" Dock="Fill"/></Panel>"#;
        assert!(crate::compile::compile(src).is_ok(), "{:?}", crate::compile::compile(src).err());
        let bad = r#"<Panel><SplashArtwork Artwork="Calendar"/></Panel>"#;
        assert!(crate::compile::compile(bad).is_err(), "an unknown artwork is refused");
        let c = content_of("Drive", "", "Version 0.1.0", "", "Démarrage…", 0.4, "MIT", "");
        assert_eq!(c.product, "Kubuno Drive");
        assert_eq!(c.tagline, Artwork::Drive.tagline());
        assert_eq!(c.progress, Some(0.4));
        assert_eq!(c.legal, "© Kubuno contributors · MIT");
        assert_eq!(content_of("Chat", "", "", "", "", -1.0, "", "").progress, None);
    }

    #[test]
    fn the_artwork_fits_its_box_centred() {
        let ((x, y), s) = fit(Rect::new(0.0, 0.0, 400.0, 400.0));
        assert_eq!(s, 0.5);
        assert_eq!((x, y), (0.0, 75.0));
        let ((x, y), s) = fit(Rect::new(10.0, 10.0, 810.0, 510.0));
        assert_eq!((s, x, y), (1.0, 10.0, 10.0));
    }
}
