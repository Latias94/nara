use std::collections::{BTreeMap, BTreeSet};

use nara_ecs::Resource;

/// Irreversible settlement in Nara fixed-tick coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettlementBoundary {
    /// Completed fixed count. Reelback CompletedTick(T) maps to T + 1.
    /// Gameplay retires records with sim_tick < completed_fixed_tick.
    pub completed_fixed_tick: u64,
    /// Host-local restore notification only. Exclude from peer and permanent effect identities.
    pub restore_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedEffectRecord<K, E> {
    pub key: K,
    pub tick: u64,
    pub delivery_sequence: u64,
    pub payload: E,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PreparedBatchError {
    #[error("a batch is already awaiting a receipt")]
    BatchAlreadyPending,
    #[error("receipt belongs to a different queue or batch")]
    StaleToken,
    #[error("a prepared effect was rolled back")]
    InvalidatedByRollback,
    #[error("a prepared effect was replaced")]
    InvalidatedByMutation,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Reservation<K> {
    key: K,
    tick: u64,
    entry_version: u64,
    delivery_sequence: u64,
}

/// Opaque receipt for exactly one ordered snapshot. Queue identity is process-local.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedBatchToken<K> {
    queue_id: u64,
    generation: u64,
    entries: Vec<Reservation<K>>,
}

#[derive(Debug)]
pub struct PreparedEffectBatch<K, E> {
    pub token: PreparedBatchToken<K>,
    pub records: Vec<ConfirmedEffectRecord<K, E>>,
}

#[derive(Debug)]
struct Pending<E> {
    tick: u64,
    version: u64,
    payload: E,
}

/// Keep this resource outside rollback snapshots. Replay replaces speculative effects,
/// while confirmed keys survive until the host retires their replay window.
#[derive(Debug, Resource)]
pub struct ConfirmedEffectQueue<E, K = String> {
    pending: BTreeMap<K, Pending<E>>,
    by_tick: BTreeSet<(u64, K)>,
    queue_id: u64,
    generation: u64,
    version: u64,
    prepared: Option<PreparedBatchToken<K>>,
    invalidated: Option<(u64, PreparedBatchError)>,
    delivered: BTreeMap<K, u64>,
    delivery_sequence: u64,
}

impl<E, K> Default for ConfirmedEffectQueue<E, K> {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            queue_id: NEXT
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .expect("effect queue identities exhausted"),
            generation: 0,
            version: 0,
            prepared: None,
            invalidated: None,
            pending: BTreeMap::new(),
            by_tick: BTreeSet::new(),
            delivered: BTreeMap::new(),
            delivery_sequence: 0,
        }
    }
}

impl<E, K: Ord + Clone> ConfirmedEffectQueue<E, K> {
    /// The earliest pending tick wins. Replaying that tick replaces its payload.
    pub fn enqueue(&mut self, speculative_tick: u64, key: K, payload: E) {
        let previous = self.pending.get(&key).map(|entry| entry.tick);
        if self.was_delivered(&key) || previous.is_some_and(|tick| tick < speculative_tick) {
            return;
        }
        // Clone keys before changing either index or invalidating a live receipt.
        let reindex = previous != Some(speculative_tick);
        let old_index = previous.filter(|_| reindex).map(|tick| (tick, key.clone()));
        let new_index = reindex.then(|| (speculative_tick, key.clone()));
        if self
            .prepared
            .as_ref()
            .is_some_and(|batch| batch.entries.iter().any(|e| e.key == key))
        {
            self.invalidate(PreparedBatchError::InvalidatedByMutation);
        }
        self.version = self
            .version
            .checked_add(1)
            .expect("effect versions exhausted");
        if let Some(old) = old_index {
            self.by_tick.remove(&old);
        }
        if let Some(new) = new_index {
            self.by_tick.insert(new);
        }
        self.pending.insert(
            key,
            Pending {
                tick: speculative_tick,
                version: self.version,
                payload,
            },
        );
    }

    fn invalidate(&mut self, reason: PreparedBatchError) {
        if let Some(batch) = self.prepared.take() {
            self.invalidated = Some((batch.generation, reason));
        }
    }

