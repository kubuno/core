//! A byte-capped cache with least-recently-used eviction.
//!
//! Every cache of the renderer goes through it, each with its own small budget: an entry carries
//! its size, the total never stays above the cap (the oldest entries go first, down to 3/4 of the
//! cap so evictions are rare), [`Lru::evict_unused`] drops what the last frames did not use, and
//! [`Lru::clear`] gives everything back (a hidden or idle window).

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;

struct Entry<V> {
    value: V,
    bytes: usize,
    used: u64,
}

pub struct Lru<K, V> {
    map: HashMap<K, Entry<V>>,
    bytes: usize,
    cap: usize,
    tick: u64,
}

/// Bookkeeping per entry, on top of what its value declares.
const ENTRY_OVERHEAD: usize = 48;

impl<K: Hash + Eq + Clone, V> Lru<K, V> {
    pub fn new(cap: usize) -> Self {
        Self { map: HashMap::new(), bytes: 0, cap, tick: 0 }
    }

    /// The value for `key`, marked as used.
    pub fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.tick += 1;
        let tick = self.tick;
        self.map.get_mut(key).map(|e| {
            e.used = tick;
            &e.value
        })
    }

    /// Inserts `value` (`bytes` large). A value larger than the whole cap is not kept.
    pub fn insert(&mut self, key: K, value: V, bytes: usize) {
        let bytes = bytes + ENTRY_OVERHEAD;
        if bytes > self.cap {
            return;
        }
        self.tick += 1;
        if let Some(old) = self.map.insert(key, Entry { value, bytes, used: self.tick }) {
            self.bytes -= old.bytes;
        }
        self.bytes += bytes;
        if self.bytes > self.cap {
            self.shrink_to(self.cap * 3 / 4);
        }
    }

    /// Evicts the least recently used entries until at most `target` bytes are held.
    pub fn shrink_to(&mut self, target: usize) {
        if self.bytes <= target {
            return;
        }
        let mut order: Vec<(u64, K)> = self.map.iter().map(|(k, e)| (e.used, k.clone())).collect();
        order.sort_unstable_by_key(|(u, _)| *u);
        for (_, k) in order {
            if self.bytes <= target {
                break;
            }
            if let Some(e) = self.map.remove(&k) {
                self.bytes -= e.bytes;
            }
        }
        if self.map.is_empty() {
            self.map = HashMap::new();
        }
    }

    /// Drops the entries not used during the last `ticks` accesses.
    pub fn evict_unused(&mut self, ticks: u64) {
        let limit = self.tick.saturating_sub(ticks);
        let before = self.bytes;
        let mut freed = 0;
        self.map.retain(|_, e| {
            let keep = e.used >= limit;
            if !keep {
                freed += e.bytes;
            }
            keep
        });
        self.bytes = before - freed;
        if self.map.is_empty() {
            self.map = HashMap::new();
        }
    }

    /// Drops the entry for `key`, if any.
    pub fn remove<Q>(&mut self, key: &Q)
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if let Some(e) = self.map.remove(key) {
            self.bytes -= e.bytes;
        }
    }

    /// Drops everything and gives the memory back.
    pub fn clear(&mut self) {
        self.map = HashMap::new();
        self.bytes = 0;
    }

    pub fn bytes(&self) -> usize {
        self.bytes + self.map.capacity() * (std::mem::size_of::<K>() + std::mem::size_of::<Entry<V>>())
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_least_recently_used_go_first_and_the_cap_holds() {
        let mut c: Lru<u32, u32> = Lru::new(10 * (100 + ENTRY_OVERHEAD));
        for i in 0..10 {
            c.insert(i, i, 100);
        }
        // Touch 0..5, then add more: 5..10 are the oldest.
        for i in 0..5 {
            assert!(c.get(&i).is_some());
        }
        c.insert(10, 10, 100);
        assert!(c.get(&0).is_some() && c.get(&4).is_some());
        assert!(c.get(&5).is_none());
        assert!(c.bytes <= 10 * (100 + ENTRY_OVERHEAD));
        c.insert(99, 0, 1_000_000);
        assert!(c.get(&99).is_none(), "larger than the cap: not kept");
        c.clear();
        assert_eq!(c.len(), 0);
    }
}
