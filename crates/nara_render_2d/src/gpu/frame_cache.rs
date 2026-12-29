use std::{collections::HashMap, hash::Hash};

/// Keep the previous submission warm, then shed idle overflow. A miss at the
/// ceiling sweeps inactive entries once, even for a burst of uncached draws.
pub(super) struct FrameCache<K, V, const SOFT: usize, const HARD: usize> {
    entries: HashMap<K, (V, u64)>,
    swept: Option<u64>,
}

impl<K, V, const SOFT: usize, const HARD: usize> Default for FrameCache<K, V, SOFT, HARD> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            swept: None,
        }
    }
}

impl<K: Eq + Hash, V, const SOFT: usize, const HARD: usize> FrameCache<K, V, SOFT, HARD> {
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&K, &V, u64) -> bool) {
        self.entries
            .retain(|key, (value, used)| keep(key, value, *used));
    }

    pub(super) fn prune(&mut self, frame: u64, ttl: u64) {
        let mut excess = self.len().saturating_sub(SOFT);
        self.retain(|_, _, used| {
            let age = frame.saturating_sub(used);
            if age > ttl || (age > 1 && excess > 0) {
                excess = excess.saturating_sub(1);
                return false;
            }
            true
        });
    }

    pub(super) fn get_mut<Q: Eq + Hash + ?Sized>(&mut self, key: &Q, frame: u64) -> Option<&mut V>
    where
        K: std::borrow::Borrow<Q>,
    {
        let (value, used) = self.entries.get_mut(key)?;
        *used = frame;
        Some(value)
    }

    pub(super) fn peek_mut(&mut self, key: &K) -> Option<&mut (V, u64)> {
        self.entries.get_mut(key)
    }

    pub(super) fn has_room(&mut self, frame: u64) -> bool {
        if self.len() == HARD && self.swept != Some(frame) {
            self.retain(|_, _, used| used == frame);
            self.swept = Some(frame);
        }
        self.len() < HARD
    }

    pub(super) fn insert(&mut self, key: K, value: V, frame: u64) {
        if self.has_room(frame) || self.entries.contains_key(&key) {
            self.entries.insert(key, (value, frame));
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/frame_cache.rs"]
mod tests;
