use std::time::Duration;

use crate::{
    AudioBusId, AudioError, AudioMixer, BusEffectConfig, LookaheadLimiterHandle,
    LookaheadLimiterSettings, MAX_EFFECTS_PER_BUS,
    dsp::{EffectControl, validate_frequency, validate_mix},
};

use super::tween;

pub(super) fn validate_chain(effects: &[BusEffectConfig]) -> Result<(), AudioError> {
    if effects.len() > MAX_EFFECTS_PER_BUS {
        return Err(AudioError::EffectCapacity);
    }
    for effect in effects {
        effect.validate()?;
    }
    Ok(())
}

impl AudioMixer {
    /// Returns the first DSP preparation failure since the last successful sync.
    #[must_use]
    pub fn dsp_error(&self) -> Option<&str> {
        self.dsp_error.as_deref()
    }

    /// Reclaims retired DSP state and prepares inserts for the current output format. AudioPlugin
    /// calls this during its mixer updates. Custom control loops can call it after device changes.
    /// While waiting for preparation, an incompatible compiled graph remains silent.
    pub fn sync_dsp(&mut self) -> Result<(), AudioError> {
        self.service_bgm();
        self.reap_dsp();
        let revision = self.render_control()?.stamp(0).format_revision;
        let format = self.master.effects.budget().format();
        self.master.effects.discard_stale_pending(format);
        self.sends.discard_stale_pending(format);
        for bus in self.buses.values_mut() {
            bus.mix.effects.discard_stale_pending(format);
        }
        let requested = self.buses.values().fold(
            self.master
                .effects
                .reprepare_bytes(format)
                .saturating_add(self.sends.reprepare_bytes(format)),
            |bytes, bus| bytes.saturating_add(bus.mix.effects.reprepare_bytes(format)),
        );
        if let Err(error) = self.master.effects.budget().check(requested) {
            self.dsp_error.get_or_insert_with(|| {
                let message = error.to_string();
                eprintln!("Nara audio could not prepare DSP: {message}");
                message
            });
            return Err(error);
        }
        if let Err(error) = self.sync_graph() {
            self.dsp_error.get_or_insert_with(|| error.to_string());
            return Err(error);
        }
        self.master.effects.reprepare(format, || None);
        for bus in self.buses.values_mut() {
            bus.mix.effects.reprepare(format, || None);
        }
        self.sends.reprepare(format);
        self.render_control()?.prepared(revision);
        self.dsp_error = None;
        Ok(())
    }

    pub(super) fn reap_dsp(&mut self) {
        self.reap_voices();
        self.dry.reap();
        self.graph_sender.reap();
        if let Some(g) = &mut self.graph {
            g.updates.reap();
            for m in g.auxes.values_mut() {
                m.effects.reap();
            }
        }
        self.master.effects.reap();
        for bus in self.buses.values_mut() {
            bus.mix.effects.reap();
        }
        self.sends.reap();
    }

    /// Adds a bus routed to master with its ordered DSP inserts.
    pub fn add_bus_with_effects(
        &mut self,
        id: AudioBusId,
        effects: &[BusEffectConfig],
    ) -> Result<(), AudioError> {
        self.create_sub_bus_with_effects(id, AudioBusId::MASTER, effects)
    }

    /// Installs or updates the final limiter after master gain. `None` removes its latency.
    pub fn set_master_limiter(
        &mut self,
        settings: impl Into<Option<LookaheadLimiterSettings>>,
    ) -> Result<(), AudioError> {
        self.apply_limiter(settings.into())?;
        self.base_profile = self.profile;
        Ok(())
    }
    pub(super) fn apply_limiter(
        &mut self,
        settings: Option<LookaheadLimiterSettings>,
    ) -> Result<(), AudioError> {
        if let Some(settings) = settings {
            settings.validate()?;
        }
        self.master_limiter.set_settings(settings);
        self.profile = settings.map_or(
            crate::MasteringProfile::Measurement,
            crate::MasteringProfile::Custom,
        );
        Ok(())
    }

