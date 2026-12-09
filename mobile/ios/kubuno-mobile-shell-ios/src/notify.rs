//! iOS local notifications: `UNUserNotificationCenter` through objc2.
//!
//! The permission state is cached in an atomic, refreshed asynchronously at start-up and after each request (the
//! centre only answers through completion handlers). A small delegate class shows notifications while the app is in
//! the foreground and reports the notification the user opened as a [`NotificationTap`]. The app's `Info.plist`
//! needs no key for local notifications.

use std::sync::atomic::{AtomicU8, Ordering};

use block2::{Block, RcBlock};
use kubuno_mobile_platform::notify::{dispatch_tap, Notification, NotificationTap, Notifier, Permission};
use kubuno_mobile_platform::PlatformError;
use objc2::rc::Id;
use objc2::runtime::{AnyObject, Bool};
use objc2::{class, declare_class, msg_send, msg_send_id, mutability, ClassType, DeclaredClass};
use objc2_foundation::{NSObject, NSString};

use crate::uikit;

#[link(name = "UserNotifications", kind = "framework")]
extern "C" {}

const NOT_DETERMINED: u8 = 0;
const GRANTED: u8 = 1;
const DENIED: u8 = 2;

static STATE: AtomicU8 = AtomicU8::new(NOT_DETERMINED);

/// The userInfo key carrying the app's payload.
const PAYLOAD_KEY: &str = "kubuno.payload";
/// `UNAuthorizationOptionBadge | Sound | Alert`.
const AUTH_OPTIONS: usize = 1 | 2 | 4;
/// `UNNotificationPresentationOptionSound | Banner | List` (shown even in the foreground).
const PRESENT_OPTIONS: usize = (1 << 1) | (1 << 4) | (1 << 3);

declare_class!(
    struct NotificationDelegate;

    // SAFETY: NSObject has no subclassing requirements, the class has no ivars and implements no Drop.
    unsafe impl ClassType for NotificationDelegate {
        type Super = NSObject;
        type Mutability = mutability::InteriorMutable;
        const NAME: &'static str = "KubunoNotificationDelegate";
    }

    impl DeclaredClass for NotificationDelegate {}

    // The `UNUserNotificationCenterDelegate` methods UNUserNotificationCenter calls (it dispatches on the selectors).
    unsafe impl NotificationDelegate {
        #[method(userNotificationCenter:willPresentNotification:withCompletionHandler:)]
        fn will_present(&self, _center: &AnyObject, _notification: &AnyObject, completion: &Block<dyn Fn(usize)>) {
            completion.call((PRESENT_OPTIONS,));
        }

        #[method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:)]
        fn did_receive(&self, _center: &AnyObject, response: &AnyObject, completion: &Block<dyn Fn()>) {
            report_tap(response);
            completion.call(());
        }
    }
);

/// Report the notification a response (`UNNotificationResponse`) is about.
fn report_tap(response: &AnyObject) {
    // SAFETY: plain property reads along response.notification.request.{identifier, content.userInfo}.
    unsafe {
        let notification: Id<AnyObject> = msg_send_id![response, notification];
        let request: Id<AnyObject> = msg_send_id![&*notification, request];
        let identifier: Id<NSString> = msg_send_id![&*request, identifier];
        let content: Id<AnyObject> = msg_send_id![&*request, content];
        let info: Id<AnyObject> = msg_send_id![&*content, userInfo];
        let key = NSString::from_str(PAYLOAD_KEY);
        let payload: Option<Id<NSString>> = msg_send_id![&*info, objectForKey: &*key];
        let Ok(id) = identifier.to_string().parse::<u32>() else { return };
        dispatch_tap(NotificationTap { id, payload: payload.map(|p| p.to_string()).unwrap_or_default() });
    }
}

fn center() -> Result<Id<AnyObject>, PlatformError> {
    // SAFETY: `+[UNUserNotificationCenter currentNotificationCenter]` takes no argument.
    let c: Option<Id<AnyObject>> = unsafe { msg_send_id![class!(UNUserNotificationCenter), currentNotificationCenter] };
    c.ok_or_else(|| PlatformError::Failed("no notification centre".into()))
}

