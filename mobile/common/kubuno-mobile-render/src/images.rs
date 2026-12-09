//! Raster sources for the mobile views, keyed by the short name a `.kbview` gives in an `Image="…"` attribute,
//! decoded on demand and cached for the whole process.
//!
//! Two kinds of source feed an `Image`:
//! - **embedded** (`'static`): an app registers the JPEGs its screens ship with ([`register_image`], from its
//!   [`crate::App::setup`]) - e.g. a logo. These cost nothing beyond the binary.
//! - **dynamic** (runtime): an app registers bytes it fetched at runtime ([`register_dynamic_image`], typically from
//!   a background download posted back to the UI thread) - a server thumbnail, an avatar, a photo. A row of a
//!   `Repeater` binds its box to a per-row key (`Image="{Bind thumb}"`), so a list shows one server image per row.
//!
//! The renderer embeds no image of its own. The encoded dynamic bytes live in a byte-capped, least-recently-used
//! store ([`DYNAMIC_SOURCE_CAP`]), a decode guard rejects an over-large image before it is rasterised
//! ([`MAX_IMAGE_PIXELS`]), and the whole dynamic set can be released when the app is hidden ([`release_images`]).
//! Every registration or release bumps a version the layout key folds in, so a newly arrived image repaints the view.
//!
//!
//! The decoded rasters are kept up to [`CACHE_BYTES`], the least recently used dropped first. When a view is laid out,
//! the images it shows that are not decoded yet are decoded together, one per core ([`prefetch`]), instead of one
//! after the other in the middle of the first paint.
//!
//! The cache is ONE process-wide cache (behind a lock), not one per thread, so the band-parallel paint
//! (`crate::frame`) reads the same decoded raster from every worker and the whole process holds at most one
//! copy and one [`CACHE_BYTES`] budget. The decoded rasters are `Arc`, so a worker holds one while it paints.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use kubuno_render_core::Lru;

use jpeg_decoder::PixelFormat;
use tiny_skia::{IntSize, Pixmap};

/// Bytes of decoded rasters kept (premultiplied RGBA, 4 bytes a pixel).
const CACHE_BYTES: usize = 64 * 1024 * 1024;

/// At most this many images are decoded at once (each decode holds its own working buffers).
const MAX_PARALLEL_DECODES: usize = 4;

/// Decode guard: an image wider*taller than this is rejected (keeps one raster's RGBA under ~16 MiB). A 4 Mpx cap
/// comfortably covers thumbnails (256 px) and full-screen previews (about 1200 px) while refusing a hostile giant.
const MAX_IMAGE_PIXELS: usize = 4 * 1024 * 1024;

/// Byte cap of the encoded dynamic sources kept for lazy / repeated decode (JPEGs are small; this is a few hundred
/// thumbnails). When full, the least-recently-used source is dropped; the app re-registers it if it scrolls back.
const DYNAMIC_SOURCE_CAP: usize = 8 * 1024 * 1024;

struct Entry {
    img: Option<Arc<Pixmap>>,
    bytes: usize,
    used: u64,
}

#[derive(Default)]
struct Cache {
    bytes: usize,
    tick: u64,
    entries: HashMap<String, Entry>,
}

impl Cache {
    fn get(&mut self, key: &str) -> Option<Option<Arc<Pixmap>>> {
        self.tick += 1;
        let tick = self.tick;
        self.entries.get_mut(key).map(|e| {
            e.used = tick;
            e.img.clone()
        })
    }

    /// Insert a decoded raster, first dropping the least recently used ones until it fits the cap.
    fn insert(&mut self, key: &str, img: Option<Pixmap>) -> Option<Arc<Pixmap>> {
        let bytes = img.as_ref().map_or(0, |p| p.data().len());
        while self.bytes + bytes > CACHE_BYTES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| k.clone()) else { break };
            if let Some(e) = self.entries.remove(&oldest) {
                self.bytes -= e.bytes;
            }
        }
        self.tick += 1;
        let img = img.map(Arc::new);
        self.bytes += bytes;
        if let Some(old) = self.entries.insert(key.to_string(), Entry { img: img.clone(), bytes, used: self.tick }) {
            self.bytes -= old.bytes;
        }
        img
    }

    fn remove(&mut self, key: &str) {
        if let Some(e) = self.entries.remove(key) {
            self.bytes -= e.bytes;
        }
    }
}

/// The JPEG bytes registered for each key (embedded sources).
static SOURCES: LazyLock<Mutex<HashMap<String, &'static [u8]>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// The encoded bytes the app registered at runtime (server images), byte-capped and LRU-evicted.
static DYNAMIC: LazyLock<Mutex<Lru<String, Arc<Vec<u8>>>>> =
    LazyLock::new(|| Mutex::new(Lru::new(DYNAMIC_SOURCE_CAP)));
/// The decoded rasters (a key's entry is dropped when the key is registered again).
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::default()));
/// Bumped on every registration / release so the view is laid out again when an image arrives or is dropped.
static VERSION: AtomicU64 = AtomicU64::new(0);

