use crate::blackboard::NarrativeCommand;
use nara_app::{ConfirmedEffectQueue, ConfirmedEffectRecord};
use nara_asset::AssetProductRef;
use nara_ecs::{Message, Resource};
use std::{collections::BTreeMap, sync::Arc};

/// Provenance of an emitted narrative effect or command.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum NarrativeEffectSource {
    DialogueCommand {
        #[serde(with = "graph_identity")]
        graph: AssetProductRef,
        node_id: String,
    },
    QuestReward {
        quest_id: String,
    },
}

// AssetProductRef's authored record uses a map visitor. Binary fixed messages use its
// canonical 32-byte identity so both encoding and decoding work with sequence codecs.
mod graph_identity {
    use super::AssetProductRef;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        graph: &AssetProductRef,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        graph.to_bytes().serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<AssetProductRef, D::Error> {
        AssetProductRef::from_bytes(<[u8; 32]>::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

/// Stable deduplication key for [`NarrativeConfirmedEffects`].
///
/// Ordered primarily by monotonic `sequence` so effects emitted on the same fixed tick deliver
/// in exact causal emission order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NarrativeEffectKey {
    pub sequence: u64,
    pub source: NarrativeEffectSource,
    pub command_id: String,
}

/// Irreversible narrative effect deferred until tick confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarrativeEffect {
    pub source: NarrativeEffectSource,
    pub sequence: u64,
    pub command: NarrativeCommand,
}

type PendingEffects = BTreeMap<NarrativeEffectKey, (u64, NarrativeEffect)>;

/// Pending commands belong to the fixed checkpoint. The host owns the delivery ledger.
///
/// Call [`Self::confirm_through`] only at a committed boundary. Restoring a branch never
/// reopens confirmed ticks, even after delivery keys have aged out of the replay window.
/// Loading a fresh save slot with [`Self::reset`] invalidates existing checkpoints.
#[derive(Debug, Default, Resource)]
pub struct NarrativeConfirmedEffects {
    pub(super) pending: Arc<PendingEffects>,
    delivery: ConfirmedEffectQueue<NarrativeEffect, NarrativeEffectKey>,
    confirmed_through: Option<u64>,
    // Distinguish a restored branch from a replacement queue with a fresh ledger.
    pub(super) ledger_id: Arc<()>,
}

impl NarrativeConfirmedEffects {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enqueue(
        &mut self,
        speculative_tick: u64,
        key: NarrativeEffectKey,
        payload: NarrativeEffect,
    ) {
        if self
            .confirmed_through
            .is_some_and(|tick| speculative_tick <= tick)
            || self.was_delivered(&key)
            || self
                .pending
                .get(&key)
                .is_some_and(|(tick, _)| *tick < speculative_tick)
        {
            return;
        }
        Arc::make_mut(&mut self.pending).insert(key, (speculative_tick, payload));
    }

    pub fn rollback_from(&mut self, tick: u64) {
        Arc::make_mut(&mut self.pending).retain(|_, (pending_tick, _)| *pending_tick < tick);
    }

    pub(super) fn restore_pending(&mut self, saved: &Arc<PendingEffects>) {
        self.pending = Arc::clone(saved);
        if let Some(through) = self.confirmed_through {
            let keep = |key: &NarrativeEffectKey, tick: u64| {
                tick > through && !self.delivery.was_delivered(key)
            };
            if self
                .pending
                .iter()
                .any(|(key, (tick, _))| !keep(key, *tick))
            {
                Arc::make_mut(&mut self.pending).retain(|key, (tick, _)| keep(key, *tick));
            }
        }
    }

    #[must_use]
    pub fn confirm_through(
        &mut self,
        confirmed_tick: u64,
    ) -> Vec<ConfirmedEffectRecord<NarrativeEffectKey, NarrativeEffect>> {
        if self
            .confirmed_through
            .is_some_and(|tick| confirmed_tick <= tick)
        {
            return Vec::new();
        }
        if self
            .pending
            .values()
            .any(|(tick, _)| *tick <= confirmed_tick)
        {
            let ready = Arc::make_mut(&mut self.pending)
                .extract_if(.., |_, (tick, _)| *tick <= confirmed_tick);
            for (key, (tick, payload)) in ready {
                self.delivery.enqueue(tick, key, payload);
            }
        }
        self.confirmed_through = Some(confirmed_tick);
        self.delivery.confirm_through(confirmed_tick)
    }

    pub fn retain_confirmed_window(&mut self, min_tick: u64) {
        self.delivery.retain_confirmed_window(min_tick);
    }

    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    #[must_use]
    pub fn confirmed_count(&self) -> usize {
        self.delivery.confirmed_count()
    }

    #[must_use]
    pub fn was_delivered(&self, key: &NarrativeEffectKey) -> bool {
        self.delivery.was_delivered(key)
    }

    /// Clears all pending speculative effects, delivered deduplication keys, and delivery
    /// sequence state (for example when loading a fresh save slot).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Rollback-safe fixed message published whenever a dialogue command or quest reward fires.
/// Read by tick through `nara_app::FixedEventLog<NarrativeCommandEvent>`.
#[derive(Debug, Clone, PartialEq, Eq, Message, serde::Serialize, serde::Deserialize)]
pub struct NarrativeCommandEvent {
    pub tick: u64,
    pub source: NarrativeEffectSource,
    pub sequence: u64,
    pub command: NarrativeCommand,
}
