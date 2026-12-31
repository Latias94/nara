//! Persist prepared snapshots with progress before releasing SDK commands.
use crate::{CapabilityStatus, PlatformCommand, StorageDurability};
use std::{collections::BTreeSet, sync::Arc};
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct AchievementKey {
    pub profile_id: String,
    pub achievement_id: String,
    pub authoritative_event_id: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
pub enum AchievementDelivery {
    #[schema(discriminant = 0)]
    IdempotencyKey,
    #[schema(discriminant = 1)]
    QueryableUnlock,
    #[schema(discriminant = 2)]
    NaturallyIdempotent,
    #[schema(discriminant = 3)]
    Unverifiable,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
pub enum AchievementState {
    #[schema(discriminant = 0)]
    Speculative,
    #[schema(discriminant = 1)]
    Discarded,
    #[schema(discriminant = 2)]
    Staged,
    #[schema(discriminant = 3)]
    Pending,
    #[schema(discriminant = 4)]
    InFlight,
    #[schema(discriminant = 5)]
    VerifyRemote,
    #[schema(discriminant = 6)]
    AckPendingSave,
    #[schema(discriminant = 7)]
    Acknowledged,
    #[schema(discriminant = 8)]
    UnknownOutcome,
}
use AchievementState::*;
#[derive(Clone, Debug, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct AchievementOutboxEntry {
    pub key: AchievementKey,
    pub confirmed_tick: u64,
    pub delivery: AchievementDelivery,
    pub state: AchievementState,
    pub physical_attempts: u64,
    pub logical_unlocks: u64,
    pub duplicate_callbacks: u64,
    pub unknown_outcomes: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, nara_reflect::Schema)]
