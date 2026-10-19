//! Raster sources for the mobile views, keyed by the name a `.kbview` gives in an `Image="…"` / `Image="{Bind key}"`
//! attribute, decoded on demand and cached per thread.
//!
//! Two kinds of source feed an `Image`:
//! - **embedded** (`'static`): an app registers the JPEGs its screens ship with ([`register_image`], from its
//!   [`crate::App::setup`]) - e.g. a logo. These cost nothing beyond the binary.
//! - **dynamic** (runtime): an app registers bytes it fetched at runtime ([`register_dynamic_image`], typically from
//!   a background download posted back to the UI thread) - a server thumbnail, an avatar, a photo. A row of a
//!   `Repeater` binds its box to a per-row key (`Image="{Bind thumb}"`), so a list shows one server image per row.
//!
//! Memory is bounded (see [[feedback-speed-without-memory]]): the encoded dynamic bytes and the decoded rasters each
//! live in a byte-capped LRU, a decode guard rejects an over-large image before it is rasterised, and the whole set
//! can be released when the app is hidden ([`release_images`]). Decoding is lazy: only an image a frame actually
//! paints is decoded. Every registration or release bumps a version the painter folds into its cache key, so a
//! newly arrived image re-rasterises the view. Like the data context, this lives on the UI thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use jpeg_decoder::PixelFormat;
use tiny_skia::{IntSize, Pixmap};

/// Decode guard: an image wider*taller than this is rejected (keeps one raster's RGBA under ~16 MiB). A 4 Mpx cap
/// comfortably covers thumbnails (256 px) and full-screen previews (≈ 1200 px) while refusing a hostile giant.
const MAX_IMAGE_PIXELS: usize = 4 * 1024 * 1024;
/// Byte cap of the encoded dynamic sources kept for lazy / repeated decode (JPEGs are small; this is ~a few hundred
/// thumbnails). When full, the least-recently-used source is dropped; the app re-registers it if it scrolls back.
const DYNAMIC_SOURCE_CAP: usize = 8 * 1024 * 1024;
/// Byte cap of the decoded raster cache (the heavy one): ~24 MiB holds ≈ 90 thumbnails or a handful of previews.
const DECODED_CAP: usize = 24 * 1024 * 1024;

/// A byte-capped, least-recently-used map. Each value carries its weight in bytes; inserting past the cap evicts the
/// least-recently-used entries until it fits again (always keeping at least the entry just inserted). `get` refreshes
/// recency. One small map per kind, holding at most what the cap allows: no unbounded growth, no per-frame
/// allocation (entries are reused across frames and only touched on a cache miss or a scroll).
struct ByteLru<V> {
    entries: HashMap<String, (V, usize, u64)>,
    bytes: usize,
    cap: usize,
    tick: u64,
}

impl<V: Clone> ByteLru<V> {
    fn new(cap: usize) -> Self {
        Self { entries: HashMap::new(), bytes: 0, cap, tick: 0 }
    }

