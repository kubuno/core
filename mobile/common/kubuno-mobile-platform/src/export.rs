//! Getting data out of the app: save a file to the user's storage, "open with" another app, the share sheet, and
//! opening a link in the browser.
//!
//! * [`save_file`] puts a copy where the user finds it. Android: the shared `Download` folder (MediaStore, Android 10+,
//!   no permission needed). iOS: the system "save to Files" sheet, where the user chooses the place.
//! * [`share_file`] / [`open_file`] show the system share sheet / the "open with" chooser for a file. On Android both
//!   first save the file in `Download` (a content URI is what other apps can read); on iOS the file goes through the
//!   app's cache and the share sheet.
//! * [`share_text`] shares a piece of text, [`open_url`] opens a web / mail / phone link.
//!
//! The portable layer refuses unsafe names and links before reaching the OS; the OS call itself is the shell's.

use std::sync::Arc;

use crate::{PlatformError, Slot};

/// The largest file these calls take (it travels through memory and, on Android, a JNI byte array).
pub const MAX_FILE_BYTES: usize = 256 * 1024 * 1024;

/// A file the app hands to the OS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutFile {
    /// The file name, without any folder (`Rapport.pdf`).
    pub name: String,
    /// The MIME type (`application/pdf`).
    pub mime: String,
    pub bytes: Vec<u8>,
}

impl OutFile {
    /// Validates the name (no folder, no control characters, not hidden-dot-only) and fills in the MIME type from the
    /// extension when `mime` is empty.
    pub fn new(name: &str, mime: &str, bytes: Vec<u8>) -> Result<Self, PlatformError> {
        let name = name.trim();
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) || name.chars().any(char::is_control) || name.len() > 255 {
            return Err(PlatformError::Invalid(format!("bad file name {name:?}")));
        }
        if bytes.len() > MAX_FILE_BYTES {
            return Err(PlatformError::Invalid(format!("{} is too large to hand to the system ({} bytes)", name, bytes.len())));
        }
        let mime = match mime.trim() {
            "" => crate::picker::mime_from_name(name).unwrap_or("application/octet-stream"),
            m if m.contains('/') && !m.contains(char::is_whitespace) => m,
            m => return Err(PlatformError::Invalid(format!("bad MIME type {m:?}"))),
        };
        Ok(Self { name: name.to_string(), mime: mime.to_string(), bytes })
    }
}

/// Where [`save_file`] put a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SavedTo {
    /// A known place (an Android `content://` URI, a path), for the message "saved to ...".
    Location(String),
    /// The user chose the place in a system sheet that does not tell us where (iOS "save to Files").
    ChosenByUser,
}

/// What the OS side offers. Implemented by the shells; every method is called from the UI thread.
pub trait FileExport: Send + Sync {
    /// Save a copy in the user's storage.
    fn save_file(&self, file: &OutFile) -> Result<SavedTo, PlatformError>;
    /// Show the share sheet for `file`.
    fn share_file(&self, file: &OutFile) -> Result<(), PlatformError>;
    /// Show the "open with" chooser for `file`.
    fn open_file(&self, file: &OutFile) -> Result<(), PlatformError>;
    /// Show the share sheet for a piece of text.
    fn share_text(&self, text: &str) -> Result<(), PlatformError>;
    /// Open `url` (already validated: `http`, `https`, `mailto` or `tel`) in the app that handles it.
    fn open_url(&self, url: &str) -> Result<(), PlatformError>;
}

/// A call recorded by [`RecordingExport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportCall {
    Save(OutFile),
    Share(OutFile),
    Open(OutFile),
    ShareText(String),
    OpenUrl(String),
}

/// An exporter that only records its calls, for tests.
#[derive(Default)]
pub struct RecordingExport {
    pub calls: std::sync::Mutex<Vec<ExportCall>>,
}

impl RecordingExport {
    fn record(&self, call: ExportCall) {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).push(call);
    }
}

impl FileExport for RecordingExport {
    fn save_file(&self, file: &OutFile) -> Result<SavedTo, PlatformError> {
        self.record(ExportCall::Save(file.clone()));
        Ok(SavedTo::Location(format!("recorded://{}", file.name)))
    }
    fn share_file(&self, file: &OutFile) -> Result<(), PlatformError> {
        self.record(ExportCall::Share(file.clone()));
        Ok(())
    }
    fn open_file(&self, file: &OutFile) -> Result<(), PlatformError> {
        self.record(ExportCall::Open(file.clone()));
        Ok(())
    }
    fn share_text(&self, text: &str) -> Result<(), PlatformError> {
        self.record(ExportCall::ShareText(text.to_string()));
        Ok(())
    }
    fn open_url(&self, url: &str) -> Result<(), PlatformError> {
        self.record(ExportCall::OpenUrl(url.to_string()));
        Ok(())
    }
}

static SLOT: Slot<dyn FileExport> = Slot::new();