    pub fn rollback_from(&mut self, tick: u64) {
        if self
            .prepared
            .as_ref()
            .is_some_and(|batch| batch.entries.iter().any(|e| e.tick >= tick))
        {
            self.invalidate(PreparedBatchError::InvalidatedByRollback);
        }
        while self.by_tick.last().is_some_and(|(t, _)| *t >= tick) {
            let (_, key) = self.by_tick.pop_last().expect("pending rollback entry");
            self.pending.remove(&key);
        }
    }

    fn plan_reservation(
        &self,
        confirmed_tick: u64,
        limit: usize,
    ) -> Result<PreparedBatchToken<K>, PreparedBatchError> {
        if self.prepared.is_some() {
            return Err(PreparedBatchError::BatchAlreadyPending);
        }
        let entries = self
            .by_tick
            .iter()
            .take_while(|(tick, _)| *tick <= confirmed_tick)
            .take(limit)
            .enumerate()
            .map(|(index, (tick, key))| Reservation {
                key: key.clone(),
                tick: *tick,
                entry_version: self.pending[key].version,
                delivery_sequence: self
                    .delivery_sequence
                    .checked_add(index as u64 + 1)
                    .expect("effect delivery sequence exhausted"),
            })
            .collect();
        Ok(PreparedBatchToken {
            queue_id: self.queue_id,
            generation: self
                .generation
                .checked_add(1)
                .expect("effect generations exhausted"),
            entries,
        })
    }

    fn publish(&mut self, token: &PreparedBatchToken<K>) {
        self.prepared = Some(token.clone());
        self.generation = token.generation;
    }

    /// Persist the returned records before committing. Even an empty reservation
    /// must be committed or aborted. Replay after restart requires an authoritative log.
    pub fn prepare_through(
        &mut self,
        confirmed_tick: u64,
        limit: usize,
    ) -> Result<PreparedEffectBatch<K, E>, PreparedBatchError>
    where
        E: Clone,
    {
        let token = self.plan_reservation(confirmed_tick, limit)?;
        let records = token
            .entries
            .iter()
            .map(|r| ConfirmedEffectRecord {
                key: r.key.clone(),
                tick: r.tick,
                delivery_sequence: r.delivery_sequence,
                payload: self.pending[&r.key].payload.clone(),
            })
            .collect();
        self.publish(&token);
        Ok(PreparedEffectBatch { token, records })
    }

    fn validate(&self, token: &PreparedBatchToken<K>) -> Result<(), PreparedBatchError> {
        if token.queue_id != self.queue_id {
            return Err(PreparedBatchError::StaleToken);
        }
        if let Some((generation, reason)) = self.invalidated
            && generation == token.generation
        {
            return Err(reason);
        }
        if self.prepared.as_ref() != Some(token) {
            return Err(PreparedBatchError::StaleToken);
        }
        if token.entries.iter().any(|r| {
            self.pending
                .get(&r.key)
                .is_none_or(|e| e.version != r.entry_version)
        }) {
            return Err(PreparedBatchError::InvalidatedByMutation);
        }
        Ok(())
    }

    pub fn abort_prepared(
        &mut self,
        token: PreparedBatchToken<K>,
    ) -> Result<(), PreparedBatchError> {
        self.validate(&token)?;
        self.prepared = None;
        Ok(())
    }

    pub fn commit_prepared(
        &mut self,
        token: PreparedBatchToken<K>,
    ) -> Result<Vec<ConfirmedEffectRecord<K, E>>, PreparedBatchError> {
        self.validate(&token)?;
        self.prepared = None;
        Ok(token
            .entries
            .into_iter()
            .map(|r| {
                let (key, entry) = self.pending.remove_entry(&r.key).expect("validated effect");
                let (_, key) = self.by_tick.take(&(r.tick, key)).expect("indexed effect");
                self.delivered.insert(key, r.tick);
                self.delivery_sequence = r.delivery_sequence;
                ConfirmedEffectRecord {
                    key: r.key,
                    tick: r.tick,
                    delivery_sequence: r.delivery_sequence,
                    payload: entry.payload,
                }
            })
            .collect())
    }

