use std::time::Duration;

use crate::{
    AudioBusId, AudioError, AudioMixAsset, AudioMixSnapshot, AudioMixer, AudioSendId, BusDucking,
    MAX_AUDIO_BUSES, dsp::chain_memory_bytes,
};

use super::tween;

impl AudioMixer {
    /// Installs a mix's sends and buses and applies its master settings. Existing buses keep
    /// their routes to parents, active voices, pause, mute, and solo state. Matching insert chains
    /// keep their DSP history. Sends omitted from the mix are removed, and omitted send levels on
    /// declared buses are set to silence.
    pub fn apply_mix(&mut self, mix: &AudioMixAsset) -> Result<(), AudioError> {
        let source = mix.source();
        let new_buses = source
            .buses
            .iter()
            .filter(|bus| !self.buses.contains_key(bus.name.as_str()))
            .count();
        if self.buses.len() + new_buses > MAX_AUDIO_BUSES {
            return Err(AudioError::BusCapacity);
        }
        if source.sends.len() > self.sends.capacity() {
            return Err(AudioError::SendTrackCapacity);
        }

        self.reap_dsp();
        let budget = self.master.effects.budget();
        let format = budget.format();
        let mut requested = self
            .master
            .effects
            .replacement_bytes(&source.master_effects, format);
        for bus in &source.buses {
            let bytes = if let Some(existing) = self.buses.get(bus.name.as_str()) {
                existing.mix.effects.replacement_bytes(&bus.effects, format)
            } else {
                chain_memory_bytes(bus.effects.iter().copied(), format)
            };
            requested = requested.saturating_add(bytes);
        }
        for send in &source.sends {
            requested = requested.saturating_add(self.sends.replacement_bytes(
                &send.name,
                send.config,
                format,
            ));
        }
        budget.check(requested)?;

        let obsolete: Vec<_> = self
            .sends
            .names()
            .filter(|id| {
                source
                    .sends
                    .binary_search_by(|send| send.name.as_str().cmp(id.as_str()))
                    .is_err()
            })
            .cloned()
            .collect();
        for id in obsolete {
            self.remove_reverb_send(&id)?;
        }
        for send in &source.sends {
            self.sends
                .configure(AudioSendId::new(send.name.clone()), send.config, format)?;
        }
        let send_names: Vec<_> = source
            .sends
            .iter()
            .map(|send| AudioSendId::new(send.name.clone()))
            .collect();
        for bus in &source.buses {
            let id = AudioBusId::new(bus.name.clone());
            if let Some(existing) = self.buses.get_mut(&id) {
                existing
                    .mix
                    .effects
                    .configure(&bus.effects, format, || None);
            } else {
                self.install_bus(id.clone(), &AudioBusId::MASTER, &bus.effects, format)?;
            }
            self.set_bus_volume(&id, bus.volume)?;
            for send in &send_names {
                let level = bus
                    .send_levels
                    .get(send.as_str())
                    .copied()
                    .unwrap_or_default();
                self.set_bus_send_level(&id, send, level, Duration::ZERO)?;
            }
        }
        for bus in &source.buses {
            let ducking = bus.ducking.as_ref().map(|ducking| BusDucking {
                trigger: AudioBusId::new(ducking.trigger.clone()),
                threshold: ducking.threshold,
                duck_gain: ducking.duck_gain,
                attack: Duration::from_secs_f64(f64::from(ducking.attack_ms) / 1000.0),
                release: Duration::from_secs_f64(f64::from(ducking.release_ms) / 1000.0),
            });
            self.set_bus_ducking(&AudioBusId::new(bus.name.clone()), ducking)?;
        }
        self.master
            .effects
            .configure(&source.master_effects, format, || None);
        self.set_bus_volume(&AudioBusId::MASTER, source.master_volume)?;
        if source.master_limiter.is_none()
            && matches!(
                self.profile,
                crate::MasteringProfile::ProductionSafe | crate::MasteringProfile::LowLatency
            )
        {
            return Ok(());
        }
        self.set_master_limiter(source.master_limiter)
    }

    /// Tweens the named snapshot's sparse overrides on the render clock. Checks that every
    /// referenced control exists and each targeted insert matches the mix before sending updates.
    pub fn transition_to_snapshot(
        &mut self,
        mix: &AudioMixAsset,
        snapshot_name: &str,
        duration: Duration,
    ) -> Result<(), AudioError> {
        let snapshot = mix
            .snapshot(snapshot_name)
            .ok_or_else(|| AudioError::UnknownSnapshot(snapshot_name.to_owned()))?;
        self.check_snapshot_targets(mix, snapshot)?;
        let transition = tween(duration);

        for (name, target) in &snapshot.buses {
            let id = AudioBusId::new(name.clone());
            let bus = self.mix_mut(&id)?;
            if let Some(volume) = target.volume {
                bus.settings.volume = volume;
            }
            if let Some(muted) = target.muted {
                bus.settings.muted = muted;
            }
            if target.volume.is_some() || target.muted.is_some() {
                bus.apply_gain(Some(duration));
            }
            for (&index, effect) in &target.effects {
                self.effect_control(&id, usize::from(index))?.set_mix(
                    effect.mix,
                    effect.bypassed,
                    transition,
                );
            }
            for (send, &level) in &target.send_levels {
                self.set_bus_send_level(&id, &AudioSendId::new(send.clone()), level, duration)?;
            }
        }
        if let Some(enabled) = snapshot.master_limiter_enabled {
            self.master_limiter.set_enabled(enabled, transition);
        }
        Ok(())
    }

    fn check_snapshot_targets(
        &self,
        asset: &AudioMixAsset,
        snapshot: &AudioMixSnapshot,
    ) -> Result<(), AudioError> {
        if snapshot.master_limiter_enabled.is_some() && self.master_limiter.settings().is_none() {
            return Err(AudioError::MissingMasterLimiter);
        }
        for (name, target) in &snapshot.buses {
            let bus = AudioBusId::new(name.clone());
            let mix = self.mix(&bus)?;
            if !target.effects.is_empty() {
                let source = asset.source();
                let expected = if bus == AudioBusId::MASTER {
                    &source.master_effects[..]
                } else {
                    source
                        .buses
                        .binary_search_by(|bus| bus.name.cmp(name))
                        .map_or(&[][..], |index| &source.buses[index].effects[..])
                };
                for &index in target.effects.keys() {
                    let index = usize::from(index);
                    let control = mix.effects.controls.get(index).ok_or_else(|| {
                        AudioError::UnknownBusEffect {
                            bus: bus.clone(),
                            index,
                        }
                    })?;
                    if !expected
                        .get(index)
                        .is_some_and(|config| config.same_layout(control.config()))
                    {
                        return Err(AudioError::BusEffectLayoutMismatch { bus, index });
                    }
                }
            }
            for send in target.send_levels.keys() {
                self.sends.route(&AudioSendId::new(send.clone()))?;
            }
        }
        Ok(())
    }
}
