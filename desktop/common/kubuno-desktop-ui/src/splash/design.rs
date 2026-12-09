//! The portable half of the splash design: the artworks, their colours, the layout of the 800 x 500
//! design space and the parts a painter draws. The painting itself is `art` (Direct2D, Windows).

use crate::loc::tx;
use crate::Rect;

/// The design width of the card, in DIP.
pub const WIDTH: f32 = 800.0;
/// The design height of the card, in DIP.
pub const HEIGHT: f32 = 500.0;
/// The card's corner radius (Windows 11's large-window radius, a little rounder).
pub const RADIUS: f32 = 12.0;

/// Which application's artwork.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Artwork {
    /// The shell (`kubuno-desktop`): the Kubuno mark - aperture rings and floating cubes.
    Kubuno,
    /// Drive: stacked storage slabs and data streams, amber status lights.
    Drive,
    /// Chat: ripples and speech bubbles in sky and teal.
    Chat,
    /// Documents (Office): fanned pages and a sweeping ribbon in azure.
    Documents,
}

impl Artwork {
    pub const ALL: [Artwork; 4] = [Artwork::Kubuno, Artwork::Drive, Artwork::Chat, Artwork::Documents];

    /// Its name in a `.kbview` (`Artwork="Drive"`).
    pub fn name(self) -> &'static str {
        match self {
            Artwork::Kubuno => "Kubuno",
            Artwork::Drive => "Drive",
            Artwork::Chat => "Chat",
            Artwork::Documents => "Documents",
        }
    }

    /// The artwork named `name` (case-insensitive; « Desktop » and « Shell » are the Kubuno one,
    /// « Office » the Documents one).
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "kubuno" | "desktop" | "shell" => Some(Artwork::Kubuno),
            "drive" | "files" => Some(Artwork::Drive),
            "chat" => Some(Artwork::Chat),
            "documents" | "office" | "docs" => Some(Artwork::Documents),
            _ => None,
        }
    }

    /// The product it stands for.
    pub fn product(self) -> &'static str {
        match self {
            Artwork::Kubuno => "Kubuno Desktop",
            Artwork::Drive => "Kubuno Drive",
            Artwork::Chat => "Kubuno Chat",
            Artwork::Documents => "Kubuno Documents",
        }
    }

    /// Its default tagline.
    pub fn tagline(self) -> &'static str {
        match self {
            Artwork::Kubuno => tx("ui_your_sovereign_cloud_right_on_your_desktop", "Your sovereign cloud, right on your desktop."),
            Artwork::Drive => tx("ui_your_files_everywhere_synced_on_your_own_server", "Your files everywhere, synced on your own server."),
            Artwork::Chat => tx("ui_messages_and_meetings_directly_connected", "Messages and meetings, directly connected."),
            Artwork::Documents => tx("ui_write_lay_out_share", "Write, lay out, share."),
        }
    }

    /// Its colours.
    pub fn palette(self) -> Palette {
        match self {
            // The Kubuno logo's blue (#2563EB) and its cube's lavender, with a violet spark.
            Artwork::Kubuno => Palette { ink: 0x050A1F, deep: 0x0B1645, mid: 0x1D3DB8, accent: 0x2563EB, light: 0xA5B8FB, spark: 0x8B5CF6 },
            // The Drive logo: cobalt slabs, sky line, amber lights.
            Artwork::Drive => Palette { ink: 0x030B20, deep: 0x07194A, mid: 0x1547C9, accent: 0x2563EB, light: 0x7DD3FC, spark: 0xFACC15 },
            // The Chat logo's sky hexagon, with cyan and teal.
            Artwork::Chat => Palette { ink: 0x021420, deep: 0x05283E, mid: 0x0369A1, accent: 0x0EA5E9, light: 0x67E8F9, spark: 0x2DD4BF },
            // The Documents logo: azure hexagon, light-blue page, navy badge.
            Artwork::Documents => Palette { ink: 0x020D22, deep: 0x062049, mid: 0x0A4F9E, accent: 0x0078D4, light: 0x78B0F0, spark: 0xD6E6FB },
        }
    }
}

/// The colours of an artwork, as `0xRRGGBB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// The darkest ground (behind the type).
    pub ink: u32,
    /// The ground.
    pub deep: u32,
    /// The lit ground (toward the hero).
    pub mid: u32,
    /// The module's accent (its logo's main colour).
    pub accent: u32,
    /// The light tint (lines, glows).
    pub light: u32,
    /// The second accent (sparks, packets).
    pub spark: u32,
}

/// Where everything goes in the 800 × 500 design space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    pub card: Rect,
    /// The small Kubuno mark, top left.
    pub mark: Rect,
    /// « KUBUNO », beside it.
    pub eyebrow: Rect,
    /// « Kubuno », light, above the product name.
    pub lead: Rect,
    /// The product name, large.
    pub title: Rect,
    pub tagline: Rect,
    pub version: Rect,
    pub status: Rect,
    /// The progress bar's track.
    pub progress: Rect,
    pub legal: Rect,
    pub credits: Rect,
    /// The hero mark's centre and size.
    pub hero: (f32, f32),
    pub hero_size: f32,
}

impl Layout {
    /// The one layout of the splash.
    pub fn standard() -> Self {
        Self {
            card: Rect::new(0.0, 0.0, WIDTH, HEIGHT),
            mark: Rect::new(48.0, 42.0, 78.0, 72.0),
            eyebrow: Rect::new(88.0, 42.0, 380.0, 72.0),
            lead: Rect::new(47.0, 138.0, 468.0, 176.0),
            title: Rect::new(44.0, 166.0, 470.0, 256.0),
            tagline: Rect::new(48.0, 262.0, 470.0, 286.0),
            version: Rect::new(48.0, 294.0, 470.0, 314.0),
            status: Rect::new(48.0, 382.0, 460.0, 402.0),
            progress: Rect::new(48.0, 412.0, 460.0, 414.5),
            legal: Rect::new(48.0, 434.0, 620.0, 450.0),
            credits: Rect::new(48.0, 452.0, 700.0, 468.0),
            hero: (606.0, 232.0),
            hero_size: 250.0,
        }
    }

    /// The hero's square.
    pub fn hero_rect(&self) -> Rect {
        let h = self.hero_size / 2.0;
        Rect::new(self.hero.0 - h, self.hero.1 - h, self.hero.0 + h, self.hero.1 + h)
    }
}

/// Which parts of the splash to paint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Parts {
    /// The card: ground, motif, hero, type - all but the status line and the progress bar.
    Static,
    /// The status line and the progress bar (`progress` as displayed; `phase` drives the
    /// indeterminate shimmer, `0..1`).
    Dynamic { progress: Option<f32>, phase: f32 },
    /// Both: a still of the whole splash (the designer's preview).
    All { progress: Option<f32>, phase: f32 },
}
