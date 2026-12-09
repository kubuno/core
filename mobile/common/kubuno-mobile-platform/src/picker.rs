//! The file / photo picker: the user chooses one or several files, the app gets their name, type, size and a way to
//! read them a piece at a time (a large video never has to sit whole in memory).
//!
//! The picker is **asynchronous**: [`pick_files`] shows the system UI and returns at once; `done` is called later,
//! on an unspecified thread, with the files or with [`PlatformError::Cancelled`] (the user closed the picker). An app
//! hands the result back to its UI thread with the renderer's `post_ui`. Only one picker is shown at a time; a second
//! request while one is open fails with [`PlatformError::Failed`].
//!
//! [`PickedFile::reader`] has exactly the shape of the module apps' hooks (`PickedFile.read` of Drive's
//! `set_picker` / `upload_files`), and [`PickedFile::read_all`] gives the bytes a chat `send_attachment` needs.

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::{PlatformError, Slot};

/// What the user may pick.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum PickKind {
    /// Any file.
    #[default]
    Any,
    /// Photos and other images.
    Images,
    /// Videos.
    Videos,
    /// Photos and videos.
    Media,
    /// Only files of these MIME types (`application/pdf`, `image/*`...).
    Mime(Vec<String>),
}

impl PickKind {
    /// The MIME patterns this kind stands for (`*/*` for any file), as Android's `EXTRA_MIME_TYPES` wants them.
    pub fn mime_patterns(&self) -> Vec<String> {
        match self {
            PickKind::Any => vec!["*/*".into()],
            PickKind::Images => vec!["image/*".into()],
            PickKind::Videos => vec!["video/*".into()],
            PickKind::Media => vec!["image/*".into(), "video/*".into()],
            PickKind::Mime(list) if list.is_empty() => vec!["*/*".into()],
            PickKind::Mime(list) => list.clone(),
        }
    }
}

/// A request to pick files.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct PickRequest {
    /// Allow several files.
    pub multiple: bool,
    pub kind: PickKind,
}

/// Where the bytes of a picked file come from. Implemented by the shells for the OS's own handles; [`BytesSource`] and
/// [`PathSource`] cover memory and plain files.
pub trait FileSource: Send + Sync {
    /// Up to `len` bytes starting at `offset` (fewer at the end of the file, none past it).
    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>>;
}

/// A file held in memory.
pub struct BytesSource(pub Vec<u8>);

impl FileSource for BytesSource {
    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(self.0.len());
        let end = start.saturating_add(len).min(self.0.len());
        Ok(self.0[start..end].to_vec())
    }
}

/// A file on disk (opened for each read, so no handle is kept while the app waits).
pub struct PathSource(pub PathBuf);

impl FileSource for PathSource {
    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(&self.0)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut out = Vec::new();
        file.take(len as u64).read_to_end(&mut out)?;
        Ok(out)
    }
}

/// A file the user picked.
#[derive(Clone)]
pub struct PickedFile {
    /// The display name, without any folder (`IMG_0042.jpg`).
    pub name: String,
    /// The MIME type, `application/octet-stream` when the OS does not know it.
    pub mime: String,
    /// The size in bytes.
    pub size: u64,
    pub source: Arc<dyn FileSource>,
}

impl std::fmt::Debug for PickedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PickedFile").field("name", &self.name).field("mime", &self.mime).field("size", &self.size).finish_non_exhaustive()
    }
}

/// The reader shape the module apps use: `(offset, len)` to bytes.
pub type Reader = Arc<dyn Fn(u64, usize) -> Result<Vec<u8>, String> + Send + Sync>;

impl PickedFile {
    /// A picked file from its parts; the name is reduced to its last path component and an empty MIME type becomes
    /// `application/octet-stream`.
    pub fn new(name: &str, mime: &str, size: u64, source: Arc<dyn FileSource>) -> Self {
        let name = name.rsplit(['/', '\\']).next().unwrap_or_default().trim();
        let name = if name.is_empty() { "file" } else { name };
        let mime = if mime.trim().is_empty() { "application/octet-stream" } else { mime.trim() };
        Self { name: name.to_string(), mime: mime.to_string(), size, source }
    }

    /// A file held in memory.
    pub fn from_bytes(name: &str, mime: &str, bytes: Vec<u8>) -> Self {
        let size = bytes.len() as u64;
        Self::new(name, mime, size, Arc::new(BytesSource(bytes)))
    }

