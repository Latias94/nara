/// Result for one distinct pipeline key. Only validated pipelines are resident.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsoPrewarmOutcome {
    Resident {
        cache_hit: bool,
    },
    /// Missing an input. Retry only in a future cold-dispatch slot.
    WaitingAssets,
    /// Already dispatched. Poll validation without creating another pipeline.
    Pending,
    Failed,
    Unsupported,
}

/// Snapshot of one prewarm inventory. Pending includes queued keys, validation and missing assets.
/// Compiled counts newly resident keys, including validation completed in a later slice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PsoPrewarmReport {
    pub planned: usize,
    pub resident: usize,
    pub pending: usize,
    pub queued: usize,
    pub validating: usize,
    pub waiting_assets: usize,
    /// Cold attempts and terminal transitions in the latest scheduler step.
    pub dispatched: usize,
    pub settled: usize,
    /// Unfinished work required before recording. A drawable fallback can unblock startup.
    pub blocking: usize,
    pub failed: usize,
    pub unsupported: usize,
    pub cache_hits: usize,
    pub compiled: usize,
    pub elapsed_ms: u64,
}

impl PsoPrewarmReport {
    pub fn wait_for_asset(&mut self) {
        self.record(PsoPrewarmOutcome::WaitingAssets, 1);
    }

    pub fn enqueue(&mut self, count: usize) {
        self.queued += count;
        self.planned += count;
        self.pending += count;
        self.blocking += count;
    }

    /// Add disjoint keys after deduplication by the owning pipeline cache.
    pub fn record(&mut self, outcome: PsoPrewarmOutcome, count: usize) {
        self.planned += count;
        match outcome {
            PsoPrewarmOutcome::Resident { cache_hit } => {
                self.resident += count;
                if cache_hit {
                    self.cache_hits += count;
                } else {
                    self.compiled += count;
                }
            }
            PsoPrewarmOutcome::WaitingAssets => {
                self.pending += count;
                self.waiting_assets += count;
            }
            PsoPrewarmOutcome::Pending => {
                self.pending += count;
                self.validating += count;
                self.blocking += count;
            }
            PsoPrewarmOutcome::Failed => self.failed += count,
            PsoPrewarmOutcome::Unsupported => self.unsupported += count,
        }
    }
}

/// Budgeted, epoch-local work after the renderer has deduplicated the concrete pipeline keys.
/// A deferred validation is polled at most once per step and retains its original cache provenance.
pub struct PsoPrewarmQueue<K> {
    queued: std::collections::VecDeque<K>,
    waiting: Vec<K>,
    validating: Vec<K>,
    settled: PsoPrewarmReport,
    started: Option<nara_app::profiling::TraceInstant>,
}

impl<K> Default for PsoPrewarmQueue<K> {
    fn default() -> Self {
        Self {
            queued: Default::default(),
            waiting: Vec::new(),
            validating: Vec::new(),
            settled: Default::default(),
            started: None,
        }
    }
}

impl<K> PsoPrewarmQueue<K> {
    pub fn begin(&mut self) -> &mut std::collections::VecDeque<K> {
        self.started
            .get_or_insert_with(nara_app::profiling::TraceInstant::now);
        &mut self.queued
    }

    /// Replace one previously settled resident after its device cache entry was evicted.
    pub fn requeue_resident(&mut self, key: K, cache_hit: bool) {
        self.settled.planned -= 1;
        self.settled.resident -= 1;
        if cache_hit {
            self.settled.cache_hits -= 1;
        } else {
            self.settled.compiled -= 1;
        }
        self.begin().push_back(key);
    }

    /// Keys still waiting for dispatch or validation, excluding settled history.
    pub fn pending(&self) -> impl Iterator<Item = &K> {
        self.queued
            .iter()
            .chain(&self.validating)
            .chain(&self.waiting)
    }

    pub fn is_idle(&self) -> bool {
        self.queued.is_empty() && self.validating.is_empty() && self.waiting.is_empty()
    }

    pub fn step(
        &mut self,
        budget: Option<usize>,
        mut attempt: impl FnMut(&K) -> PsoPrewarmOutcome,
    ) -> PsoPrewarmReport {
        self.step_phased(budget, |key, _| attempt(key))
    }

    /// Validation remains pollable at zero budget. Only cold work may create a PSO.
    pub fn step_phased(
        &mut self,
        budget: Option<usize>,
        mut attempt: impl FnMut(&K, bool) -> PsoPrewarmOutcome,
    ) -> PsoPrewarmReport {
        self.step_retryable(budget, |key, cold| Some(attempt(key, cold)))
    }

