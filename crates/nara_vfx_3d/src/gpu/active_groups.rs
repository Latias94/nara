use std::collections::HashMap;

const CACHE_FRAMES: u64 = 3;
pub(super) const MAX_GROUPS: usize = 8_192;

// Preserve a large working set across consecutive submissions without rebuilding it.
pub(super) struct ActiveGroups<K, V, const SOFT: usize> {
    pub(super) entries: HashMap<K, (V, u64)>,
    full_at: Option<u64>,
}

impl<K: Eq + std::hash::Hash, V: Clone, const SOFT: usize> ActiveGroups<K, V, SOFT> {
    pub(super) fn new() -> Self {
        Self {
            entries: HashMap::new(),
            full_at: None,
        }
    }

    pub(super) fn begin_frame(&mut self, frame: u64) {
        let mut excess = self.entries.len().saturating_sub(SOFT);
        self.entries.retain(|_, (_, used)| {
            let age = frame.saturating_sub(*used);
            if age > CACHE_FRAMES || (age > 1 && excess > 0) {
                excess = excess.saturating_sub(1);
                return false;
            }
            true
        });
    }

    pub(super) fn get(&mut self, key: &K, frame: u64, create: impl FnOnce() -> V) -> V
    where
        K: Clone,
    {
        if let Some((group, used)) = self.entries.get_mut(key) {
            *used = frame;
            return group.clone();
        }
        let group = create();
        if self.entries.len() == MAX_GROUPS && self.full_at != Some(frame) {
            self.entries.retain(|_, (_, used)| *used == frame);
            self.full_at = Some(frame);
        }
        if self.entries.len() < MAX_GROUPS {
            self.entries.insert(key.clone(), (group.clone(), frame));
        }
        group
    }
}
