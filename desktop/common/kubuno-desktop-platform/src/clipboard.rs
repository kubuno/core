//! The system clipboard (PORTABLE-DESKTOP.md 4.9): the portable vocabulary and the format logic the three
//! non-Windows backends share. The backends themselves own the transport (X11 `CLIPBOARD` selection with `INCR`,
//! Wayland `wl_data_device`, AppKit `NSPasteboard`); everything that does not need a connection lives here so it can
//! be unit-tested on any machine.
//!
//! A clipboard holds one payload per format; a format is a MIME type. Text is always UTF-8
//! ([`TEXT`]); the backends translate to and from the legacy names of their system (`UTF8_STRING` and `STRING` on
//! X11, `public.utf8-plain-text` on macOS).

use std::sync::Arc;

/// Plain text, UTF-8. The canonical name of every plain-text flavour.
pub const TEXT: &str = "text/plain;charset=utf-8";
/// HTML (UTF-8).
pub const HTML: &str = "text/html";
/// A PNG image.
pub const PNG: &str = "image/png";
/// A list of file URIs (`file:///...`, one per line).
pub const URI_LIST: &str = "text/uri-list";

/// One format of the clipboard's content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardItem {
    /// The format, a MIME type (see [`canonical_mime`]).
    pub mime: String,
    /// The payload.
    pub data: Vec<u8>,
}

impl ClipboardItem {
    pub fn new(mime: &str, data: Vec<u8>) -> Self {
        Self { mime: canonical_mime(mime), data }
    }

    /// A plain-text item.
    pub fn text(text: &str) -> Self {
        Self { mime: TEXT.to_string(), data: text.as_bytes().to_vec() }
    }

    /// An HTML item.
    pub fn html(html: &str) -> Self {
        Self { mime: HTML.to_string(), data: html.as_bytes().to_vec() }
    }

    /// A PNG item (the encoded file).
    pub fn png(bytes: Vec<u8>) -> Self {
        Self { mime: PNG.to_string(), data: bytes }
    }
}

/// The canonical spelling of a MIME type: lower case, no blanks, and every plain-text flavour (`text/plain`,
/// `text/plain;charset=UTF-8`, `UTF8_STRING`, `STRING`, `TEXT`) folded onto [`TEXT`].
pub fn canonical_mime(mime: &str) -> String {
    let lower: String = mime.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
    match lower.as_str() {
        "text/plain" | "text/plain;charset=utf-8" | "text/plain;charset=\"utf-8\"" | "utf8_string" | "string" | "text" | "public.utf8-plain-text" => TEXT.to_string(),
        _ => lower,
    }
}

/// Whether `mime` is a plain-text flavour.
pub fn is_text_mime(mime: &str) -> bool {
    canonical_mime(mime) == TEXT
}

/// The item of `items` that answers a request for `wanted` (compared canonically).
pub fn find_item<'a>(items: &'a [ClipboardItem], wanted: &str) -> Option<&'a ClipboardItem> {
    let wanted = canonical_mime(wanted);
    items.iter().find(|i| canonical_mime(&i.mime) == wanted)
}

/// The X11 target names under which a clipboard format is offered, best first. Text is offered under the three
/// names clients ask for; every other format under its MIME type.
pub fn x11_targets_for(mime: &str) -> Vec<String> {
    let mime = canonical_mime(mime);
    if mime == TEXT {
        ["UTF8_STRING", "text/plain;charset=utf-8", "text/plain", "STRING", "TEXT"].iter().map(|s| (*s).to_string()).collect()
    } else {
        vec![mime]
    }
}

/// UTF-8 text as ISO 8859-1 (the `STRING` target); a character outside it becomes `?`.
pub fn utf8_to_latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| if (c as u32) < 256 { c as u32 as u8 } else { b'?' }).collect()
}

/// ISO 8859-1 bytes (the `STRING` target) as UTF-8 text.
pub fn latin1_to_utf8(bytes: &[u8]) -> String {
    bytes.iter().map(|b| char::from(*b)).collect()
}

