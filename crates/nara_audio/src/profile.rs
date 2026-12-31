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

/// Baseline capacities for new streams. Existing rings keep their original storage.
#[derive(nara_ecs::Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmStreamBudget {
    pub native_batches: usize,
    pub cooperative_frames: usize,
}
impl Default for PcmStreamBudget {
    fn default() -> Self {
        Self {
            native_batches: 16,
            cooperative_frames: 4096,
        }
    }
}
impl PcmStreamBudget {
    pub fn effective(self, level: nara_core::MemoryPressureLevel) -> Self {
        let divisor = pressure_divisor(level);
        Self {
            native_batches: (self.native_batches / divisor).max(1),
            cooperative_frames: (self.cooperative_frames / divisor).max(1),
        }
    }
}
/// Cloned by control-side stream preparations so a caller holding an unarmed
/// prefetch observes a pressure change on its next fill, even outside ECS.
#[derive(Clone, Default)]
pub(crate) struct PcmPressure(std::sync::Arc<std::sync::atomic::AtomicU8>);
impl PcmPressure {
    pub fn set(&self, level: nara_core::MemoryPressureLevel) {
        self.0
            .store(level as u8, std::sync::atomic::Ordering::Release);
    }
    pub fn get(&self) -> nara_core::MemoryPressureLevel {
        use nara_core::MemoryPressureLevel::*;
        match self.0.load(std::sync::atomic::Ordering::Acquire) {
            n if n == Critical as u8 => Critical,
            n if n == Elevated as u8 => Elevated,
            _ => Nominal,
        }
    }
}
pub(crate) fn pressure_divisor(level: nara_core::MemoryPressureLevel) -> usize {
    use nara_core::MemoryPressureLevel::*;
    match level {
        Nominal => 1,
        Elevated => 2,
        Critical => 4,
    }
}
impl crate::AudioMixer {
    pub fn pcm_budget(&self) -> PcmStreamBudget {
        self.pump.budget
    }
    pub fn pcm_pressure(&self) -> nara_core::MemoryPressureLevel {
        self.pump.pressure.get()
    }
}
pub(crate) fn govern_pcm(
    ledger: Option<nara_ecs::Res<nara_asset::MemoryLedgerResource>>,
    baseline: Option<nara_ecs::Res<PcmStreamBudget>>,
    mut mixer: nara_ecs::ResMut<crate::AudioMixer>,
    director: Option<nara_ecs::ResMut<crate::MusicDirector>>,
) {
    let level = ledger
        .map(|l| l.pressure(nara_core::MemoryDomainClass::CpuLinear))
        .unwrap_or_default();
    mixer.pump.pressure.set(level);
    mixer.pump.budget = baseline
        .as_deref()
        .copied()
        .unwrap_or_default()
        .effective(level);
    if level == nara_core::MemoryPressureLevel::Critical {
        if mixer.has_active_bgm() {
            mixer.cancel_bgm_preparation();
        }
        if let Some(mut director) = director {
            director.discard_prefetch();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::MemoryPressureLevel::*;
    #[test]
    fn a12_a14_baseline() {
        let base = PcmStreamBudget::default();
        for (level, n, c) in [
            (Elevated, 8, 2048),
            (Critical, 4, 1024),
            (Critical, 4, 1024),
            (Nominal, 16, 4096),
        ] {
            assert_eq!(
                base.effective(level),
                PcmStreamBudget {
                    native_batches: n,
                    cooperative_frames: c
                }
            );
        }
        let custom = PcmStreamBudget {
            native_batches: 10,
            cooperative_frames: 1024,
        };
        assert_eq!(custom.effective(Nominal), custom);
        assert_eq!(custom.effective(Elevated).native_batches, 5);
    }
    #[test]
    fn governor_follows_ledger_across_pressure_transitions() {
        use nara_core::{MemoryCeilingProfile, MemoryDomain, MemoryLedger};
        use nara_ecs::bevy_ecs::system::RunSystemOnce;
        let ledger = MemoryLedger::new(MemoryCeilingProfile::Custom {
            cpu_linear_cap_bytes: 1000,
            gpu_resident_cap_bytes: 1000,
        });
        let mut world = nara_ecs::World::new();
        world.insert_resource(crate::AudioMixer::mock().unwrap());
        world.insert_resource(nara_asset::MemoryLedgerResource::new(ledger.clone()));
        let base = PcmStreamBudget {
            native_batches: 12,
            cooperative_frames: 3200,
        };
        world.insert_resource(base);
        let mut check = |level| {
            world.run_system_once(govern_pcm).unwrap();
            let m = world.resource::<crate::AudioMixer>();
            assert_eq!(m.pcm_pressure(), level);
            assert_eq!(m.pcm_budget(), base.effective(level));
        };
        let a = ledger.record_unbounded(MemoryDomain::CpuSegmentCache, 760);
        check(Elevated);
        let b = ledger.record_unbounded(MemoryDomain::CpuSceneStaging, 180);
        check(Critical);
        check(Critical);
        drop((a, b));
        check(Nominal);
    }
    #[test]
    fn a18_optional_provider() {
        use nara_ecs::bevy_ecs::system::RunSystemOnce;
        let mut w = nara_ecs::World::new();
        w.insert_resource(crate::AudioMixer::mock().unwrap());
        w.run_system_once(govern_pcm).unwrap();
        let m = w.resource::<crate::AudioMixer>();
        assert_eq!(m.pcm_pressure(), Nominal);
        assert_eq!(m.pcm_budget(), PcmStreamBudget::default());
    }
}
