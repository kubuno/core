//! The system file dialogs: open file(s), save file and choose folder.
//!
//! Each call answers a [`Pending`]: the dialog runs on a worker thread on Linux (the portal answers by a D-Bus
//! signal, possibly minutes later) so the caller can keep its UI loop running until [`Pending::is_done`]; on macOS
//! the panel is run modally on the calling (main) thread by AppKit and the answer is ready on return. The `wake`
//! callback is called from the worker when the answer is ready (it should wake the UI loop).
//!
//! A cancelled dialog is `Ok(None)`. [`DialogError::Unavailable`] means there is no system dialog to ask (no
//! `xdg-desktop-portal` FileChooser on the session bus, or called off the main thread on macOS); the caller decides
//! what to do (Kubuno has no drawn fallback picker yet, PORTABLE-DESKTOP.md M5).
//!
//! The portal request is built by [`portal`] (pure, unit-tested) and sent by `linux`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
pub mod portal;

/// One entry of a dialog's file-type list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFilter {
    /// Shown to the user (`Calendar files (*.ics)`).
    pub name: String,
    /// Glob patterns (`*.ics`, `*.ICS`); `*` or `*.*` matches everything.
    pub patterns: Vec<String>,
}

impl FileFilter {
    /// A filter from Windows Forms' pattern text (`*.ics;*.ical`).
    pub fn from_pattern_list(name: &str, patterns: &str) -> Self {
        Self { name: name.to_string(), patterns: patterns.split(';').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect() }
    }
}

/// An open-file dialog.
#[derive(Debug, Clone, Default)]
pub struct OpenSpec {
    pub title: String,
    pub multiple: bool,
    pub filters: Vec<FileFilter>,
    pub initial_dir: Option<PathBuf>,
}

/// A save-file dialog.
#[derive(Debug, Clone, Default)]
pub struct SaveSpec {
    pub title: String,
    pub filters: Vec<FileFilter>,
    pub initial_dir: Option<PathBuf>,
    /// The name proposed in the dialog.
    pub file_name: String,
    /// Appended when the chosen name has no extension (without the dot).
    pub default_ext: Option<String>,
}

/// A choose-folder dialog.
#[derive(Debug, Clone, Default)]
pub struct FolderSpec {
    pub title: String,
    pub initial_dir: Option<PathBuf>,
}

/// Why no answer could be had from a dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogError {
    /// There is no system dialog on this system or in this context.
    Unavailable(String),
    /// The dialog failed.
    Failed(String),
}

impl std::fmt::Display for DialogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DialogError::Unavailable(m) => write!(f, "no system file dialog: {m}"),
            DialogError::Failed(m) => write!(f, "the file dialog failed: {m}"),
        }
    }
}

impl std::error::Error for DialogError {}

/// What a dialog answers: the choice, `None` for Cancel, or an error.
pub type Outcome<T> = Result<Option<T>, DialogError>;

/// An answer that may not be ready yet.
pub struct Pending<T> {
    slot: Arc<Mutex<Option<T>>>,
}

impl<T> Pending<T> {
    #[allow(dead_code)]
    pub(crate) fn new() -> (Self, Arc<Mutex<Option<T>>>) {
        let slot = Arc::new(Mutex::new(None));
        (Self { slot: slot.clone() }, slot)
    }

    /// An answer that is ready already (macOS runs its panel inline; other systems may never call it).
    #[allow(dead_code)]
    pub(crate) fn ready(value: T) -> Self {
        Self { slot: Arc::new(Mutex::new(Some(value))) }
    }

    /// Whether the answer is ready.
    pub fn is_done(&self) -> bool {
        self.slot.lock().map(|s| s.is_some()).unwrap_or(true)
    }

    /// Takes the answer (once); `None` while it is not ready.
    pub fn take(&self) -> Option<T> {
        self.slot.lock().ok().and_then(|mut s| s.take())
    }
}

/// The wake-up the worker calls when the answer is ready.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Asks the user for one or more existing files.
pub fn open_files(spec: OpenSpec, wake: Wake) -> Pending<Outcome<Vec<PathBuf>>> {
    #[cfg(all(unix, not(target_os = "macos")))]
    return linux::open_files(spec, wake);
    #[cfg(target_os = "macos")]
    return Pending::ready({
        let _ = &wake;
        macos::open_files(&spec)
    });
    #[cfg(not(any(all(unix, not(target_os = "macos")), target_os = "macos")))]
    return unavailable(spec, wake);
}

