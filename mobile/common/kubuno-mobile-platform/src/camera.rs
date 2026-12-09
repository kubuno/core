//! Camera capture: take a photo (or record a short video) with the system camera and get the file back as a
//! [`PickedFile`], the same type the file picker returns - so an app's "upload" or "send" path handles both.
//!
//! Like the picker it is asynchronous: [`capture`] shows the system camera UI and returns at once; `done` is called
//! later, on an unspecified thread, with the file or [`PlatformError::Cancelled`].

use std::sync::{Arc, Mutex};

use crate::picker::PickedFile;
use crate::{PlatformError, Slot};

/// What to capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CaptureKind {
    /// A still photo (JPEG).
    #[default]
    Photo,
    /// A video clip.
    Video,
}

/// What the camera calls when the user has taken the shot (or cancelled).
pub type CaptureDone = Box<dyn FnOnce(Result<PickedFile, PlatformError>) + Send>;

/// The system camera. Implemented by the shells.
pub trait Camera: Send + Sync {
    /// Whether this device can capture (an app hides its "take a photo" button otherwise).
    fn available(&self) -> bool {
        true
    }
    /// Show the camera for `kind`; call `done` once, whatever happens.
    fn capture(&self, kind: CaptureKind, done: CaptureDone);
}

/// The camera of a platform that cannot capture: every request fails with [`PlatformError::Unsupported`].
pub struct UnsupportedCamera(pub &'static str);

impl Camera for UnsupportedCamera {
    fn available(&self) -> bool {
        false
    }
    fn capture(&self, _kind: CaptureKind, done: CaptureDone) {
        done(Err(PlatformError::Unsupported(self.0)));
    }
}

/// A camera answering from a script, for tests.
#[derive(Default)]
pub struct ScriptedCamera {
    pub requests: Mutex<Vec<CaptureKind>>,
    pub answer: Mutex<Option<Result<PickedFile, PlatformError>>>,
}

impl Camera for ScriptedCamera {
    fn capture(&self, kind: CaptureKind, done: CaptureDone) {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).push(kind);
        done(self.answer.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or(Err(PlatformError::Cancelled)));
    }
}

/// The file name of a capture taken at `unix_secs` (`capture_1765274400.jpg`), for shells whose camera returns none.
pub fn capture_name(kind: CaptureKind, unix_secs: u64) -> String {
    match kind {
        CaptureKind::Photo => format!("capture_{unix_secs}.jpg"),
        CaptureKind::Video => format!("capture_{unix_secs}.mov"),
    }
}

static SLOT: Slot<dyn Camera> = Slot::new();

/// Install the OS camera (the shell does it once, before the app's `setup`).
pub fn install(camera: Arc<dyn Camera>) {
    SLOT.set(camera);
}

/// Whether the device can capture.
pub fn capture_available() -> bool {
    SLOT.get().is_some_and(|c| c.available())
}

/// Show the camera; `done` receives the captured file or an error ([`PlatformError::Cancelled`],
/// [`PlatformError::Unsupported`]).
pub fn capture(kind: CaptureKind, done: impl FnOnce(Result<PickedFile, PlatformError>) + Send + 'static) {
    match SLOT.get() {
        Some(camera) => camera.capture(kind, Box::new(done)),
        None => done(Err(PlatformError::Unsupported("no camera installed"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn names_follow_the_kind() {
        assert_eq!(capture_name(CaptureKind::Photo, 7), "capture_7.jpg");
        assert_eq!(capture_name(CaptureKind::Video, 7), "capture_7.mov");
    }

    #[test]
    fn the_facade_drives_the_installed_camera() {
        let cam = Arc::new(ScriptedCamera::default());
        install(cam.clone());
        assert!(capture_available());
        *cam.answer.lock().expect("lock") = Some(Ok(PickedFile::from_bytes("a.jpg", "image/jpeg", vec![1, 2])));
        let (tx, rx) = mpsc::channel();
        capture(CaptureKind::Photo, move |r| tx.send(r).expect("send"));
        assert_eq!(rx.recv().expect("answer").expect("file").size, 2);
        let (tx, rx) = mpsc::channel();
        capture(CaptureKind::Video, move |r| tx.send(r).expect("send"));
        assert_eq!(rx.recv().expect("answer").expect_err("cancelled"), PlatformError::Cancelled);
        assert_eq!(*cam.requests.lock().expect("lock"), vec![CaptureKind::Photo, CaptureKind::Video]);
        install(Arc::new(UnsupportedCamera("none")));
        assert!(!capture_available());
        let (tx, rx) = mpsc::channel();
        capture(CaptureKind::Photo, move |r| tx.send(r).expect("send"));
        assert!(matches!(rx.recv().expect("answer"), Err(PlatformError::Unsupported(_))));
    }
}
