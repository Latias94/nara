use std::{borrow::Cow, collections::BTreeMap, fmt, time::Duration};

use kira::{
    Decibels,
    effect::EffectBuilder,
    track::{SendTrackBuilder, SendTrackHandle, SendTrackId, TrackBuilder},
};

use crate::{
    AudioError, AudioMixer,
    backend::OutputBackend,
    dsp::{
        DspParameterError, EffectChainControl, finite_range, low_pass, reverb_builder,
        validate_frequency, validate_reverb,
    },
};

use super::{AudioBusId, decibels, tween};

/// Hard limit on named reverb sends per mixer.
pub const MAX_SEND_TRACKS: usize = 8;

/// Stable name for a reverb return in the mixer.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AudioSendId(Cow<'static, str>);

impl AudioSendId {
    #[must_use]
    pub fn new(name: impl Into<Cow<'static, str>>) -> Self {
        Self(name.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AudioSendId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Number of send tracks reserved at mixer creation. `0` disables the pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SendPoolConfig {
    pub capacity: usize,
}

impl Default for SendPoolConfig {
    fn default() -> Self {
        Self {
            capacity: MAX_SEND_TRACKS,
        }
    }
}

impl SendPoolConfig {
    pub(super) fn validate(self) -> Result<(), AudioError> {
        if self.capacity > MAX_SEND_TRACKS {
            return Err(AudioError::SendTrackCapacity);
        }
        Ok(())
    }
}

/// A wet-only reverb return. `gain` is the return's linear gain into master.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(default, deny_unknown_fields))]
pub struct ReverbSendConfig {
    pub gain: f32,
    pub feedback: f32,
    pub damping: f32,
    pub stereo_width: f32,
    /// Optional low-pass cutoff before the reverb, in Hz.
    pub pre_filter_hz: Option<f32>,
}

impl Default for ReverbSendConfig {
    fn default() -> Self {
        Self {
            gain: 1.0,
            feedback: 0.85,
            damping: 0.2,
            stereo_width: 1.0,
            pre_filter_hz: None,
        }
    }
}

impl ReverbSendConfig {
    pub fn validate(&self) -> Result<(), DspParameterError> {
        finite_range("send gain", self.gain, 0.0..=2.0)?;
        validate_reverb(self.feedback, self.damping, self.stereo_width)?;
        if let Some(hz) = self.pre_filter_hz {
            validate_frequency("pre_filter_hz", hz)?;
        }
        Ok(())
    }
}

pub(super) struct SendPool {
    slots: Vec<SendSlot>,
    names: BTreeMap<AudioSendId, usize>,
}

struct SendSlot {
    track: SendTrackHandle,
    effects: EffectChainControl,
    config: Option<ReverbSendConfig>,
}

impl SendPool {
    pub(super) fn new(
        backend: &mut OutputBackend,
        config: SendPoolConfig,
    ) -> Result<Self, AudioError> {
        let mut slots = Vec::with_capacity(config.capacity);
        for _ in 0..config.capacity {
            let (effect, effects) = EffectChainControl::new(true);
            let track = backend
                .add_send_track(SendTrackBuilder::new().with_built_effect(effect))
                .map_err(|_| AudioError::SendTrackCapacity)?;
            slots.push(SendSlot {
                track,
                effects,
                config: None,
            });
        }
        Ok(Self {
            slots,
            names: BTreeMap::new(),
        })
    }

    pub(super) fn wire(&self, builder: TrackBuilder) -> TrackBuilder {
        // Kira can tween an existing route but cannot add a route once the bus is built.
        self.slots.iter().fold(builder, |builder, slot| {
            builder.with_send(slot.track.id(), Decibels::SILENCE)
        })
    }

    pub(super) fn available(&self) -> usize {
        self.slots.len() - self.names.len()
    }

    pub(super) fn contains(&self, id: &AudioSendId) -> bool {
        self.names.contains_key(id)
    }

    pub(super) fn names(&self) -> impl Iterator<Item = &AudioSendId> {
        self.names.keys()
    }

    pub(super) fn configure(
        &mut self,
        id: AudioSendId,
        config: ReverbSendConfig,
    ) -> Result<(), AudioError> {
        let index = self.names.get(&id).copied().unwrap_or(self.names.len());
        let slot = self
            .slots
            .get_mut(index)
            .ok_or(AudioError::SendTrackCapacity)?;
        if slot.config != Some(config) {
            let mut chain = Vec::with_capacity(2);
            if let Some(hz) = config.pre_filter_hz {
                chain.push(low_pass(hz).build().0);
            }
            chain.push(
                reverb_builder(config.feedback, config.damping, config.stereo_width, 1.0)
                    .build()
                    .0,
            );
            slot.effects.replace(chain);
            slot.track
                .set_volume(decibels(config.gain), tween(Duration::ZERO));
            slot.config = Some(config);
        }
        self.names.insert(id, index);
        Ok(())
    }

    pub(super) fn track_id(&self, id: &AudioSendId) -> Result<SendTrackId, AudioError> {
        self.names
            .get(id)
            .and_then(|&index| self.slots.get(index))
            .map(|slot| slot.track.id())
            .ok_or_else(|| AudioError::UnknownSend(id.clone()))
    }
}

impl AudioMixer {
    /// Assigns a reserved send slot to a named wet reverb return. Existing buses can use it
    /// immediately with [`Self::set_bus_send_level`].
    pub fn add_reverb_send(
        &mut self,
        id: AudioSendId,
        config: ReverbSendConfig,
    ) -> Result<(), AudioError> {
        if id.as_str().trim().is_empty() {
            return Err(AudioError::EmptySendName);
        }
        if self.sends.contains(&id) {
            return Err(AudioError::DuplicateSend(id));
        }
        config.validate()?;
        self.sends.configure(id, config)
    }

    /// Sets a post-fader send gain in `0.0..=2.0`. Kira tweens the route in decibels on the
    /// audio clock. Reverb already in the return continues to decay after the input fades out.
    pub fn set_bus_send_level(
        &mut self,
        bus: &AudioBusId,
        send: &AudioSendId,
        level: f32,
        fade: Duration,
    ) -> Result<(), AudioError> {
        finite_range("send level", level, 0.0..=2.0)?;
        let track_id = self.sends.track_id(send)?;
        self.sound_bus(bus)?
            .track
            .set_send(track_id, decibels(level), tween(fade))
            .map_err(|_| AudioError::MissingSendRoute {
                bus: bus.clone(),
                send: send.clone(),
            })
    }
}
