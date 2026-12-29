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
    /// Linear gain, clamped to 0..=2 at the replay boundary.
    pub volume: f32,
    /// Playback ratio, clamped to 0.25..=4 at the replay boundary.
    pub pitch: f32,
    pub priority: u8,
    pub policy: AudioConfirmationPolicy,
    pub payload_fingerprint: u64,
}

impl AudioCueIntent {
    /// A unity-gain, normal-speed SFX cue with explicit confirmation policy.
    #[must_use]
    pub fn new(key: AudioCueKey, clip: Handle<AudioClip>, policy: AudioConfirmationPolicy) -> Self {
        Self {
            key,
            clip,
            bus: AudioBusId::SFX,
            volume: 1.0,
            pitch: 1.0,
            priority: 0,
            policy,
            payload_fingerprint: 0,
        }
    }
}
