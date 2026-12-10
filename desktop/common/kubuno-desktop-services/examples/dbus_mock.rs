//! A stand-in for the session services the tests need on a machine without a desktop session: a notification
//! daemon (`org.freedesktop.Notifications`), the settings portal (`org.freedesktop.portal.Settings`) and the
//! file chooser portal (`org.freedesktop.portal.FileChooser`), all on the session bus.
//!
//! Run it under `dbus-run-session`, then run the client under test:
//!
//! ```text
//! dbus-run-session -- sh -c 'cargo run --example dbus_mock & sleep 1; ...client...'
//! ```
//!
//! - `Notify` prints its arguments, returns id 1, then raises `ActionInvoked(1, "default")` (a click) and
//!   `NotificationClosed(1, 2)` after 300 ms.
//! - `ReadOne`/`Read` answer a dark scheme and the accent `(0.2, 0.6, 0.3)`; `MOCK_FLIP_AFTER=<seconds>` flips the
//!   scheme to light after that long and emits `SettingChanged`.
//! - `OpenFile`/`SaveFile` answer `file:///tmp/m5-picked.ics` (or `MOCK_PICK`) as the `Response` signal of the
//!   request object, 200 ms after the call; `MOCK_CANCEL=1` answers "cancelled" instead.

#[cfg(all(unix, not(target_os = "macos")))]
mod mock {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    use std::time::Duration;

    use zbus::blocking::Connection;
    use zbus::object_server::SignalEmitter;
    use zbus::zvariant::{OwnedValue, Value};

    static CONN: OnceLock<Connection> = OnceLock::new();
    static DARK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

