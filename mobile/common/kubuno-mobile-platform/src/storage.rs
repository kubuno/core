//! Per-app private storage: a directory only this app can read, for an offline cache or a local database.
//!
//! It is **not** the secret store (`kubuno-mobile-account`'s `SecretStore`, backed by Keystore / Keychain, for tokens
//! and keys): files here are ordinary files, private to the app by the OS sandbox, removed when the app is uninstalled.
//!
//! * [`app_files_dir`]: durable data (a SQLite database, an offline copy of documents); backed up by the OS where
//!   the OS backs up app data.
//! * [`app_cache_dir`]: data that can be rebuilt (thumbnails, downloads); the OS may clear it when space runs low.
//!
//! Apps address files by a **relative path** below one of these roots through [`AppDir`], which refuses anything that
//! could leave the root (`..`, absolute paths, backslashes, empty names).

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::{PlatformError, Slot};

/// Where the OS keeps this app's private data. Implemented by the shells.
pub trait AppStorage: Send + Sync {
    /// The durable private directory of the app.
    fn files_dir(&self) -> PathBuf;
    /// The private directory the OS may clear to reclaim space.
    fn cache_dir(&self) -> PathBuf;
}

/// A fixed pair of directories: the shells use it with the paths the OS gave them, tests with a temporary folder.
#[derive(Clone, Debug)]
pub struct FixedStorage {
    pub files: PathBuf,
    pub cache: PathBuf,
}

impl AppStorage for FixedStorage {
    fn files_dir(&self) -> PathBuf {
        self.files.clone()
    }
    fn cache_dir(&self) -> PathBuf {
        self.cache.clone()
    }
}

static SLOT: Slot<dyn AppStorage> = Slot::new();

/// Install the OS storage (the shell does it once, before the app's `setup`).
pub fn install(storage: Arc<dyn AppStorage>) {
    SLOT.set(storage);
}

/// Without an installed storage (host tools, tests) the process's temporary directory stands in, so nothing is kept
/// across runs.
fn fallback() -> FixedStorage {
    let base = std::env::temp_dir().join("kubuno-mobile-app");
    FixedStorage { files: base.join("files"), cache: base.join("cache") }
}

fn current() -> Arc<dyn AppStorage> {
    SLOT.get().unwrap_or_else(|| Arc::new(fallback()))
}

/// The app's durable private directory (created if missing).
pub fn app_files_dir() -> PathBuf {
    let dir = current().files_dir();
    ensure(&dir);
    dir
}

/// The app's cache directory (created if missing).
pub fn app_cache_dir() -> PathBuf {
    let dir = current().cache_dir();
    ensure(&dir);
    dir
}

/// A handle on the files of the app (see [`AppDir::files`]) or its cache ([`AppDir::cache`]).
#[derive(Clone, Debug)]
pub struct AppDir {
    root: PathBuf,
}

impl AppDir {
    /// The durable directory.
    pub fn files() -> Self {
        Self { root: app_files_dir() }
    }

    /// The cache directory.
    pub fn cache() -> Self {
        Self { root: app_cache_dir() }
    }

    /// A handle on an explicit root (tests, a shell's own layout).
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The directory itself.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The absolute path of `rel` under the root, after refusing anything that could escape it. Nothing is created.
    pub fn path(&self, rel: &str) -> Result<PathBuf, PlatformError> {
        Ok(self.root.join(sanitize(rel)?))
    }

    /// The whole content of the file `rel`, `None` when it does not exist.
    pub fn read(&self, rel: &str) -> Result<Option<Vec<u8>>, PlatformError> {
        match std::fs::read(self.path(rel)?) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_error("read", e)),
        }
    }

    /// Replace the file `rel` (parent folders created) so that a crash never leaves it half written: the bytes go to
    /// a sibling temporary file that is then renamed over it.
    pub fn write(&self, rel: &str, bytes: &[u8]) -> Result<(), PlatformError> {
        let path = self.path(rel)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_error("create folder", e))?;
        }
        let mut tmp = path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, bytes).map_err(|e| io_error("write", e))?;
        std::fs::rename(&tmp, &path).map_err(|e| io_error("rename", e))
    }

    /// Delete the file `rel` (nothing happens when it does not exist).
    pub fn remove(&self, rel: &str) -> Result<(), PlatformError> {
        match std::fs::remove_file(self.path(rel)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_error("delete", e)),
        }
    }

    /// The names of the files and folders directly inside the folder `rel` (`""` is the root), sorted.
    pub fn list(&self, rel: &str) -> Result<Vec<String>, PlatformError> {
        let dir = if rel.is_empty() { self.root.clone() } else { self.path(rel)? };
        let mut names = Vec::new();
        match std::fs::read_dir(&dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    if let Some(n) = entry.file_name().to_str() {
                        names.push(n.to_string());
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error("list", e)),
        }
        names.sort();
        Ok(names)
    }
}

/// `rel` as a path that stays under its root: normal components only.
fn sanitize(rel: &str) -> Result<PathBuf, PlatformError> {
    if rel.is_empty() || rel.contains('\\') || rel.contains('\0') {
        return Err(PlatformError::Invalid(format!("bad storage path {rel:?}")));
    }
    let path = Path::new(rel);
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            _ => return Err(PlatformError::Invalid(format!("bad storage path {rel:?}"))),
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(PlatformError::Invalid(format!("bad storage path {rel:?}")));
    }
    Ok(clean)
}

fn ensure(dir: &Path) {
    if let Err(e) = std::fs::create_dir_all(dir) {
        log::error!("KUBUNO: cannot create the app directory {}: {e}", dir.display());
    }
}

fn io_error(what: &str, e: io::Error) -> PlatformError {
    PlatformError::Failed(format!("{what}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kubuno-platform-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn paths_cannot_escape_the_root() {
        let d = AppDir::at(temp_root("escape"));
        for bad in ["", "..", "../x", "a/../../x", "/etc/passwd", "a\\b", "./", "."] {
            assert!(d.path(bad).is_err(), "{bad:?} must be refused");
        }
        assert!(d.path("db/offline.sqlite").is_ok());
        assert!(d.path("a/./b").is_ok());
    }

    #[test]
    fn write_read_list_remove_round_trip() {
        let root = temp_root("roundtrip");
        let d = AppDir::at(&root);
        assert_eq!(d.read("cache/a.bin").expect("read"), None);
        d.write("cache/a.bin", b"one").expect("write");
        d.write("cache/a.bin", b"two").expect("overwrite");
        d.write("cache/b.bin", b"x").expect("write b");
        assert_eq!(d.read("cache/a.bin").expect("read"), Some(b"two".to_vec()));
        assert_eq!(d.list("cache").expect("list"), vec!["a.bin".to_string(), "b.bin".to_string()]);
        d.remove("cache/a.bin").expect("remove");
        d.remove("cache/a.bin").expect("removing twice is fine");
        assert_eq!(d.list("cache").expect("list"), vec!["b.bin".to_string()]);
        assert!(d.list("missing").expect("missing folder").is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_installed_storage_wins_over_the_fallback() {
        let root = temp_root("installed");
        install(Arc::new(FixedStorage { files: root.join("f"), cache: root.join("c") }));
        assert_eq!(app_files_dir(), root.join("f"));
        assert_eq!(app_cache_dir(), root.join("c"));
        assert!(root.join("f").is_dir());
        let _ = std::fs::remove_dir_all(root);
    }
}