/// Install the OS exporter (the shell does it once, before the app's `setup`).
pub fn install(export: Arc<dyn FileExport>) {
    SLOT.set(export);
}

fn current() -> Result<Arc<dyn FileExport>, PlatformError> {
    SLOT.get().ok_or(PlatformError::Unsupported("no file export installed"))
}

/// Save `bytes` as `name` in the user's storage. The result is the line a UI shows (see [`describe`]).
pub fn save_file(name: &str, mime: &str, bytes: &[u8]) -> Result<SavedTo, PlatformError> {
    let file = OutFile::new(name, mime, bytes.to_vec())?;
    current()?.save_file(&file)
}

/// Show the share sheet for the file.
pub fn share_file(name: &str, mime: &str, bytes: &[u8]) -> Result<(), PlatformError> {
    let file = OutFile::new(name, mime, bytes.to_vec())?;
    current()?.share_file(&file)
}

/// Show the "open with" chooser for the file.
pub fn open_file(name: &str, mime: &str, bytes: &[u8]) -> Result<(), PlatformError> {
    let file = OutFile::new(name, mime, bytes.to_vec())?;
    current()?.open_file(&file)
}

/// Show the share sheet for `text`.
pub fn share_text(text: &str) -> Result<(), PlatformError> {
    if text.trim().is_empty() {
        return Err(PlatformError::Invalid("nothing to share".into()));
    }
    current()?.share_text(text)
}

/// Open a link: only `http`, `https`, `mailto` and `tel` are handed to the OS (never `file:`, `intent:` or an app's
/// private scheme).
pub fn open_url(url: &str) -> Result<(), PlatformError> {
    let url = url.trim();
    if !is_safe_url(url) {
        return Err(PlatformError::Invalid(format!("refused link {url:?}")));
    }
    current()?.open_url(url)
}

/// Whether `url` is a link [`open_url`] accepts.
pub fn is_safe_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else { return false };
    let scheme = scheme.to_ascii_lowercase();
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) || rest.is_empty() {
        return false;
    }
    match scheme.as_str() {
        "http" | "https" => rest.starts_with("//") && rest.len() > 2,
        "mailto" | "tel" => true,
        _ => false,
    }
}

/// The line a UI shows after [`save_file`] (`Ok(text)`), in the shape of the module apps' save hooks.
pub fn describe(saved: &SavedTo) -> String {
    match saved {
        SavedTo::Location(l) => l.clone(),
        SavedTo::ChosenByUser => "the place you chose".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_and_mime_types_are_validated() {
        assert!(OutFile::new("a/b.txt", "", vec![]).is_err());
        assert!(OutFile::new("..", "", vec![]).is_err());
        assert!(OutFile::new("a\\b", "", vec![]).is_err());
        assert!(OutFile::new("", "", vec![]).is_err());
        assert!(OutFile::new("x\ny", "", vec![]).is_err());
        assert!(OutFile::new("x.pdf", "not a mime", vec![]).is_err());
        assert_eq!(OutFile::new("x.pdf", "", vec![1]).expect("pdf").mime, "application/pdf");
        assert_eq!(OutFile::new("x.zzz", "", vec![1]).expect("unknown").mime, "application/octet-stream");
        assert_eq!(OutFile::new(" Rapport 1.pdf ", "application/pdf", vec![1]).expect("trim").name, "Rapport 1.pdf");
    }

    #[test]
    fn only_web_mail_and_phone_links_are_opened() {
        for ok in ["https://kubuno.com/x?y=1", "http://a", "mailto:a@b.c", "TEL:+33123456789"] {
            assert!(is_safe_url(ok), "{ok}");
        }
        for bad in ["", "file:///etc/passwd", "intent://x#Intent;end", "javascript:alert(1)", "https:", "https://", "https://a b", "kubuno://x", "noscheme"] {
            assert!(!is_safe_url(bad), "{bad}");
        }
    }

    #[test]
    fn the_facade_validates_then_forwards_to_the_installed_exporter() {
        let rec = Arc::new(RecordingExport::default());
        install(rec.clone());
        let saved = save_file("a.txt", "text/plain", b"hi").expect("save");
        assert_eq!(describe(&saved), "recorded://a.txt");
        share_file("a.txt", "", b"hi").expect("share");
        open_file("a.pdf", "", b"%PDF").expect("open");
        share_text("hello").expect("text");
        open_url("https://kubuno.com").expect("url");
        assert!(save_file("../x", "", b"").is_err());
        assert!(open_url("file:///x").is_err());
        assert!(share_text("  ").is_err());
        let calls = rec.calls.lock().expect("lock").clone();
        assert_eq!(calls.len(), 5);
        assert!(matches!(&calls[1], ExportCall::Share(f) if f.mime == "text/plain"));
        assert!(matches!(&calls[2], ExportCall::Open(f) if f.mime == "application/pdf"));
        assert_eq!(calls[4], ExportCall::OpenUrl("https://kubuno.com".into()));
    }
}
