//! The Android implementations of the platform services (`kubuno-mobile-platform`), installed before the app's `setup`.

use std::sync::Arc;

use android_activity::AndroidApp;
use kubuno_mobile_platform::camera::UnsupportedCamera;
use kubuno_mobile_platform::location::UnsupportedLocator;
use kubuno_mobile_platform::picker::UnsupportedPicker;
use kubuno_mobile_platform::storage::{self, FixedStorage};

/// Install every service this shell implements.
pub fn install_all(app: &AndroidApp) {
    install_storage(app);
    install_picker_and_camera();
    kubuno_mobile_platform::clipboard::install(Arc::new(crate::clipboard::AndroidClipboard));
    kubuno_mobile_platform::notify::install(Arc::new(crate::notify::AndroidNotifier));
    kubuno_mobile_platform::export::install(Arc::new(crate::export::AndroidExport));
    install_location();
}

/// Geolocation needs the Java glue twice: `KubunoLocation` (the listener) and `KubunoActivity` (the permission answer).
fn install_location() {
    if crate::intent_results::glue_sdk().is_some() {
        kubuno_mobile_platform::location::install(Arc::new(crate::location::AndroidLocator));
    } else {
        kubuno_mobile_platform::location::install(Arc::new(UnsupportedLocator("the app's activity is not com.kubuno.mobile.KubunoActivity (the Java glue): declare it in the manifest")));
    }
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

/// The picker and the camera need the Java glue (`KubunoActivity`) to receive `onActivityResult`; the camera also needs
/// MediaStore inserts without a storage permission (Android 10+). Without them the services stay `Unsupported`.
fn install_picker_and_camera() {
    const MISSING_GLUE: &str = "the app's activity is not com.kubuno.mobile.KubunoActivity (the Java glue that receives Activity.onActivityResult): declare it in the manifest";
    match crate::intent_results::glue_sdk() {
        Some(sdk) => {
            kubuno_mobile_platform::picker::install(Arc::new(crate::intent_results::AndroidPicker));
            if sdk >= 29 {
                kubuno_mobile_platform::camera::install(Arc::new(crate::intent_results::AndroidCamera));
            } else {
                kubuno_mobile_platform::camera::install(Arc::new(UnsupportedCamera("the camera needs Android 10 or newer")));
            }
        }
        None => {
            log::warn!("KUBUNO: {MISSING_GLUE}");
            kubuno_mobile_platform::picker::install(Arc::new(UnsupportedPicker(MISSING_GLUE)));
            kubuno_mobile_platform::camera::install(Arc::new(UnsupportedCamera(MISSING_GLUE)));
        }
    }
}
