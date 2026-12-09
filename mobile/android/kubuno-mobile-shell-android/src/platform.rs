//! The Android implementations of the platform services (`kubuno-mobile-platform`), installed before the app's `setup`.

use std::sync::Arc;

use android_activity::AndroidApp;
use kubuno_mobile_platform::picker::UnsupportedPicker;
use kubuno_mobile_platform::storage::{self, FixedStorage};

/// Install every service this shell implements.
pub fn install_all(app: &AndroidApp) {
    install_storage(app);
    // No file picker: see the module documentation of `picker` in this crate.
    kubuno_mobile_platform::picker::install(Arc::new(UnsupportedPicker(
        "Android returns a picked file to Activity.onActivityResult, which a pure-Rust NativeActivity cannot receive (needs a small Java/Kotlin glue)",
    )));
    kubuno_mobile_platform::camera::install(Arc::new(kubuno_mobile_platform::camera::UnsupportedCamera(
        "ACTION_IMAGE_CAPTURE returns the photo to Activity.onActivityResult, which a pure-Rust NativeActivity cannot receive (needs a small Java/Kotlin glue)",
    )));
    kubuno_mobile_platform::clipboard::install(Arc::new(crate::clipboard::AndroidClipboard));
    kubuno_mobile_platform::notify::install(Arc::new(crate::notify::AndroidNotifier));
    kubuno_mobile_platform::export::install(Arc::new(crate::export::AndroidExport));
}

/// Private storage: `<files dir>/kubuno-app` (next to the secret store's own folder, which stays separate) and the
/// app's `cache` directory (a sibling of the files directory, where Android keeps `getCacheDir()`).
fn install_storage(app: &AndroidApp) {
    let Some(files) = app.internal_data_path() else {
        log::error!("KUBUNO: no internal data path: the app storage falls back to a temporary folder");
        return;
    };
    let cache = files.parent().map(|p| p.join("cache")).unwrap_or_else(|| files.join("cache"));
    storage::install(Arc::new(FixedStorage { files: files.join("kubuno-app"), cache }));
}
