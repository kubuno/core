//! The file dialogs over `org.freedesktop.portal.FileChooser` (zbus, blocking API), one worker thread per dialog.
//!
//! The answer arrives as the `Response` signal of the request object the call returns. The client subscribes to the
//! object's path BEFORE calling (the path is known from the handle token it passes), so a fast answer cannot be
//! missed.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type as MessageType;
use zbus::zvariant::{OwnedValue, SerializeDict, Type};
use zbus::MatchRule;

use super::portal::{self, Request, ResponseKind};
use super::{DialogError, FolderSpec, OpenSpec, Outcome, Pending, SaveSpec, Wake};

const DEST: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE: &str = "org.freedesktop.portal.FileChooser";

/// [`portal::Options`] as the `a{sv}` the portal reads (absent options are left out).
#[derive(Debug, Default, SerializeDict, Type)]
#[zvariant(signature = "a{sv}")]
struct WireOptions {
    handle_token: String,
    modal: bool,
    multiple: Option<bool>,
    directory: Option<bool>,
    filters: Option<Vec<portal::PortalFilter>>,
    current_name: Option<String>,
    current_folder: Option<Vec<u8>>,
}

impl From<&portal::Options> for WireOptions {
    fn from(o: &portal::Options) -> Self {
        Self {
            handle_token: o.handle_token.clone(),
            modal: o.modal,
            multiple: o.multiple,
            directory: o.directory,
            filters: (!o.filters.is_empty()).then(|| o.filters.clone()),
            current_name: o.current_name.clone(),
            current_folder: o.current_folder.clone(),
        }
    }
}

fn token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    portal::new_token(COUNTER.fetch_add(1, Ordering::Relaxed))
}

fn classify(e: &zbus::Error) -> DialogError {
    let text = e.to_string();
    let missing = ["ServiceUnknown", "NameHasNoOwner", "UnknownMethod", "UnknownObject", "UnknownInterface", "NotSupported"];
    if missing.iter().any(|m| text.contains(m)) {
        DialogError::Unavailable(format!("the FileChooser portal is not available ({text})"))
    } else {
        DialogError::Failed(text)
    }
}

/// Sends `request` and waits for the user's answer; the chosen URIs, or `None` when the user cancelled.
fn ask(request: &Request) -> Outcome<Vec<String>> {
    let conn = Connection::session().map_err(|e| DialogError::Unavailable(format!("no session bus: {e}")))?;
    let unique = conn.unique_name().map(|n| n.to_string()).ok_or_else(|| DialogError::Failed("the connection has no unique name".into()))?;
    let path = portal::request_path(&unique, &request.options.handle_token);
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("org.freedesktop.portal.Request")
        .and_then(|b| b.member("Response"))
        .and_then(|b| b.path(path.as_str()))
        .map(|b| b.build())
        .map_err(|e| DialogError::Failed(e.to_string()))?;
    let iter = MessageIterator::for_match_rule(rule, &conn, None).map_err(|e| DialogError::Failed(e.to_string()))?;
    let wire = WireOptions::from(&request.options);
    conn.call_method(Some(DEST), PATH, Some(IFACE), request.method.name(), &(request.parent_window.as_str(), request.title.as_str(), &wire)).map_err(|e| classify(&e))?;
    for msg in iter {
        let Ok(msg) = msg else { continue };
        let Ok((code, results)) = msg.body().deserialize::<(u32, HashMap<String, OwnedValue>)>() else { continue };
        return match portal::response_kind(code) {
            ResponseKind::Success => {
                let uris = results.get("uris").and_then(|v| Vec::<String>::try_from(v.try_clone().ok()?).ok()).unwrap_or_default();
                Ok(Some(uris))
            }
            ResponseKind::Cancelled => Ok(None),
            ResponseKind::Failed(n) => Err(DialogError::Failed(format!("the portal answered {n}"))),
        };
    }
    Err(DialogError::Failed("the portal closed the connection without an answer".into()))
}

fn spawn<T: Send + 'static>(wake: Wake, work: impl FnOnce() -> Outcome<T> + Send + 'static) -> Pending<Outcome<T>> {
    let (pending, slot) = Pending::new();
    let thread_slot = slot.clone();
    let thread_wake = wake.clone();
    let spawned = std::thread::Builder::new().name("kubuno-file-dialog".into()).spawn(move || {
        let answer = work();
        if let Ok(mut s) = thread_slot.lock() {
            *s = Some(answer);
        }
        thread_wake();
    });
    if let Err(e) = spawned {
        if let Ok(mut s) = slot.lock() {
            *s = Some(Err(DialogError::Failed(format!("cannot start the dialog thread: {e}"))));
        }
        wake();
    }
    pending
}

pub(super) fn open_files(spec: OpenSpec, wake: Wake) -> Pending<Outcome<Vec<PathBuf>>> {
    let request = portal::open_request(&spec, &token());
    spawn(wake, move || ask(&request).map(|r| r.map(|uris| portal::paths_from_uris(&uris))))
}

pub(super) fn save_file(spec: SaveSpec, wake: Wake) -> Pending<Outcome<PathBuf>> {
    let request = portal::save_request(&spec, &token());
    spawn(wake, move || {
        ask(&request).map(|r| r.and_then(|uris| portal::paths_from_uris(&uris).into_iter().next()).map(|p| super::with_default_ext(&p, spec.default_ext.as_deref())))
    })
}

pub(super) fn pick_folder(spec: FolderSpec, wake: Wake) -> Pending<Outcome<PathBuf>> {
    let request = portal::folder_request(&spec, &token());
    spawn(wake, move || ask(&request).map(|r| r.and_then(|uris| portal::paths_from_uris(&uris).into_iter().next())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_options_dictionary_has_the_portal_signature() {
        use zbus::zvariant::{serialized::Context, to_bytes, Type, LE};
        assert_eq!(WireOptions::SIGNATURE.to_string(), "a{sv}");
        let req = portal::open_request(&OpenSpec { title: "t".into(), multiple: true, ..Default::default() }, "tok");
        let wire = WireOptions::from(&req.options);
        let bytes = to_bytes(Context::new_dbus(LE, 0), &wire).expect("serialises");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("handle_token") && text.contains("tok") && text.contains("multiple"), "{text}");
        assert!(!text.contains("current_name"), "absent options are left out");
    }
}
