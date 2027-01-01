use crate::{RenderPresentationStamp, RenderTarget};
use std::{
    collections::HashMap,
    sync::{Arc, PoisonError, RwLock},
};

pub(super) struct PresentedTargets<T>(
    RwLock<HashMap<RenderTarget, Arc<T>>>,
    std::sync::atomic::AtomicU64,
);
impl<T> Default for PresentedTargets<T> {
    fn default() -> Self {
        Self(RwLock::default(), Default::default())
    }
}
impl<T> PresentedTargets<T> {
    fn recover<G>(&self, poison: PoisonError<G>) -> G {
        // The map only stores complete immutable snapshots. All callbacks and
        // destructors run outside the write lock. An interrupted prune may have
        // removed only some stale entries, so invalidate its batch marker.
        self.1.store(0, std::sync::atomic::Ordering::Relaxed);
        self.0.clear_poison();
        poison.into_inner()
    }

    pub(super) fn get(&self, target: RenderTarget) -> Option<Arc<T>> {
        self.0
            .read()
            .unwrap_or_else(|error| self.recover(error))
            .get(&target)
            .cloned()
    }
    pub(super) fn publish(
        &self,
        batch: Option<std::num::NonZeroU64>,
        target: RenderTarget,
        value: Option<T>,
        live: impl Fn(&T) -> bool,
    ) {
        // All packets stamped by a submission share one pruning pass. Manual unstamped
        // publications always prune. A racing publisher may do extra work but never removes
        // a replacement: stale entries are still compared by Arc identity below.
        let prune = batch.is_none_or(|id| {
            self.1.swap(id.get(), std::sync::atomic::Ordering::Relaxed) != id.get()
        });
        let mut candidates: Vec<_> = if prune {
            self.0
                .read()
                .unwrap_or_else(|error| self.recover(error))
                .iter()
                .filter(|(key, _)| **key != target)
                .map(|(&key, value)| (key, Arc::clone(value)))
                .collect()
        } else {
            Vec::new()
        };
        candidates.retain(|(_, value)| !live(value));
        let mut removed = Vec::with_capacity(candidates.len() + 1);
        let value = value.map(Arc::new);
        {
            let mut map = self.0.write().unwrap_or_else(|error| self.recover(error));
            for (key, stale) in &candidates {
                // A callback may have already replaced this target.
                if map
                    .get(key)
                    .is_some_and(|current| Arc::ptr_eq(current, stale))
                {
                    removed.extend(map.remove(key));
                }
            }
            removed.extend(match value {
                Some(value) => map.insert(target, value),
                None => map.remove(&target),
            });
        }
    }
    pub(super) fn invalidate(
        &self,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
        stamp_of: impl FnOnce(&T) -> RenderPresentationStamp,
    ) {
        let candidate = if let Some(stamp) = stamp {
            let Some(value) = self.get(target) else {
                return;
            };
            if stamp_of(&value) != stamp {
                return;
            }
            Some(value)
        } else {
            None
        };
        let removed = {
            let mut map = self.0.write().unwrap_or_else(|error| self.recover(error));
            if candidate
                .as_ref()
                .is_some_and(|value| map.get(&target).is_none_or(|v| !Arc::ptr_eq(v, value)))
            {
                return;
            }
            map.remove(&target)
        };
        drop(removed);
    }
    pub(super) fn clear(&self) {
        let removed =
            std::mem::take(&mut *self.0.write().unwrap_or_else(|error| self.recover(error)));
        drop(removed);
    }
}

#[test]
fn reentrant_publication_preserves_replacement_after_poison() {
    let table = PresentedTargets::default();
    let key = || RenderTarget::Image(crate::RenderImage2d::allocate_handle().unwrap());
    let (a, b) = (key(), key());
    table.publish(None, a, Some(1), |_| true);
    let _ = std::panic::catch_unwind(|| {
        let _guard = table.0.write().unwrap();
        panic!("poison");
    });
    table.publish(None, b, Some(2), |_| {
        assert_eq!(*table.get(a).unwrap(), 1);
        table.publish(None, a, Some(3), |_| true);
        false
    });
    assert_eq!(*table.get(a).unwrap(), 3);
    assert!(!table.0.is_poisoned());
    table.clear();
    assert!(table.get(b).is_none());
}

#[test]
fn batch_prunes_once_and_keeps_each_target() {
    let table = PresentedTargets::default();
    let count = std::cell::Cell::new(0);
    let batch = std::num::NonZeroU64::new(42);
    let keys: Vec<_> = (0..256)
        .map(|_| RenderTarget::Image(crate::RenderImage2d::allocate_handle().unwrap()))
        .collect();
    for (index, &key) in keys.iter().enumerate() {
        table.publish(batch, key, Some(index), |_| {
            count.set(count.get() + 1);
            true
        });
    }
    assert_eq!(count.get(), 0);
    for (index, &key) in keys.iter().enumerate() {
        assert_eq!(*table.get(key).unwrap(), index);
    }
    table.publish(std::num::NonZeroU64::new(43), keys[0], None, |_| {
        count.set(count.get() + 1);
        false
    });
    assert_eq!(count.get(), 255);
    assert!(keys.iter().all(|&k| table.get(k).is_none()));
}

#[test]
fn stamp_lookup_can_replace_the_target_during_invalidation() {
    let table = PresentedTargets::default();
    let key = RenderTarget::Image(crate::RenderImage2d::allocate_handle().unwrap());
    let stamp = RenderPresentationStamp {
        source_generation: crate::RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: None,
    };
    table.publish(None, key, Some(1), |_| true);
    table.invalidate(key, Some(stamp), |_| {
        table.publish(None, key, Some(2), |_| true);
        stamp
    });
    assert_eq!(*table.get(key).unwrap(), 2);
}
