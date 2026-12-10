//! The `org.freedesktop.portal.FileChooser` request, built without any D-Bus connection so it can be unit-tested
//! (and checked against the portal documentation): the options dictionary, the request object path the answer
//! arrives on, and the decoding of the answer's URIs.

use std::path::{Path, PathBuf};

use super::{FileFilter, FolderSpec, OpenSpec, SaveSpec};

/// Which portal method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    OpenFile,
    SaveFile,
}

impl Method {
    pub fn name(self) -> &'static str {
        match self {
            Method::OpenFile => "OpenFile",
            Method::SaveFile => "SaveFile",
        }
    }
}

/// A portal filter: its name and `(kind, pattern)` pairs, kind 0 being a glob.
pub type PortalFilter = (String, Vec<(u32, String)>);

/// The request's options (`a{sv}` on the wire).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Options {
    pub handle_token: String,
    pub modal: bool,
    pub multiple: Option<bool>,
    pub directory: Option<bool>,
    pub filters: Vec<PortalFilter>,
    pub current_name: Option<String>,
    /// A NUL-terminated byte string, as the portal wants paths.
    pub current_folder: Option<Vec<u8>>,
}

/// A whole portal call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: Method,
    /// `x11:<hex xid>`, `wayland:<handle>` or empty.
    pub parent_window: String,
    pub title: String,
    pub options: Options,
}

pub fn filters(filters: &[FileFilter]) -> Vec<PortalFilter> {
    filters.iter().filter(|f| !f.patterns.is_empty()).map(|f| (f.name.clone(), f.patterns.iter().map(|p| (0u32, p.clone())).collect())).collect()
}

fn folder_bytes(dir: &Path) -> Vec<u8> {
    let mut bytes = dir.to_string_lossy().into_owned().into_bytes();
    bytes.push(0);
    bytes
}

pub fn open_request(spec: &OpenSpec, token: &str) -> Request {
    Request {
        method: Method::OpenFile,
        parent_window: String::new(),
        title: spec.title.clone(),
        options: Options {
            handle_token: token.to_string(),
            modal: true,
            multiple: Some(spec.multiple),
            directory: None,
            filters: filters(&spec.filters),
            current_name: None,
            current_folder: spec.initial_dir.as_deref().map(folder_bytes),
        },
    }
}

pub fn save_request(spec: &SaveSpec, token: &str) -> Request {
    Request {
        method: Method::SaveFile,
        parent_window: String::new(),
        title: spec.title.clone(),
        options: Options {
            handle_token: token.to_string(),
            modal: true,
            multiple: None,
            directory: None,
            filters: filters(&spec.filters),
            current_name: (!spec.file_name.is_empty()).then(|| spec.file_name.clone()),
            current_folder: spec.initial_dir.as_deref().map(folder_bytes),
        },
    }
}

pub fn folder_request(spec: &FolderSpec, token: &str) -> Request {
    Request {
        method: Method::OpenFile,
        parent_window: String::new(),
        title: spec.title.clone(),
        options: Options {
            handle_token: token.to_string(),
            modal: true,
            multiple: Some(false),
            directory: Some(true),
            filters: Vec::new(),
            current_name: None,
            current_folder: spec.initial_dir.as_deref().map(folder_bytes),
        },
    }
}

/// The object path of the request whose handle token is `token`, for a client whose unique bus name is
/// `unique_name` (`:1.42` becomes `1_42`): the answer's `Response` signal is emitted there, and the client
/// subscribes before calling so it cannot miss it.
pub fn request_path(unique_name: &str, token: &str) -> String {
    let sender: String = unique_name.trim_start_matches(':').chars().map(|c| if c == '.' { '_' } else { c }).collect();
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

/// A handle token no other request of this process uses (the portal wants `[A-Za-z0-9_]`).
pub fn new_token(counter: u64) -> String {
    format!("kubuno_{}_{}", std::process::id(), counter)
}

/// The paths of a response's `uris` (`file://` only; percent-decoded).
pub fn paths_from_uris(uris: &[String]) -> Vec<PathBuf> {
    uris.iter().filter_map(|u| u.strip_prefix("file://")).map(|rest| PathBuf::from(percent_decode(rest.strip_prefix("localhost").unwrap_or(rest)))).collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(b) = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a `Response` code means: 0 success, 1 the user cancelled, anything else an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseKind {
    Success,
    Cancelled,
    Failed(u32),
}

pub fn response_kind(code: u32) -> ResponseKind {
    match code {
        0 => ResponseKind::Success,
        1 => ResponseKind::Cancelled,
        n => ResponseKind::Failed(n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_request_carries_filters_and_the_start_folder() {
        let spec = OpenSpec {
            title: "Import".into(),
            multiple: true,
            filters: vec![FileFilter::from_pattern_list("Calendars (*.ics)", "*.ics;*.ical"), FileFilter::from_pattern_list("Empty", "")],
            initial_dir: Some(PathBuf::from("/home/me")),
        };
        let r = open_request(&spec, "t1");
        assert_eq!(r.method.name(), "OpenFile");
        assert_eq!(r.title, "Import");
        assert!(r.options.modal);
        assert_eq!(r.options.multiple, Some(true));
        assert_eq!(r.options.filters, vec![("Calendars (*.ics)".to_string(), vec![(0, "*.ics".to_string()), (0, "*.ical".to_string())])]);
        assert_eq!(r.options.current_folder, Some(b"/home/me\0".to_vec()));
        assert_eq!(r.options.handle_token, "t1");
    }

    #[test]
    fn a_save_request_proposes_the_name() {
        let spec = SaveSpec { title: "Export".into(), file_name: "agenda.ics".into(), ..Default::default() };
        let r = save_request(&spec, "t2");
        assert_eq!(r.method.name(), "SaveFile");
        assert_eq!(r.options.current_name.as_deref(), Some("agenda.ics"));
        assert_eq!(r.options.multiple, None);
        assert!(save_request(&SaveSpec::default(), "t").options.current_name.is_none());
    }

    #[test]
    fn a_folder_request_asks_for_a_directory() {
        let r = folder_request(&FolderSpec { title: "Pick".into(), initial_dir: None }, "t3");
        assert_eq!(r.method, Method::OpenFile);
        assert_eq!(r.options.directory, Some(true));
        assert_eq!(r.options.multiple, Some(false));
    }

    #[test]
    fn the_request_path_follows_the_portal_convention() {
        assert_eq!(request_path(":1.42", "abc"), "/org/freedesktop/portal/desktop/request/1_42/abc");
        assert!(new_token(7).chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    }

    #[test]
    fn response_uris_become_paths() {
        let uris = vec!["file:///home/me/a%20b.ics".to_string(), "file://localhost/tmp/x".to_string(), "https://example.invalid/x".to_string()];
        assert_eq!(paths_from_uris(&uris), vec![PathBuf::from("/home/me/a b.ics"), PathBuf::from("/tmp/x")]);
        assert_eq!(response_kind(0), ResponseKind::Success);
        assert_eq!(response_kind(1), ResponseKind::Cancelled);
        assert_eq!(response_kind(2), ResponseKind::Failed(2));
    }
}
