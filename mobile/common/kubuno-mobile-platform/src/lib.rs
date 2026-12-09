//! Platform services for the Kubuno mobile apps.
//!
//! Every capability follows the same shape: a small **trait** the app codes against, a **free-function facade**
//! (`app_files_dir()`, ...) that reaches the implementation the OS shell installed, and a **safe fallback** used when
//! none was installed (host tools, tests, a platform where the capability is impossible): either a harmless stand-in
//! or a [`PlatformError::Unsupported`] the app shows as "not available on this device". Nothing here touches an OS
//! API: the Android shell (JNI) and the iOS shell (objc2) install the real implementations before the app's `setup`.
//!
//! | Capability | Module |
//! |---|---|
//! | Per-app private storage (files dir, cache dir) | [`storage`] |
//! | Clipboard (text) | [`clipboard`] |
//! | File / photo picker | [`picker`] |
//! | Camera capture (photo, video) | [`camera`] |
//! | Local notifications (post, tap callback; no push) | [`notify`] |
//! | Geolocation (one-shot position, continuous watch, permission) | [`location`] |
//! | Save to user storage, open with, share sheet, open a link | [`export`] |

mod error;
pub mod camera;
pub mod clipboard;
pub mod export;
pub mod location;
pub mod notify;
pub mod picker;
pub mod storage;

pub use error::PlatformError;

use std::sync::{Arc, Mutex};

/// The installed implementation of one capability (process-wide).
pub(crate) struct Slot<T: ?Sized>(Mutex<Option<Arc<T>>>);

impl<T: ?Sized> Slot<T> {
    pub(crate) const fn new() -> Self {
        Slot(Mutex::new(None))
    }

    pub(crate) fn set(&self, value: Arc<T>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
    }

    pub(crate) fn get(&self) -> Option<Arc<T>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}