/// The bytes a request for X11 target `target` is answered with, or `None` when the items do not have that
/// format. `STRING` is Latin-1; every other text target is UTF-8.
pub fn x11_payload(items: &[ClipboardItem], target: &str) -> Option<Vec<u8>> {
    let wanted = canonical_mime(target);
    let item = find_item(items, &wanted)?;
    if target == "STRING" {
        let text = String::from_utf8_lossy(&item.data);
        return Some(utf8_to_latin1(&text));
    }
    Some(item.data.clone())
}

/// The data of a read in the format the caller asked for: a `STRING` answer is Latin-1 and becomes UTF-8.
pub fn decode_x11_payload(target: &str, bytes: Vec<u8>) -> Vec<u8> {
    if target == "STRING" {
        latin1_to_utf8(&bytes).into_bytes()
    } else {
        bytes
    }
}

/// How large one `INCR` chunk is for a server whose maximum request is `max_request_bytes` (the ICCCM wants
/// chunks a good deal under the limit): a quarter of it, at least 4 KiB.
pub fn incr_chunk_size(max_request_bytes: usize) -> usize {
    (max_request_bytes / 4).max(4096)
}

/// The data above which a selection is sent with the `INCR` protocol rather than in one property.
pub fn incr_threshold(max_request_bytes: usize) -> usize {
    incr_chunk_size(max_request_bytes)
}

/// The chunks of an `INCR` transfer, in order: the data cut into pieces of `chunk` bytes, then one EMPTY chunk
/// that tells the requestor the transfer is over; after that `None`.
#[derive(Debug, Clone)]
pub struct IncrChunks {
    data: Arc<Vec<u8>>,
    chunk: usize,
    pos: usize,
    finished: bool,
}

impl IncrChunks {
    pub fn new(data: Arc<Vec<u8>>, chunk: usize) -> Self {
        Self { data, chunk: chunk.max(1), pos: 0, finished: false }
    }

    /// The next chunk to put in the property; an empty slice is the terminator.
    pub fn next_chunk(&mut self) -> Option<&[u8]> {
        if self.finished {
            return None;
        }
        if self.pos >= self.data.len() {
            self.finished = true;
            return Some(&[]);
        }
        let end = (self.pos + self.chunk).min(self.data.len());
        let piece = &self.data[self.pos..end];
        self.pos = end;
        Some(piece)
    }

    /// Whether the terminator has been handed out.
    pub fn is_finished(&self) -> bool {
        self.finished
    }
}

/// Reassembles the chunks of an incoming `INCR` transfer; stops accepting data past `limit` bytes.
#[derive(Debug, Default)]
pub struct IncrReader {
    data: Vec<u8>,
    limit: usize,
    overflow: bool,
}

impl IncrReader {
    pub fn new(limit: usize) -> Self {
        Self { data: Vec::new(), limit, overflow: false }
    }

    /// Adds a chunk; an empty one ends the transfer (returns `true`).
    pub fn push(&mut self, chunk: &[u8]) -> bool {
        if chunk.is_empty() {
            return true;
        }
        if self.data.len() + chunk.len() > self.limit {
            self.overflow = true;
            return false;
        }
        self.data.extend_from_slice(chunk);
        false
    }

    /// Whether the limit was hit (the data is then incomplete and must be discarded).
    pub fn overflowed(&self) -> bool {
        self.overflow
    }

    pub fn finish(self) -> Option<Vec<u8>> {
        (!self.overflow).then_some(self.data)
    }
}

/// The largest clipboard payload a backend reads (a paste larger than this is refused).
pub const MAX_READ_BYTES: usize = 256 * 1024 * 1024;

/// Decodes `file://` URIs of a `text/uri-list` into paths (percent-decoded, comments skipped).
pub fn uri_list_paths(list: &str) -> Vec<String> {
    list.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.strip_prefix("file://"))
        .map(|rest| percent_decode(rest.strip_prefix("localhost").unwrap_or(rest)))
        .collect()
}