    struct Notifications;

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl Notifications {
        fn get_capabilities(&self) -> Vec<String> {
            vec!["actions".into(), "body".into(), "body-markup".into()]
        }

        #[allow(clippy::too_many_arguments)]
        fn notify(&self, app: String, replaces: u32, icon: String, summary: String, body: String, actions: Vec<String>, hints: HashMap<String, OwnedValue>, timeout: i32) -> u32 {
            let mut keys: Vec<&String> = hints.keys().collect();
            keys.sort();
            println!("MOCK Notify app={app:?} replaces={replaces} icon={icon:?} summary={summary:?} body={body:?} actions={actions:?} hints={keys:?} timeout={timeout}");
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                if let Some(c) = CONN.get() {
                    let _ = c.emit_signal(None::<&str>, "/org/freedesktop/Notifications", "org.freedesktop.Notifications", "ActionInvoked", &(1u32, "default"));
                    let _ = c.emit_signal(None::<&str>, "/org/freedesktop/Notifications", "org.freedesktop.Notifications", "NotificationClosed", &(1u32, 2u32));
                }
            });
            1
        }

        fn get_server_information(&self) -> (String, String, String, String) {
            ("kubuno-mock".into(), "kubuno".into(), "0".into(), "1.2".into())
        }
    }

    struct Settings;

    fn value_of(key: &str) -> Option<Value<'static>> {
        match key {
            "color-scheme" => Some(Value::U32(if DARK.load(std::sync::atomic::Ordering::Relaxed) { 1 } else { 2 })),
            "accent-color" => Some(Value::from((0.2f64, 0.6f64, 0.3f64))),
            _ => None,
        }
    }

    #[zbus::interface(name = "org.freedesktop.portal.Settings")]
    impl Settings {
        fn read_one(&self, namespace: String, key: String) -> zbus::fdo::Result<OwnedValue> {
            let v = if namespace == "org.freedesktop.appearance" { value_of(&key) } else { None };
            v.ok_or_else(|| zbus::fdo::Error::Failed("no such setting".into()))?.try_into().map_err(|e: zbus::zvariant::Error| zbus::fdo::Error::Failed(e.to_string()))
        }

        fn read(&self, namespace: String, key: String) -> zbus::fdo::Result<OwnedValue> {
            let inner = if namespace == "org.freedesktop.appearance" { value_of(&key) } else { None };
            let inner = inner.ok_or_else(|| zbus::fdo::Error::Failed("no such setting".into()))?;
            Value::Value(Box::new(inner)).try_into().map_err(|e: zbus::zvariant::Error| zbus::fdo::Error::Failed(e.to_string()))
        }

        #[zbus(signal)]
        async fn setting_changed(emitter: &SignalEmitter<'_>, namespace: &str, key: &str, value: Value<'_>) -> zbus::Result<()>;
    }

    struct FileChooser;

    fn answer(path: String) {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let cancel = std::env::var_os("MOCK_CANCEL").is_some();
            let uri = std::env::var("MOCK_PICK").unwrap_or_else(|_| "file:///tmp/m5-picked.ics".to_string());
            let mut results: HashMap<&str, Value<'_>> = HashMap::new();
            if !cancel {
                results.insert("uris", Value::from(vec![uri]));
            }
            if let Some(c) = CONN.get() {
                let _ = c.emit_signal(None::<&str>, path.as_str(), "org.freedesktop.portal.Request", "Response", &(u32::from(cancel), results));
            }
        });
    }

    fn handle(method: &str, hdr: &zbus::message::Header<'_>, title: &str, options: &HashMap<String, OwnedValue>) -> zbus::zvariant::OwnedObjectPath {
        let token = options.get("handle_token").and_then(|v| <&str>::try_from(v).ok()).unwrap_or("none").to_string();
        let sender = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        let path = format!("/org/freedesktop/portal/desktop/request/{}/{}", sender.trim_start_matches(':').replace('.', "_"), token);
        let mut keys: Vec<&String> = options.keys().collect();
        keys.sort();
        println!("MOCK {method} title={title:?} options={keys:?} -> {path}");
        answer(path.clone());
        zbus::zvariant::OwnedObjectPath::try_from(path).unwrap_or_else(|_| zbus::zvariant::OwnedObjectPath::try_from("/").expect("root path"))
    }

    #[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
    impl FileChooser {
        fn open_file(&self, #[zbus(header)] hdr: zbus::message::Header<'_>, _parent: String, title: String, options: HashMap<String, OwnedValue>) -> zbus::zvariant::OwnedObjectPath {
            handle("OpenFile", &hdr, &title, &options)
        }

        fn save_file(&self, #[zbus(header)] hdr: zbus::message::Header<'_>, _parent: String, title: String, options: HashMap<String, OwnedValue>) -> zbus::zvariant::OwnedObjectPath {
            handle("SaveFile", &hdr, &title, &options)
        }
    }

    pub fn run() -> zbus::Result<()> {
        let conn = zbus::blocking::connection::Builder::session()?
            .name("org.freedesktop.Notifications")?
            .name("org.freedesktop.portal.Desktop")?
            .serve_at("/org/freedesktop/Notifications", Notifications)?
            .serve_at("/org/freedesktop/portal/desktop", Settings)?
            .serve_at("/org/freedesktop/portal/desktop", FileChooser)?
            .build()?;
        let _ = CONN.set(conn.clone());
        println!("MOCK ready");
        if let Some(secs) = std::env::var("MOCK_FLIP_AFTER").ok().and_then(|v| v.parse::<u64>().ok()) {
            std::thread::sleep(Duration::from_secs(secs));
            DARK.store(false, std::sync::atomic::Ordering::Relaxed);
            conn.emit_signal(None::<&str>, "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Settings", "SettingChanged", &("org.freedesktop.appearance", "color-scheme", Value::Value(Box::new(Value::U32(2)))))?;
            println!("MOCK flipped to light");
        }
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
}

fn main() {
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Err(e) = mock::run() {
        eprintln!("mock failed: {e}");
        std::process::exit(1);
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    eprintln!("the D-Bus mock only runs on Linux");
}
