use std::{collections::HashMap, hash::Hash};

/// Keys link the recency list directly through the table. Hits allocate nothing and neither
/// promotion nor eviction scans the resident set. Callers supply the out-of-line storage size.
pub(super) struct ByteLru<K, V> {
    entries: HashMap<K, Entry<K, V>>,
    oldest: Option<K>,
    newest: Option<K>,
    pub(super) budget: usize,
    pub(super) resident: usize,
    pub(super) evictions: u64,
}

struct Entry<K, V> {
    older: Option<K>,
    newer: Option<K>,
    bytes: usize,
    value: V,
}

impl<K: Copy + Eq + Hash, V> ByteLru<K, V> {
    pub(super) fn new(budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            oldest: None,
            newest: None,
            budget,
            resident: 0,
            evictions: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    fn unlink(&mut self, older: Option<K>, newer: Option<K>) {
        if let Some(key) = older {
            self.entries.get_mut(&key).unwrap().newer = newer;
        } else {
            self.oldest = newer;
        }
        if let Some(key) = newer {
            self.entries.get_mut(&key).unwrap().older = older;
        } else {
            self.newest = older;
        }
    }

    fn append(&mut self, key: K) {
        if let Some(previous) = self.newest.replace(key) {
            self.entries.get_mut(&previous).unwrap().newer = Some(key);
        } else {
            self.oldest = Some(key);
        }
    }

    pub(super) fn get(&mut self, key: K) -> Option<&V> {
        let entry = self.entries.get_mut(&key)?;
        if entry.newer.is_some() {
            let older = entry.older;
            let newer = entry.newer.take();
            entry.older = self.newest;
            self.unlink(older, newer);
            self.append(key);
        }
        self.peek(key)
    }

    /// Inspect a value without changing the eviction order.
    pub(super) fn peek(&self, key: K) -> Option<&V> {
        self.entries.get(&key).map(|entry| &entry.value)
    }

    pub(super) fn set_budget(&mut self, bytes: usize) {
        self.budget = bytes;
        self.trim(bytes);
    }

    fn trim(&mut self, limit: usize) {
        while self.resident > limit {
            let entry = self.entries.remove(&self.oldest.unwrap()).unwrap();
            self.unlink(entry.older, entry.newer);
            self.resident -= entry.bytes;
            self.evictions += 1;
        }
    }

    pub(super) fn entry_bytes(payload: usize) -> usize {
        payload.saturating_add(size_of::<(K, Entry<K, V>)>())
    }

    pub(super) fn insert(&mut self, key: K, value: V, payload: usize) -> bool {
        let bytes = Self::entry_bytes(payload);
        let Some(limit) = self.budget.checked_sub(bytes) else {
            return false;
        };
        if let Some(old) = self.entries.remove(&key) {
            self.unlink(old.older, old.newer);
            self.resident -= old.bytes;
        }
        self.trim(limit);
        self.entries.insert(
            key,
            Entry {
                older: self.newest,
                newer: None,
                bytes,
                value,
            },
        );
        self.append(key);
        self.resident += bytes;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peeking_at_the_oldest_entry_does_not_promote_it() {
        let mut cache = ByteLru::<u8, u8>::new(2 * size_of::<(u8, Entry<u8, u8>)>());
        assert!(cache.insert(1, 10, 0));
        assert!(cache.insert(2, 20, 0));
        assert_eq!(cache.peek(1), Some(&10));
        assert!(cache.insert(3, 30, 0));
        assert_eq!(cache.peek(1), None);
        assert_eq!(cache.peek(2), Some(&20));
    }

    #[test]
    fn mixed_sizes_refresh_replace_and_trim_in_recency_order() {
        let overhead = size_of::<(u8, Entry<u8, u8>)>();
        let unit = overhead + 64;
        let mut cache = ByteLru::<u8, u8>::new(4 * unit);
        for key in 1..=4 {
            assert!(cache.insert(key, key, 64));
        }
        assert_eq!(cache.resident, cache.budget);
        assert_eq!(cache.get(2), Some(&2));
        // Promote a middle entry and replace another entry with a larger payload.
        assert!(cache.insert(4, 9, 64 + unit));
        assert_eq!(cache.get(1), None);
        assert_eq!(cache.get(4), Some(&9));
        assert_eq!(cache.evictions, 1);
        assert!(!cache.insert(5, 5, cache.budget));
        assert!(cache.insert(6, 6, 64 + 2 * unit));
        assert_eq!(
            (cache.len(), cache.evictions, cache.resident),
            (1, 4, 3 * unit)
        );
        assert_eq!(cache.get(6), Some(&6));
        cache.set_budget(0);
        assert_eq!((cache.len(), cache.resident), (0, 0));
        cache.set_budget(unit);
        assert!(cache.insert(7, 7, 64));
        assert_eq!(cache.get(7), Some(&7));
    }
}