/// `%XX` decoding (invalid sequences are kept as they are).
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(b) = hex {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_flavours_fold_onto_one_name() {
        for name in ["text/plain", "TEXT/PLAIN; charset=UTF-8", "UTF8_STRING", "STRING", "public.utf8-plain-text"] {
            assert_eq!(canonical_mime(name), TEXT, "{name}");
            assert!(is_text_mime(name));
        }
        assert_eq!(canonical_mime("Image/PNG"), PNG);
        assert!(!is_text_mime("text/html"));
    }

    #[test]
    fn items_are_found_by_canonical_name() {
        let items = vec![ClipboardItem::html("<b>x</b>"), ClipboardItem::text("x")];
        assert_eq!(find_item(&items, "UTF8_STRING").map(|i| i.data.as_slice()), Some(&b"x"[..]));
        assert!(find_item(&items, "image/png").is_none());
    }

    #[test]
    fn text_is_offered_under_every_x11_text_target() {
        let t = x11_targets_for("text/plain");
        assert_eq!(t[0], "UTF8_STRING");
        assert!(t.contains(&"STRING".to_string()));
        assert_eq!(x11_targets_for("image/png"), vec!["image/png".to_string()]);
    }

    #[test]
    fn string_target_is_latin1() {
        let items = vec![ClipboardItem::text("café \u{20AC}")];
        assert_eq!(x11_payload(&items, "STRING"), Some(b"caf\xe9 ?".to_vec()));
        assert_eq!(x11_payload(&items, "UTF8_STRING"), Some("café \u{20AC}".as_bytes().to_vec()));
        assert_eq!(x11_payload(&items, "image/png"), None);
        assert_eq!(decode_x11_payload("STRING", b"caf\xe9".to_vec()), "café".as_bytes());
        assert_eq!(decode_x11_payload("UTF8_STRING", "é".as_bytes().to_vec()), "é".as_bytes());
    }

    #[test]
    fn incr_cuts_the_data_and_ends_with_an_empty_chunk() {
        let data = Arc::new((0..10u8).collect::<Vec<_>>());
        let mut chunks = IncrChunks::new(data, 4);
        assert_eq!(chunks.next_chunk(), Some(&[0, 1, 2, 3][..]));
        assert_eq!(chunks.next_chunk(), Some(&[4, 5, 6, 7][..]));
        assert_eq!(chunks.next_chunk(), Some(&[8, 9][..]));
        assert!(!chunks.is_finished());
        assert_eq!(chunks.next_chunk(), Some(&[][..]));
        assert!(chunks.is_finished());
        assert_eq!(chunks.next_chunk(), None);
        // An exact multiple still ends with the terminator.
        let mut exact = IncrChunks::new(Arc::new(vec![1, 2, 3, 4]), 4);
        assert_eq!(exact.next_chunk(), Some(&[1, 2, 3, 4][..]));
        assert_eq!(exact.next_chunk(), Some(&[][..]));
        // Empty data: just the terminator.
        assert_eq!(IncrChunks::new(Arc::new(Vec::new()), 4).next_chunk(), Some(&[][..]));
    }

    #[test]
    fn incr_reader_reassembles_and_enforces_the_limit() {
        let mut r = IncrReader::new(6);
        assert!(!r.push(b"abc"));
        assert!(!r.push(b"def"));
        assert!(r.push(b""));
        assert_eq!(r.finish(), Some(b"abcdef".to_vec()));
        let mut big = IncrReader::new(4);
        assert!(!big.push(b"abc"));
        assert!(!big.push(b"def"));
        assert!(big.overflowed());
        assert_eq!(big.finish(), None);
    }

    #[test]
    fn incr_chunk_size_follows_the_server_limit() {
        assert_eq!(incr_chunk_size(1_000_000), 250_000);
        assert_eq!(incr_chunk_size(100), 4096);
    }

    #[test]
    fn uri_lists_become_paths() {
        let list = "# comment\r\nfile:///home/me/a%20b.txt\r\nfile://localhost/tmp/x\r\nhttps://x/y\r\n";
        assert_eq!(uri_list_paths(list), vec!["/home/me/a b.txt".to_string(), "/tmp/x".to_string()]);
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
    }
}
