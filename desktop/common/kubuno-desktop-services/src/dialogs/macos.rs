//! `NSOpenPanel` and `NSSavePanel`, run modally on the main thread (AppKit's own modal loop: the other windows of
//! the application keep their last frame while the panel is up).

use std::path::PathBuf;

use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSModalResponseOK, NSOpenPanel, NSSavePanel};
use objc2_foundation::{NSArray, NSString, NSURL};

use super::{allowed_extensions, DialogError, FileFilter, FolderSpec, OpenSpec, Outcome, SaveSpec};

fn main_thread() -> Result<MainThreadMarker, DialogError> {
    MainThreadMarker::new().ok_or_else(|| DialogError::Unavailable("NSOpenPanel and NSSavePanel must run on the main thread".into()))
}

fn dir_url(dir: &std::path::Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&dir.to_string_lossy()), true)
}

#[allow(deprecated)]
fn restrict(panel: &NSSavePanel, filters: &[FileFilter]) {
    if let Some(exts) = allowed_extensions(filters) {
        let list: Vec<Retained<NSString>> = exts.iter().map(|e| NSString::from_str(e)).collect();
        panel.setAllowedFileTypes(Some(&NSArray::from_retained_slice(&list)));
    }
}

fn path_of(url: &NSURL) -> Option<PathBuf> {
    url.path().map(|p| PathBuf::from(p.to_string()))
}

pub(super) fn open_files(spec: &OpenSpec) -> Outcome<Vec<PathBuf>> {
    let mtm = main_thread()?;
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(true);
    panel.setCanChooseDirectories(false);
    panel.setAllowsMultipleSelection(spec.multiple);
    if !spec.title.is_empty() {
        panel.setMessage(Some(&NSString::from_str(&spec.title)));
    }
    restrict(&panel, &spec.filters);
    if let Some(dir) = &spec.initial_dir {
        panel.setDirectoryURL(Some(&dir_url(dir)));
    }
    if panel.runModal() != NSModalResponseOK {
        return Ok(None);
    }
    let paths: Vec<PathBuf> = panel.URLs().iter().filter_map(|u| path_of(&u)).collect();
    Ok((!paths.is_empty()).then_some(paths))
}

pub(super) fn save_file(spec: &SaveSpec) -> Outcome<PathBuf> {
    let mtm = main_thread()?;
    let panel = NSSavePanel::savePanel(mtm);
    panel.setCanCreateDirectories(true);
    if !spec.title.is_empty() {
        panel.setMessage(Some(&NSString::from_str(&spec.title)));
    }
    if !spec.file_name.is_empty() {
        panel.setNameFieldStringValue(&NSString::from_str(&spec.file_name));
    }
    restrict(&panel, &spec.filters);
    if let Some(dir) = &spec.initial_dir {
        panel.setDirectoryURL(Some(&dir_url(dir)));
    }
    if panel.runModal() != NSModalResponseOK {
        return Ok(None);
    }
    Ok(panel.URL().and_then(|u| path_of(&u)).map(|p| super::with_default_ext(&p, spec.default_ext.as_deref())))
}

pub(super) fn pick_folder(spec: &FolderSpec) -> Outcome<PathBuf> {
    let mtm = main_thread()?;
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(false);
    panel.setCanChooseDirectories(true);
    panel.setCanCreateDirectories(true);
    panel.setAllowsMultipleSelection(false);
    if !spec.title.is_empty() {
        panel.setMessage(Some(&NSString::from_str(&spec.title)));
    }
    if let Some(dir) = &spec.initial_dir {
        panel.setDirectoryURL(Some(&dir_url(dir)));
    }
    if panel.runModal() != NSModalResponseOK {
        return Ok(None);
    }
    Ok(panel.URLs().iter().next().and_then(|u| path_of(&u)))
}
