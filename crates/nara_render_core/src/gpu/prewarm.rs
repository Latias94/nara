/// Result for one distinct pipeline key. Only validated pipelines are resident.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsoPrewarmOutcome {
    Resident { cache_hit: bool },
    Pending,
    Failed,
    Unsupported,
}

/// Snapshot of one prewarm inventory. Pending includes queued and validating keys.
/// Compiled counts newly resident keys, including validation completed in a later slice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PsoPrewarmReport {
    pub planned: usize,
    pub resident: usize,
    pub pending: usize,
    pub failed: usize,
    pub unsupported: usize,
    pub cache_hits: usize,
    pub compiled: usize,
    pub elapsed_ms: u64,
}

impl PsoPrewarmReport {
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
            PsoPrewarmOutcome::Pending => self.pending += count,
            PsoPrewarmOutcome::Failed => self.failed += count,
            PsoPrewarmOutcome::Unsupported => self.unsupported += count,
        }
    }
}

/// Budgeted, epoch-local work after the renderer has deduplicated the concrete pipeline keys.
/// A deferred validation is polled at most once per step and retains its original cache provenance.
pub struct PsoPrewarmQueue<K> {
    queued: std::collections::VecDeque<K>,
    validating: Vec<K>,
    settled: PsoPrewarmReport,
    started: Option<nara_app::profiling::TraceInstant>,
}

impl<K> Default for PsoPrewarmQueue<K> {
    fn default() -> Self {
        Self {
            queued: Default::default(),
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

    pub fn is_idle(&self) -> bool {
        self.queued.is_empty() && self.validating.is_empty()
    }

    pub fn step(
        &mut self,
        budget: Option<usize>,
        mut attempt: impl FnMut(&K) -> PsoPrewarmOutcome,
    ) -> PsoPrewarmReport {
        use PsoPrewarmOutcome::*;
        self.validating.retain(|key| {
            let outcome = match attempt(key) {
                Pending => return true,
                Resident { .. } => Resident { cache_hit: false },
                outcome => outcome,
            };
            self.settled.record(outcome, 1);
            false
        });
        let mut remaining = budget.unwrap_or(usize::MAX).max(1);
        while remaining > 0
            && let Some(key) = self.queued.pop_front()
        {
            let outcome = attempt(&key);
            if !matches!(outcome, Resident { cache_hit: true }) {
                remaining -= 1;
            }
            if outcome == Pending {
                self.validating.push(key);
            } else {
                self.settled.record(outcome, 1);
            }
        }
        let mut report = self.settled;
        report.record(Pending, self.queued.len() + self.validating.len());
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

#[cfg(test)]
mod tests {
    use super::*;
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
                elapsed_ms: settled.elapsed_ms
            }
        );
        assert_eq!(queue.step(None, |_| unreachable!()), settled);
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