    pub fn delivery_sequence(&self) -> u64 {
        self.delivery_sequence
    }

    /// Immediate local delivery. An outstanding durable reservation blocks this path.
    #[must_use]
    pub fn confirm_through(&mut self, confirmed_tick: u64) -> Vec<ConfirmedEffectRecord<K, E>> {
        let Ok(token) = self.plan_reservation(confirmed_tick, usize::MAX) else {
            return Vec::new();
        };
        self.publish(&token);
        self.commit_prepared(token)
            .expect("fresh effect reservation")
    }

    /// Keys delivered before this tick can be reused once replay can no longer reach them.
    pub fn retain_confirmed_window(&mut self, min_tick: u64) {
        self.delivered.retain(|_, tick| *tick >= min_tick);
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn confirmed_count(&self) -> usize {
        self.delivered.len()
    }

    pub fn was_delivered(&self, key: &K) -> bool {
        self.delivered.contains_key(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloning_failure_does_not_publish_a_reservation() {
        struct PanicOnClone;
        impl Clone for PanicOnClone {
            fn clone(&self) -> Self {
                panic!("payload clone")
            }
        }
        let mut q = ConfirmedEffectQueue::default();
        q.enqueue(1, 7, PanicOnClone);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| q.prepare_through(1, 1)))
                .is_err()
        );
        assert_eq!(q.delivery_sequence(), 0);
        assert_eq!(q.confirm_through(1).len(), 1);
    }

