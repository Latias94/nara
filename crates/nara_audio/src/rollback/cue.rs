use crate::{AudioBusId, AudioClip};
use nara_asset::Handle;
/// Authored UUID or host-assigned stable identifier including spawn generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AudioSourceId(pub u128);
/// Include a deterministic occurrence ordinal for repeated events within a tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CueId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AudioCueKey {
    pub sim_tick: u64,
    pub source: AudioSourceId,
    pub cue: CueId,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioConfirmationPolicy {
    Speculative { grace_frames: u32, fade_frames: u32 },
    ConfirmedOnly,
}
#[derive(Clone, Debug, PartialEq)]
pub struct AudioCueIntent {
    pub key: AudioCueKey,
    pub clip: Handle<AudioClip>,
    pub bus: AudioBusId,
    pub priority: u8,
    pub policy: AudioConfirmationPolicy,
    pub payload_fingerprint: u64,
}
