//! Document fonts from the operating system (owner decision D2, PORTABLE-DESKTOP.md 5.1).
//!
//! The interface is set in the bundled UI font on every OS; a DOCUMENT font (Arial, Times New Roman,
//! Calibri...) comes from the system of each OS, as on the web. fontique's own system backends are
//! not used (they would pull DirectWrite, fontconfig or CoreText into the build and enumerate every
//! face at start-up); instead the usual font directories are indexed lazily, the first time a
//! document family is asked for, by reading only the `name` table of each file. The files of a
//! family are then loaded and registered under the family name the document used.
//!
//! The index is ordered by path, so a given machine always resolves a family to the same files.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// The font files of each family name (lower case), every name a face declares (family and
/// typographic family) pointing at its file.
#[derive(Default)]
pub struct SystemFontIndex {
    families: HashMap<String, Vec<PathBuf>>,
}

impl SystemFontIndex {
    /// Indexes the font directories of this OS. Unreadable files and directories are skipped.
    pub fn scan() -> Self {
        let mut files = Vec::new();
        for dir in font_dirs() {
            collect(&dir, 0, &mut files);
        }
        files.sort();
        files.dedup();
        let mut families: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for path in files {
            for name in read_family_names(&path).unwrap_or_default() {
                let entry = families.entry(name.to_lowercase()).or_default();
                if !entry.contains(&path) {
                    entry.push(path.clone());
                }
            }
        }
        Self { families }
    }

    /// The files of `family` (case-insensitive), in path order.
    pub fn files(&self, family: &str) -> &[PathBuf] {
        self.families.get(&family.trim().to_lowercase()).map(Vec::as_slice).unwrap_or(&[])
    }

    /// How many family names are known.
    pub fn len(&self) -> usize {
        self.families.len()
    }

    pub fn is_empty(&self) -> bool {
        self.families.is_empty()
    }
}

/// The directories fonts are installed in, per OS.
fn font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let env = |name: &str| std::env::var_os(name).map(PathBuf::from);
    if cfg!(windows) {
        if let Some(root) = env("WINDIR").or_else(|| env("SystemRoot")) {
            dirs.push(root.join("Fonts"));
        }
        if let Some(local) = env("LOCALAPPDATA") {
            dirs.push(local.join("Microsoft").join("Windows").join("Fonts"));
        }
    } else if cfg!(target_os = "macos") {
        dirs.push(PathBuf::from("/System/Library/Fonts"));
        dirs.push(PathBuf::from("/Library/Fonts"));
        if let Some(home) = env("HOME") {
            dirs.push(home.join("Library").join("Fonts"));
        }
    } else {
        dirs.push(PathBuf::from("/usr/share/fonts"));
        dirs.push(PathBuf::from("/usr/local/share/fonts"));
        if let Some(data) = env("XDG_DATA_HOME") {
            dirs.push(data.join("fonts"));
        }
        if let Some(home) = env("HOME") {
            dirs.push(home.join(".local").join("share").join("fonts"));
            dirs.push(home.join(".fonts"));
        }
    }
    dirs
}

fn collect(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            collect(&path, depth + 1, out);
        } else {
            let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
            if matches!(ext.as_deref(), Some("ttf" | "otf" | "ttc" | "otc")) {
                out.push(path);
            }
        }
    }
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes([*b.get(at)?, *b.get(at + 1)?, *b.get(at + 2)?, *b.get(at + 3)?]))
}

fn read_at(file: &mut File, offset: u64, len: usize) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// The family names (name IDs 1 and 16) of every face in the file, reading only the table
/// directories and the `name` tables.
pub fn read_family_names(path: &Path) -> Option<Vec<String>> {
    let mut file = File::open(path).ok()?;
    let head = read_at(&mut file, 0, 12)?;
    let offsets: Vec<u32> = if &head[..4] == b"ttcf" {
        let count = be32(&head, 8)?.min(256) as usize;
        let table = read_at(&mut file, 12, count * 4)?;
        (0..count).filter_map(|i| be32(&table, i * 4)).collect()
    } else {
        vec![0]
    };
    let mut names = Vec::new();
    for offset in offsets {
        let dir = read_at(&mut file, offset as u64, 12)?;
        let tables = be16(&dir, 4)? as usize;
        let records = read_at(&mut file, offset as u64 + 12, tables * 16)?;
        let name_table = (0..tables).find_map(|i| {
            let r = &records[i * 16..i * 16 + 16];
            (&r[..4] == b"name").then(|| (be32(r, 8), be32(r, 12)))
        });
        let Some((Some(at), Some(len))) = name_table else { continue };
        let Some(data) = read_at(&mut file, at as u64, (len as usize).min(1 << 20)) else { continue };
        for id in [1u16, 16] {
            if let Some(name) = name_record(&data, id) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
    }
    Some(names)
}

/// The English (or first) string of name ID `id` in a `name` table.
fn name_record(data: &[u8], id: u16) -> Option<String> {
    let count = be16(data, 2)? as usize;
    let storage = be16(data, 4)? as usize;
    let mut best: Option<(u8, String)> = None;
    for i in 0..count {
        let r = 6 + i * 12;
        let (platform, encoding, language, name_id) = (be16(data, r)?, be16(data, r + 2)?, be16(data, r + 4)?, be16(data, r + 6)?);
        if name_id != id {
            continue;
        }
        let (len, off) = (be16(data, r + 8)? as usize, be16(data, r + 10)? as usize);
        let Some(bytes) = data.get(storage + off..storage + off + len) else { continue };
        let (rank, text) = match (platform, encoding) {
            (3, 1) | (3, 10) | (0, _) => {
                let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
                (if language == 0x409 || platform == 0 { 0 } else { 1 }, String::from_utf16_lossy(&units))
            }
            // Mac Roman: ASCII is all a family name needs here.
            (1, 0) => (2, bytes.iter().map(|&b| b as char).collect()),
            _ => continue,
        };
        if best.as_ref().is_none_or(|(r, _)| rank < *r) {
            best = Some((rank, text));
        }
    }
    best.map(|(_, s)| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bundled UI files parse with the same reader (they stand in for system files here).
    #[test]
    fn family_names_are_read_from_the_name_table() {
        let dir = std::env::temp_dir().join(format!("kubuno-sysfonts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("selawksb.ttf");
        std::fs::write(&path, kubuno_desktop_fonts::UI_FACES[3].data).expect("write");
        let names = read_family_names(&path).expect("names");
        assert!(names.iter().any(|n| n == "Selawik Semibold"), "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
