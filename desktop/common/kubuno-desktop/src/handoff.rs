//! Single instance and URL hand-off, portable (PORTABLE-DESKTOP.md 4.9).
//!
//! A program that opens `kubuno://` links calls [`start`] first thing:
//!
//! ```ignore
//! let mut instance = match kubuno_desktop::handoff::start("kubuno-chat", "kubuno") {
//!     Start::Forwarded => return Ok(()),          // the running instance got this launch's URL and was raised
//!     Start::Primary(instance) => instance,
//! };
//! // ... once the window can act on a URL:
//! instance.serve(move |urls| { /* urls of a second launch (empty: just raise the window), or the one the OS opened */ });
//! ```
//!
//! The mechanism underneath is `kubuno-desktop-single-instance` on every OS (a lock plus a hand-off endpoint: a
//! named mutex and pipe on Windows, `flock` and a Unix socket on Linux and macOS); a second launch's command line
//! travels over it. On macOS a bundled app is also handed its URLs by LaunchServices (the `GetURL` Apple Event,
//! `application:openURLs:`): those reach the same handler. Registering the scheme with the system (a `.desktop`
//! file with `MimeType=x-scheme-handler/kubuno` on Linux, `CFBundleURLTypes` in `Info.plist` on macOS, the registry
//! on Windows) belongs to packaging (PORTABLE-DESKTOP.md M8).

use std::sync::Arc;

use kubuno_desktop_single_instance::{acquire, Activation, InstanceKey, Outcome, Primary, DEFAULT_WAIT};

/// What [`start`] decided.
pub enum Start {
    /// This process is the instance (or no hand-off endpoint could be had: it runs on its own anyway).
    Primary(Instance),
    /// Another instance got this launch's command line: exit without showing anything.
    Forwarded,
}

/// The running instance; keep it alive for the whole life of the process.
pub struct Instance {
    primary: Option<Primary>,
    scheme: String,
}

/// The arguments of `args` that are URLs of `scheme` (`kubuno://chat/42`, `kubuno:chat/42`).
pub fn urls_in_args(args: &[String], scheme: &str) -> Vec<String> {
    let prefix = format!("{scheme}:");
    args.iter().filter(|a| a.len() > prefix.len() && a[..prefix.len()].eq_ignore_ascii_case(&prefix)).cloned().collect()
}

/// Takes the single instance of `app` for this user session, or forwards this launch's command line to the one
/// that runs. `scheme` is the URL scheme the program handles (`"kubuno"`).
pub fn start(app: &str, scheme: &str) -> Start {
    start_with(&InstanceKey::per_session(app), &Activation::from_env(), scheme)
}

/// [`start`] with an explicit key and activation (tests, a named developer instance).
pub fn start_with(key: &InstanceKey, activation: &Activation, scheme: &str) -> Start {
    match acquire(key, activation, DEFAULT_WAIT) {
        Ok(Outcome::Primary(primary)) => Start::Primary(Instance { primary: Some(primary), scheme: scheme.to_string() }),
        Ok(Outcome::Forwarded { pid }) => {
            tracing::info!(pid, "single instance: this launch was handed to the running instance");
            Start::Forwarded
        }
        Ok(Outcome::Unreachable(e)) => {
            tracing::warn!("single instance: the running instance does not answer ({e}); starting anyway");
            Start::Primary(Instance { primary: None, scheme: scheme.to_string() })
        }
        Err(e) => {
            tracing::warn!("single instance: cannot take the instance lock ({e}); starting anyway");
            Start::Primary(Instance { primary: None, scheme: scheme.to_string() })
        }
    }
}


impl Instance {
    /// Starts delivering hand-offs to `handler`, on a background thread (post to the UI thread, e.g. with a
    /// `UiDispatcher`): the URLs of every later launch's command line (empty when it carried none: raise the
    /// window), and, on macOS, each URL the system opens in this process (also the one that launched it).
    pub fn serve(&mut self, handler: impl Fn(Vec<String>) + Send + Sync + 'static) {
        let handler = Arc::new(handler);
        if let Some(primary) = self.primary.as_mut() {
            let (h, scheme) = (handler.clone(), self.scheme.clone());
            primary.serve(move |activation| h(urls_in_args(&activation.args, &scheme)));
        }
        let (h, scheme) = (handler, self.scheme.clone());
        kubuno_desktop_platform::url_events::set_open_url_handler(move |url| {
            if !urls_in_args(std::slice::from_ref(&url), &scheme).is_empty() {
                h(vec![url]);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::time::Duration;

    #[test]
    fn urls_are_picked_out_of_arguments() {
        let args: Vec<String> = ["--sample", "kubuno://chat/42", "KUBUNO:meet/7", "kubunox://no", "kubuno:"].map(String::from).to_vec();
        assert_eq!(urls_in_args(&args, "kubuno"), vec!["kubuno://chat/42".to_string(), "KUBUNO:meet/7".to_string()]);
        assert!(urls_in_args(&[], "kubuno").is_empty());
    }

    // Unix only: a second "launch" inside one process meets the first on the flock; a Windows named mutex is
    // re-entrant inside one process (the crate's own tests run two processes there).
    #[cfg(unix)]
    #[test]
    fn a_second_launch_hands_its_url_to_the_first() {
        let key = InstanceKey::dev("kubuno-handoff-test", &format!("t{}", std::process::id()));
        let Start::Primary(mut first) = start_with(&key, &Activation::default(), "kubuno") else { panic!("the first launch must be the instance") };
        let (tx, rx) = mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        first.serve(move |urls| {
            if let Ok(tx) = tx.lock() {
                let _ = tx.send(urls);
            }
        });
        let link = Activation { args: vec!["kubuno://chat/42".into()], cwd: None };
        assert!(matches!(start_with(&key, &link, "kubuno"), Start::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).expect("the URL arrives"), vec!["kubuno://chat/42".to_string()]);
        // A launch without a URL only raises the window: an empty list.
        assert!(matches!(start_with(&key, &Activation::default(), "kubuno"), Start::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).expect("the raise arrives"), Vec::<String>::new());
    }
}
