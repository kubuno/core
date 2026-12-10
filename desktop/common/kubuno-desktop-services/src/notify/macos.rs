//! `UNUserNotificationCenter` (macOS).
//!
//! The user notification centre exists only for a process that runs from an `.app` bundle (it raises an
//! Objective-C exception otherwise), so an unbundled launch (`cargo run`, a bare executable) answers
//! [`Delivery::LoggedOnly`] and the caller shows its own in-app notice. In a bundle the first notification asks
//! the user for permission (a system prompt); a notification sent before the answer is held by the system and shown
//! once it is granted. A click on a notification reaches the callback through the centre's delegate (the delegate
//! also lets the banner show while the application is frontmost, which the system otherwise suppresses).

use std::collections::HashMap;
use std::sync::{Mutex, Once, OnceLock};

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread};
use objc2_foundation::{NSBundle, NSError, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
    UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};

use super::{Callback, Delivery, Notification, NotificationEvent, NotifyError};

fn callbacks() -> &'static Mutex<HashMap<String, Callback>> {
    static TABLE: OnceLock<Mutex<HashMap<String, Callback>>> = OnceLock::new();
    TABLE.get_or_init(Mutex::default)
}

/// Whether this process runs from an `.app` bundle with an identifier (the condition for the notification centre).
pub fn is_bundled() -> bool {
    let bundle = NSBundle::mainBundle();
    bundle.bundleIdentifier().is_some() && bundle.bundlePath().to_string().ends_with(".app")
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop.
    #[unsafe(super(NSObject))]
    #[name = "KubunoNotificationDelegate"]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(&self, _center: &UNUserNotificationCenter, _notification: &UNNotification, completion: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>) {
            completion.call((UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::Sound | UNNotificationPresentationOptions::List,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(&self, _center: &UNUserNotificationCenter, response: &UNNotificationResponse, completion: &DynBlock<dyn Fn()>) {
            let id = response.notification().request().identifier().to_string();
            let action = response.actionIdentifier().to_string();
            let event = if action == "com.apple.UNNotificationDefaultActionIdentifier" { NotificationEvent::Clicked } else { NotificationEvent::Action(action) };
            let cb = callbacks().lock().ok().and_then(|t| t.get(&id).cloned());
            if let Some(cb) = cb {
                cb(event);
            }
            completion.call(());
        }
    }
);

fn install_delegate(center: &UNUserNotificationCenter) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let delegate: Retained<Delegate> = {
            let this = Delegate::alloc().set_ivars(());
            // SAFETY: NSObject's designated initialiser on a freshly allocated instance.
            unsafe { msg_send![super(this), init] }
        };
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        // The centre keeps only a weak reference: the delegate lives as long as the process.
        std::mem::forget(delegate);
        let handler = RcBlock::new(|granted: Bool, error: *mut NSError| {
            if !error.is_null() {
                tracing::warn!("notification permission request failed");
            }
            tracing::info!(granted = granted.as_bool(), "notification permission");
        });
        center.requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound, &handler);
    });
}

pub(super) fn send(n: &Notification, callback: Callback) -> Result<Delivery, NotifyError> {
    if !is_bundled() {
        tracing::info!(title = %n.title, body = %n.body, "notification not shown by the system: the process does not run from an .app bundle (UNUserNotificationCenter needs one); logged only");
        return Ok(Delivery::LoggedOnly);
    }
    let center = UNUserNotificationCenter::currentNotificationCenter();
    install_delegate(&center);
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(&n.title));
    content.setBody(&NSString::from_str(&n.body));
    content.setSound(Some(&UNNotificationSound::defaultSound()));
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = format!("kubuno-{}-{}", std::process::id(), COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&NSString::from_str(&id), &content, None);
    if let Ok(mut table) = callbacks().lock() {
        table.insert(id, callback);
    }
    let done = RcBlock::new(|error: *mut NSError| {
        if !error.is_null() {
            tracing::warn!("the system refused a notification");
        }
    });
    center.addNotificationRequest_withCompletionHandler(&request, Some(&done));
    Ok(Delivery::System)
}