/// The encoded bytes behind a key: embedded (`'static`) or runtime-registered (shared).
enum Source {
    Static(&'static [u8]),
    Dynamic(Arc<Vec<u8>>),
}

impl Source {
    fn bytes(&self) -> &[u8] {
        match self {
            Source::Static(b) => b,
            Source::Dynamic(v) => v,
        }
    }
}

fn sources() -> std::sync::MutexGuard<'static, HashMap<String, &'static [u8]>> {
    SOURCES.lock().unwrap_or_else(|e| e.into_inner())
}

fn dynamic() -> std::sync::MutexGuard<'static, Lru<String, Arc<Vec<u8>>>> {
    DYNAMIC.lock().unwrap_or_else(|e| e.into_inner())
}

fn cache() -> std::sync::MutexGuard<'static, Cache> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

fn bump() {
    VERSION.fetch_add(1, Ordering::Relaxed);
}

/// The image-registry version, folded into the layout key.
pub(crate) fn version() -> u64 {
    VERSION.load(Ordering::Relaxed)
}

/// Register the embedded JPEG bytes `Image="key"` shows (replacing any earlier ones for that key). Called from the
/// app's [`crate::App::setup`], on the shell's UI thread, before the first frame.
pub fn register_image(key: &str, jpeg: &'static [u8]) {
    sources().insert(key.to_string(), jpeg);
    cache().remove(key);
    bump();
}

/// Register bytes fetched at runtime for `Image="{Bind key}"` / `Image="key"` (a server thumbnail, avatar or photo),
/// replacing any earlier ones for that key. Typically called from the UI thread after a background download posts its
/// result back (see [`crate::post_ui`]). The bytes are copied into a byte-capped store and decoded lazily the first
/// time a frame paints that key. Supports baseline JPEG; an over-large image (see the decode guard) simply never
/// shows.
pub fn register_dynamic_image(key: &str, bytes: &[u8]) {
    dynamic().insert(key.to_string(), Arc::new(bytes.to_vec()), bytes.len());
    // Drop any stale decode so the next paint picks up the new bytes.
    cache().remove(key);
    bump();
}

/// Forget a dynamic image's bytes and its decoded raster (e.g. a row the app knows will not be shown again). An
/// embedded ('static) source is not affected.
pub fn unregister_dynamic_image(key: &str) {
    dynamic().remove(key);
    cache().remove(key);
    bump();
}

/// Release every decoded raster and every dynamic source, to free memory when the app is hidden or under pressure
/// (the shell calls this when the activity is stopped). Embedded ('static) sources are kept (they cost nothing), so
/// the app's own screens still show when it comes back; dynamic images are re-registered by the app as needed.
pub fn release_images() {
    *cache() = Cache::default();
    dynamic().clear();
    bump();
}

/// The encoded bytes registered for `key`: a runtime image overrides an embedded one of the same name.
fn source(key: &str) -> Option<Source> {
    if let Some(v) = dynamic().get(key) {
        return Some(Source::Dynamic(v.clone()));
    }
    sources().get(key).copied().map(Source::Static)
}

/// The raster for `key` as a premultiplied-RGBA pixmap (decoded once, then cached). `None` for an unknown key, an
/// image that fails to decode or one the decode guard rejects as too large. The decode happens off the cache lock, so
/// parallel painters never block one another on it.
pub fn image(key: &str) -> Option<Arc<Pixmap>> {
    if let Some(hit) = cache().get(key) {
        return hit;
    }
    let src = source(key)?;
    let decoded = decode_capped(src.bytes());
    cache().insert(key, decoded)
}

/// Decode baseline JPEG bytes for the registry, guarding against an over-large image: the header is read first so an
/// image above the pixel cap is rejected before the full-frame allocation and decode. This is what bounds the memory
/// a server image can cost, independently of the byte-capped cache.
fn decode_capped(bytes: &[u8]) -> Option<Pixmap> {
    // A PNG (a server thumbnail of a transparent image): its size sits in the IHDR chunk, right after the signature.
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let dim = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
        let (w, h) = (dim(16)?, dim(20)?);
        if w.saturating_mul(h) > MAX_IMAGE_PIXELS {
            return None;
        }
        return Pixmap::decode_png(bytes).ok();
    }
    let mut dec = jpeg_decoder::Decoder::new(bytes);
    dec.read_info().ok()?;
    let info = dec.info()?;
    if (info.width as usize).saturating_mul(info.height as usize) > MAX_IMAGE_PIXELS {
        return None;
    }
    decode_jpeg(bytes)
}

