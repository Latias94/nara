use crate::{RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId};
use std::{collections::HashMap, hash::Hash};

/// Per-target resources. Recording may reuse committed scratch, but replacements stay private
/// until their exact submission succeeds. Keep temporal writes double buffered in `T`.
pub struct ViewResourceMap<K, T> {
    live: HashMap<K, T>,
    staged: HashMap<K, (RenderPresentationStamp, T)>,
    retired: Vec<K>,
}
impl<K, T> Default for ViewResourceMap<K, T> {
    fn default() -> Self {
        Self {
            live: HashMap::new(),
            staged: HashMap::new(),
            retired: Vec::new(),
        }
    }
}
impl<K, T> std::ops::Deref for ViewResourceMap<K, T> {
    type Target = HashMap<K, T>;
    fn deref(&self) -> &Self::Target {
        &self.live
    }
}
impl<K: Copy + Eq + Hash, T> ViewResourceMap<K, T> {
    pub fn prepare(
        &mut self,
        key: K,
        stamp: RenderPresentationStamp,
        reusable: impl FnOnce(&T) -> bool,
        create: impl FnOnce() -> T,
    ) -> &mut T {
        if let Some(value) = self.live.get_mut(&key)
            && reusable(value)
            && !self.retired.contains(&key)
            && !self.staged.contains_key(&key)
        {
            return value;
        }
        if self.staged.get(&key).is_some_and(|entry| entry.0 != stamp) {
            self.staged.remove(&key);
        }
        &mut self
            .staged
            .entry(key)
            .or_insert_with(|| (stamp, create()))
            .1
    }
    /// Commit only the matching recording. A late callback cannot take a newer entry.
    pub fn finish(&mut self, key: K, stamp: RenderPresentationStamp, submitted: bool) {
        if self.staged.get(&key).is_some_and(|entry| entry.0 == stamp)
            && let Some((_, value)) = self.staged.remove(&key)
            && submitted
        {
            self.live.insert(key, value);
        }
    }
    pub fn recording(&self, key: &K) -> Option<&T> {
        self.staged
            .get(key)
            .map(|v| &v.1)
            .or_else(|| self.live.get(key))
    }
    pub fn get_mut(&mut self, key: &K) -> Option<&mut T> {
        self.staged
            .get_mut(key)
            .map(|v| &mut v.1)
            .or_else(|| self.live.get_mut(key))
    }
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.live.values_mut()
    }
    pub fn retain(&mut self, keep: impl FnMut(&K, &mut T) -> bool) {
        self.live.retain(keep);
    }
    pub fn clear(&mut self) {
        self.abort();
        self.live.clear();
    }
    pub fn abort(&mut self) {
        self.staged.clear();
        self.retired.clear();
    }
    pub fn finish_retirements(&mut self, submitted: bool) {
        if submitted {
            for k in self.retired.drain(..) {
                self.live.remove(&k);
            }
        } else {
            self.abort();
        }
    }
}
/// Key space for per-view resources. Adapted window frames can use three distinct keys.
#[derive(Clone, Copy)]
pub enum ViewTarget {
    /// Destination requested by the camera before adaptation.
    Logical,
    /// Actual output receiving the draw statistics and invalidation callbacks.
    Output,
    /// Resolved source window (or image) owning the camera history.
    Temporal,
}
impl ViewTarget {
    pub fn of(self, f: &RenderFramePacket) -> RenderTarget {
        match self {
            Self::Logical => f.logical_target(),
            Self::Output => f.target().logical_id(),
            Self::Temporal => f.temporal_target(),
        }
    }
}
impl<T> ViewResourceMap<(RenderTarget, RenderViewId), T> {
    pub fn begin(
        &mut self,
        scope: ViewTarget,
        frames: &[&RenderFramePacket],
        complete: bool,
        mut alive: impl FnMut(&mut T) -> bool,
    ) {
        self.abort();
        self.retired
            .extend(self.live.iter_mut().filter_map(|(&key, value)| {
                (!alive(value)
                    || complete
                        && !frames.iter().any(|f| {
                            scope.of(f) == key.0 && f.views().iter().any(|v| v.id == key.1)
                        }))
                .then_some(key)
            }));
    }
    pub fn finish_target(&mut self, scope: ViewTarget, frame: &RenderFramePacket, submitted: bool) {
        let target = scope.of(frame);
        let stamp = frame.presentation_stamp();
        let retired = frame
            .image_registration()
            .is_some_and(|image| !image.is_live());
        // Only complete extraction decides whether an absent view has disappeared.
        if submitted && retired {
            self.live.retain(|&(t, _), _| t != target);
        } else if submitted && matches!(scope, ViewTarget::Temporal) {
            self.live
                .retain(|&(t, id), _| t == target || !frame.views().iter().any(|v| v.id == id));
        }
        for view in frame.views() {
            self.finish((target, view.id), stamp, submitted && !retired);
        }
    }
}
#[cfg(test)]
#[path = "../../../tests/unit/view_resources.rs"]
mod tests;
