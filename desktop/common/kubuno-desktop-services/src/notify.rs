//! Desktop notifications.
//!
//! [`notify`] shows one notification and reports what the user does with it through a callback: a click on the
//! body ([`NotificationEvent::Clicked`]), one of the action buttons ([`NotificationEvent::Action`]) or its end
//! ([`NotificationEvent::Closed`]). It answers how it was delivered ([`Delivery`]): `System` when the OS accepted
//! it, `LoggedOnly` when this OS or this launch cannot show one (macOS outside an `.app` bundle, where
//! `UNUserNotificationCenter` does not exist) so the caller can fall back to its own in-app notice.
//!
//! The model and the argument building are pure and unit-tested; the transport is in `linux` (D-Bus) and `macos`.

use std::sync::Arc;

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

/// How urgent a notification is (D-Bus urgency hint 0, 1, 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

/// A button of a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    /// What [`NotificationEvent::Action`] reports. `default` is reserved for the click on the body.
    pub id: String,
    pub label: String,
}

/// A notification to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    /// The application's name as the notification centre shows it.
    pub app_name: String,
    pub title: String,
    pub body: String,
    /// An icon name of the theme or an absolute path (Linux); ignored on macOS (the bundle's icon is used).
    pub icon: Option<String>,
    pub urgency: Urgency,
    /// How long it stays: `None` the system's default, `Some(0)` until dismissed.
    pub timeout_ms: Option<u32>,
    pub actions: Vec<Action>,
    /// The application's `.desktop` file name without extension (Linux hint `desktop-entry`).
    pub desktop_entry: Option<String>,
}

impl Notification {
    pub fn new(app_name: &str, title: &str, body: &str) -> Self {
        Self {
            app_name: app_name.to_string(),
            title: title.to_string(),
            body: body.to_string(),
            icon: None,
            urgency: Urgency::Normal,
            timeout_ms: None,
            actions: Vec::new(),
            desktop_entry: None,
        }
    }
}

/// Why a notification ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    Expired,
    Dismissed,
    Closed,
    Unknown,
}

/// What happened to a notification after it was shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationEvent {
    /// The user clicked the notification itself.
    Clicked,
    /// The user pressed the action button with this id.
    Action(String),
    /// The notification went away.
    Closed(CloseReason),
}

/// How a notification was delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The operating system accepted it.
    System,
    /// It could not be shown by the system (no bundle, no service, or the user refused): only logged. The caller
    /// should show its own notice.
    LoggedOnly,
}

/// Why a notification could not be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyError(pub String);

impl std::fmt::Display for NotifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotifyError {}

/// The callback that receives a notification's events (on a service thread).
pub type Callback = Arc<dyn Fn(NotificationEvent) + Send + Sync>;

/// Shows `notification`; `on_event` receives what happens to it. Never blocks for the user.
pub fn notify(notification: &Notification, on_event: impl Fn(NotificationEvent) + Send + Sync + 'static) -> Result<Delivery, NotifyError> {
    let callback: Callback = Arc::new(on_event);
    send(notification, callback)
}

/// Shows `notification` and ignores what the user does with it.
pub fn notify_simple(notification: &Notification) -> Result<Delivery, NotifyError> {
    notify(notification, |_| {})
}

#[cfg(all(unix, not(target_os = "macos")))]
fn send(notification: &Notification, callback: Callback) -> Result<Delivery, NotifyError> {
    linux::send(notification, callback)
}

#[cfg(target_os = "macos")]
fn send(notification: &Notification, callback: Callback) -> Result<Delivery, NotifyError> {
    macos::send(notification, callback)
}

#[cfg(not(any(all(unix, not(target_os = "macos")), target_os = "macos")))]
fn send(notification: &Notification, _callback: Callback) -> Result<Delivery, NotifyError> {
    tracing::info!(title = %notification.title, "notification: no system service on this OS in this crate; only logged");
    Ok(Delivery::LoggedOnly)
}

/// The arguments of `org.freedesktop.Notifications.Notify`, before they become D-Bus values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyArgs {
    pub app_name: String,
    pub replaces_id: u32,
    pub icon: String,
    pub summary: String,
    pub body: String,
    /// `[id, label, id, label, ...]` as the specification flattens them.
    pub actions: Vec<String>,
    pub urgency: u8,
    pub desktop_entry: Option<String>,
    /// `-1` the server's default, `0` never, else milliseconds.
    pub expire_timeout: i32,
}

/// What a notification server can do (`GetCapabilities`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerCaps {
    pub body_markup: bool,
    pub actions: bool,
}

