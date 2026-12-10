//! Variants of an image resource: one drawing per theme, one drawing per size.
//!
//! An image or an icon may exist in several drawings: one for the dark theme, one made for a
//! larger size. Each drawing is an ordinary entry of the resource file whose name is the name of
//! the image followed by **qualifiers**, the way Windows names the variants of a packaged
//! resource (`logo.theme-dark.png`, `logo.targetsize-32.png`):
//!
//! ```xml
//! <Image Name="paste" File="icons/paste.svg"/>
//! <Image Name="paste.theme-dark" File="icons/dark/paste.svg"/>
//! <Image Name="paste.size-32" File="icons/32/paste.svg"/>
//! <Image Name="paste.size-32.theme-dark" File="icons/dark/32/paste.svg"/>
//! ```
//!
//! * `theme-dark`, `theme-light`: the drawing of that theme. One without a theme serves both.
//! * `size-<n>`: the drawing made for an icon `n` DIP wide. It is shown from 75 % of that size
//!   (a 32 DIP drawing from 24 DIP); below, the next smaller drawing is, and the entry without a
//!   size is the smallest of all.
//!
//! A view names the image alone (`{Res paste}`, `kbres:icons/paste`): the painters ask
//! [`resolve_variant`] which drawing to show for the theme and the size they paint at, so an icon
//! follows a theme switch and picks its large drawing by itself. Being plain entries, the variants
//! are edited like any other image in the resource editor, and translated like any other
//! (`resources.fr.kbres` may hold `logo.theme-dark` too).

use crate::{parse_uri, uri, Kind, Source};

/// The share of its design size from which a sized drawing is shown: a 32 DIP drawing serves
/// from 24 DIP.
pub const SIZE_THRESHOLD: f32 = 0.75;

/// The qualifiers of an entry name.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Qualifiers {
    /// `theme-dark` (`Some(true)`), `theme-light` (`Some(false)`), or a drawing for both themes.
    pub dark: Option<bool>,
    /// `size-<n>`: the size, in DIP, the drawing is made for.
    pub size: Option<f32>,
}

/// `(image name, qualifiers)` of entry `name`: `paste.size-32.theme-dark` is the image `paste`
/// for 32 DIP in the dark theme. A name whose dotted parts are not all qualifiers is an image of
/// its own (`okButton.Image`). Pure.
pub fn split_name(name: &str) -> (&str, Qualifiers) {
    let mut qualifiers = Qualifiers::default();
    let mut base = name;
    while let Some((head, last)) = base.rsplit_once('.') {
        if head.is_empty() {
            break;
        }
        match last {
            "theme-dark" if qualifiers.dark.is_none() => qualifiers.dark = Some(true),
            "theme-light" if qualifiers.dark.is_none() => qualifiers.dark = Some(false),
            _ => match last.strip_prefix("size-").and_then(|n| n.parse::<f32>().ok()).filter(|n| n.is_finite() && *n > 0.0) {
                Some(size) if qualifiers.size.is_none() => qualifiers.size = Some(size),
                _ => break,
            },
        }
        base = head;
    }
    (base, qualifiers)
}

/// The entry to show for image `base` among `names` (the entry names of its set), in the dark or
/// the light theme, `size` DIP wide: `None` when `base` itself is. Pure.
///
/// The drawings of the other theme are left out; then the largest drawing shown at that size is
/// taken (see [`SIZE_THRESHOLD`]); of two drawings of one size, the one made for the theme wins
/// over the one made for both.
pub fn pick<'a>(base: &str, names: impl Iterator<Item = &'a str>, dark: bool, size: f32) -> Option<&'a str> {
    let mut best: Option<(&'a str, Qualifiers)> = None;
    for name in names {
        let (b, q) = split_name(name);
        if b != base || name == base || q.dark.is_some_and(|d| d != dark) {
            continue;
        }
        if q.size.is_some_and(|s| s * SIZE_THRESHOLD > size) {
            continue;
        }
        // Against the unqualified entry (no size, no theme), then against the best so far.
        let better = match best {
            None => true,
            Some((_, held)) => (q.size.unwrap_or(0.0), q.dark.is_some()) > (held.size.unwrap_or(0.0), held.dark.is_some()),
        };
        if better {
            best = Some((name, q));
        }
    }
    best.map(|(name, _)| name)
}

