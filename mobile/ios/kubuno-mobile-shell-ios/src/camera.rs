//! The iOS camera: `UIImagePickerController` with the camera as its source, through objc2. A photo is encoded as JPEG,
//! a video is the file the system recorded.

use std::cell::RefCell;
use std::sync::Mutex;

use kubuno_mobile_platform::camera::{capture_name, Camera, CaptureDone, CaptureKind};
use kubuno_mobile_platform::picker::PickedFile;
use kubuno_mobile_platform::PlatformError;
use objc2::rc::Id;
use objc2::runtime::AnyObject;
use objc2::{class, declare_class, msg_send, msg_send_id, mutability, ClassType, DeclaredClass};
use objc2_foundation::{NSArray, NSObject, NSString};

use crate::uikit;

/// `UIImagePickerControllerSourceTypeCamera`.
const SOURCE_CAMERA: isize = 1;

static PENDING: Mutex<Option<(CaptureKind, CaptureDone)>> = Mutex::new(None);

thread_local! {
    /// The delegate must outlive the controller (UIKit keeps only a weak reference to it).
    static DELEGATE: RefCell<Option<Id<CameraDelegate>>> = const { RefCell::new(None) };
}

#[link(name = "UIKit", kind = "framework")]
extern "C" {
    /// `NSData *UIImageJPEGRepresentation(UIImage *image, CGFloat compressionQuality)`.
    fn UIImageJPEGRepresentation(image: *const AnyObject, quality: f64) -> *mut AnyObject;
}

declare_class!(
    struct CameraDelegate;

    // SAFETY: NSObject has no subclassing requirements, the class has no ivars and implements no Drop.
    unsafe impl ClassType for CameraDelegate {
        type Super = NSObject;
        type Mutability = mutability::InteriorMutable;
        const NAME: &'static str = "KubunoCameraDelegate";
    }

    impl DeclaredClass for CameraDelegate {}

    // The `UIImagePickerControllerDelegate` methods UIKit calls (it dispatches on the selectors).
    unsafe impl CameraDelegate {
        #[method(imagePickerController:didFinishPickingMediaWithInfo:)]
        fn did_finish(&self, controller: &AnyObject, info: &AnyObject) {
            dismiss(controller);
            finish(read_capture(info));
        }

        #[method(imagePickerControllerDidCancel:)]
        fn did_cancel(&self, controller: &AnyObject) {
            dismiss(controller);
            finish(Err(PlatformError::Cancelled));
        }
    }
);

fn dismiss(controller: &AnyObject) {
    // SAFETY: `-[UIViewController dismissViewControllerAnimated:completion:]` on the main thread, nil completion.
    unsafe {
        let none: Option<&block2::Block<dyn Fn()>> = None;
        let _: () = msg_send![controller, dismissViewControllerAnimated: true, completion: none];
    }
}

fn finish(result: Result<PickedFile, PlatformError>) {
    DELEGATE.with(|d| d.borrow_mut().take());
    let pending = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some((_, done)) = pending {
        done(result);
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The captured media of the picker's `info` dictionary as a file.
fn read_capture(info: &AnyObject) -> Result<PickedFile, PlatformError> {
    let kind = PENDING.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|(k, _)| *k).unwrap_or_default();
    // SAFETY: Foundation / UIKit reads on the main thread; the info keys are the documented string constants.
    unsafe {
        match kind {
            CaptureKind::Video => {
                let key = NSString::from_str("UIImagePickerControllerMediaURL");
                let url: Option<Id<AnyObject>> = msg_send_id![info, objectForKey: &*key];
                let path: Option<Id<NSString>> = url.and_then(|u| msg_send_id![&*u, path]);
                let path = path.ok_or_else(|| PlatformError::Failed("no video file".into()))?;
                PickedFile::from_path(&capture_name(kind, now_secs()), "video/quicktime", std::path::PathBuf::from(path.to_string()))
                    .map_err(|e| PlatformError::Failed(format!("video file: {e}")))
            }
            CaptureKind::Photo => {
                let key = NSString::from_str("UIImagePickerControllerOriginalImage");
                let image: Option<Id<AnyObject>> = msg_send_id![info, objectForKey: &*key];
                let image = image.ok_or_else(|| PlatformError::Failed("no image".into()))?;
                let data = UIImageJPEGRepresentation(&*image, 0.92);
                let data: Id<AnyObject> = Id::retain(data).ok_or_else(|| PlatformError::Failed("cannot encode the photo".into()))?;
                let len: usize = msg_send![&*data, length];
                let ptr: *const u8 = msg_send![&*data, bytes];
                let bytes = if ptr.is_null() { Vec::new() } else { std::slice::from_raw_parts(ptr, len).to_vec() };
                Ok(PickedFile::from_bytes(&capture_name(kind, now_secs()), "image/jpeg", bytes))
            }
        }
    }
}

pub struct IosCamera;

fn camera_available() -> bool {
    // SAFETY: `+[UIImagePickerController isSourceTypeAvailable:]` takes the source type and returns a BOOL.
    unsafe { msg_send![class!(UIImagePickerController), isSourceTypeAvailable: SOURCE_CAMERA] }
}

impl Camera for IosCamera {
    fn available(&self) -> bool {
        camera_available()
    }

    fn capture(&self, kind: CaptureKind, done: CaptureDone) {
        if let Err(e) = uikit::require_main_thread() {
            return done(Err(e));
        }
        if !camera_available() {
            return done(Err(PlatformError::Unsupported("this device has no camera")));
        }
        {
            let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            if pending.is_some() {
                return done(Err(PlatformError::Failed("the camera is already open".into())));
            }
            *pending = Some((kind, done));
        }
        if let Err(e) = show(kind) {
            finish(Err(e));
        }
    }
}

fn show(kind: CaptureKind) -> Result<(), PlatformError> {
    let media = NSString::from_str(if kind == CaptureKind::Video { "public.movie" } else { "public.image" });
    let media_types = NSArray::from_vec(vec![media]);
    // SAFETY: a plain `alloc` / `init` of the class declared above and of UIKit's picker controller.
    let delegate: Id<CameraDelegate> = unsafe { msg_send_id![CameraDelegate::alloc(), init] };
    let controller: Id<AnyObject> = unsafe { msg_send_id![msg_send_id![class!(UIImagePickerController), alloc], init] };
    // SAFETY: property setters on the main thread; the delegate is kept alive in `DELEGATE` below.
    unsafe {
        let _: () = msg_send![&*controller, setSourceType: SOURCE_CAMERA];
        let _: () = msg_send![&*controller, setMediaTypes: &*media_types];
        let _: () = msg_send![&*controller, setDelegate: &*delegate];
    }
    DELEGATE.with(|d| *d.borrow_mut() = Some(delegate));
    uikit::present(&controller)
}
