//! Interface strings of the design system (dialog buttons, ribbon, dock, tables, splash...), in
//! the current UI culture.
//!
//! The neutral text is English (`resources/ui.kbres`); satellites such as `resources/ui.fr.kbres`
//! translate it. Each call site keeps its English text next to the key, so a missing key degrades to
//! English instead of an empty label. Applications can still override any label through the
//! builders; these are only the defaults.

kubuno_desktop_resources::resources!(pub(crate) UiStrings, "../resources/ui.kbres");

/// The text of resource `key` in the current culture, or `english` when the set has no such key.
///
/// Unit tests always get `english`: the culture follows the machine's display language, and an
/// assertion must not depend on it (the French catalogue is checked by its own test).
pub(crate) fn tx(key: &str, english: &'static str) -> &'static str {
    if cfg!(test) {
        return english;
    }
    let text = UiStrings::set().text(key);
    if text.is_empty() {
        english
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::UiStrings;

    /// Every `tx("key", "English")` call of the crate, found in the sources.
    fn call_sites() -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut stack = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).expect("read src").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).expect("read source");
                    let mut rest = text.as_str();
                    while let Some(at) = rest.find("tx(\"ui_") {
                        rest = &rest[at + 4..];
                        let Some(key_end) = rest.find('"') else { break };
                        let key = rest[..key_end].to_string();
                        let after = &rest[key_end + 1..];
                        let Some(open) = after.find('"') else { break };
                        let body = &after[open + 1..];
                        let Some(close) = body.find("\")") else { break };
                        out.push((key, body[..close].replace("\\\"", "\"")));
                    }
                }
            }
        }
        out
    }

    #[test]
    fn every_string_of_the_design_system_is_translated_to_french() {
        let sites = call_sites();
        assert!(sites.len() > 80, "found {} call sites", sites.len());
        for (key, english) in sites {
            assert_eq!(UiStrings::set().text_in(&key, "en"), english, "{key}: the neutral file must hold the call site's English");
            let french = UiStrings::set().text_in(&key, "fr");
            assert!(!french.is_empty() && french != english, "{key} has no French text");
        }
    }

    #[test]
    fn french_differs_from_english_for_the_dialog_buttons() {
        assert_eq!(UiStrings::set().text_in("ui_cancel", "fr"), "Annuler");
        assert_eq!(UiStrings::set().text_in("ui_overwrite", "fr"), "Écraser");
    }
}