    /// A cold attempt returning None could not enter the worker queue. Keep it cold
    /// and stop this slice so a saturated worker cannot cause a busy loop.
    pub fn step_retryable(
        &mut self,
        budget: Option<usize>,
        mut attempt: impl FnMut(&K, bool) -> Option<PsoPrewarmOutcome>,
    ) -> PsoPrewarmReport {
        use PsoPrewarmOutcome::*;
        let before = self.settled.planned;
        let mut dispatched = 0;
        if budget != Some(0) {
            self.queued.extend(self.waiting.drain(..));
        }
        let mut index = 0;
        while index < self.validating.len() {
            let outcome = attempt(&self.validating[index], false).unwrap_or(Pending);
            if outcome == Pending {
                index += 1;
                continue;
            }
            let key = self.validating.swap_remove(index);
            match outcome {
                WaitingAssets => self.waiting.push(key),
                Resident { .. } => self.settled.record(Resident { cache_hit: false }, 1),
                other => self.settled.record(other, 1),
            }
        }
        let mut remaining = budget.unwrap_or(usize::MAX);
        while remaining > 0
            && let Some(key) = self.queued.pop_front()
        {
            let Some(outcome) = attempt(&key, true) else {
                self.queued.push_front(key);
                break;
            };
            if outcome == WaitingAssets {
                self.waiting.push(key);
                continue;
            }
            if !matches!(outcome, Resident { cache_hit: true } | Unsupported) {
                remaining -= 1;
                dispatched += 1;
            }
            if outcome == Pending {
                self.validating.push(key);
            } else {
                self.settled.record(outcome, 1);
            }
        }
        let mut report = self.settled;
        report.dispatched = dispatched;
        report.settled = report.planned - before;
        report.record(WaitingAssets, self.waiting.len());
        report.record(Pending, self.validating.len());
        report.enqueue(self.queued.len());
        if let Some(started) = self.started {
            report.elapsed_ms += started.elapsed().as_millis() as u64;
            if self.is_idle() {
                self.settled.elapsed_ms = report.elapsed_ms;
                self.started = None;
            }
        }
        report
    }
}

