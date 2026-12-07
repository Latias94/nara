use std::time::Duration;

use crate::{
    AudioBusId, AudioError, AudioMixAsset, AudioMixSnapshot, AudioMixer, AudioSendId, BusDucking,
    MAX_AUDIO_BUSES,
};

use super::tween;

impl AudioMixer {
    /// Installs a mix's sends and buses and applies its master settings. Existing buses keep
    /// their routes to parents, active voices, pause, mute, and solo state. For each declared
    /// bus, a send omitted from its initial levels is set to silence.
    pub fn apply_mix(&mut self, mix: &AudioMixAsset) -> Result<(), AudioError> {
        let source = mix.source();
        let new_buses = source
            .buses
            .iter()
            .filter(|bus| !self.buses.contains_key(&AudioBusId::new(bus.name.clone())))
            .count();
        if self.buses.len() + new_buses > MAX_AUDIO_BUSES {
            return Err(AudioError::BusCapacity);
        }
        let new_sends = source
            .sends
            .iter()
            .filter(|send| !self.sends.contains(&AudioSendId::new(send.name.clone())))
            .count();
        if new_sends > self.sends.available() {
            return Err(AudioError::SendTrackCapacity);
        }

        for send in &source.sends {
            self.sends
                .configure(AudioSendId::new(send.name.clone()), send.config)?;
        }
        let send_names: Vec<_> = self.sends.names().cloned().collect();
        for bus in &source.buses {
            let id = AudioBusId::new(bus.name.clone());
            if let Some(existing) = self.buses.get_mut(&id) {
                existing.mix.effects.configure(&bus.effects);
            } else {
                self.add_bus_with_effects(id.clone(), &bus.effects)?;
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
        self.master.effects.configure(&source.master_effects);
        self.set_bus_volume(&AudioBusId::MASTER, source.master_volume)?;
        self.set_master_limiter(source.master_limiter)
    }

    /// Tweens the named snapshot's sparse overrides on the render clock. Checks that every
    /// referenced control exists in the mixer before sending any updates.
    pub fn transition_to_snapshot(
        &mut self,
        mix: &AudioMixAsset,
        snapshot_name: &str,
        duration: Duration,
    ) -> Result<(), AudioError> {
        let snapshot = mix
            .snapshot(snapshot_name)
            .ok_or_else(|| AudioError::UnknownSnapshot(snapshot_name.to_owned()))?;
        self.check_snapshot_targets(snapshot)?;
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

    fn check_snapshot_targets(&self, snapshot: &AudioMixSnapshot) -> Result<(), AudioError> {
        if snapshot.master_limiter_enabled.is_some() && self.master_limiter.settings().is_none() {
            return Err(AudioError::MissingMasterLimiter);
        }
        for (name, target) in &snapshot.buses {
            let bus = AudioBusId::new(name.clone());
            let mix = self.mix(&bus)?;
            if let Some((&index, _)) = target.effects.last_key_value()
                && usize::from(index) >= mix.effects.controls.len()
            {
                return Err(AudioError::UnknownBusEffect {
                    bus,
                    index: usize::from(index),
                });
            }
            for send in target.send_levels.keys() {
                self.sends.track_id(&AudioSendId::new(send.clone()))?;
            }
        }
        Ok(())
    }
}
