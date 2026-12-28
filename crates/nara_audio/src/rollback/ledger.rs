use super::*;
use crate::{AudioRollbackSnapshot, OneShot};
use std::collections::BTreeMap;
pub const MAX_ROLLBACK_CUES: usize = 16384;
#[derive(Debug, thiserror::Error)]
pub enum AudioRollbackError {
    #[error("replay interval is incomplete, malformed or already confirmed")]
    InvalidBatch,
    #[error("unconfirmed audio ledger is full")]
    RollbackLedgerPressure,
    #[error("audio cue is not resident")]
    NotResident,
    #[error(transparent)]
    Audio(#[from] crate::AudioError),
}
pub(super) struct Batch {
    pub first: u64,
    pub next: u64,
    pub end: u64,
    pub generation: u64,
    pub cues: BTreeMap<AudioCueKey, AudioCueIntent>,
}
pub(super) struct Entry {
    pub intent: AudioCueIntent,
    pub shot: Option<OneShot>,
    pub removed: bool,
    pub starts: u32,
}
#[derive(Default, nara_ecs::Resource)]
pub struct AudioRollbackReconciler {
    pub(super) batch: Option<Batch>,
    pub(super) generation: u64,
    // Host confirmation is irreversible, even when publishing the last cue fails.
    pub(super) settlement: Option<u64>,
    pub(super) entries: BTreeMap<AudioCueKey, Entry>,
    pub(super) stats: AudioRollbackSnapshot,
}
impl AudioRollbackReconciler {
    pub fn physical_starts(&self, key: AudioCueKey) -> u32 {
        self.entries.get(&key).map_or(0, |e| e.starts)
    }
    pub fn voice(&self, key: AudioCueKey) -> Option<&OneShot> {
        self.entries.get(&key)?.shot.as_ref()
    }
    pub fn snapshot(&self) -> AudioRollbackSnapshot {
        self.stats
    }
    pub fn discard_replay_batch(&mut self) {
        self.batch = None;
    }
}
