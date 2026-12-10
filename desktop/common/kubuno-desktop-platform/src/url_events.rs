//! URLs the operating system hands to the running application (`kubuno://...`).
//!
//! macOS delivers them as the `GetURL` Apple Event (a click on a link while the bundled app runs, or the launch
//! the link caused); the AppKit backend feeds this module. Linux and Windows hand a URL over as a command-line
//! argument of a second launch instead (`kubuno-desktop-single-instance`), so nothing feeds it there.
//!
//! A URL that arrives before the application installed its handler (it is the launch URL) is kept and given to
//! the handler when it is set.

use std::sync::Mutex;

type Handler = Box<dyn Fn(String) + Send + Sync>;

struct State {
    handler: Option<Handler>,
    pending: Vec<String>,
}

static STATE: Mutex<State> = Mutex::new(State { handler: None, pending: Vec::new() });

/// The most URLs kept while no handler is installed (a runaway sender cannot grow the queue).
const MAX_PENDING: usize = 16;

/// Installs the handler that receives every URL the system opens in this process, on the thread the system
/// delivers it on (the main thread on macOS); the ones that arrived before are delivered now.
pub fn set_open_url_handler(handler: impl Fn(String) + Send + Sync + 'static) {
    let pending = match STATE.lock() {
        Ok(mut s) => {
            s.handler = Some(Box::new(handler));
            std::mem::take(&mut s.pending)
        }
        Err(_) => return,
    };
    for url in pending {
        deliver(url);
    }
}

/// What a backend calls when the system opens `url` in this process.
pub fn deliver(url: String) {
    let Ok(mut s) = STATE.lock() else { return };
    match &s.handler {
        Some(h) => h(url),
        None => {
            if s.pending.len() < MAX_PENDING {
                s.pending.push(url);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_url_before_the_handler_is_kept_then_delivered() {
        let got = Arc::new(Mutex::new(Vec::<String>::new()));
        deliver("kubuno://chat/early".into());
        let g = got.clone();
        set_open_url_handler(move |u| g.lock().expect("lock").push(u));
        deliver("kubuno://chat/late".into());
        let seen = got.lock().expect("lock").clone();
        assert_eq!(seen, vec!["kubuno://chat/early".to_string(), "kubuno://chat/late".to_string()]);
    }
}