    #[test]
    fn one_record_reservation_does_not_sort_the_backlog() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COMPARISONS: AtomicUsize = AtomicUsize::new(0);
        #[derive(Clone, Eq, PartialEq)]
        struct Key(u32);
        impl Ord for Key {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                COMPARISONS.fetch_add(1, Ordering::Relaxed);
                self.0.cmp(&other.0)
            }
        }
        impl PartialOrd for Key {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }
        let mut q = ConfirmedEffectQueue::default();
        for i in 0..4096 {
            q.enqueue(1, Key(i), i);
        }
        COMPARISONS.store(0, Ordering::Relaxed);
        for i in 0..16 {
            let batch = q.prepare_through(1, 1).unwrap();
            assert_eq!(batch.records[0].payload, i);
            q.commit_prepared(batch.token).unwrap();
        }
        // Even all sixteen prepare/commit pairs should cost less than one full sort.
        assert!(COMPARISONS.load(Ordering::Relaxed) < 4095);
    }

    #[test]
    fn single_record_drains_follow_tick_then_key_after_replacement_and_rollback() {
        let mut q = ConfirmedEffectQueue::default();
        for key in (0..256).rev() {
            q.enqueue(key % 4, key, key);
        }
        q.enqueue(0, 255, 999);
        q.rollback_from(3);
        let mut expected: Vec<_> = (0..256)
            .filter(|k| k % 4 < 3)
            .map(|k| (k % 4, k, k))
            .collect();
        expected.push((0, 255, 999));
        expected.sort_unstable();
        for (tick, key, payload) in expected {
            let batch = q.prepare_through(2, 1).unwrap();
            let record = &batch.records[0];
            assert_eq!(
                (record.tick, record.key, record.payload),
                (tick, key, payload)
            );
            assert_eq!(q.commit_prepared(batch.token).unwrap(), batch.records);
        }
        assert_eq!(q.pending_count(), 0);
    }

    #[test]
    fn replay_only_delivers_reemitted_effects_once() {
        let mut world = nara_ecs::World::new();
        world.init_resource::<ConfirmedEffectQueue<u32>>();
        let mut queue = world.resource_mut::<ConfirmedEffectQueue<u32>>();
        let reward = String::from("reward");
        let sound = String::from("sfx");
        queue.enqueue(2, reward.clone(), 10);
        queue.enqueue(3, sound.clone(), 1);
        assert!(queue.confirm_through(1).is_empty());
        queue.rollback_from(2);
        assert_eq!(queue.pending_count(), 0);
        queue.enqueue(2, reward.clone(), 20);
        assert_eq!(
            queue.confirm_through(2),
            [ConfirmedEffectRecord {
                key: reward.clone(),
                tick: 2,
                delivery_sequence: 1,
                payload: 20,
            }]
        );
        queue.rollback_from(2);
        queue.enqueue(3, reward.clone(), 30);
        assert!(queue.confirm_through(3).is_empty());
        assert!(queue.was_delivered(&reward));
        assert!(!queue.was_delivered(&sound));
        assert_eq!(queue.confirmed_count(), 1);
        assert_eq!(queue.pending_count(), 0);
    }

    #[test]
    fn orders_unique_keys_replaces_pending_payloads_and_prunes_history() {
        let mut queue = ConfirmedEffectQueue::<_, u32>::default();
        queue.enqueue(5, 1, "future");
        queue.enqueue(4, 3, "old");
        queue.enqueue(4, 3, "replacement");
        queue.enqueue(6, 2, "late");
        queue.enqueue(4, 2, "early");
        queue.enqueue(3, 9, "first");
        queue.enqueue(5, 9, "duplicate");
        queue.rollback_from(6);
        let records = queue.confirm_through(4);
        assert_eq!(
            records
                .iter()
                .map(|entry| (
                    entry.tick,
                    entry.key,
                    entry.payload,
                    entry.delivery_sequence
                ))
                .collect::<Vec<_>>(),
            [
                (3, 9, "first", 1),
                (4, 2, "early", 2),
                (4, 3, "replacement", 3)
            ]
        );
        assert_eq!(queue.pending_count(), 1);
        queue.retain_confirmed_window(4);
        assert_eq!(queue.confirmed_count(), 2);
        assert!(!queue.was_delivered(&9));
        queue.enqueue(6, 9, "new");
        let records = queue.confirm_through(u64::MAX);
        assert_eq!(records[0].delivery_sequence, 4);
        assert_eq!(records[1].delivery_sequence, 5);
        assert_eq!(records[1].payload, "new");
    }

    #[test]
    fn rollback_reenqueue_rejects_old_receipt_even_with_a_new_reservation() {
        let mut q = ConfirmedEffectQueue::default();
        q.enqueue(742, "Boss", "A");
        let a = q.prepare_through(742, 1).unwrap();
        q.rollback_from(738);
        q.enqueue(742, "Boss", "B");
        let b = q.prepare_through(742, 1).unwrap();
        assert_eq!(
            q.commit_prepared(a.token),
            Err(PreparedBatchError::InvalidatedByRollback)
        );
        assert_eq!(q.delivery_sequence(), 0);
        assert!(!q.was_delivered(&"Boss"));
        assert_eq!(q.commit_prepared(b.token).unwrap()[0].payload, "B");
    }

    #[test]
    fn receipts_are_exclusive_versioned_and_queue_local() {
        let mut q = ConfirmedEffectQueue::default();
        q.enqueue(2, 1, 2);
        q.enqueue(1, 2, 1);
        let a = q.prepare_through(2, 1).unwrap();
        assert_eq!(a.records[0].key, 2);
        assert!(matches!(
            q.prepare_through(2, 1),
            Err(PreparedBatchError::BatchAlreadyPending)
        ));
        assert!(q.confirm_through(2).is_empty());
        let mut other = ConfirmedEffectQueue::<i32, i32>::default();
        assert_eq!(
            other.abort_prepared(a.token.clone()),
            Err(PreparedBatchError::StaleToken)
        );
        q.enqueue(1, 2, 3);
        assert_eq!(
            q.commit_prepared(a.token),
            Err(PreparedBatchError::InvalidatedByMutation)
        );
        let b = q.prepare_through(2, 1).unwrap();
        q.abort_prepared(b.token.clone()).unwrap();
        let c = q.prepare_through(2, 1).unwrap();
        assert_eq!(c.records[0].delivery_sequence, 1);
        assert_eq!(
            q.commit_prepared(b.token),
            Err(PreparedBatchError::StaleToken)
        );
        assert_eq!(q.commit_prepared(c.token.clone()).unwrap(), c.records);
        assert_eq!(
            q.commit_prepared(c.token),
            Err(PreparedBatchError::StaleToken)
        );
        assert_eq!(q.delivery_sequence(), 1);
        assert_eq!(q.pending_count(), 1);
    }
}