    /// The value for `key`, refreshing its recency.
    fn get(&mut self, key: &str) -> Option<V> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.2 = tick;
        Some(entry.0.clone())
    }

    /// Insert (or replace) `key` with a value weighing `weight` bytes, then evict until within the cap.
    fn insert(&mut self, key: String, value: V, weight: usize) {
        self.tick += 1;
        if let Some((_, old, _)) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old);
        }
        self.entries.insert(key, (value, weight, self.tick));
        self.bytes += weight;
        while self.bytes > self.cap && self.entries.len() > 1 {
            if let Some(lru) = self.entries.iter().min_by_key(|(_, (_, _, t))| *t).map(|(k, _)| k.clone()) {
                if let Some((_, w, _)) = self.entries.remove(&lru) {
                    self.bytes = self.bytes.saturating_sub(w);
                }
            } else {
                break;
            }
        }
    }

    /// Drop the entry for `key`, if any.
    fn remove(&mut self, key: &str) {
        if let Some((_, w, _)) = self.entries.remove(key) {
            self.bytes = self.bytes.saturating_sub(w);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

thread_local! {
    /// Embedded JPEG bytes by key (the app's own 'static assets). Free beyond the binary, so uncapped.
    static STATIC_SOURCES: RefCell<HashMap<String, &'static [u8]>> = RefCell::new(HashMap::new());
    /// Encoded bytes the app registered at runtime (server images), byte-capped and LRU-evicted.
    static DYNAMIC_SOURCES: RefCell<ByteLru<Rc<Vec<u8>>>> = RefCell::new(ByteLru::new(DYNAMIC_SOURCE_CAP));
    /// Decoded rasters for every key (embedded and dynamic), byte-capped and LRU-evicted.
    static DECODED: RefCell<ByteLru<Rc<Pixmap>>> = RefCell::new(ByteLru::new(DECODED_CAP));
}

/// Bumped on every registration / release so the painter re-rasterises when an image arrives or is dropped.
static VERSION: AtomicU64 = AtomicU64::new(0);

fn bump() {
    VERSION.fetch_add(1, Ordering::Relaxed);
}

/// The image-registry version, folded into the painter's cache key.
pub(crate) fn version() -> u64 {
    VERSION.load(Ordering::Relaxed)
}

/// Register the embedded JPEG bytes `Image="key"` shows (replacing any earlier ones for that key). Called from the
/// app's [`crate::App::setup`], on the shell's UI thread, before the first frame.
pub fn register_image(key: &str, jpeg: &'static [u8]) {
    STATIC_SOURCES.with(|s| s.borrow_mut().insert(key.to_string(), jpeg));
    DECODED.with(|c| c.borrow_mut().remove(key));
    bump();
}

/// Register bytes fetched at runtime for `Image="{Bind key}"` / `Image="key"` (a server thumbnail, avatar or photo),
/// replacing any earlier ones for that key. Typically called from the UI thread after a background download posts its
/// result back (see [`crate::post_ui`]). The bytes are copied into a byte-capped store and decoded lazily the first
/// time a frame paints that key. Supports baseline JPEG; an over-large image (see the decode guard) simply never
/// shows.
pub fn register_dynamic_image(key: &str, bytes: &[u8]) {
    let weight = bytes.len();
    DYNAMIC_SOURCES.with(|s| s.borrow_mut().insert(key.to_string(), Rc::new(bytes.to_vec()), weight));
    // Drop any stale decode so the next paint picks up the new bytes.
    DECODED.with(|c| c.borrow_mut().remove(key));
    bump();
}

/// Forget a dynamic image's bytes and its decoded raster (e.g. a row the app knows will not be shown again). An
/// embedded ('static) source is not affected.
pub fn unregister_dynamic_image(key: &str) {
    DYNAMIC_SOURCES.with(|s| s.borrow_mut().remove(key));
    DECODED.with(|c| c.borrow_mut().remove(key));
    bump();
}

/// Release every decoded raster and every dynamic source, to free memory when the app is hidden or under pressure
/// (the shell calls this when the activity is stopped). Embedded ('static) sources are kept (they cost nothing), so
/// the app's own screens still show when it comes back; dynamic images are re-registered by the app as needed.
pub fn release_images() {
    DECODED.with(|c| c.borrow_mut().clear());
    DYNAMIC_SOURCES.with(|s| s.borrow_mut().clear());
    bump();
}

/// The raster for `key` as a premultiplied-RGBA pixmap: served from the decoded LRU, else decoded on demand from a
/// dynamic then an embedded source and cached. `None` for an unknown key, an image that fails to decode, or one the
/// decode guard rejects as too large.
pub(crate) fn image(key: &str) -> Option<Rc<Pixmap>> {
    if let Some(hit) = DECODED.with(|c| c.borrow_mut().get(key)) {
        return Some(hit);
    }
    let built = decode(key)?;
    let weight = (built.width() as usize) * (built.height() as usize) * 4;
    let rc = Rc::new(built);
    DECODED.with(|c| c.borrow_mut().insert(key.to_string(), rc.clone(), weight));
    Some(rc)
}

/// Decode `key` from a dynamic source first (a runtime image overrides an embedded one of the same name), then an
/// embedded source.
fn decode(key: &str) -> Option<Pixmap> {
    if let Some(bytes) = DYNAMIC_SOURCES.with(|s| s.borrow_mut().get(key)) {
        return decode_capped(&bytes);
    }
    let bytes = STATIC_SOURCES.with(|s| s.borrow().get(key).copied())?;
    decode_capped(bytes)
}

/// Decode baseline JPEG bytes for the registry, guarding against an over-large image: the header is read first so an
/// image above the pixel cap is rejected before the full-frame allocation and decode. This is what bounds the memory
/// a server image can cost, independently of the byte-capped cache.
fn decode_capped(bytes: &[u8]) -> Option<Pixmap> {
    let mut dec = jpeg_decoder::Decoder::new(bytes);
    dec.read_info().ok()?;
    let info = dec.info()?;
    if (info.width as usize).saturating_mul(info.height as usize) > MAX_IMAGE_PIXELS {
        return None;
    }
    decode_jpeg(bytes)
}

/// Decode baseline JPEG bytes to a premultiplied-RGBA pixmap (opaque, so straight == premultiplied). Public so an app
/// can decode the JPEG rasters it embeds for its own host controls (JPEG is far smaller than PNG for imagery); its
/// behaviour is unchanged (no size cap - the registry applies the cap through [`decode_capped`]).
pub fn decode_jpeg(bytes: &[u8]) -> Option<Pixmap> {
    let mut dec = jpeg_decoder::Decoder::new(bytes);
    let pixels = dec.decode().ok()?;
    let info = dec.info()?;
    let (w, h) = (info.width as u32, info.height as u32);
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    match info.pixel_format {
        PixelFormat::RGB24 => {
            for px in pixels.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 0xff]);
            }
        }
        PixelFormat::L8 => {
            for &g in &pixels {
                rgba.extend_from_slice(&[g, g, g, 0xff]);
            }
        }
        _ => return None,
    }
    Pixmap::from_vec(rgba, IntSize::from_wh(w, h)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_JPEG: &[u8] = include_bytes!("../tests/fixtures/sample.jpg");

    #[test]
    fn a_dynamic_image_decodes_and_overrides_an_embedded_one_of_the_same_key() {
        release_images();
        assert!(image("srv").is_none(), "unknown key: nothing");
        register_dynamic_image("srv", SAMPLE_JPEG);
        let a = image("srv").expect("a registered dynamic image decodes");
        assert!(a.width() > 0 && a.height() > 0);
        // A second fetch is served from the decoded cache (same Rc).
        let b = image("srv").expect("cached");
        assert!(Rc::ptr_eq(&a, &b), "served from the decoded cache");
        // Releasing frees everything; the next fetch is a miss until re-registered.
        release_images();
        assert!(image("srv").is_none(), "released");
    }

    #[test]
    fn the_decoded_cache_is_byte_capped_and_evicts_least_recently_used() {
        release_images();
        // A tiny cap so a couple of rasters overflow it.
        DECODED.with(|c| *c.borrow_mut() = ByteLru::new(1));
        register_dynamic_image("a", SAMPLE_JPEG);
        register_dynamic_image("b", SAMPLE_JPEG);
        let _ = image("a"); // decode a (cache now holds a, over cap on the next insert)
        let _ = image("b"); // decode b: inserting evicts the least-recently-used (a)
        let held = DECODED.with(|c| c.borrow().entries.len());
        assert_eq!(held, 1, "the byte cap keeps only the most recent raster");
        // Restore a sane cap for the other tests sharing this thread.
        DECODED.with(|c| *c.borrow_mut() = ByteLru::new(DECODED_CAP));
        release_images();
    }

    #[test]
    fn decode_capped_reads_the_header_then_decodes_within_the_guard() {
        // The sample (320x320) is well under the pixel cap, so it decodes through the guarded path; garbage fails.
        assert!(decode_capped(SAMPLE_JPEG).is_some());
        assert!(decode_capped(b"not a jpeg").is_none());
        // The public decoder keeps its original (uncapped) behaviour for an app's own host controls.
        assert!(decode_jpeg(SAMPLE_JPEG).is_some());
    }
}
