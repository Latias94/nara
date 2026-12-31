use super::*;
use crate::{AudioRollbackSnapshot, OneShot};
use nara_app::{CueError, PresentationCueKey, PresentationCueReconciler};
#[derive(Debug, thiserror::Error)]
pub enum AudioRollbackError {
    #[error("replay interval is incomplete, malformed or already confirmed")]
    InvalidBatch,
    #[error("unconfirmed audio ledger is full")]
    RollbackLedgerPressure,
    #[error("deferred audio cue expired before playback")]
    Expired,
    #[error("audio cue is not resident")]
    NotResident,
    #[error(transparent)]
    Audio(#[from] crate::AudioError),
}
impl<E: Into<AudioRollbackError>> From<CueError<E>> for AudioRollbackError {
    fn from(error: CueError<E>) -> Self {
        match error {
            CueError::InvalidBatch | CueError::Rejected(_) => Self::InvalidBatch,
            CueError::CueLedgerPressure => Self::RollbackLedgerPressure,
            CueError::Publication(e) => e.into(),
        }
    }
}
impl From<std::convert::Infallible> for AudioRollbackError {
    fn from(never: std::convert::Infallible) -> Self {
        match never {}
    }
}
impl From<AudioCueKey> for PresentationCueKey {
    fn from(key: AudioCueKey) -> Self {
        Self {
            sim_tick: key.sim_tick,
            source: key.source.0,
            cue: key.cue.0,
        }
    }
}
impl nara_app::PresentationCue for AudioCueIntent {
    fn key(&self) -> PresentationCueKey {
        self.key.into()
    }
    fn policy(&self) -> nara_app::CueConfirmationPolicy {
        match self.policy {
            AudioConfirmationPolicy::ConfirmedOnly => {
                nara_app::CueConfirmationPolicy::ConfirmedOnly
            }
            AudioConfirmationPolicy::Speculative { .. } => {
                nara_app::CueConfirmationPolicy::Speculative
            }
        }
    }
}
#[derive(Default, nara_ecs::Resource)]
pub struct AudioRollbackReconciler {
    pub(super) core: PresentationCueReconciler<AudioCueIntent, OneShot>,
    pub(super) stats: AudioRollbackSnapshot,
    pub(super) expired: std::collections::BTreeMap<AudioCueKey, AudioCueIntent>,
    pub(super) receipts: std::collections::BTreeMap<AudioCueKey, StartReceipt>,
    pub(super) duplicates: std::sync::Arc<std::sync::atomic::AtomicU64>,
}
impl AudioRollbackReconciler {
    /// Stop all bound voices (including deferred starts) and forget this match.
    /// A fresh counter isolates the next match from late render callbacks.
    pub fn reset(&mut self, mixer: &mut crate::AudioMixer) {
        for &key in self.receipts.keys() {
            if let Some(voice) = self.voice(key) {
                voice.stop();
            }
        }
        *self = Self::default();
        mixer.rollback = self.snapshot();
        mixer.rollback_duplicates = self.duplicates.clone();
    }

    pub fn physical_starts(&self, key: AudioCueKey) -> u32 {
        self.core.physical_starts(key.into())
    }
    pub fn state(&self, key: AudioCueKey) -> Option<nara_app::CueState> {
        if self.voice(key).is_some_and(OneShot::expired) {
            return Some(nara_app::CueState::ExpiredTombstone);
        }
        self.core.state(key.into())
    }
    pub fn voice(&self, key: AudioCueKey) -> Option<&OneShot> {
        self.core.binding(key.into())
    }
    pub fn snapshot(&self) -> AudioRollbackSnapshot {
        AudioRollbackSnapshot {
            duplicate_starts: self.duplicates.load(std::sync::atomic::Ordering::Acquire),
            ..self.stats
        }
    }
    pub fn discard_replay_batch(&mut self) {
        self.core.discard_replay_batch();
    }
}

/// Shared by all physical voices admitted for one unchanged cue payload.
#[derive(Clone, Default)]
pub(crate) struct StartReceipt {
    pub(super) started: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(super) duplicates: std::sync::Arc<std::sync::atomic::AtomicU64>,
}
impl StartReceipt {
    pub(crate) fn record(&self) {
        use std::sync::atomic::Ordering;
        if self.started.swap(true, Ordering::AcqRel) {
            self.duplicates.fetch_add(1, Ordering::Release);
        }
    }
}
