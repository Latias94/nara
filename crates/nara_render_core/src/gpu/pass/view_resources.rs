use crate::{RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId};
use std::{collections::HashMap, hash::Hash};

/// Per-target resources. Recording may reuse committed scratch, but replacements stay private
/// until their exact submission succeeds. Keep temporal writes double buffered in `T`.
pub struct ViewResourceMap<K, T> {
    temporal: HashMap<RenderViewId, Vec<K>>,
    live: HashMap<K, T>,
    staged: HashMap<K, (RenderPresentationStamp, T)>,
    retired: std::collections::HashSet<K>,
    epoch: Option<crate::gpu::GpuEpoch>,
}
impl<K, T> Default for ViewResourceMap<K, T> {
    fn default() -> Self {
        Self {
            temporal: HashMap::new(),
            live: HashMap::new(),
            staged: HashMap::new(),
            retired: Default::default(),
            epoch: None,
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
    /// Cut device-local resources before reuse. The caller can clear dependent bindings
    /// when this returns true, including after abandoning a staged replacement.
    pub fn bind_epoch(&mut self, epoch: crate::gpu::GpuEpoch) -> bool {
        let changed = self.epoch != Some(epoch);
        if changed {
            self.clear();
            self.epoch = Some(epoch);
        }
        changed
    }
    pub fn prepare(
        &mut self,
        key: K,
        stamp: RenderPresentationStamp,
        reusable: impl FnOnce(&T) -> bool,
        create: impl FnOnce() -> T,
    ) -> &mut T {
        self.try_prepare(key, stamp, reusable, || {
            Ok::<_, std::convert::Infallible>(create())
        })
        .unwrap()
    }
    pub fn try_prepare<E>(
        &mut self,
        key: K,
        stamp: RenderPresentationStamp,
        reusable: impl FnOnce(&T) -> bool,
        create: impl FnOnce() -> Result<T, E>,
    ) -> Result<&mut T, E> {
        if let Some(value) = self.live.get_mut(&key)
            && reusable(value)
            && !self.retired.contains(&key)
            && !self.staged.contains_key(&key)
        {
            return Ok(value);
        }
        if self.staged.get(&key).is_none_or(|entry| entry.0 != stamp) {
            let value = create()?;
            self.staged.insert(key, (stamp, value));
        }
        Ok(&mut self.staged.get_mut(&key).unwrap().1)
    }
    /// Commit only the matching recording. A late callback cannot take a newer entry.
    pub fn finish(&mut self, key: K, stamp: RenderPresentationStamp, submitted: bool) {
        self.finish_with_retirement(key, stamp, submitted, drop);
    }
    /// Only a committed replacement retires the old resource. The callback may retain it
    /// until the corresponding queue ticket completes or invalidate cached bindings.
    pub fn finish_with_retirement(
        &mut self,
        key: K,
        stamp: RenderPresentationStamp,
        submitted: bool,
        retire: impl FnOnce(T),
    ) {
        if self.staged.get(&key).is_some_and(|entry| entry.0 == stamp)
            && let Some((_, value)) = self.staged.remove(&key)
            && submitted
        {
            self.retired.remove(&key);
            if let Some(old) = self.live.insert(key, value) {
                retire(old);
            }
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
        self.temporal.clear();
        self.staged.clear();
        self.retired.clear();
    }
    pub fn finish_retirements(&mut self, submitted: bool) {
        if submitted {
            for k in self.retired.drain() {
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
    /// Stages retirement for dead resources and destinations missing from a complete extraction.
    /// The caller reconciles the views of a surviving destination once it submits.
    pub fn begin(
        &mut self,
        scope: ViewTarget,
        frames: &[&RenderFramePacket],
        complete: bool,
        alive: impl FnMut(&mut T) -> bool,
    ) {
        self.begin_retaining(scope, frames, complete, alive, |_| false);
    }

    /// Like [`Self::begin`], while preserving cached resources for cadence-retained destinations.
    pub fn begin_retaining(
        &mut self,
        scope: ViewTarget,
        frames: &[&RenderFramePacket],
        complete: bool,
        mut alive: impl FnMut(&mut T) -> bool,
        mut retained_target: impl FnMut(RenderTarget) -> bool,
    ) {
        self.abort();
        if matches!(scope, ViewTarget::Temporal) {
            for &key in self.live.keys() {
                self.temporal.entry(key.1).or_default().push(key);
            }
        }
        let mut active = std::collections::HashSet::new();
        if complete && !self.live.is_empty() {
            active.extend(frames.iter().map(|f| scope.of(f)));
        }
        self.retired
            .extend(self.live.iter_mut().filter_map(|(&key, value)| {
                (!alive(value) || (complete && !retained_target(key.0) && !active.contains(&key.0)))
                    .then_some(key)
            }));
    }
    /// Settles this recording and returns whether it can publish view resources.
    pub fn finish_target(
        &mut self,
        scope: ViewTarget,
        frame: &RenderFramePacket,
        submitted: bool,
    ) -> bool {
        let target = scope.of(frame);
        let stamp = frame.presentation_stamp();
        // A packet for an expired registration can still settle after its image was replaced.
        // The presentation registry invalidates committed resources by their exact stamp.
        let publish = submitted
            && frame
                .image_registration()
                .is_none_or(|image| image.is_live());
        for view in frame.views() {
            let key = (target, view.id);
            self.finish(key, stamp, publish);
            if publish && matches!(scope, ViewTarget::Temporal) {
                let owners = self.temporal.entry(view.id).or_default();
                for old in owners.drain(..) {
                    if old != key {
                        self.live.remove(&old);
                    }
                }
                if self.live.contains_key(&key) {
                    owners.push(key);
                }
            }
        }
        publish
    }
}
#[cfg(test)]
#[path = "../../../tests/unit/view_resources.rs"]
mod tests;
