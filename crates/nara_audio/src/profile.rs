use crate::{AudioAcousticBudget, AudioVoiceBudget, VoiceAdmissionLimits};

/// Initial presentation budgets. Gameplay ray counts are independent of the output device.
#[derive(Clone, Copy, Debug)]
pub struct AudioRuntimeProfile {
    pub acoustics: AudioAcousticBudget,
    pub voices: VoiceAdmissionLimits,
    pub players: AudioVoiceBudget,
    pub music_prime_frames: usize,
    pub music_fill_frames: usize,
}
impl Default for AudioRuntimeProfile {
    fn default() -> Self {
        Self::for_web(cfg!(target_family = "wasm"))
    }
}
impl AudioRuntimeProfile {
    pub fn for_web(web: bool) -> Self {
        let scale = if web { 2 } else { 1 };
        Self {
            acoustics: AudioAcousticBudget {
                gameplay_rays_per_tick: 64,
                realtime_rays_per_frame: if web { 16 } else { 64 },
                max_active_probes: 512,
                max_zone_sends_per_voice: if web { 2 } else { 4 },
                max_stale_ticks: 16,
            },
            voices: VoiceAdmissionLimits {
                physical: 128 / scale,
                virtual_voices: 1024 / scale,
                streams: 16 / scale,
                retiring: 16 / scale,
                protected_music: 8 / scale,
                protected_dialogue: 8 / scale,
                automated_starts: 128 / scale,
            },
            players: AudioVoiceBudget {
                max_physical_voices: 128 / scale,
                audibility_threshold: 0.0001,
            },
            music_prime_frames: if web { 8192 } else { 4096 },
            music_fill_frames: 4096,
        }
    }
}
