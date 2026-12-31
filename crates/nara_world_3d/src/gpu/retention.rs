//! Cache lifetimes are measured in successfully submitted batches, never render attempts.
use nara_render_core::gpu::{GpuByteBudget, GpuEpoch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuRetentionPolicy {
    /// Number of consecutive low-demand batches to tolerate before reallocating.
    pub shrink_grace_submissions: u64,
    /// Number of complete unused batches after which a resource can be evicted.
    pub evict_idle_submissions: u64,
}
impl GpuRetentionPolicy {
    // Three seconds at 60 Hz keeps blades warm through cuts and pans.
    pub const FOLIAGE: Self = Self::new(180, 180);
    pub(crate) const TRANSIENT: Self = Self::new(60, 60);
    pub(crate) const TERRAIN: Self = Self::new(60, 2);
    const fn new(shrink_grace_submissions: u64, evict_idle_submissions: u64) -> Self {
        Self {
            shrink_grace_submissions,
            evict_idle_submissions,
        }
    }
    pub(crate) fn expired(self, now: u64, last: u64) -> bool {
        now.saturating_sub(last) >= self.evict_idle_submissions
    }
}

#[derive(Default)]
pub(crate) struct RetentionClock {
    committed: u64,
    pending: bool,
}
impl RetentionClock {
    pub(crate) fn begin(&mut self) -> u64 {
        self.pending = true;
        self.committed.saturating_add(1)
    }
    pub(crate) fn settle(&mut self, submitted: bool) -> Option<u64> {
        if !std::mem::take(&mut self.pending) || !submitted {
            return None;
        }
        self.committed = self.committed.saturating_add(1);
        Some(self.committed)
    }
}
#[derive(Default)]
pub(crate) struct LastUse {
    committed: u64,
    touched: bool,
}
impl LastUse {
    pub(crate) fn touch(&mut self) {
        self.touched = true;
    }
    pub(crate) fn retain(&mut self, now: Option<u64>, policy: GpuRetentionPolicy) -> bool {
        let touched = std::mem::take(&mut self.touched);
        let Some(now) = now else { return true };
        if touched {
            self.committed = now;
        }
        !policy.expired(now, self.committed)
    }
}
#[derive(Default)]
pub(crate) struct ShrinkTracker {
    low: u64,
    peak: u32,
    pending: Option<u32>,
}
impl ShrinkTracker {
    pub(crate) fn request(
        &mut self,
        resident: u32,
        demand: u32,
        policy: GpuRetentionPolicy,
    ) -> Option<u32> {
        let demand = self.pending.unwrap_or(0).max(demand);
        self.pending = Some(demand);
        if demand > resident {
            return Some(demand);
        }
        (demand <= resident / 2 && self.low >= policy.shrink_grace_submissions)
            .then(|| self.peak.max(demand))
    }
    pub(crate) fn settle(&mut self, submitted: bool, resident: u32) {
        let demand = self.pending.take();
        if !submitted {
            return;
        }
        if let Some(demand) = demand.filter(|d| *d <= resident / 2) {
            self.low = self.low.saturating_add(1);
            self.peak = self.peak.max(demand);
        } else {
            *self = Self::default();
        }
    }
}
/// Gather the largest request across views and release oversized scratch only
/// between submissions. A busy sibling view cancels the entire low-demand run.
#[derive(Default)]
pub(crate) struct BufferDemand {
    peak: u64,
    low: u64,
}
impl BufferDemand {
    pub(crate) fn observe(&mut self, bytes: u64) {
        self.peak = self.peak.max(bytes);
    }
    pub(crate) fn release(
        &mut self,
        submitted: bool,
        capacity: u64,
        policy: GpuRetentionPolicy,
    ) -> bool {
        let peak = std::mem::take(&mut self.peak);
        if !submitted {
            return false;
        }
        if capacity == 0 || peak > capacity / 2 {
            self.low = 0;
            return false;
        }
        self.low += 1;
        if self.low >= policy.shrink_grace_submissions {
            self.low = 0;
            true
        } else {
            false
        }
    }
}
#[test]
fn scratch_tracks_peak_across_views_and_ignores_aborts() {
    let mut demand = BufferDemand::default();
    let policy = GpuRetentionPolicy::new(2, 2);
    demand.observe(3);
    assert!(!demand.release(true, 8, policy));
    demand.observe(7);
    demand.observe(1);
    assert!(!demand.release(true, 8, policy));
    assert!(!demand.release(true, 8, policy));
    assert!(!demand.release(false, 8, policy));
    assert!(demand.release(true, 8, policy));
}
/// Outstanding queue work continues to own charges after a same-device cache flush.
#[derive(Default)]
pub(crate) struct EpochBudget(Option<(GpuEpoch, GpuByteBudget)>);
impl EpochBudget {
    pub(crate) fn park(&mut self, epoch: GpuEpoch, budget: GpuByteBudget) {
        self.0 = Some((epoch, budget));
    }
    pub(crate) fn outstanding(&self) -> u64 {
        self.0.as_ref().map_or(0, |(_, b)| b.used())
    }
    pub(crate) fn resume(&mut self, epoch: GpuEpoch, limit: u64) -> GpuByteBudget {
        let mut budget = self
            .0
            .take()
            .filter(|(e, _)| *e == epoch)
            .map_or_else(|| GpuByteBudget::new(limit), |(_, b)| b);
        budget.set_limit(limit);
        budget
    }

    pub(crate) fn get(&mut self, epoch: GpuEpoch, limit: u64) -> &GpuByteBudget {
        if self.0.as_ref().is_none_or(|(e, _)| *e != epoch) {
            self.0 = Some((epoch, GpuByteBudget::new(limit)));
        }
        let (_, budget) = self.0.as_mut().unwrap();
        budget.set_limit(limit);
        budget
    }
}
/// Dormant scopes retain allocations but cannot plan, publish, or dispatch fields.
pub(crate) struct DormantScopes<T> {
    entries: std::collections::BTreeMap<nara_render_3d::WorldFieldScope, (u64, Option<T>)>,
    clock: RetentionClock,
}
impl<T> Default for DormantScopes<T> {
    fn default() -> Self {
        Self {
            entries: Default::default(),
            clock: Default::default(),
        }
    }
}
impl<T: Default> DormantScopes<T> {
    pub(crate) fn begin(
        &mut self,
        active: &mut std::collections::BTreeMap<nara_render_3d::WorldFieldScope, T>,
    ) {
        self.clock.begin();
        for (key, state) in std::mem::take(active) {
            self.entries.entry(key).or_default().1 = Some(state);
        }
    }
    pub(crate) fn activate(&mut self, key: nara_render_3d::WorldFieldScope) -> T {
        // A vacant payload is checked out for this submission. Keep its last
        // committed age until settlement, even when recording is retried.
        self.entries
            .entry(key)
            .or_default()
            .1
            .take()
            .unwrap_or_default()
    }
    pub(crate) fn finish(&mut self, submitted: bool) {
        if let Some(now) = self.clock.settle(submitted) {
            self.entries.retain(|_, (last, payload)| {
                if payload.is_none() {
                    *last = now;
                }
                !GpuRetentionPolicy::TRANSIENT.expired(now, *last)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aborted_scope_revival_does_not_refresh_idle_age() {
        let mut active = std::collections::BTreeMap::new();
        let mut dormant = DormantScopes::<usize>::default();
        let key = nara_render_3d::WorldFieldScope::default();
        dormant.begin(&mut active);
        active.insert(key, dormant.activate(key) + 7);
        dormant.finish(true);
        for _ in 1..GpuRetentionPolicy::TRANSIENT.evict_idle_submissions {
            dormant.begin(&mut active);
            dormant.finish(true);
        }
        dormant.begin(&mut active);
        let saved = dormant.activate(key);
        assert_eq!(saved, 7);
        active.insert(key, saved);
        dormant.finish(false);
        dormant.begin(&mut active);
        dormant.finish(true);
        assert_eq!(dormant.activate(key), 0);
    }
    const POLICY: GpuRetentionPolicy = GpuRetentionPolicy::FOLIAGE;
    #[test]
    fn rebound_and_aborted_attempts_do_not_accelerate_shrink() {
        let mut tracker = ShrinkTracker::default();
        for i in 0..180 {
            assert_eq!(
                tracker.request(128, if i == 60 { 48 } else { 16 }, POLICY),
                None
            );
            tracker.settle(true, 128);
        }
        assert_eq!(tracker.request(128, 8, POLICY), Some(48));
        tracker.settle(false, 128);
        assert_eq!(tracker.request(128, 96, POLICY), None);
        tracker.settle(true, 128);
        for _ in 0..180 {
            assert_eq!(tracker.request(128, 32, POLICY), None);
            tracker.settle(false, 128);
            assert_eq!(tracker.request(128, 16, POLICY), None);
            tracker.settle(true, 128);
        }
        assert_eq!(tracker.request(128, 16, POLICY), Some(16));
    }
    #[test]
    fn idle_expiration_counts_commits_once_per_batch() {
        let mut clock = RetentionClock::default();
        let mut usage = LastUse::default();
        for i in 1..=180 {
            assert_eq!(clock.begin(), i);
            assert_eq!(clock.begin(), i);
            usage.touch();
            assert!(usage.retain(clock.settle(false), POLICY));
            clock.begin();
            assert_eq!(usage.retain(clock.settle(true), POLICY), i < 180);
            assert_eq!(clock.settle(true), None);
        }
    }
}