/// Dispatch can advance without changing residency.
pub(super) fn run_slice<E>(
    budget: super::PrewarmBudget<'_>,
    mut step: impl FnMut() -> Result<Option<PsoPrewarmReport>, E>,
) -> Result<Option<PsoPrewarmReport>, E> {
    let mut progress = None;
    for _ in 0..budget.max_steps.max(1) {
        let Some(state) = step()? else {
            return Ok(None);
        };
        progress = Some(state);
        if state.blocking == 0
            || state.queued == 0
            || (state.dispatched == 0 && state.settled == 0)
            || (budget.expired)()
        {
            break;
        }
    }
    Ok(progress)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturated_worker_stays_cold_then_settles_without_an_extra_slice() {
        let mut queue = PsoPrewarmQueue::default();
        queue.begin().push_back(1);
        let busy = queue.step_retryable(Some(1), |_, cold| {
            assert!(cold);
            None
        });
        assert_eq!(
            (busy.queued, busy.validating, busy.failed, busy.dispatched),
            (1, 0, 0, 0)
        );
        let dispatch = queue.step_phased(Some(1), |_, cold| {
            assert!(cold);
            PsoPrewarmOutcome::Pending
        });
        assert_eq!(dispatch.validating, 1);
        let ready = queue.step_phased(Some(0), |_, cold| {
            assert!(!cold);
            PsoPrewarmOutcome::Resident { cache_hit: false }
        });
        assert_eq!((ready.blocking, ready.resident, ready.failed), (0, 1, 0));
    }
    #[test]
    fn assets_retry_once_per_slice_and_validation_only_polls() {
        use PsoPrewarmOutcome::*;
        let mut q = PsoPrewarmQueue::default();
        q.begin().extend([1, 2]);
        let report = q.step_phased(Some(1), |k, cold| {
            assert!(cold);
            if *k == 1 { WaitingAssets } else { Pending }
        });
        assert_eq!(
            (report.waiting_assets, report.validating, report.dispatched),
            (1, 1, 1)
        );
        let report = q.step_phased(Some(0), |k, cold| {
            assert_eq!((*k, cold), (2, false));
            Resident { cache_hit: false }
        });
        assert_eq!(
            (report.waiting_assets, report.validating, report.dispatched),
            (1, 0, 0)
        );
        let report = q.step_phased(None, |_, _| WaitingAssets);
        assert_eq!(
            (report.pending, report.blocking, report.dispatched),
            (1, 0, 0)
        );
        let report = q.step_phased(Some(1), |k, cold| {
            assert_eq!((*k, cold), (1, true));
            Resident { cache_hit: false }
        });
        assert_eq!((report.pending, report.compiled), (0, 2));
        assert!(q.is_idle());
    }

    #[test]
    fn prewarm_slice_dispatches_pending_work_without_spinning_or_charging_hits() {
        use PsoPrewarmOutcome::*;
        for (limit, expected) in [(3, 3), (20, 16)] {
            let mut queue = PsoPrewarmQueue::default();
            queue.begin().extend(0..32);
            let calls = std::cell::Cell::new(0);
            let state = run_slice(
                super::super::PrewarmBudget {
                    max_steps: 16,
                    expired: &mut || calls.get() >= limit,
                },
                || {
                    calls.set(calls.get() + 1);
                    Ok::<_, ()>(Some(queue.step(Some(1), |k| {
                        if *k < 16 {
                            Resident { cache_hit: true }
                        } else {
                            Pending
                        }
                    })))
                },
            )
            .unwrap()
            .unwrap();
            assert_eq!(calls.get(), expected);
            assert_eq!(
                (state.cache_hits, state.validating, state.queued),
                (16, expected, 16 - expected)
            );
            assert_eq!(
                (state.resident, state.blocking, state.pending),
                (16, 16, 16)
            );
        }
        let mut queue = PsoPrewarmQueue::default();
        queue.begin().extend(0..24);
        let hits = queue.step(Some(1), |_| Resident { cache_hit: true });
        assert_eq!((hits.settled, hits.dispatched, hits.blocking), (24, 0, 0));
        queue.begin().push_back(24);
        let mut polls = 0;
        let mut state = run_slice(
            super::super::PrewarmBudget {
                max_steps: 16,
                expired: &mut || false,
            },
            || {
                polls += 1;
                Ok::<_, ()>(Some(queue.step(Some(1), |_| Pending)))
            },
        )
        .unwrap()
        .unwrap();
        state.wait_for_asset();
        assert_eq!(
            (
                polls,
                state.queued,
                state.validating,
                state.waiting_assets,
                state.blocking
            ),
            (1, 0, 1, 1, 1)
        );
        assert_eq!(state.planned, state.resident + state.pending);
    }

    #[test]
    fn prewarm_queue_counts_deferred_validation_once_across_slices() {
        use PsoPrewarmOutcome::*;
        let mut queue = PsoPrewarmQueue::default();
        queue.begin().extend([0, 1, 2, 3]);
        let first = queue.step(Some(1), |key| match key {
            0 => Resident { cache_hit: true },
            1 => Pending,
            _ => unreachable!(),
        });
        assert_eq!(
            (
                first.planned,
                first.resident,
                first.pending,
                first.cache_hits
            ),
            (4, 1, 3, 1)
        );
        let second = queue.step(None, |key| match key {
            1 => Pending,
            2 => Failed,
            3 => Unsupported,
            _ => unreachable!(),
        });
        assert_eq!(
            (second.pending, second.failed, second.unsupported),
            (1, 1, 1)
        );
        let settled = queue.step(None, |_| Resident { cache_hit: true });
        assert_eq!(
            settled,
            PsoPrewarmReport {
                planned: 4,
                resident: 2,
                pending: 0,
                compiled: 1,
                cache_hits: 1,
                failed: 1,
                unsupported: 1,
                elapsed_ms: settled.elapsed_ms,
                settled: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            queue.step(None, |_| unreachable!()),
            PsoPrewarmReport {
                settled: 0,
                ..settled
            }
        );
    }

    #[test]
    fn only_validated_keys_contribute_to_residency() {
        use PsoPrewarmOutcome::*;
        let mut report = PsoPrewarmReport::default();
        report.record(Pending, 3);
        report.record(Failed, 2);
        report.record(Unsupported, 1);
        assert_eq!((report.planned, report.resident), (6, 0));
        report.record(Resident { cache_hit: false }, 4);
        report.record(Resident { cache_hit: true }, 5);
        assert_eq!(
            (
                report.planned,
                report.resident,
                report.compiled,
                report.cache_hits
            ),
            (15, 9, 4, 5)
        );
        assert_eq!(
            report.planned,
            report.resident + report.pending + report.failed + report.unsupported
        );
    }
}

#[test]
fn zero_budget_only_polls_prior_validations() {
    use PsoPrewarmOutcome::*;
    let mut queue = PsoPrewarmQueue::default();
    queue.begin().extend([1, 2]);
    assert_eq!(queue.step_phased(Some(0), |_, _| panic!()).queued, 2);
    assert_eq!(
        queue
            .step_phased(Some(1), |_, cold| {
                assert!(cold);
                Pending
            })
            .dispatched,
        1
    );
    let report = queue.step_phased(Some(0), |&key, cold| {
        assert_eq!(key, 1);
        assert!(!cold);
        Resident { cache_hit: false }
    });
    assert_eq!(
        (report.queued, report.resident, report.dispatched),
        (1, 1, 0)
    );
}