/// Asks the user where to save a file.
pub fn save_file(spec: SaveSpec, wake: Wake) -> Pending<Outcome<PathBuf>> {
    #[cfg(all(unix, not(target_os = "macos")))]
    return linux::save_file(spec, wake);
    #[cfg(target_os = "macos")]
    return Pending::ready({
        let _ = &wake;
        macos::save_file(&spec)
    });
    #[cfg(not(any(all(unix, not(target_os = "macos")), target_os = "macos")))]
    return unavailable(spec, wake);
}

/// Asks the user for a folder.
pub fn pick_folder(spec: FolderSpec, wake: Wake) -> Pending<Outcome<PathBuf>> {
    #[cfg(all(unix, not(target_os = "macos")))]
    return linux::pick_folder(spec, wake);
    #[cfg(target_os = "macos")]
    return Pending::ready({
        let _ = &wake;
        macos::pick_folder(&spec)
    });
    #[cfg(not(any(all(unix, not(target_os = "macos")), target_os = "macos")))]
    return unavailable(spec, wake);
}

#[cfg(not(any(all(unix, not(target_os = "macos")), target_os = "macos")))]
fn unavailable<S, T>(_spec: S, _wake: Wake) -> Pending<Outcome<T>> {
    Pending::ready(Err(DialogError::Unavailable("this crate has no system dialog on this OS".into())))
}

/// `path` with `.ext` appended when its file name has no extension.
pub fn with_default_ext(path: &Path, ext: Option<&str>) -> PathBuf {
    match ext.map(|e| e.trim_start_matches('.')).filter(|e| !e.is_empty()) {
        Some(ext) if path.extension().is_none() && path.file_name().is_some() => {
            let mut s = path.as_os_str().to_os_string();
            s.push(".");
            s.push(ext);
            PathBuf::from(s)
        }
        _ => path.to_path_buf(),
    }
}

/// The extensions (no dot, no star) of the filters, for systems that restrict by extension (macOS), or `None`
/// when any filter accepts everything (`*`, `*.*`) or no filter has an extension pattern.
pub fn allowed_extensions(filters: &[FileFilter]) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for pattern in filters.iter().flat_map(|f| f.patterns.iter()) {
        if pattern == "*" || pattern == "*.*" {
            return None;
        }
        if let Some(ext) = pattern.strip_prefix("*.") {
            let ext = ext.to_ascii_lowercase();
            if !ext.is_empty() && !ext.contains(['*', '?']) && !out.contains(&ext) {
                out.push(ext);
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_extension_is_appended_only_when_missing() {
        assert_eq!(with_default_ext(Path::new("/tmp/cal"), Some("ics")), PathBuf::from("/tmp/cal.ics"));
        assert_eq!(with_default_ext(Path::new("/tmp/cal.txt"), Some(".ics")), PathBuf::from("/tmp/cal.txt"));
        assert_eq!(with_default_ext(Path::new("/tmp/cal"), None), PathBuf::from("/tmp/cal"));
        assert_eq!(with_default_ext(Path::new("/tmp/cal"), Some("")), PathBuf::from("/tmp/cal"));
    }

    #[test]
    fn filters_parse_and_restrict() {
        let f = FileFilter::from_pattern_list("Calendars", "*.ics; *.ICAL;");
        assert_eq!(f.patterns, vec!["*.ics", "*.ICAL"]);
        assert_eq!(allowed_extensions(std::slice::from_ref(&f)), Some(vec!["ics".to_string(), "ical".to_string()]));
        let all = FileFilter::from_pattern_list("All", "*.*");
        assert_eq!(allowed_extensions(&[f, all]), None);
        assert_eq!(allowed_extensions(&[]), None);
    }

    #[test]
    fn pending_hands_the_answer_over_once() {
        let (p, slot) = Pending::<u32>::new();
        assert!(!p.is_done());
        assert_eq!(p.take(), None);
        *slot.lock().expect("lock") = Some(5);
        assert!(p.is_done());
        assert_eq!(p.take(), Some(5));
        assert!(!p.is_done());
    }
}
