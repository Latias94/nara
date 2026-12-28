use super::*;
use crate::{AudioRollbackSnapshot, OneShot};
use nara_app::{CueError, PresentationCueKey, PresentationCueReconciler};
pub const MAX_ROLLBACK_CUES: usize = nara_app::MAX_PRESENTATION_CUES;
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
}
impl AudioRollbackReconciler {
    pub fn physical_starts(&self, key: AudioCueKey) -> u32 {
        self.core.physical_starts(key.into())
    }
    pub fn voice(&self, key: AudioCueKey) -> Option<&OneShot> {
        self.core.binding(key.into())
    }
    pub fn snapshot(&self) -> AudioRollbackSnapshot {
        self.stats
    }
    pub fn discard_replay_batch(&mut self) {
        self.core.discard_replay_batch();
    }
}
