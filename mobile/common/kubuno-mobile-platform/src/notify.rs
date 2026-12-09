//! Local notifications: show a notification now, and learn when the user taps it.
//!
//! **Local only.** Remote push (Firebase Cloud Messaging on Android, APNs on iOS) is out of scope of these crates: it
//! needs a push provider account, a per-app registration and a server-side sender, none of which this repository
//! provides yet. An app that wants "new message" alerts today shows a local notification when its own connection
//! (WebSocket, polling) learns of the event while the process is alive.
//!
//! Flow: ask [`notification_permission`]; if it is [`Permission::NotDetermined`] call [`request_notification_permission`]
//! (the system prompt is answered later: poll the permission again); [`post_notification`]; and register
//! [`set_tap_handler`] once at start-up to receive the [`NotificationTap`] of a notification the user opened - on
//! Android also for the one that launched the app. The handler runs on the shell's UI thread.

use std::sync::{Arc, Mutex};

use crate::{PlatformError, Slot};

const MAX_TITLE: usize = 200;
const MAX_BODY: usize = 2000;
const MAX_PAYLOAD: usize = 2000;

/// A notification to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    /// Identifies the notification: posting the same id again replaces it, [`cancel_notification`] removes it.
    pub id: u32,
    pub title: String,
    pub body: String,
    /// An opaque string handed back in the [`NotificationTap`] (a conversation id, a route...). Never shown.
    pub payload: String,
}

impl Notification {
    /// A validated notification: a non-empty title, and bounded lengths.
    pub fn new(id: u32, title: &str, body: &str, payload: &str) -> Result<Self, PlatformError> {
        let title = title.trim();
        if title.is_empty() {
            return Err(PlatformError::Invalid("a notification needs a title".into()));
        }
        if title.chars().count() > MAX_TITLE || body.chars().count() > MAX_BODY || payload.len() > MAX_PAYLOAD {
            return Err(PlatformError::Invalid("notification text too long".into()));
        }
        Ok(Self { id, title: title.to_string(), body: body.to_string(), payload: payload.to_string() })
    }
}

/// Whether the app may show notifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Granted,
    Denied,
    /// The user has not been asked yet ([`request_notification_permission`] shows the prompt).
    NotDetermined,
}

/// The user opened a notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationTap {
    pub id: u32,
    pub payload: String,
}

/// The OS notification centre. Implemented by the shells.
pub trait Notifier: Send + Sync {
    /// The current permission.
    fn permission(&self) -> Result<Permission, PlatformError>;
    /// Show the system permission prompt if the user was not asked yet. Returns at once; the answer is read later with
    /// [`Notifier::permission`].
    fn request_permission(&self) -> Result<(), PlatformError>;
    fn post(&self, notification: &Notification) -> Result<(), PlatformError>;
    fn cancel(&self, id: u32) -> Result<(), PlatformError>;
}

/// A notifier that records what it was asked, for tests.
#[derive(Default)]
pub struct RecordingNotifier {
    pub permission: Mutex<Option<Permission>>,
    pub posted: Mutex<Vec<Notification>>,
    pub cancelled: Mutex<Vec<u32>>,
    pub requests: Mutex<u32>,
}

impl Notifier for RecordingNotifier {
    fn permission(&self) -> Result<Permission, PlatformError> {
        Ok(self.permission.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or(Permission::Granted))
    }
    fn request_permission(&self) -> Result<(), PlatformError> {
        *self.requests.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        Ok(())
    }
    fn post(&self, n: &Notification) -> Result<(), PlatformError> {
        if self.permission()? != Permission::Granted {
            return Err(PlatformError::PermissionDenied("notifications"));
        }
        let mut posted = self.posted.lock().unwrap_or_else(|e| e.into_inner());
        posted.retain(|p| p.id != n.id);
        posted.push(n.clone());
        Ok(())
    }
    fn cancel(&self, id: u32) -> Result<(), PlatformError> {
        self.posted.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| p.id != id);
        self.cancelled.lock().unwrap_or_else(|e| e.into_inner()).push(id);
        Ok(())
    }
}

static SLOT: Slot<dyn Notifier> = Slot::new();

/// Install the OS notifier (the shell does it once, before the app's `setup`).
pub fn install(notifier: Arc<dyn Notifier>) {
    SLOT.set(notifier);
}

