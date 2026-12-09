//! The iOS file picker: `UIDocumentPickerViewController` in import mode (the chosen files are copied into the app's
//! temporary directory, so they can be read without a security-scoped bookmark), with a small delegate class declared
//! through objc2.

use std::cell::RefCell;
use std::sync::Mutex;

use kubuno_mobile_platform::picker::{mime_from_name, FilePicker, PickDone, PickRequest, PickedFile};
use kubuno_mobile_platform::PlatformError;
use objc2::rc::Id;
use objc2::runtime::AnyObject;
use objc2::{class, declare_class, msg_send, msg_send_id, mutability, ClassType, DeclaredClass};
use objc2_foundation::{NSArray, NSObject, NSString};

use crate::uikit;

/// The callback of the picker on screen (one at a time).
static PENDING: Mutex<Option<PickDone>> = Mutex::new(None);

thread_local! {
    /// The delegate must outlive the picker (UIKit keeps only a weak reference to it).
    static DELEGATE: RefCell<Option<Id<PickerDelegate>>> = const { RefCell::new(None) };
}

declare_class!(
    struct PickerDelegate;

    // SAFETY: NSObject has no subclassing requirements, the class has no ivars and implements no Drop.
    unsafe impl ClassType for PickerDelegate {
        type Super = NSObject;
        type Mutability = mutability::InteriorMutable;
        const NAME: &'static str = "KubunoPickerDelegate";
    }

    impl DeclaredClass for PickerDelegate {}

    // The `UIDocumentPickerDelegate` methods UIKit calls (it dispatches on the selectors).
    unsafe impl PickerDelegate {
        #[method(documentPicker:didPickDocumentsAtURLs:)]
        fn did_pick(&self, _controller: &AnyObject, urls: &AnyObject) {
            finish(Ok(files_from_urls(urls)));
        }

        #[method(documentPickerWasCancelled:)]
        fn was_cancelled(&self, _controller: &AnyObject) {
            finish(Err(PlatformError::Cancelled));
        }
    }
);

/// Hand the outcome to the waiting callback and let the delegate go.
fn finish(result: Result<Vec<PickedFile>, PlatformError>) {
    DELEGATE.with(|d| d.borrow_mut().take());
    let done = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(done) = done {
        done(result);
    }
}

/// The picked files from the delegate's `NSArray<NSURL>`.
fn files_from_urls(urls: &AnyObject) -> Vec<PickedFile> {
    // SAFETY: `urls` is an NSArray of NSURL; `count`, `objectAtIndex:`, `path` and `lastPathComponent` are plain reads.
    unsafe {
        let count: usize = msg_send![urls, count];
        let mut files = Vec::with_capacity(count);
        for i in 0..count {
            let url: Id<AnyObject> = msg_send_id![urls, objectAtIndex: i];
            let path: Option<Id<NSString>> = msg_send_id![&*url, path];
            let name: Option<Id<NSString>> = msg_send_id![&*url, lastPathComponent];
            let (Some(path), Some(name)) = (path, name) else { continue };
            let name = name.to_string();
            let mime = mime_from_name(&name).unwrap_or("");
            match PickedFile::from_path(&name, mime, std::path::PathBuf::from(path.to_string())) {
                Ok(f) => files.push(f),
                Err(e) => log::error!("KUBUNO: cannot open the picked file {name}: {e}"),
            }
        }
        files
    }
}

pub struct IosPicker;

impl FilePicker for IosPicker {
    fn pick(&self, request: PickRequest, done: PickDone) {
        if let Err(e) = uikit::require_main_thread() {
            return done(Err(e));
        }
        {
            let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            if pending.is_some() {
                return done(Err(PlatformError::Failed("a picker is already open".into())));
            }
            *pending = Some(done);
        }
        if let Err(e) = show(&request) {
            finish(Err(e));
        }
    }
}

fn show(request: &PickRequest) -> Result<(), PlatformError> {
    let types: Vec<Id<NSString>> = request.kind.uti_patterns().iter().map(|u| NSString::from_str(u)).collect();
    let types = NSArray::from_vec(types);
    let delegate: Id<PickerDelegate> = {
        // SAFETY: a plain `alloc` / `init` of the class declared above.
        unsafe { msg_send_id![PickerDelegate::alloc(), init] }
    };
    // SAFETY: UIKit calls on the main thread; every object stays alive across its call. Mode 0 is
    // `UIDocumentPickerModeImport`.
    let picker: Id<AnyObject> = unsafe {
        msg_send_id![msg_send_id![class!(UIDocumentPickerViewController), alloc], initWithDocumentTypes: &*types, inMode: 0usize]
    };
    unsafe {
        let _: () = msg_send![&*picker, setAllowsMultipleSelection: request.multiple];
        let _: () = msg_send![&*picker, setDelegate: &*delegate];
    }
    DELEGATE.with(|d| *d.borrow_mut() = Some(delegate));
    uikit::present(&picker)
}
