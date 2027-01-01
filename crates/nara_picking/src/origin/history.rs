use super::{OriginHistory, PickOriginLease, PickUnavailable, add, subtract, types::Checkpoint};
use nara_ecs::Entity;
use std::sync::Arc;

impl OriginHistory {
    pub fn lease(&self) -> PickOriginLease {
        PickOriginLease(self.epoch.clone())
    }

    pub fn cursor(&self) -> u64 {
        *self.epoch
    }

    /// Cumulative world offset at the capture epoch.
    pub fn origin_at(&self, epoch: u64) -> Result<[f64; 3], PickUnavailable> {
        if epoch == self.cursor() {
            return Ok(self.offset);
        }
        self.samples
            .iter()
            .find(|sample| *sample.epoch == epoch)
            .map(|sample| sample.before)
            .ok_or(PickUnavailable::RetiredOrigin)
    }

    pub fn require_epoch(&self, epoch: u64) -> Result<(), PickUnavailable> {
        if self.is_live(epoch) {
            Ok(())
        } else {
            Err(PickUnavailable::RetiredOrigin)
        }
    }

    pub fn is_live(&self, epoch: u64) -> bool {
        epoch == self.cursor() || self.samples.iter().any(|s| *s.epoch == epoch)
    }

    pub(super) fn advance(
        &mut self,
        after: [f64; 3],
        nominal: [f64; 3],
        entities: impl Iterator<Item = (Entity, [f64; 3])>,
    ) {
        let epoch = self.cursor();
        self.samples.push(Checkpoint {
            epoch: self.epoch.clone(),
            before: self.offset,
            prefix: self.prefix,
            changes: Default::default(),
        });
        self.offset = after;
        self.epoch = Arc::new(epoch + 1);
        // The just-completed epoch is available to rebase handlers in this schedule.
        // Older checkpoints survive exactly as long as a packet or target holds a lease.
        self.samples
            .retain(|s| *s.epoch == epoch || Arc::strong_count(&s.epoch) > 1);
        self.scratch.clear();
        for (entity, actual) in entities {
            self.scratch.insert(entity);
            if actual != nominal {
                for sample in &mut self.samples {
                    let change = sample.changes.entry(entity).or_default();
                    change.exception = add(change.exception, subtract(actual, nominal));
                }
            }
        }
        // For exempt entities use the latest membership as the baseline. A transition
        // corrects only the prefix preceding that change. Ordinary entities need no rows.
        for &entity in self.captured.symmetric_difference(&self.scratch) {
            for sample in &mut self.samples {
                let delta = subtract(self.prefix, sample.prefix);
                if delta == [0.; 3] {
                    continue;
                }
                let change = sample.changes.entry(entity).or_default();
                change.lifecycle = if self.scratch.contains(&entity) {
                    subtract(change.lifecycle, delta)
                } else {
                    add(change.lifecycle, delta)
                };
            }
        }
        std::mem::swap(&mut self.captured, &mut self.scratch);
        self.prefix = add(self.prefix, nominal);
    }
}
