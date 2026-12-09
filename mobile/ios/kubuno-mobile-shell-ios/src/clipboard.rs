//! The iOS clipboard: `UIPasteboard.generalPasteboard` through objc2.

use kubuno_mobile_platform::clipboard::Clipboard;
use kubuno_mobile_platform::PlatformError;
use objc2::rc::Id;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send, msg_send_id};
use objc2_foundation::NSString;

pub struct IosClipboard;

fn general() -> Result<Id<AnyObject>, PlatformError> {
    // SAFETY: `+[UIPasteboard generalPasteboard]` takes no argument and returns the shared pasteboard object.
    let pb: Option<Id<AnyObject>> = unsafe { msg_send_id![class!(UIPasteboard), generalPasteboard] };
    pb.ok_or_else(|| PlatformError::Failed("no general pasteboard".into()))
}

impl Clipboard for IosClipboard {
    fn set_text(&self, text: &str) -> Result<(), PlatformError> {
        let pb = general()?;
        let value = NSString::from_str(text);
        // SAFETY: `-[UIPasteboard setString:]` takes an NSString; `value` outlives the call.
        unsafe {
            let _: () = msg_send![&*pb, setString: &*value];
        }
        Ok(())
    }

    fn text(&self) -> Result<Option<String>, PlatformError> {
        let pb = general()?;
        // SAFETY: `-[UIPasteboard string]` returns an NSString or nil.
        let value: Option<Id<NSString>> = unsafe { msg_send_id![&*pb, string] };
        Ok(value.map(|s| s.to_string()))
    }
}