/// Make the delegate the centre's and refresh the cached permission. Called once from the main thread at start-up.
pub fn install_delegate() {
    let Ok(center) = center() else { return };
    // SAFETY: a plain `alloc` / `init`; the centre keeps its delegate weakly, so the object is leaked on purpose (one
    // per process, it lives as long as the app).
    unsafe {
        let delegate: Id<NotificationDelegate> = msg_send_id![NotificationDelegate::alloc(), init];
        let _: () = msg_send![&*center, setDelegate: &*delegate];
        std::mem::forget(delegate);
    }
    refresh_state(&center);
}

/// Ask the centre for the authorisation status; the answer updates [`STATE`].
fn refresh_state(center: &AnyObject) {
    let block = RcBlock::new(|settings: *mut AnyObject| {
        if settings.is_null() {
            return;
        }
        // SAFETY: `settings` is the UNNotificationSettings the centre passes; `authorizationStatus` is a plain read.
        let status: isize = unsafe { msg_send![&*settings, authorizationStatus] };
        STATE.store(
            match status {
                0 => NOT_DETERMINED,
                1 => DENIED,
                _ => GRANTED,
            },
            Ordering::Relaxed,
        );
    });
    // SAFETY: `-[UNUserNotificationCenter getNotificationSettingsWithCompletionHandler:]` takes a block.
    unsafe {
        let _: () = msg_send![center, getNotificationSettingsWithCompletionHandler: &*block];
    }
}

pub struct IosNotifier;

impl Notifier for IosNotifier {
    fn permission(&self) -> Result<Permission, PlatformError> {
        Ok(match STATE.load(Ordering::Relaxed) {
            GRANTED => Permission::Granted,
            DENIED => Permission::Denied,
            _ => Permission::NotDetermined,
        })
    }

    fn request_permission(&self) -> Result<(), PlatformError> {
        uikit::require_main_thread()?;
        let center = center()?;
        let block = RcBlock::new(|granted: Bool, _error: *mut AnyObject| {
            STATE.store(if granted.as_bool() { GRANTED } else { DENIED }, Ordering::Relaxed);
        });
        // SAFETY: `-[UNUserNotificationCenter requestAuthorizationWithOptions:completionHandler:]`.
        unsafe {
            let _: () = msg_send![&*center, requestAuthorizationWithOptions: AUTH_OPTIONS, completionHandler: &*block];
        }
        Ok(())
    }

    fn post(&self, n: &Notification) -> Result<(), PlatformError> {
        let center = center()?;
        // SAFETY: Foundation / UserNotifications object construction; every object lives across its call.
        unsafe {
            let content: Id<AnyObject> = msg_send_id![msg_send_id![class!(UNMutableNotificationContent), alloc], init];
            let title = NSString::from_str(&n.title);
            let body = NSString::from_str(&n.body);
            let _: () = msg_send![&*content, setTitle: &*title];
            let _: () = msg_send![&*content, setBody: &*body];
            let key = NSString::from_str(PAYLOAD_KEY);
            let payload = NSString::from_str(&n.payload);
            let info: Id<AnyObject> = msg_send_id![class!(NSDictionary), dictionaryWithObject: &*payload, forKey: &*key];
            let _: () = msg_send![&*content, setUserInfo: &*info];
            let identifier = NSString::from_str(&n.id.to_string());
            // A nil trigger delivers the notification immediately.
            let none: Option<&AnyObject> = None;
            let request: Id<AnyObject> =
                msg_send_id![class!(UNNotificationRequest), requestWithIdentifier: &*identifier, content: &*content, trigger: none];
            let no_handler: Option<&Block<dyn Fn(*mut AnyObject)>> = None;
            let _: () = msg_send![&*center, addNotificationRequest: &*request, withCompletionHandler: no_handler];
        }
        Ok(())
    }

    fn cancel(&self, id: u32) -> Result<(), PlatformError> {
        let center = center()?;
        let identifier = NSString::from_str(&id.to_string());
        // SAFETY: both calls take an NSArray of identifiers.
        unsafe {
            let ids: Id<AnyObject> = msg_send_id![class!(NSArray), arrayWithObject: &*identifier];
            let _: () = msg_send![&*center, removePendingNotificationRequestsWithIdentifiers: &*ids];
            let _: () = msg_send![&*center, removeDeliveredNotificationsWithIdentifiers: &*ids];
        }
        Ok(())
    }
}