#[schema(
    crate = "nara_reflect",
    id = "nara.platform.AchievementOutbox",
    version = 1
)]
pub struct AchievementOutboxSnapshot {
    pub provider_id: String,
    pub entries: Vec<AchievementOutboxEntry>,
}
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OutboxError {
    #[error("invalid outbox or account")]
    InvalidSnapshot,
    #[error("persistence operation already active")]
    Busy,
    #[error("stale persistence receipt")]
    StaleReceipt,
    #[error("persistent storage required")]
    NotDurable,
    #[error("invalid achievement transition")]
    InvalidTransition,
}
/// One provider and player. Keep authoritative events replayable until the staged save commits.
pub struct AchievementOutbox {
    snapshot: AchievementOutboxSnapshot,
    profile: String,
    active: Option<Arc<PersistenceBatch>>,
}
#[must_use = "commit or cancel the prepared write after storage settles"]
pub enum OutboxCommit {
    Ready(PreparedWrite),
    Busy,
}
pub struct PreparedWrite(Arc<PersistenceBatch>);
struct PersistenceBatch {
    operation_id: u128,
    snapshot: AchievementOutboxSnapshot,
    dispatch: Option<AchievementKey>,
}
impl OutboxCommit {
    pub fn try_snapshot(&self) -> Result<&AchievementOutboxSnapshot, OutboxError> {
        match self {
            Self::Ready(write) => Ok(&write.0.snapshot),
            Self::Busy => Err(OutboxError::Busy),
        }
    }
    /// For serialized writers. Concurrent callers should use try_snapshot.
    /// # Panics
    /// Panics if another write is still active.
    pub fn snapshot(&self) -> &AchievementOutboxSnapshot {
        self.try_snapshot().expect("outbox writer busy")
    }
}
fn valid(id: &str) -> bool {
    !id.is_empty() && id.len() <= 512
}
impl AchievementOutboxEntry {
    fn uncertain(&mut self) {
        self.unknown_outcomes = self.unknown_outcomes.saturating_add(1);
        self.state = match self.delivery {
            AchievementDelivery::QueryableUnlock => VerifyRemote,
            AchievementDelivery::Unverifiable => UnknownOutcome,
            _ => Pending,
        };
    }
}
impl AchievementOutbox {
    pub fn new(provider: &str, profile: &str) -> Result<Self, OutboxError> {
        Self::restore(
            provider,
            profile,
            AchievementOutboxSnapshot {
                provider_id: provider.into(),
                entries: vec![],
            },
        )
    }
    pub fn restore(
        provider: &str,
        profile: &str,
        mut snapshot: AchievementOutboxSnapshot,
    ) -> Result<Self, OutboxError> {
        if !valid(provider)
            || !valid(profile)
            || snapshot.provider_id != provider
            || snapshot.entries.len() > 65536
            || !snapshot
                .entries
                .windows(2)
                .all(|pair| pair[0].key < pair[1].key)
        {
            return Err(OutboxError::InvalidSnapshot);
        }
        let mut ids = BTreeSet::new();
        for entry in &mut snapshot.entries {
            let key = &entry.key;
            if key.profile_id != profile
                || !valid(&key.achievement_id)
                || !valid(&key.authoritative_event_id)
                || !ids.insert(key.achievement_id.clone())
                || entry.logical_unlocks != u64::from(entry.state == Acknowledged)
                || !matches!(
                    entry.state,
                    Pending | InFlight | VerifyRemote | Acknowledged | UnknownOutcome
                )
            {
                return Err(OutboxError::InvalidSnapshot);
            }
            if entry.state == InFlight {
                entry.uncertain()
            }
        }
        Ok(Self {
            snapshot,
            profile: profile.into(),
            active: Default::default(),
        })
    }
    pub fn entries(&self) -> &[AchievementOutboxEntry] {
        &self.snapshot.entries
    }
    pub fn speculate(
        &mut self,
        key: AchievementKey,
        tick: u64,
        delivery: AchievementDelivery,
    ) -> Result<bool, OutboxError> {
        if key.profile_id != self.profile
            || !valid(&key.achievement_id)
            || !valid(&key.authoritative_event_id)
        {
            return Err(OutboxError::InvalidSnapshot);
        }
        let entries = &mut self.snapshot.entries;
        if entries
            .iter()
            .any(|e| e.key.achievement_id == key.achievement_id && e.state != Discarded)
        {
            return Ok(false);
        }
        entries.retain(|e| e.state != Discarded);
        if entries.len() >= 65536 {
            return Err(OutboxError::InvalidSnapshot);
        }
        let index = entries.partition_point(|e| e.key < key);
        entries.insert(
            index,
            AchievementOutboxEntry {
                key,
                confirmed_tick: tick,
                delivery,
                state: Speculative,
                physical_attempts: 0,
                logical_unlocks: 0,
                unknown_outcomes: 0,
                duplicate_callbacks: 0,
            },
        );
        Ok(true)
    }
    pub fn rollback_from(&mut self, tick: u64) {
        for e in &mut self.snapshot.entries {
            if e.state == Speculative && e.confirmed_tick >= tick {
                e.state = Discarded;
            }
        }
    }
    pub fn confirm_through(&mut self, tick: u64) {
        for e in &mut self.snapshot.entries {
            if e.state == Speculative && e.confirmed_tick <= tick {
                e.state = Staged;
            }
        }
    }
    /// Write ahead even for the first attempt. A crash between dispatch and ACK
    /// must never cause blind resubmission to an unverifiable provider.
    /// Exactly one writer is admitted. Retain its handle through the write and
    /// settle it with committed or cancel before requesting the next batch.
    pub fn prepare(&mut self, operation_id: u128, capability: CapabilityStatus) -> OutboxCommit {
        if self.active.is_some() {
            return OutboxCommit::Busy;
        }
        let mut snapshot = self.snapshot.clone();
        snapshot
            .entries
            .retain(|e| !matches!(e.state, Speculative | Discarded));
        let mut dispatch = None;
        for e in &mut snapshot.entries {
            match e.state {
                Staged => e.state = Pending,
                AckPendingSave => e.state = Acknowledged,
                Pending if dispatch.is_none() && capability == CapabilityStatus::Available => {
                    e.state = InFlight;
                    e.physical_attempts = e.physical_attempts.saturating_add(1);
                    dispatch = Some(e.key.clone());
                }
                _ => {}
            }
        }
        let batch = Arc::new(PersistenceBatch {
            operation_id,
            snapshot,
            dispatch,
        });
        self.active = Some(batch.clone());
        OutboxCommit::Ready(PreparedWrite(batch))
    }
    /// Call only once the storage operation has failed or cancellation has settled.
    pub fn cancel(
        &mut self,
        commit: impl std::borrow::Borrow<OutboxCommit>,
    ) -> Result<(), OutboxError> {
        self.settle(commit.borrow()).map(drop)
    }
    fn settle(&mut self, commit: &OutboxCommit) -> Result<Arc<PersistenceBatch>, OutboxError> {
        let OutboxCommit::Ready(PreparedWrite(batch)) = commit else {
            return Err(OutboxError::Busy);
        };
        if !self
            .active
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, batch))
        {
            return Err(OutboxError::StaleReceipt);
        }
        Ok(self.active.take().expect("verified active writer"))
    }
    /// Recover a moved or dropped writer for the same operation without starting
    /// another write. A retained handle always excludes a second writer.
    pub fn recover_writer(&mut self, operation_id: u128) -> Result<OutboxCommit, OutboxError> {
        let batch = self
            .active
            .as_mut()
            .filter(|batch| batch.operation_id == operation_id)
            .ok_or(OutboxError::StaleReceipt)?;
        if Arc::get_mut(batch).is_none() {
            return Err(OutboxError::Busy);
        }
        Ok(OutboxCommit::Ready(PreparedWrite(batch.clone())))
    }
    /// Borrow the handle to retry settlement after a mismatched receipt.
    pub fn committed(
        &mut self,
        commit: impl std::borrow::Borrow<OutboxCommit>,
        receipt_id: u128,
        durability: StorageDurability,
    ) -> Result<Option<PlatformCommand>, OutboxError> {
        let commit = commit.borrow();
        if let OutboxCommit::Ready(write) = commit
            && write.0.operation_id != receipt_id
        {
            return Err(OutboxError::StaleReceipt);
        }
        if !durability.persistent() {
            if matches!(commit, OutboxCommit::Ready(_)) {
                self.cancel(commit)?;
            }
            return Err(OutboxError::NotDurable);
        }
        let batch = self.settle(commit)?;
        // Apply only persistence transitions. Concurrent callbacks, counters and new
        // confirmations are live changes for the following batch.

        for saved in &batch.snapshot.entries {
            let i = self.snapshot.entries.partition_point(|e| e.key < saved.key);
            let current = &mut self.snapshot.entries[i];
            debug_assert_eq!(current.key, saved.key);
            match (current.state, saved.state) {
                (Staged, Pending) | (AckPendingSave, Acknowledged) => current.state = saved.state,
                (Pending, InFlight) if batch.dispatch.as_ref() == Some(&saved.key) => {
                    current.state = InFlight;
                    current.physical_attempts = saved.physical_attempts;
                }
                _ => {}
            }
        }
        Ok(batch.dispatch.clone().map(PlatformCommand::Unlock))
    }
    /// A negative query or synchronous rejection proves it is safe to retry.
    pub fn complete(
        &mut self,
        key: &AchievementKey,
        outcome: Option<bool>,
    ) -> Result<(), OutboxError> {
        let e = self
            .snapshot
            .entries
            .iter_mut()
            .find(|e| &e.key == key)
            .ok_or(OutboxError::InvalidTransition)?;
        match (e.state, outcome) {
            (Acknowledged | AckPendingSave, _) => {
                e.duplicate_callbacks = e.duplicate_callbacks.saturating_add(1)
            }
            (InFlight | VerifyRemote | UnknownOutcome, Some(true)) => {
                e.state = AckPendingSave;
                e.logical_unlocks = 1;
            }
            (InFlight | VerifyRemote, Some(false)) => e.state = Pending,
            (InFlight, None) => e.uncertain(),
            (VerifyRemote | UnknownOutcome, None) => {}
            _ => return Err(OutboxError::InvalidTransition),
        }
        Ok(())
    }
}
