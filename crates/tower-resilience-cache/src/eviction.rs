//! Cache eviction policies.
//!
//! This module defines different strategies for evicting entries from the cache
//! when it reaches capacity.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::num::NonZeroUsize;

/// Eviction policy for the cache.
///
/// Determines which entry to evict when the cache reaches capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EvictionPolicy {
    /// Least Recently Used - evicts the entry that was accessed longest ago.
    ///
    /// Best for general-purpose caching where recent items are more likely
    /// to be accessed again.
    #[default]
    Lru,

    /// Least Frequently Used - evicts the entry with the lowest access count.
    ///
    /// Best for long-lived caches where consistently popular items should
    /// be retained regardless of recency.
    Lfu,

    /// First In, First Out - evicts the oldest entry regardless of access pattern.
    ///
    /// Best for time-based caching where age matters more than access patterns.
    Fifo,
}

/// Trait for cache storage implementations with different eviction policies.
pub(crate) trait EvictionStore<K, V>: Send {
    /// Gets a value from the cache.
    fn get(&mut self, key: &K) -> Option<&V>;

    /// Inserts a value into the cache.
    /// Returns the evicted entry if the cache was full.
    fn insert(&mut self, key: K, value: V) -> Option<(K, V)>;

    /// Removes a specific key from the cache.
    fn remove(&mut self, key: &K) -> Option<V>;

    /// Returns the current number of entries.
    fn len(&self) -> usize;

    /// Clears all entries.
    fn clear(&mut self);

    /// Returns true if the cache is empty.
    #[allow(dead_code)]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// LRU (Least Recently Used) cache storage.
pub(crate) struct LruStore<K, V> {
    cache: lru::LruCache<K, V>,
}

impl<K: Hash + Eq, V> LruStore<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity).unwrap_or(NonZeroUsize::new(100).unwrap());
        Self {
            cache: lru::LruCache::new(cap),
        }
    }
}

impl<K: Hash + Eq + Send, V: Send> EvictionStore<K, V> for LruStore<K, V> {
    fn get(&mut self, key: &K) -> Option<&V> {
        self.cache.get(key)
    }

    fn insert(&mut self, key: K, value: V) -> Option<(K, V)> {
        self.cache.push(key, value)
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        self.cache.pop(key)
    }

    fn len(&self) -> usize {
        self.cache.len()
    }

    fn clear(&mut self) {
        self.cache.clear();
    }
}

/// Entry in the LFU store.
struct LfuEntry<V> {
    value: V,
    /// Number of accesses, starting at 1 on insert.
    frequency: usize,
    /// Insertion sequence number, unique per entry.
    seq: u64,
}

/// LFU (Least Frequently Used) cache storage.
///
/// Among entries with the same access count, the oldest one is evicted first.
pub(crate) struct LfuStore<K, V> {
    data: HashMap<K, LfuEntry<V>>,
    /// Keys ordered by `(frequency, seq)`; the first one is evicted next.
    order: BTreeMap<(usize, u64), K>,
    next_seq: u64,
    capacity: usize,
}

impl<K: Hash + Eq + Clone, V> LfuStore<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            data: HashMap::with_capacity(capacity),
            order: BTreeMap::new(),
            next_seq: 0,
            capacity: capacity.max(1),
        }
    }

    /// Counts one more access for `entry` and moves it in the eviction order.
    fn touch(order: &mut BTreeMap<(usize, u64), K>, entry: &mut LfuEntry<V>) {
        if let Some(key) = order.remove(&(entry.frequency, entry.seq)) {
            entry.frequency = entry.frequency.saturating_add(1);
            order.insert((entry.frequency, entry.seq), key);
        }
    }
}

impl<K: Hash + Eq + Clone + Send, V: Send> EvictionStore<K, V> for LfuStore<K, V> {
    fn get(&mut self, key: &K) -> Option<&V> {
        let entry = self.data.get_mut(key)?;
        Self::touch(&mut self.order, entry);
        Some(&entry.value)
    }

    fn insert(&mut self, key: K, value: V) -> Option<(K, V)> {
        // If key exists, update it
        if let Some(entry) = self.data.get_mut(&key) {
            let old_value = std::mem::replace(&mut entry.value, value);
            Self::touch(&mut self.order, entry);
            return Some((key, old_value));
        }

        // If at capacity, evict LFU item
        let evicted = if self.data.len() >= self.capacity {
            self.order.pop_first().and_then(|(_, lfu_key)| {
                let entry = self.data.remove(&lfu_key)?;
                Some((lfu_key, entry.value))
            })
        } else {
            None
        };

        // Insert new item
        let seq = self.next_seq;
        self.next_seq += 1;
        self.order.insert((1, seq), key.clone());
        self.data.insert(
            key,
            LfuEntry {
                value,
                frequency: 1,
                seq,
            },
        );

        evicted
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        let entry = self.data.remove(key)?;
        self.order.remove(&(entry.frequency, entry.seq));
        Some(entry.value)
    }