    /// Returns the final master limiter's meter and settings.
    #[must_use]
    pub fn master_limiter(&self) -> &LookaheadLimiterHandle {
        &self.master_limiter
    }

    /// Looks up a limiter insert by its zero-based index in the bus chain.
    #[must_use]
    pub fn bus_limiter(&self, bus: &AudioBusId, index: usize) -> Option<&LookaheadLimiterHandle> {
        self.mix(bus).ok()?.effects.controls.get(index)?.limiter()
    }

    /// Updates an installed limiter insert's parameters at the next audio buffer boundary.
    /// Setting `enabled` also selects whether the insert is bypassed.
    pub fn set_bus_limiter(
        &mut self,
        bus: &AudioBusId,
        index: usize,
        settings: LookaheadLimiterSettings,
    ) -> Result<(), AudioError> {
        settings.validate()?;
        if self.graph.is_some()
            && self
                .bus_limiter(bus, index)
                .and_then(|h| h.settings())
                .is_some_and(|s| s.lookahead_ms != settings.lookahead_ms)
        {
            // A latency edit changes the delay on every converging edge.
            let mut source = self.live_source();
            let effects = if *bus == AudioBusId::MASTER {
                &mut source.master.effects
            } else if let Some(aux) = source.auxes.iter_mut().find(|a| a.name == bus.as_str()) {
                &mut aux.effects
            } else {
                &mut source
                    .buses
                    .iter_mut()
                    .find(|b| b.name == bus.as_str())
                    .unwrap()
                    .effects
            };
            effects[index] = BusEffectConfig::LookaheadLimiter(settings);
            return self.install_graph(super::AudioMixGraph::compile(&source)?);
        }
        self.effect_control(bus, index)?
            .set_limiter_settings(settings)
            .ok_or_else(|| AudioError::NotALimiter {
                bus: bus.clone(),
                index,
            })
    }

    /// Tweens an insert's dry/wet mix. For an EQ band, `mix` scales the configured gain in dB.
    pub fn set_bus_effect_mix(
        &mut self,
        bus: &AudioBusId,
        index: usize,
        mix: f32,
        fade: Duration,
    ) -> Result<(), AudioError> {
        validate_mix(mix)?;
        self.effect_control(bus, index)?
            .set_mix(Some(mix), None, tween(fade));
        Ok(())
    }

    /// Fades to dry or back to the insert's current mix. A bypassed limiter retains its latency.
    pub fn set_bus_effect_bypassed(
        &mut self,
        bus: &AudioBusId,
        index: usize,
        bypassed: bool,
        fade: Duration,
    ) -> Result<(), AudioError> {
        self.effect_control(bus, index)?
            .set_mix(None, Some(bypassed), tween(fade));
        Ok(())
    }

    /// Tweens a filter insert's cutoff in Hz on the audio clock.
    pub fn set_filter_cutoff(
        &mut self,
        bus: &AudioBusId,
        index: usize,
        cutoff_hz: f32,
        fade: Duration,
    ) -> Result<(), AudioError> {
        validate_frequency("cutoff_hz", cutoff_hz)?;
        self.effect_control(bus, index)?
            .set_filter_cutoff(cutoff_hz, tween(fade))
            .ok_or_else(|| AudioError::NotAFilter {
                bus: bus.clone(),
                index,
            })
    }

    pub(super) fn effect_control(
        &mut self,
        bus: &AudioBusId,
        index: usize,
    ) -> Result<&mut EffectControl, AudioError> {
        self.mix_mut(bus)?
            .effects
            .controls
            .get_mut(index)
            .ok_or_else(|| AudioError::UnknownBusEffect {
                bus: bus.clone(),
                index,
            })
    }
}

#[cfg(test)]
mod tests;
