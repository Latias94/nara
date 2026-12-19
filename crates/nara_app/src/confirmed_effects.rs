use std::collections::BTreeMap;

use nara_ecs::Resource;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedEffectRecord<K, E> {
    pub key: K,
    pub tick: u64,
    pub delivery_sequence: u64,
    pub payload: E,
}

/// Keep this resource outside rollback snapshots. Replay replaces speculative effects,
/// while confirmed keys survive until the host retires their replay window.
#[derive(Debug, Resource)]
pub struct ConfirmedEffectQueue<E, K = String> {
    pending: BTreeMap<K, (u64, E)>,
    delivered: BTreeMap<K, u64>,
    delivery_sequence: u64,
}

impl<E, K> Default for ConfirmedEffectQueue<E, K> {
    fn default() -> Self {
        Self {
            pending: BTreeMap::new(),
            delivered: BTreeMap::new(),
            delivery_sequence: 0,
        }
    }
}

impl<E, K: Ord + Clone> ConfirmedEffectQueue<E, K> {
    /// The earliest pending tick wins. Replaying that tick replaces its payload.
    pub fn enqueue(&mut self, speculative_tick: u64, key: K, payload: E) {
        if self.was_delivered(&key)
            || self
                .pending
                .get(&key)
                .is_some_and(|(tick, _)| *tick < speculative_tick)
        {
            return;
        }
        self.pending.insert(key, (speculative_tick, payload));
    }

    pub fn rollback_from(&mut self, tick: u64) {
        self.pending
            .retain(|_, (pending_tick, _)| *pending_tick < tick);
    }

    /// Deliver in (tick, key) order, starting at sequence 1 across all confirmations.
    #[must_use]
    pub fn confirm_through(&mut self, confirmed_tick: u64) -> Vec<ConfirmedEffectRecord<K, E>> {
        let mut ready: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, (tick, _))| *tick <= confirmed_tick)
            .map(|(key, (tick, _))| (*tick, key.clone()))
            .collect();
        ready.sort_unstable();
        self.delivery_sequence
            .checked_add(ready.len() as u64)
            .expect("effect delivery sequence exhausted");
        ready
            .into_iter()
            .map(|(tick, key)| {
                let (delivered_key, (_, payload)) =
                    self.pending.remove_entry(&key).expect("pending effect");
                self.delivered.insert(delivered_key, tick);
                self.delivery_sequence += 1;
                ConfirmedEffectRecord {
                    key,
                    tick,
                    delivery_sequence: self.delivery_sequence,
                    payload,
                }
            })
            .collect()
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
}
