//! Raster sources for the mobile views, keyed by the short name a `.kbview` gives in an `Image="…"` attribute,
//! decoded on demand and cached for the whole process.
//!
//! The renderer embeds no image of its own: an app registers the JPEGs its screens show ([`register_image`], from
//! its [`crate::App::setup`]) - e.g. the Photos app's sample photos, which live in the photos module.
//!
//! The decoded rasters are kept up to [`CACHE_BYTES`], the least recently used dropped first. When a view is laid out,
//! the images it shows that are not decoded yet are decoded together, one per core ([`prefetch`]), instead of one
//! after the other in the middle of the first paint.
//!
//! The cache is ONE process-wide cache (behind a lock), not one per thread, so the band-parallel paint
//! (`crate::frame`) reads the same decoded raster from every worker and the whole process holds at most one
//! copy and one [`CACHE_BYTES`] budget. The decoded rasters are `Arc`, so a worker holds one while it paints.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use jpeg_decoder::PixelFormat;
use tiny_skia::{IntSize, Pixmap};

/// Bytes of decoded rasters kept (premultiplied RGBA, 4 bytes a pixel).
const CACHE_BYTES: usize = 64 * 1024 * 1024;

/// At most this many images are decoded at once (each decode holds its own working buffers).
const MAX_PARALLEL_DECODES: usize = 4;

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

/// The JPEG bytes registered for each key.
static SOURCES: LazyLock<Mutex<HashMap<String, &'static [u8]>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// The decoded rasters (a key's entry is dropped when the key is registered again).
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::default()));

fn sources() -> std::sync::MutexGuard<'static, HashMap<String, &'static [u8]>> {
    SOURCES.lock().unwrap_or_else(|e| e.into_inner())
}

fn cache() -> std::sync::MutexGuard<'static, Cache> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Register the JPEG bytes `Image="key"` shows (replacing any earlier ones for that key). Called from the app's
/// [`crate::App::setup`], on the shell's UI thread, before the first frame.
pub fn register_image(key: &str, jpeg: &'static [u8]) {
    sources().insert(key.to_string(), jpeg);
    cache().remove(key);
}

/// The raw JPEG bytes registered for `key`.
fn image_bytes(key: &str) -> Option<&'static [u8]> {
    sources().get(key).copied()
}

/// The raster for `key` as a premultiplied-RGBA pixmap (decoded once, then cached). `None` for an unknown key or an
/// image that fails to decode. The decode happens off the cache lock, so parallel painters never block one another
/// on it.
pub fn image(key: &str) -> Option<Arc<Pixmap>> {
    if let Some(hit) = cache().get(key) {
        return hit;
    }
    let bytes = image_bytes(key)?;
    let decoded = decode_jpeg(bytes);
    cache().insert(key, decoded)
}

/// Decode the registered images among `keys` that are not cached yet, several at once (one per core, at most
/// [`MAX_PARALLEL_DECODES`]), so a screen of photos is ready for its first paint. Same rasters as [`image`].
pub(crate) fn prefetch(keys: &[String]) {
    let missing: Vec<(&str, &'static [u8])> = {
        let cache = cache();
        let sources = sources();
        keys.iter()
            .filter(|k| !cache.entries.contains_key(k.as_str()))
            .filter_map(|k| Some((k.as_str(), sources.get(k.as_str()).copied()?)))
            .collect()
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
                    *slot = decode_jpeg(missing[i].1);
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