/// Decode the registered images among `keys` that are not cached yet, several at once (one per core, at most
/// [`MAX_PARALLEL_DECODES`]), so a screen of photos is ready for its first paint. Same rasters as [`image`].
pub(crate) fn prefetch(keys: &[String]) {
    let missing: Vec<(&str, Source)> = {
        let todo: Vec<&String> = {
            let cache = cache();
            keys.iter().filter(|k| !cache.entries.contains_key(k.as_str())).collect()
        };
        todo.into_iter().filter_map(|k| Some((k.as_str(), source(k)?))).collect()
    };
    if missing.len() < 2 {
        for (k, _) in missing {
            let _ = image(k);
        }
        return;
    }
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let workers = cores.min(MAX_PARALLEL_DECODES).min(missing.len()).max(1);
    let mut decoded: Vec<Option<Pixmap>> = (0..missing.len()).map(|_| None).collect();
    std::thread::scope(|s| {
        // Worker `w` decodes images w, w + workers, w + 2·workers… into their own slots.
        let mut slots: Vec<Vec<(usize, &mut Option<Pixmap>)>> = (0..workers).map(|_| Vec::new()).collect();
        for (i, slot) in decoded.iter_mut().enumerate() {
            slots[i % workers].push((i, slot));
        }
        for share in slots {
            let missing = &missing;
            s.spawn(move || {
                for (i, slot) in share {
                    *slot = decode_capped(missing[i].1.bytes());
                }
            });
        }
    });
    let mut cache = cache();
    for ((k, _), img) in missing.iter().zip(decoded) {
        cache.insert(k, img);
    }
}

/// Decode baseline JPEG bytes to a premultiplied-RGBA pixmap (opaque, so straight == premultiplied). Public so an
/// app can decode the JPEG rasters it embeds for its own host controls (JPEG is far smaller than PNG for imagery).
///
/// The decoder's RGB (or grey) output is widened to RGBA in place, from the last pixel back, so no second buffer
/// of the image is held.
pub fn decode_jpeg(bytes: &[u8]) -> Option<Pixmap> {
    let mut dec = jpeg_decoder::Decoder::new(bytes);
    let mut px = dec.decode().ok()?;
    let info = dec.info()?;
    let (w, h) = (info.width as u32, info.height as u32);
    let n = (w as usize) * (h as usize);
    let channels = match info.pixel_format {
        PixelFormat::RGB24 => 3,
        PixelFormat::L8 => 1,
        _ => return None,
    };
    if px.len() != n * channels {
        return None;
    }
    // Exactly the RGBA size: a plain `resize` would double the capacity and keep the slack for the image's life.
    px.reserve_exact(n * 4 - px.len());
    px.resize(n * 4, 0);
    // Pixel i's source bytes sit at i·channels, before or at its destination 4·i: walking backwards never overwrites
    // a source byte still to be read.
    for i in (0..n).rev() {
        let s = i * channels;
        let rgba = if channels == 3 { [px[s], px[s + 1], px[s + 2], 0xff] } else { [px[s], px[s], px[s], 0xff] };
        px[i * 4..i * 4 + 4].copy_from_slice(&rgba);
    }
    Pixmap::from_vec(px, IntSize::from_wh(w, h)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_JPEG: &[u8] = include_bytes!("../tests/fixtures/sample.jpg");

    /// The original two-buffer conversion.
    fn reference(bytes: &[u8]) -> Option<Pixmap> {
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

    #[test]
    fn in_place_widening_matches_the_two_buffer_conversion() {
        let a = decode_jpeg(SAMPLE_JPEG).expect("decode");
        let b = reference(SAMPLE_JPEG).expect("decode");
        assert_eq!(a.data(), b.data());
    }

    #[test]
    fn parallel_prefetch_decodes_what_image_decodes() {
        for i in 0..5 {
            register_image(&format!("pf{i}"), SAMPLE_JPEG);
        }
        let keys: Vec<String> = (0..5).map(|i| format!("pf{i}")).collect();
        prefetch(&keys);
        let reference = decode_jpeg(SAMPLE_JPEG).expect("decode");
        for k in &keys {
            assert_eq!(image(k).expect("cached").data(), reference.data());
        }
    }

    #[test]
    fn the_cache_drops_the_least_recently_used_beyond_its_cap() {
        let mut c = Cache::default();
        let big = |n: u32| Pixmap::new(1024, n).expect("pixmap");
        // Three rasters of 24 MiB each: the third pushes the oldest out.
        c.insert("a", Some(big(6 * 1024)));
        c.insert("b", Some(big(6 * 1024)));
        let _ = c.get("a");
        c.insert("c", Some(big(6 * 1024)));
        assert!(c.bytes <= CACHE_BYTES);
        assert!(c.entries.contains_key("a") && c.entries.contains_key("c"));
        assert!(!c.entries.contains_key("b"), "b was the least recently used");
    }
}

#[cfg(test)]
mod png_tests {
    use super::*;

    #[test]
    fn a_png_thumbnail_decodes_like_a_jpeg_one() {
        let mut pm = Pixmap::new(3, 2).expect("pixmap");
        pm.fill(tiny_skia::Color::from_rgba8(10, 200, 30, 255));
        let bytes = pm.encode_png().expect("encode");
        register_dynamic_image("png-thumb", &bytes);
        let img = image("png-thumb").expect("a PNG is decoded");
        assert_eq!((img.width(), img.height()), (3, 2));
        // A truncated PNG is refused, not a panic.
        register_dynamic_image("png-bad", &bytes[..20]);
        assert!(image("png-bad").is_none());
    }
}