fn current() -> Result<Arc<dyn Notifier>, PlatformError> {
    SLOT.get().ok_or(PlatformError::Unsupported("no notification centre installed"))
}

/// The current notification permission.
pub fn notification_permission() -> Result<Permission, PlatformError> {
    current()?.permission()
}

/// Show the system permission prompt when the user was not asked yet.
pub fn request_notification_permission() -> Result<(), PlatformError> {
    current()?.request_permission()
}

/// Show a notification (replacing the one with the same id).
pub fn post_notification(id: u32, title: &str, body: &str, payload: &str) -> Result<(), PlatformError> {
    let n = Notification::new(id, title, body, payload)?;
    current()?.post(&n)
}

/// Remove a notification from the shade.
pub fn cancel_notification(id: u32) -> Result<(), PlatformError> {
    current()?.cancel(id)
}

type TapHandler = Arc<dyn Fn(NotificationTap) + Send + Sync>;

struct Taps {
    handler: Option<TapHandler>,
    /// Taps that arrived before a handler was registered (the notification that launched the app), delivered in order
    /// once it is.
    pending: Vec<NotificationTap>,
}

static TAPS: Mutex<Taps> = Mutex::new(Taps { handler: None, pending: Vec::new() });

/// Register what happens when the user opens a notification. Taps that arrived earlier are delivered now.
pub fn set_tap_handler(handler: impl Fn(NotificationTap) + Send + Sync + 'static) {
    let handler: TapHandler = Arc::new(handler);
    let pending = {
        let mut taps = TAPS.lock().unwrap_or_else(|e| e.into_inner());
        taps.handler = Some(handler.clone());
        std::mem::take(&mut taps.pending)
    };
    for tap in pending {
        handler(tap);
    }
}

/// For the shells: report that the user opened the notification `id` (queued when no handler is registered yet).
pub fn dispatch_tap(tap: NotificationTap) {
    let handler = {
        let mut taps = TAPS.lock().unwrap_or_else(|e| e.into_inner());
        match taps.handler.clone() {
            Some(h) => Some(h),
            None => {
                taps.pending.push(tap.clone());
                None
            }
        }
    };
    if let Some(h) = handler {
        h(tap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifications_are_validated() {
        assert!(Notification::new(1, "  ", "b", "").is_err());
        assert!(Notification::new(1, &"x".repeat(201), "b", "").is_err());
        assert!(Notification::new(1, "t", &"x".repeat(2001), "").is_err());
        assert!(Notification::new(1, "t", "b", &"x".repeat(2001)).is_err());
        let n = Notification::new(7, " Nouveau message ", "Salut", "conv:42").expect("valid");
        assert_eq!((n.id, n.title.as_str(), n.payload.as_str()), (7, "Nouveau message", "conv:42"));
    }

    #[test]
    fn posting_replaces_by_id_and_needs_the_permission() {
        let rec = Arc::new(RecordingNotifier::default());
        install(rec.clone());
        post_notification(1, "a", "x", "").expect("post");
        post_notification(1, "a2", "y", "").expect("replace");
        post_notification(2, "b", "z", "").expect("post 2");
        assert_eq!(rec.posted.lock().expect("lock").iter().map(|n| n.title.clone()).collect::<Vec<_>>(), vec!["a2", "b"]);
        cancel_notification(2).expect("cancel");
        assert_eq!(rec.posted.lock().expect("lock").len(), 1);
        *rec.permission.lock().expect("lock") = Some(Permission::Denied);
        assert_eq!(post_notification(3, "c", "", ""), Err(PlatformError::PermissionDenied("notifications")));
        assert_eq!(notification_permission().expect("permission"), Permission::Denied);
        request_notification_permission().expect("request");
        assert_eq!(*rec.requests.lock().expect("lock"), 1);
    }

    #[test]
    fn taps_before_the_handler_are_queued_then_delivered_in_order() {
        // One test owns the process-wide handler: taps arrive first, then the handler is set, then a live tap.
        dispatch_tap(NotificationTap { id: 1, payload: "a".into() });
        dispatch_tap(NotificationTap { id: 2, payload: "b".into() });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        set_tap_handler(move |t| sink.lock().expect("lock").push(t.id));
        dispatch_tap(NotificationTap { id: 3, payload: "c".into() });
        assert_eq!(*seen.lock().expect("lock"), vec![1, 2, 3]);
    }
}
