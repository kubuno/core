//! `org.freedesktop.Notifications` over the session bus (zbus, blocking API).
//!
//! One connection is kept for the process. A listener thread follows the service's `ActionInvoked` and
//! `NotificationClosed` signals and calls the callback registered for the notification id.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type as MessageType;
use zbus::zvariant::Value;
use zbus::MatchRule;

use super::{action_event, build_notify_args, close_reason, Callback, Delivery, Notification, NotificationEvent, NotifyError, ServerCaps};

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

struct Service {
    conn: Connection,
    callbacks: Arc<Mutex<HashMap<u32, Callback>>>,
}

fn service() -> Result<Arc<Service>, NotifyError> {
    static SERVICE_CELL: OnceLock<Mutex<Option<Arc<Service>>>> = OnceLock::new();
    let cell = SERVICE_CELL.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().map_err(|_| NotifyError("notification service state poisoned".into()))?;
    if let Some(s) = guard.as_ref() {
        return Ok(s.clone());
    }
    let conn = Connection::session().map_err(|e| NotifyError(format!("no session bus: {e}")))?;
    let callbacks: Arc<Mutex<HashMap<u32, Callback>>> = Arc::default();
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface(SERVICE)
        .map_err(|e| NotifyError(e.to_string()))?
        .path(PATH)
        .map_err(|e| NotifyError(e.to_string()))?
        .build();
    let iter = MessageIterator::for_match_rule(rule, &conn, None).map_err(|e| NotifyError(format!("cannot follow notification signals: {e}")))?;
    let table = callbacks.clone();
    std::thread::Builder::new()
        .name("kubuno-notifications".into())
        .spawn(move || listen(iter, table))
        .map_err(|e| NotifyError(format!("cannot start the notification listener: {e}")))?;
    let s = Arc::new(Service { conn, callbacks });
    *guard = Some(s.clone());
    Ok(s)
}

fn listen(iter: MessageIterator, callbacks: Arc<Mutex<HashMap<u32, Callback>>>) {
    for msg in iter {
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let Some(member) = header.member().map(|m| m.to_string()) else { continue };
        match member.as_str() {
            "ActionInvoked" => {
                if let Ok((id, key)) = msg.body().deserialize::<(u32, String)>() {
                    let cb = callbacks.lock().ok().and_then(|t| t.get(&id).cloned());
                    if let Some(cb) = cb {
                        cb(action_event(&key));
                    }
                }
            }
            "NotificationClosed" => {
                if let Ok((id, reason)) = msg.body().deserialize::<(u32, u32)>() {
                    let cb = callbacks.lock().ok().and_then(|mut t| t.remove(&id));
                    if let Some(cb) = cb {
                        cb(NotificationEvent::Closed(close_reason(reason)));
                    }
                }
            }
            _ => {}
        }
    }
}

pub(super) fn send(n: &Notification, callback: Callback) -> Result<Delivery, NotifyError> {
    let svc = match service() {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("notification not shown: {e}");
            return Ok(Delivery::LoggedOnly);
        }
    };
    let names: Vec<String> = match svc.conn.call_method(Some(SERVICE), PATH, Some(SERVICE), "GetCapabilities", &()) {
        Ok(reply) => reply.body().deserialize().unwrap_or_default(),
        Err(e) => {
            tracing::warn!(title = %n.title, "no notification daemon on the session bus ({e}); the notification is only logged");
            return Ok(Delivery::LoggedOnly);
        }
    };
    let args = build_notify_args(n, ServerCaps::from_names(&names));
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("urgency", Value::from(args.urgency));
    if let Some(entry) = &args.desktop_entry {
        hints.insert("desktop-entry", Value::from(entry.as_str()));
    }
    let reply = svc
        .conn
        .call_method(
            Some(SERVICE),
            PATH,
            Some(SERVICE),
            "Notify",
            &(&args.app_name, args.replaces_id, &args.icon, &args.summary, &args.body, &args.actions, &hints, args.expire_timeout),
        )
        .map_err(|e| NotifyError(format!("Notify failed: {e}")))?;
    let id: u32 = reply.body().deserialize().map_err(|e| NotifyError(format!("unexpected Notify reply: {e}")))?;
    if let Ok(mut table) = svc.callbacks.lock() {
        table.insert(id, callback);
    }
    Ok(Delivery::System)
}
