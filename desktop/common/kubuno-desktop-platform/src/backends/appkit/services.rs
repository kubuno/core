//! AppKit platform services of the backend: the general pasteboard (clipboard) and the application delegate that
//! receives `kubuno://` URLs (`application:openURLs:`, the LaunchServices hand-off of a bundled app whose
//! `Info.plist` declares the scheme; PORTABLE-DESKTOP.md 4.9).

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol};
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSApplicationDelegate, NSPasteboard};
use objc2_foundation::{NSArray, NSData, NSString, NSURL};

use crate::clipboard::{self, ClipboardItem};

/// The pasteboard type (a UTI, or the MIME type itself for formats without one) of a clipboard format.
pub(super) fn pasteboard_type(mime: &str) -> String {
    match clipboard::canonical_mime(mime).as_str() {
        clipboard::TEXT => "public.utf8-plain-text".to_string(),
        clipboard::HTML => "public.html".to_string(),
        clipboard::PNG => "public.png".to_string(),
        other => other.to_string(),
    }
}

/// The clipboard format of a pasteboard type.
pub(super) fn mime_of_type(uti: &str) -> String {
    match uti {
        "public.utf8-plain-text" | "NSStringPboardType" => clipboard::TEXT.to_string(),
        "public.html" => clipboard::HTML.to_string(),
        "public.png" => clipboard::PNG.to_string(),
        other => clipboard::canonical_mime(other),
    }
}

pub(super) fn write(items: &[ClipboardItem]) -> bool {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    let mut ok = !items.is_empty();
    for item in items {
        let ty = NSString::from_str(&pasteboard_type(&item.mime));
        let data = NSData::with_bytes(&item.data);
        ok &= pb.setData_forType(Some(&data), &ty);
    }
    ok
}

pub(super) fn read(mime: &str) -> Option<Vec<u8>> {
    let pb = NSPasteboard::generalPasteboard();
    let ty = NSString::from_str(&pasteboard_type(mime));
    pb.dataForType(&ty).map(|d| d.to_vec())
}

pub(super) fn formats() -> Vec<String> {
    let pb = NSPasteboard::generalPasteboard();
    let mut out: Vec<String> = Vec::new();
    if let Some(types) = pb.types() {
        for t in types.iter() {
            let m = mime_of_type(&t.to_string());
            if !out.contains(&m) {
                out.push(m);
            }
        }
    }
    out
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "KubunoPlatformAppDelegate"]
    pub(super) struct KubunoAppDelegate;

    unsafe impl NSObjectProtocol for KubunoAppDelegate {}

    unsafe impl NSApplicationDelegate for KubunoAppDelegate {
        #[unsafe(method(application:openURLs:))]
        fn application_open_urls(&self, _app: &NSApplication, urls: &NSArray<NSURL>) {
            for url in urls.iter() {
                if let Some(text) = url.absoluteString() {
                    crate::url_events::deliver(text.to_string());
                }
            }
        }
    }
);

impl KubunoAppDelegate {
    pub(super) fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSObject's designated initialiser on a freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_map_to_pasteboard_types_and_back() {
        for mime in [clipboard::TEXT, clipboard::HTML, clipboard::PNG] {
            assert_eq!(mime_of_type(&pasteboard_type(mime)), mime);
        }
        assert_eq!(pasteboard_type("application/x-kubuno-cells"), "application/x-kubuno-cells");
        assert_eq!(mime_of_type("NSStringPboardType"), clipboard::TEXT);
    }
}
