//! The system clipboard, text only.
//!
//! Android's `ClipboardManager` and iOS's `UIPasteboard` are reached by the shells. Reading is allowed by the OS only
//! while the app is in the foreground (Android 10+), and iOS may show its "pasted from" banner: [`clipboard_text`]
//! therefore returns `Ok(None)` for "nothing there / not allowed to look".

use std::sync::{Arc, Mutex};

use crate::{PlatformError, Slot};

/// The OS clipboard. Implemented by the shells.
pub trait Clipboard: Send + Sync {
    /// Replace the clipboard content with `text`.
    fn set_text(&self, text: &str) -> Result<(), PlatformError>;
    /// The text on the clipboard, `None` when it holds none (or the OS withholds it).
    fn text(&self) -> Result<Option<String>, PlatformError>;
}

/// A clipboard kept in memory: the fallback without an installed one, and the test double.
#[derive(Default)]
pub struct MemoryClipboard {
    text: Mutex<Option<String>>,
}

impl Clipboard for MemoryClipboard {
    fn set_text(&self, text: &str) -> Result<(), PlatformError> {
        *self.text.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_string());
        Ok(())
    }

    fn text(&self) -> Result<Option<String>, PlatformError> {
        Ok(self.text.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }
}

static SLOT: Slot<dyn Clipboard> = Slot::new();

/// Install the OS clipboard (the shell does it once, before the app's `setup`).
pub fn install(clipboard: Arc<dyn Clipboard>) {
    SLOT.set(clipboard);
}

fn current() -> Arc<dyn Clipboard> {
    SLOT.get().unwrap_or_else(|| {
        // Without an OS clipboard, copy / paste still works inside the process.
        static MEMORY: std::sync::OnceLock<Arc<MemoryClipboard>> = std::sync::OnceLock::new();
        MEMORY.get_or_init(|| Arc::new(MemoryClipboard::default())).clone()
    })
}

/// Copy `text` to the clipboard.
pub fn set_clipboard_text(text: &str) -> Result<(), PlatformError> {
    current().set_text(text)
}

/// The text on the clipboard, if any.
pub fn clipboard_text() -> Result<Option<String>, PlatformError> {
    current().text()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_memory_clipboard_keeps_the_last_text() {
        let c = MemoryClipboard::default();
        assert_eq!(c.text().expect("get"), None);
        c.set_text("bonjour é 😀").expect("set");
        c.set_text("salut").expect("set again");
        assert_eq!(c.text().expect("get"), Some("salut".to_string()));
    }

    #[test]
    fn the_facade_reaches_the_installed_clipboard() {
        let mine = Arc::new(MemoryClipboard::default());
        install(mine.clone());
        set_clipboard_text("copied").expect("set");
        assert_eq!(mine.text().expect("get"), Some("copied".to_string()));
        assert_eq!(clipboard_text().expect("get"), Some("copied".to_string()));
    }
}