    /// A file on disk, read lazily.
    pub fn from_path(name: &str, mime: &str, path: PathBuf) -> std::io::Result<Self> {
        let size = std::fs::metadata(&path)?.len();
        Ok(Self::new(name, mime, size, Arc::new(PathSource(path))))
    }

    /// Up to `len` bytes from `offset`.
    pub fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>, PlatformError> {
        self.source.read_at(offset, len).map_err(|e| PlatformError::Failed(format!("read {}: {e}", self.name)))
    }

    /// The whole file, refused when it is larger than `max` bytes (so a huge video is not loaded by mistake).
    pub fn read_all(&self, max: u64) -> Result<Vec<u8>, PlatformError> {
        if self.size > max {
            return Err(PlatformError::Invalid(format!("{} is {} bytes, more than the {max} allowed", self.name, self.size)));
        }
        let mut out = Vec::with_capacity(self.size as usize);
        const CHUNK: usize = 1 << 20;
        loop {
            let part = self.read_at(out.len() as u64, CHUNK)?;
            if part.is_empty() {
                break;
            }
            out.extend_from_slice(&part);
            if out.len() as u64 > max {
                return Err(PlatformError::Invalid(format!("{} is larger than the {max} bytes allowed", self.name)));
            }
        }
        Ok(out)
    }

    /// This file as the `(offset, len)` reader of the module apps' upload hooks.
    pub fn reader(&self) -> Reader {
        let source = self.source.clone();
        Arc::new(move |offset, len| source.read_at(offset, len).map_err(|e| e.to_string()))
    }
}

impl PickKind {
    /// The Uniform Type Identifiers iOS's document picker filters with (`public.item` for any file).
    pub fn uti_patterns(&self) -> Vec<String> {
        let utis = |mimes: Vec<String>| -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            for m in mimes {
                let uti = match m.as_str() {
                    "*/*" => "public.item",
                    "application/pdf" => "com.adobe.pdf",
                    "application/zip" => "public.zip-archive",
                    "application/json" => "public.json",
                    "image/*" => "public.image",
                    "video/*" => "public.movie",
                    "audio/*" => "public.audio",
                    "text/*" | "text/plain" => "public.text",
                    _ => "public.item",
                };
                if !out.iter().any(|u| u == uti) {
                    out.push(uti.to_string());
                }
            }
            out
        };
        utis(self.mime_patterns())
    }
}

/// The MIME type of a file name by its extension (for the OS handles that do not report one), `None` when unknown.
pub fn mime_from_name(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "json" => "application/json",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        _ => return None,
    })
}

/// What the picker calls when the user has chosen (or cancelled).
pub type PickDone = Box<dyn FnOnce(Result<Vec<PickedFile>, PlatformError>) + Send>;

/// The OS file picker. Implemented by the shells.
pub trait FilePicker: Send + Sync {
    /// Whether this device can show a picker (an app hides its "attach" button otherwise).
    fn available(&self) -> bool {
        true
    }
    /// Show the picker for `request`; call `done` once, whatever happens.
    fn pick(&self, request: PickRequest, done: PickDone);
}

/// The picker of a platform that has none: every request fails with [`PlatformError::Unsupported`].
pub struct UnsupportedPicker(pub &'static str);

impl FilePicker for UnsupportedPicker {
    fn available(&self) -> bool {
        false
    }
    fn pick(&self, _request: PickRequest, done: PickDone) {
        done(Err(PlatformError::Unsupported(self.0)));
    }
}

/// A picker that answers from a script, for tests: it records the requests and hands out the queued answer.
#[derive(Default)]
pub struct ScriptedPicker {
    pub requests: Mutex<Vec<PickRequest>>,
    pub answer: Mutex<Option<Result<Vec<PickedFile>, PlatformError>>>,
}

impl FilePicker for ScriptedPicker {
    fn pick(&self, request: PickRequest, done: PickDone) {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).push(request);
        let answer = self.answer.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or(Err(PlatformError::Cancelled));
        done(answer);
    }
}

static SLOT: Slot<dyn FilePicker> = Slot::new();

/// Install the OS picker (the shell does it once, before the app's `setup`).
pub fn install(picker: Arc<dyn FilePicker>) {
    SLOT.set(picker);
}

/// Whether a picker can be shown on this device.
pub fn picker_available() -> bool {
    SLOT.get().is_some_and(|p| p.available())
}