impl ServerCaps {
    pub fn from_names(names: &[String]) -> Self {
        let has = |n: &str| names.iter().any(|c| c == n);
        Self { body_markup: has("body-markup"), actions: has("actions") }
    }
}

/// Builds the `Notify` arguments: actions flattened (and left out when the server has none), the body escaped when
/// the server renders markup, the timeout mapped.
pub fn build_notify_args(n: &Notification, caps: ServerCaps) -> NotifyArgs {
    let mut actions = Vec::new();
    if caps.actions {
        for a in n.actions.iter().filter(|a| a.id != "default") {
            actions.push(a.id.clone());
            actions.push(a.label.clone());
        }
        // The click on the body is the `default` action: the server reports it when the user clicks.
        actions.insert(0, "Open".to_string());
        actions.insert(0, "default".to_string());
    }
    NotifyArgs {
        app_name: n.app_name.clone(),
        replaces_id: 0,
        icon: n.icon.clone().unwrap_or_default(),
        summary: n.title.clone(),
        body: if caps.body_markup { escape_markup(&n.body) } else { n.body.clone() },
        actions,
        urgency: match n.urgency {
            Urgency::Low => 0,
            Urgency::Normal => 1,
            Urgency::Critical => 2,
        },
        desktop_entry: n.desktop_entry.clone(),
        expire_timeout: match n.timeout_ms {
            None => -1,
            Some(ms) => i32::try_from(ms).unwrap_or(i32::MAX),
        },
    }
}

/// Escapes the characters the notification markup subset treats as syntax.
pub fn escape_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

/// The event a `NotificationClosed` reason code means.
pub fn close_reason(code: u32) -> CloseReason {
    match code {
        1 => CloseReason::Expired,
        2 => CloseReason::Dismissed,
        3 => CloseReason::Closed,
        _ => CloseReason::Unknown,
    }
}

/// The event an `ActionInvoked` key means (`default` is the click on the notification).
pub fn action_event(key: &str) -> NotificationEvent {
    if key == "default" {
        NotificationEvent::Clicked
    } else {
        NotificationEvent::Action(key.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Notification {
        let mut n = Notification::new("Kubuno Calendar", "Stand-up", "Room <3> & coffee");
        n.actions = vec![Action { id: "snooze".into(), label: "Snooze".into() }];
        n.desktop_entry = Some("kubuno-calendar".into());
        n
    }

    #[test]
    fn arguments_flatten_actions_and_escape_the_body() {
        let caps = ServerCaps { body_markup: true, actions: true };
        let a = build_notify_args(&sample(), caps);
        assert_eq!(a.actions, vec!["default", "Open", "snooze", "Snooze"]);
        assert_eq!(a.body, "Room &lt;3&gt; &amp; coffee");
        assert_eq!(a.urgency, 1);
        assert_eq!(a.expire_timeout, -1);
        assert_eq!(a.desktop_entry.as_deref(), Some("kubuno-calendar"));
    }

    #[test]
    fn a_server_without_actions_or_markup_gets_plain_text() {
        let a = build_notify_args(&sample(), ServerCaps::default());
        assert!(a.actions.is_empty());
        assert_eq!(a.body, "Room <3> & coffee");
    }

    #[test]
    fn timeouts_and_urgency_map() {
        let mut n = sample();
        n.timeout_ms = Some(0);
        n.urgency = Urgency::Critical;
        let a = build_notify_args(&n, ServerCaps::default());
        assert_eq!((a.expire_timeout, a.urgency), (0, 2));
        n.timeout_ms = Some(10_000);
        n.urgency = Urgency::Low;
        let a = build_notify_args(&n, ServerCaps::default());
        assert_eq!((a.expire_timeout, a.urgency), (10_000, 0));
        n.timeout_ms = Some(u32::MAX);
        assert_eq!(build_notify_args(&n, ServerCaps::default()).expire_timeout, i32::MAX);
    }

    #[test]
    fn server_capabilities_are_read_from_their_names() {
        let caps = ServerCaps::from_names(&["body".into(), "actions".into(), "body-markup".into()]);
        assert!(caps.actions && caps.body_markup);
        assert_eq!(ServerCaps::from_names(&[]), ServerCaps::default());
    }

    #[test]
    fn signals_become_events() {
        assert_eq!(action_event("default"), NotificationEvent::Clicked);
        assert_eq!(action_event("snooze"), NotificationEvent::Action("snooze".into()));
        assert_eq!(close_reason(2), CloseReason::Dismissed);
        assert_eq!(close_reason(9), CloseReason::Unknown);
    }
}
