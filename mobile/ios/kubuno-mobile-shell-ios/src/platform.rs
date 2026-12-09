//! The iOS implementations of the platform services (`kubuno-mobile-platform`), installed before the app's `setup`.

use std::sync::Arc;

use kubuno_mobile_platform::storage::{self, FixedStorage};

/// Install every service this shell implements.
pub fn install_all(app_id: &str) {
    install_storage(app_id);
    #[cfg(target_os = "ios")]
    kubuno_mobile_platform::clipboard::install(Arc::new(crate::clipboard::IosClipboard));
    #[cfg(target_os = "ios")]
    kubuno_mobile_platform::picker::install(Arc::new(crate::picker::IosPicker));
    #[cfg(target_os = "ios")]
    kubuno_mobile_platform::camera::install(Arc::new(crate::camera::IosCamera));
    #[cfg(target_os = "ios")]
    {
        crate::notify::install_delegate();
        kubuno_mobile_platform::notify::install(Arc::new(crate::notify::IosNotifier));
    }
    #[cfg(target_os = "ios")]
    kubuno_mobile_platform::export::install(Arc::new(crate::export::IosExport));
    #[cfg(target_os = "ios")]
    kubuno_mobile_platform::location::install(Arc::new(crate::location::IosLocator));
}

/// Private storage: `Library/Application Support/<app id>` (durable, not user visible) and `Library/Caches/<app id>`
/// of the app container (`$HOME` of an iOS app is its container).
fn install_storage(app_id: &str) {
    let Some(home) = std::env::var_os("HOME") else {
        log::error!("KUBUNO: no HOME: the app storage falls back to a temporary folder");
        return;
    };
    let home = std::path::PathBuf::from(home).join("Library");
    storage::install(Arc::new(FixedStorage { files: home.join("Application Support").join(app_id), cache: home.join("Caches").join(app_id) }));
}