/// Show the file picker; `done` receives the chosen files, or an error ([`PlatformError::Cancelled`] when the user
/// closed it, [`PlatformError::Unsupported`] when this device has no picker).
pub fn pick_files(request: PickRequest, done: impl FnOnce(Result<Vec<PickedFile>, PlatformError>) + Send + 'static) {
    match SLOT.get() {
        Some(picker) => picker.pick(request, Box::new(done)),
        None => done(Err(PlatformError::Unsupported("no file picker installed"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn names_are_reduced_and_defaults_filled() {
        let f = PickedFile::from_bytes("DCIM/Camera\\IMG_1.jpg", " ", vec![1, 2, 3]);
        assert_eq!((f.name.as_str(), f.mime.as_str(), f.size), ("IMG_1.jpg", "application/octet-stream", 3));
        assert_eq!(PickedFile::from_bytes("", "image/png", vec![]).name, "file");
    }

    #[test]
    fn reading_by_piece_matches_the_whole_file() {
        let data: Vec<u8> = (0..=255u8).cycle().take(3_000_000).collect();
        let f = PickedFile::from_bytes("big.bin", "x/y", data.clone());
        assert_eq!(f.read_all(u64::MAX).expect("all"), data);
        let read = f.reader();
        assert_eq!(read(10, 4).expect("piece"), data[10..14].to_vec());
        assert_eq!(read(2_999_998, 10).expect("tail"), data[2_999_998..].to_vec());
        assert!(read(4_000_000, 10).expect("past the end").is_empty());
        assert!(matches!(f.read_all(1000), Err(PlatformError::Invalid(_))));
    }

    #[test]
    fn a_path_source_reads_pieces_of_a_real_file() {
        let path = std::env::temp_dir().join(format!("kubuno-picker-test-{}.bin", std::process::id()));
        std::fs::write(&path, b"0123456789").expect("write");
        let f = PickedFile::from_path("x.bin", "", path.clone()).expect("open");
        assert_eq!(f.size, 10);
        assert_eq!(f.read_at(3, 4).expect("piece"), b"3456".to_vec());
        assert_eq!(f.read_all(100).expect("all"), b"0123456789".to_vec());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn kinds_map_to_mime_patterns() {
        assert_eq!(PickKind::Any.mime_patterns(), vec!["*/*"]);
        assert_eq!(PickKind::Media.mime_patterns(), vec!["image/*", "video/*"]);
        assert_eq!(PickKind::Mime(vec![]).mime_patterns(), vec!["*/*"]);
        assert_eq!(PickKind::Mime(vec!["application/pdf".into()]).mime_patterns(), vec!["application/pdf"]);
    }

    #[test]
    fn utis_and_extensions() {
        assert_eq!(PickKind::Media.uti_patterns(), vec!["public.image", "public.movie"]);
        assert_eq!(PickKind::Any.uti_patterns(), vec!["public.item"]);
        assert_eq!(PickKind::Mime(vec!["application/pdf".into(), "x/y".into(), "z/w".into()]).uti_patterns(), vec!["com.adobe.pdf", "public.item"]);
        assert_eq!(mime_from_name("Rapport.PDF"), Some("application/pdf"));
        assert_eq!(mime_from_name("noext"), None);
        assert_eq!(mime_from_name("a.unknownext"), None);
    }

    #[test]
    fn the_facade_drives_the_installed_picker_and_reports_cancel_and_unsupported() {
        let scripted = Arc::new(ScriptedPicker::default());
        install(scripted.clone());
        assert!(picker_available());
        *scripted.answer.lock().expect("lock") = Some(Ok(vec![PickedFile::from_bytes("a.txt", "text/plain", b"hi".to_vec())]));
        let (tx, rx) = mpsc::channel();
        let req = PickRequest { multiple: true, kind: PickKind::Images };
        pick_files(req.clone(), move |r| tx.send(r).expect("send"));
        let got = rx.recv().expect("answer").expect("files");
        assert_eq!(got.len(), 1);
        assert_eq!(scripted.requests.lock().expect("lock")[0], req);
        // No scripted answer left: the user "cancelled".
        let (tx, rx) = mpsc::channel();
        pick_files(PickRequest::default(), move |r| tx.send(r).expect("send"));
        assert_eq!(rx.recv().expect("answer").expect_err("cancelled"), PlatformError::Cancelled);
        // A platform without a picker.
        install(Arc::new(UnsupportedPicker("test")));
        assert!(!picker_available());
        let (tx, rx) = mpsc::channel();
        pick_files(PickRequest::default(), move |r| tx.send(r).expect("send"));
        assert!(matches!(rx.recv().expect("answer"), Err(PlatformError::Unsupported(_))));
    }
}
