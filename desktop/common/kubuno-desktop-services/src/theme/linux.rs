//! The settings portal (`org.freedesktop.portal.Settings`, namespace `org.freedesktop.appearance`).

use std::sync::atomic::{AtomicBool, Ordering};

use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type as MessageType;
use zbus::zvariant::Value;
use zbus::MatchRule;

use super::{accent_from_components, parse_color_scheme, SystemTheme};

const DEST: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE: &str = "org.freedesktop.portal.Settings";
const NAMESPACE: &str = "org.freedesktop.appearance";

/// `v` without the variants wrapped around it (`Read` returns a variant in a variant).
fn unwrap_variant<'a, 'b>(mut v: &'b Value<'a>) -> &'b Value<'a> {
    while let Value::Value(inner) = v {
        v = inner;
    }
    v
}

fn read(conn: &Connection, key: &str) -> Option<zbus::zvariant::OwnedValue> {
    let args = (NAMESPACE, key);
    let reply = conn.call_method(Some(DEST), PATH, Some(IFACE), "ReadOne", &args).or_else(|_| conn.call_method(Some(DEST), PATH, Some(IFACE), "Read", &args)).ok()?;
    reply.body().deserialize::<zbus::zvariant::OwnedValue>().ok()
}

fn scheme_of(v: &Value<'_>) -> Option<bool> {
    match unwrap_variant(v) {
        Value::U32(n) => parse_color_scheme(*n),
        _ => None,
    }
}

fn accent_of(v: &Value<'_>) -> Option<[u8; 3]> {
    let Value::Structure(s) = unwrap_variant(v) else { return None };
    let comps: Vec<f64> = s.fields().iter().filter_map(|f| if let Value::F64(x) = unwrap_variant(f) { Some(*x) } else { None }).collect();
    if comps.len() != 3 {
        return None;
    }
    accent_from_components(comps[0], comps[1], comps[2])
}

pub(super) fn detect() -> Option<SystemTheme> {
    let conn = Connection::session().ok()?;
    let scheme = read(&conn, "color-scheme").and_then(|v| scheme_of(&v));
    let accent = read(&conn, "accent-color").and_then(|v| accent_of(&v));
    if scheme.is_none() && accent.is_none() {
        return None;
    }
    Some(SystemTheme { dark: scheme.unwrap_or(false), accent })
}

pub(super) fn start_watching() -> bool {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return true;
    }
    let Ok(conn) = Connection::session() else {
        STARTED.store(false, Ordering::SeqCst);
        return false;
    };
    let rule = MatchRule::builder().msg_type(MessageType::Signal).interface(IFACE).and_then(|b| b.member("SettingChanged")).map(|b| b.build());
    let Ok(rule) = rule else { return false };
    let Ok(iter) = MessageIterator::for_match_rule(rule, &conn, None) else { return false };
    let spawned = std::thread::Builder::new().name("kubuno-theme-watch".into()).spawn(move || {
        let _keep = conn;
        for msg in iter {
            let Ok(msg) = msg else { continue };
            if let Ok((ns, _key, _value)) = msg.body().deserialize::<(String, String, zbus::zvariant::OwnedValue)>() {
                if ns == NAMESPACE {
                    super::bump();
                }
            }
        }
    });
    spawned.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_variants_are_unwrapped() {
        let v = Value::Value(Box::new(Value::Value(Box::new(Value::U32(1)))));
        assert_eq!(scheme_of(&v), Some(true));
        assert_eq!(scheme_of(&Value::U32(2)), Some(false));
        assert_eq!(scheme_of(&Value::U32(0)), None);
        assert_eq!(scheme_of(&Value::Str("x".into())), None);
    }
}