    fn len(&self) -> usize {
        self.data.len()
    }

    fn clear(&mut self) {
        self.data.clear();
        self.order.clear();
    }
}

/// FIFO (First In, First Out) cache storage.
///
/// Backed by an LRU list that is never reordered on access, so its oldest
/// entry is always the first one inserted.
pub(crate) struct FifoStore<K, V> {
    cache: lru::LruCache<K, V>,
}

impl<K: Hash + Eq + Clone, V> FifoStore<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity).unwrap_or(NonZeroUsize::MIN);
        Self {
            cache: lru::LruCache::new(cap),
        }
    }
}

impl<K: Hash + Eq + Clone + Send, V: Send> EvictionStore<K, V> for FifoStore<K, V> {
    fn get(&mut self, key: &K) -> Option<&V> {
        self.cache.peek(key)
    }

    fn insert(&mut self, key: K, value: V) -> Option<(K, V)> {
        // If key exists, update it without changing order
        if let Some(existing) = self.cache.peek_mut(&key) {
            let old_value = std::mem::replace(existing, value);
            return Some((key, old_value));
        }

        // If at capacity, this evicts the oldest (first) item
        self.cache.push(key, value)
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        self.cache.pop(key)
    }

    fn len(&self) -> usize {
        self.cache.len()
    }

    fn clear(&mut self) {
        self.cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lru_eviction() {
        let mut store = LruStore::new(2);

        store.insert("a", 1);
        store.insert("b", 2);

        // Access "a" to make it more recent
        assert_eq!(store.get(&"a"), Some(&1));

        // Insert "c", should evict "b" (least recently used)
        let evicted = store.insert("c", 3);
        assert_eq!(evicted, Some(("b", 2)));

        assert_eq!(store.get(&"a"), Some(&1));
        assert_eq!(store.get(&"b"), None);
        assert_eq!(store.get(&"c"), Some(&3));
    }

    #[test]
    fn test_lfu_eviction() {
        let mut store = LfuStore::new(2);

        store.insert("a", 1);
        store.insert("b", 2);

        // Access "a" multiple times
        store.get(&"a");
        store.get(&"a");
        store.get(&"a");

        // Access "b" once
        store.get(&"b");

        // Insert "c", should evict "b" (least frequently used)
        let evicted = store.insert("c", 3);
        assert_eq!(evicted.map(|(k, _)| k), Some("b"));

        assert_eq!(store.get(&"a"), Some(&1));
        assert_eq!(store.get(&"b"), None);
        assert_eq!(store.get(&"c"), Some(&3));
    }

    #[test]
    fn test_fifo_eviction() {
        let mut store = FifoStore::new(2);

        store.insert("a", 1);
        store.insert("b", 2);

        // Access "b" multiple times (shouldn't matter for FIFO)
        store.get(&"b");
        store.get(&"b");

        // Insert "c", should evict "a" (first in)
        let evicted = store.insert("c", 3);
        assert_eq!(evicted, Some(("a", 1)));

        assert_eq!(store.get(&"a"), None);
        assert_eq!(store.get(&"b"), Some(&2));
        assert_eq!(store.get(&"c"), Some(&3));
    }

    #[test]
    fn test_lfu_ties_evict_oldest_and_remove_keeps_order() {
        let mut store = LfuStore::new(3);

        store.insert("a", 1);
        store.insert("b", 2);
        store.insert("c", 3);
        store.get(&"a");

        // "b" and "c" are tied; "b" is older
        assert_eq!(store.insert("d", 4), Some(("b", 2)));

        // Removing "c" leaves "d" as the least frequently used
        assert_eq!(store.remove(&"c"), Some(3));
        assert_eq!(store.len(), 2);
        store.insert("e", 5);
        assert_eq!(store.insert("f", 6), Some(("d", 4)));
        assert_eq!(store.len(), 3);

        // Updating a key counts as an access
        assert_eq!(store.insert("e", 50), Some(("e", 5)));
        assert_eq!(store.insert("g", 7), Some(("f", 6)));
        assert_eq!(store.get(&"e"), Some(&50));
    }

    #[test]
    fn test_fifo_remove_and_update_keep_insertion_order() {
        let mut store = FifoStore::new(3);

        store.insert("a", 1);
        store.insert("b", 2);
        store.insert("c", 3);

        // Updating "a" does not move it to the back
        assert_eq!(store.insert("a", 10), Some(("a", 1)));
        assert_eq!(store.len(), 3);

        assert_eq!(store.remove(&"b"), Some(2));
        assert_eq!(store.remove(&"b"), None);
        assert_eq!(store.len(), 2);

        store.insert("d", 4);
        assert_eq!(store.insert("e", 5), Some(("a", 10)));
        assert_eq!(store.insert("f", 6), Some(("c", 3)));
        assert_eq!(store.get(&"d"), Some(&4));
    }

    #[test]
    fn test_eviction_policy_default() {
        assert_eq!(EvictionPolicy::default(), EvictionPolicy::Lru);
    }
}