/// The URI of the drawing to paint for image `uri` (`kbres:<set>/<name>`) in the dark or the light
/// theme at `size` DIP: the URI of one of its variants, or `uri` itself. `None` when `uri` is not
/// the URI of an image of a registered set.
pub fn resolve_variant(uri_text: &str, dark: bool, size: f32) -> Option<String> {
    let (set, name) = parse_uri(uri_text)?;
    let sets = crate::ordered();
    let is_image = |kind: &Kind| matches!(kind, Kind::Image | Kind::Icon);
    let owner = sets.iter().filter(|s| set.is_none_or(|wanted| s.name() == wanted)).find_map(|s| {
        let entries = s.entries();
        entries.iter().any(|(n, k)| n == name && is_image(k)).then_some((s, entries))
    });
    let (source, entries): (&std::sync::Arc<dyn Source>, _) = owner?;
    let images = entries.iter().filter(|(_, k)| is_image(k)).map(|(n, _)| n.as_str());
    Some(match pick(name, images, dark, size) {
        // The owning set is named, so that a variant is never taken from another set.
        Some(variant) => uri(source.name(), variant),
        None => uri_text.trim().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualifiers_are_read_from_the_end_of_a_name() {
        assert_eq!(split_name("paste"), ("paste", Qualifiers::default()));
        assert_eq!(split_name("paste.theme-dark"), ("paste", Qualifiers { dark: Some(true), size: None }));
        assert_eq!(split_name("paste.size-32.theme-light"), ("paste", Qualifiers { dark: Some(false), size: Some(32.0) }));
        assert_eq!(split_name("paste.theme-dark.size-32"), ("paste", Qualifiers { dark: Some(true), size: Some(32.0) }));
        // A dotted name that is not made of qualifiers is an image of its own.
        assert_eq!(split_name("okButton.Image"), ("okButton.Image", Qualifiers::default()));
        assert_eq!(split_name("okButton.Image.theme-dark").0, "okButton.Image");
        assert_eq!(split_name("a.size-0"), ("a.size-0", Qualifiers::default()));
        assert_eq!(split_name("a.size-x"), ("a.size-x", Qualifiers::default()));
        assert_eq!(split_name(".theme-dark"), (".theme-dark", Qualifiers::default()));
    }

    const NAMES: &[&str] = &["paste", "paste.theme-dark", "paste.size-32", "paste.size-32.theme-dark", "bold", "bold.size-32", "cut", "cut.theme-dark", "paster.theme-dark"];

    fn chosen(base: &str, dark: bool, size: f32) -> &'static str {
        pick(base, NAMES.iter().copied(), dark, size).unwrap_or("(itself)")
    }

    #[test]
    fn the_theme_and_the_size_choose_the_drawing() {
        assert_eq!(chosen("paste", false, 16.0), "(itself)");
        assert_eq!(chosen("paste", true, 16.0), "paste.theme-dark");
        assert_eq!(chosen("paste", false, 32.0), "paste.size-32");
        assert_eq!(chosen("paste", true, 32.0), "paste.size-32.theme-dark");
        // A 32 DIP drawing is shown from 24 DIP, not below.
        assert_eq!(chosen("paste", false, 24.0), "paste.size-32");
        assert_eq!(chosen("paste", false, 23.0), "(itself)");
        assert_eq!(chosen("paste", true, 20.0), "paste.theme-dark");
        assert_eq!(chosen("paste", true, 64.0), "paste.size-32.theme-dark");
    }

    #[test]
    fn a_drawing_for_both_themes_serves_where_no_themed_one_exists() {
        assert_eq!(chosen("bold", true, 32.0), "bold.size-32");
        assert_eq!(chosen("bold", true, 16.0), "(itself)");
        // The dark theme has no large drawing: its small one is not replaced by a light one.
        assert_eq!(chosen("cut", true, 32.0), "cut.theme-dark");
        assert_eq!(chosen("cut", false, 32.0), "(itself)");
        assert_eq!(chosen("nothing", true, 32.0), "(itself)");
    }
}
