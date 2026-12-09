//! The iOS file export: "save to Files", the share sheet (which also lists "open in" apps) and opening a link, through
//! objc2.

use kubuno_mobile_platform::export::{FileExport, OutFile, SavedTo};
use kubuno_mobile_platform::storage::AppDir;
use kubuno_mobile_platform::PlatformError;
use objc2::rc::Id;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send, msg_send_id};
use objc2_foundation::NSString;

use crate::uikit;

pub struct IosExport;

/// Write `file` into the app's cache (`export/<name>`) and return its `NSURL`.
fn file_url(file: &OutFile) -> Result<Id<AnyObject>, PlatformError> {
    let cache = AppDir::cache();
    let rel = format!("export/{}", file.name);
    cache.write(&rel, &file.bytes)?;
    let path = NSString::from_str(&cache.path(&rel)?.to_string_lossy());
    // SAFETY: `+[NSURL fileURLWithPath:]` takes an NSString and returns an NSURL.
    let url: Option<Id<AnyObject>> = unsafe { msg_send_id![class!(NSURL), fileURLWithPath: &*path] };
    url.ok_or_else(|| PlatformError::Failed("no file URL".into()))
}

/// A one-element `NSArray`.
fn array_of(item: &AnyObject) -> Id<AnyObject> {
    // SAFETY: `+[NSArray arrayWithObject:]` takes any object.
    unsafe { msg_send_id![class!(NSArray), arrayWithObject: item] }
}

/// Present a share sheet for `items` (an `NSArray`).
fn share_items(items: &AnyObject) -> Result<(), PlatformError> {
    uikit::require_main_thread()?;
    // SAFETY: UIKit call on the main thread; the application activities argument is nil.
    let sheet: Id<AnyObject> = unsafe {
        let none: Option<&AnyObject> = None;
        msg_send_id![msg_send_id![class!(UIActivityViewController), alloc], initWithActivityItems: items, applicationActivities: none]
    };
    uikit::present(&sheet)
}

impl FileExport for IosExport {
    fn save_file(&self, file: &OutFile) -> Result<SavedTo, PlatformError> {
        uikit::require_main_thread()?;
        let url = file_url(file)?;
        let urls = array_of(&url);
        // SAFETY: `-[UIDocumentPickerViewController initForExportingURLs:asCopy:]` (iOS 14+) with a URL array.
        let picker: Id<AnyObject> = unsafe {
            msg_send_id![msg_send_id![class!(UIDocumentPickerViewController), alloc], initForExportingURLs: &*urls, asCopy: true]
        };
        uikit::present(&picker)?;
        Ok(SavedTo::ChosenByUser)
    }

    fn share_file(&self, file: &OutFile) -> Result<(), PlatformError> {
        let url = file_url(file)?;
        share_items(&array_of(&url))
    }

    fn open_file(&self, file: &OutFile) -> Result<(), PlatformError> {
        // The share sheet lists the apps that can open the file ("Open in...").
        self.share_file(file)
    }

    fn share_text(&self, text: &str) -> Result<(), PlatformError> {
        let text = NSString::from_str(text);
        share_items(&array_of(&text))
    }

    fn open_url(&self, url: &str) -> Result<(), PlatformError> {
        uikit::require_main_thread()?;
        let string = NSString::from_str(url);
        // SAFETY: UIKit / Foundation calls on the main thread; options is an empty dictionary, the completion nil.
        unsafe {
            let nsurl: Option<Id<AnyObject>> = msg_send_id![class!(NSURL), URLWithString: &*string];
            let nsurl = nsurl.ok_or_else(|| PlatformError::Invalid(format!("not a URL: {url}")))?;
            let app: Id<AnyObject> = msg_send_id![class!(UIApplication), sharedApplication];
            let options: Id<AnyObject> = msg_send_id![class!(NSDictionary), dictionary];
            let none: Option<&block2::Block<dyn Fn(objc2::runtime::Bool)>> = None;
            let _: () = msg_send![&*app, openURL: &*nsurl, options: &*options, completionHandler: none];
        }
        Ok(())
    }
}
