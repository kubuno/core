//! User-facing strings of this crate, in the current UI culture (neutral English in
//! `resources/session.kbres`, satellites such as `session.fr.kbres` translate it).

kubuno_desktop_resources::resources!(pub(crate) Strings, "../resources/session.kbres");

/// The text of resource `key` in the current culture, or `english` when there is none. Each `{}` is
/// replaced, in order, by one of `args`.
pub(crate) fn tr(key: &str, english: &str, args: &[&dyn std::fmt::Display]) -> String {
    let text = Strings::set().text(key);
    let mut out = if text.is_empty() { english } else { text }.to_string();
    for arg in args {
        out = out.replacen("{}", &arg.to_string(), 1);
    }
    out
}
