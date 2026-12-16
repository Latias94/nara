use std::{collections::HashMap, hash::Hash};

const STAGING_FLOOR: usize = 16_384;
const SHRINK_FRAMES: u8 = 64;

/// Accumulate peak demand across targets, then age the allocation once per frame.
#[derive(Default)]
pub(crate) struct Usage {
    peak: usize,
    low_frames: u8,
}

impl Usage {
    pub(crate) fn observe(&mut self, len: usize) {
        self.peak = self.peak.max(len);
    }

    pub(crate) fn finish(&mut self, capacity: usize, floor: usize) -> Option<usize> {
        let peak = std::mem::take(&mut self.peak);
        if capacity <= floor || peak.saturating_mul(4) >= capacity {
            self.low_frames = 0;
            return None;
        }
        self.low_frames += 1;
        if self.low_frames == SHRINK_FRAMES {
            self.low_frames = 0;
            Some(peak.next_power_of_two().max(floor))
        } else {
            None
        }
    }

    pub(crate) fn trim_vec<T>(&mut self, values: &mut Vec<T>) {
        self.observe(values.len());
        if let Some(target) = self.finish(values.capacity(), STAGING_FLOOR) {
            values.shrink_to(target);
        }
    }

    pub(crate) fn trim_map<K: Eq + Hash, V>(&mut self, values: &mut HashMap<K, V>) {
        self.observe(values.len());
        if let Some(target) = self.finish(values.capacity(), STAGING_FLOOR) {
            values.shrink_to(target);
        }
    }
}
