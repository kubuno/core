//! Small UIKit helpers shared by the platform services (iOS only): the main-thread check and the view controller
//! the system sheets are presented from.

use kubuno_mobile_platform::PlatformError;
use objc2::rc::Id;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send, msg_send_id};

/// Fails unless called on the main thread (UIKit objects must only be touched there; the shell calls the services
/// from its UI loop).
pub fn require_main_thread() -> Result<(), PlatformError> {
    // SAFETY: `+[NSThread isMainThread]` takes no argument and returns a BOOL.
    let main: bool = unsafe { msg_send![class!(NSThread), isMainThread] };
    if main {
        Ok(())
    } else {
        Err(PlatformError::Failed("UIKit services must be called from the UI thread".into()))
    }
}

/// The top-most view controller of the app's key window: where a picker or a share sheet is presented from.
pub fn top_view_controller() -> Result<Id<AnyObject>, PlatformError> {
    // SAFETY: plain property reads on UIKit objects, on the main thread (checked by the callers).
    unsafe {
        let app: Id<AnyObject> = msg_send_id![class!(UIApplication), sharedApplication];
        let key: Option<Id<AnyObject>> = msg_send_id![&*app, keyWindow];
        let window = match key {
            Some(w) => w,
            None => {
                let windows: Id<AnyObject> = msg_send_id![&*app, windows];
                let last: Option<Id<AnyObject>> = msg_send_id![&*windows, lastObject];
                last.ok_or_else(|| PlatformError::Failed("no window".into()))?
            }
        };
        let root: Option<Id<AnyObject>> = msg_send_id![&*window, rootViewController];
        let mut top = root.ok_or_else(|| PlatformError::Failed("no root view controller".into()))?;
        loop {
            let presented: Option<Id<AnyObject>> = msg_send_id![&*top, presentedViewController];
            match presented {
                Some(next) => top = next,
                None => return Ok(top),
            }
        }
    }
}

/// Present `controller` from the top view controller, animated, with no completion handler.
pub fn present(controller: &AnyObject) -> Result<(), PlatformError> {
    let top = top_view_controller()?;
    // For a popover (iPad share sheet) the controller needs an anchor: the top view.
    // SAFETY: UIKit property access and presentation on the main thread; `controller` outlives the call.
    unsafe {
        let popover: Option<Id<AnyObject>> = msg_send_id![controller, popoverPresentationController];
        if let Some(p) = popover {
            let view: Option<Id<AnyObject>> = msg_send_id![&*top, view];
            if let Some(v) = view {
                let _: () = msg_send![&*p, setSourceView: &*v];
            }
        }
        let none: Option<&block2::Block<dyn Fn()>> = None;
        let _: () = msg_send![&*top, presentViewController: controller, animated: true, completion: none];
    }
    Ok(())
}
