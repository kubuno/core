//! The fonts the Kubuno desktop bundles on every OS.
//!
//! Owner decision D1 (2026-10-16, PORTABLE-DESKTOP.md 5.1): the interface is set in **Selawik**, bundled
//! on Windows, Linux and macOS alike, so the same font files produce the same pixels everywhere.
//! Selawik is Microsoft's open font (SIL Open Font License 1.1, see `fonts/selawik/OFL.txt`), metric
//! compatible with Segoe UI, taken unmodified from the official release
//! (<https://github.com/microsoft/Selawik/releases/tag/1.01>, `Selawik_Release.zip`).
//!
//! The files are embedded (`include_bytes!`) and handed to the text engines from memory: nothing is
//! installed or registered with the operating system. Documents use the system fonts of each OS
//! (decision D2) and are not covered here.

/// The family name the bundled UI faces declare.
pub const UI_FAMILY: &str = "Selawik";

/// One bundled face: its file name, CSS weight and bytes.
#[derive(Clone, Copy, Debug)]
pub struct Face {
    pub file: &'static str,
    /// The face's family name as the font itself declares it (Selawik 1.01 has no typographic family
    /// entry, so each weight other than Regular/Bold is its own family name).
    pub family: &'static str,
    pub weight: u16,
    pub italic: bool,
    pub data: &'static [u8],
}

/// The UI faces, lightest first. Selawik 1.01 has five weights and no italics.
pub const UI_FACES: &[Face] = &[
    Face { file: "selawkl.ttf", family: "Selawik Light", weight: 300, italic: false, data: include_bytes!("../fonts/selawik/selawkl.ttf") },
    Face { file: "selawksl.ttf", family: "Selawik Semilight", weight: 350, italic: false, data: include_bytes!("../fonts/selawik/selawksl.ttf") },
    Face { file: "selawk.ttf", family: "Selawik", weight: 400, italic: false, data: include_bytes!("../fonts/selawik/selawk.ttf") },
    Face { file: "selawksb.ttf", family: "Selawik Semibold", weight: 600, italic: false, data: include_bytes!("../fonts/selawik/selawksb.ttf") },
    Face { file: "selawkb.ttf", family: "Selawik", weight: 700, italic: false, data: include_bytes!("../fonts/selawik/selawkb.ttf") },
];

/// The slant of a synthesised italic, in degrees (Selawik has no italic face): the 14° every
/// browser and the portable text stack (fontique) use, so an italic reads the same on the desktop
/// and on the web.
pub const SYNTHETIC_OBLIQUE_DEGREES: f32 = 14.0;

/// The licence the font files are distributed under (to ship next to a binary or show in an About box).
pub const UI_FONT_LICENSE: &str = include_str!("../fonts/selawik/OFL.txt");

/// Selawik has no medium (500) face: a medium weight is set in the Semibold face (owner decision,
/// 2026-10-16). The UI asks for medium for its emphasised labels (tabs, headings, strong body), which
/// Segoe UI Variable draws visibly heavier than regular; CSS matching would fall back to Regular and
/// lose that emphasis.
pub const MEDIUM_RANGE: std::ops::Range<u16> = 500..600;

/// The weight the UI is drawn with for a requested `weight`: a medium ([`MEDIUM_RANGE`]) is drawn
/// with **Selawik Semibold** (600), not with Regular as the CSS matching rule would pick; any other
/// weight is kept.
pub fn ui_weight(weight: u16) -> u16 {
    if MEDIUM_RANGE.contains(&weight) {
        600
    } else {
        weight
    }
}

/// The bundled face closest to `weight` (after [`ui_weight`]), by the CSS font matching rule
/// (section 5.2 of CSS Fonts 4): for 400..=500 try up to 500 first, then lighter, then heavier;
/// below 400 lighter first; above 500 heavier first. Deterministic, so every backend picks the
/// same face.
///
/// There is no italic face either: italics are synthesised (an oblique, see
/// [`SYNTHETIC_OBLIQUE_DEGREES`]).
pub fn ui_face_for_weight(weight: u16) -> &'static Face {
    let weight = ui_weight(weight);
    let exact = UI_FACES.iter().find(|f| f.weight == weight);
    if let Some(f) = exact {
        return f;
    }
    let lighter = || UI_FACES.iter().filter(|f| f.weight < weight).max_by_key(|f| f.weight);
    let heavier = || UI_FACES.iter().filter(|f| f.weight > weight).min_by_key(|f| f.weight);
    let found = if (400..=500).contains(&weight) {
        UI_FACES
            .iter()
            .filter(|f| f.weight > weight && f.weight <= 500)
            .min_by_key(|f| f.weight)
            .or_else(lighter)
            .or_else(heavier)
    } else if weight < 400 {
        lighter().or_else(heavier)
    } else {
        heavier().or_else(lighter)
    };
    // UI_FACES is never empty.
    found.unwrap_or(&UI_FACES[2])
}

/// Whether `family` names the INTERFACE font rather than a document font: the Windows UI families
/// the framework names today (Segoe UI and its Variable optical sizes, the WinForms message fonts),
/// the bundled family itself and the generic UI names. The portable backend sets every such family
/// in the bundled UI font (decision D1); any other family is a document font, taken from the system
/// of each OS (decision D2). The icon and symbol fonts of the Segoe family are not UI text.
pub fn is_ui_family(family: &str) -> bool {
    let f = family.trim();
    if f.is_empty() {
        return true;
    }
    let lower = f.to_ascii_lowercase();
    if lower.starts_with("segoe ui") {
        return !matches!(lower.as_str(), "segoe ui symbol" | "segoe ui emoji" | "segoe ui historic");
    }
    matches!(
        lower.as_str(),
        "selawik"
            | "selawik light"
            | "selawik semilight"
            | "selawik semibold"
            | "microsoft sans serif"
            | "ms shell dlg"
            | "ms shell dlg 2"
            | "tahoma"
            | "system-ui"
            | "ui-sans-serif"
            | "sans-serif"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_families_are_told_apart_from_document_fonts() {
        for f in ["Segoe UI", "Segoe UI Variable Text", "segoe ui variable display", "Selawik", "", "MS Shell Dlg 2", "Tahoma"] {
            assert!(is_ui_family(f), "{f}");
        }
        for f in ["Arial", "Times New Roman", "Segoe Fluent Icons", "Segoe UI Emoji", "Calibri", "Consolas"] {
            assert!(!is_ui_family(f), "{f}");
        }
    }

    #[test]
    fn every_face_is_a_truetype_file() {
        for face in UI_FACES {
            assert_eq!(&face.data[..4], &[0, 1, 0, 0], "{}", face.file);
        }
        assert!(UI_FONT_LICENSE.contains("SIL Open Font License"));
    }

    #[test]
    fn weight_matching_follows_css() {
        assert_eq!(ui_face_for_weight(400).weight, 400);
        // 500 (medium) has no face: the owner's rule sets it in Semibold (CSS would pick Regular).
        assert_eq!(ui_face_for_weight(500).weight, 600);
        assert_eq!(ui_face_for_weight(550).weight, 600);
        assert_eq!(ui_face_for_weight(450).weight, 400);
        assert_eq!(ui_weight(500), 600);
        assert_eq!(ui_weight(400), 400);
        assert_eq!(ui_face_for_weight(600).weight, 600);
        assert_eq!(ui_face_for_weight(650).weight, 700);
        assert_eq!(ui_face_for_weight(200).weight, 300);
        assert_eq!(ui_face_for_weight(900).weight, 700);
    }
}
