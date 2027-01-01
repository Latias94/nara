use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use kira::{Frame, effect::Effect, info::Info};

use crate::{
    AudioError, AudioMixer, BusEffectConfig, FilterMode,
    dsp::{
        ChainKind, DspBudget, DspFormat, DspParameterError, EffectChainControl, chain_memory_bytes,
        finite_range, validate_frequency, validate_reverb,
    },
};

use super::{AudioBusId, decibels, tween};

mod routing;

use routing::{SendInput, SendRouting};
pub(super) use routing::{
    SendRouteControls, SendTap, VoiceSendBus, VoiceSendControl, VoiceSendTap,
};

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

impl std::borrow::Borrow<str> for AudioSendId {
    fn borrow(&self) -> &str {
        self.as_str()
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

pub(super) struct SendPlan(BTreeMap<AudioSendId, usize>);

pub(super) struct SendPool {
    slots: Vec<SendSlot>,
    names: BTreeMap<AudioSendId, usize>,
    routing: Option<Arc<SendRouting>>,
}

struct SendSlot {
    config: ReverbSendConfig,
    gain: Arc<std::sync::atomic::AtomicU32>,
    effects: EffectChainControl,
    revision: Arc<AtomicU64>,
}

// Use the same filter, reverb, re-preparation, and budgeting as bus inserts.
fn send_chain(config: ReverbSendConfig) -> ([BusEffectConfig; 2], usize) {
    let filter = BusEffectConfig::Filter {
        mode: FilterMode::LowPass,
        cutoff_hz: config.pre_filter_hz.unwrap_or(20_000.0),
        resonance: 0.0,
        mix: 1.0,
    };
    let reverb = BusEffectConfig::Reverb {
        feedback: config.feedback,
        damping: config.damping,
        stereo_width: config.stereo_width,
        mix: 1.0,
    };
    (
        [filter, reverb],
        usize::from(config.pre_filter_hz.is_none()),
    )
}

impl SendPool {
    pub(super) fn memory_bytes(capacity: usize) -> usize {
        if capacity == 0 {
            0
        } else {
            SendRouting::memory_bytes(capacity)
        }
    }

    pub(super) fn new(
        returns: &mut Vec<Box<dyn Effect>>,
        config: SendPoolConfig,
        budget: &DspBudget,
    ) -> Self {
        let mut slots = Vec::with_capacity(config.capacity);
        for _ in 0..config.capacity {
            let revision = Arc::new(AtomicU64::new(0));
            let (effect, effects) =
                EffectChainControl::new(ChainKind::Send(revision.clone()), budget);
            let gain = Arc::new(std::sync::atomic::AtomicU32::new(0));
            returns.push(Box::new(SendReturn {
                effect,
                gain: gain.clone(),
            }));
            slots.push(SendSlot {
                config: ReverbSendConfig::default(),
                gain,
                effects,
                revision,
            });
        }
        let routing = (config.capacity != 0).then(|| {
            Arc::new(SendRouting::new(
                slots.iter().map(|slot| slot.revision.clone()).collect(),
            ))
        });
        Self {
            slots,
            names: BTreeMap::new(),
            routing,
        }
    }

    pub(super) fn bus_routes(
        &self,
        index: usize,
        parent: Option<usize>,
    ) -> Option<(SendTap, SendRouteControls)> {
        Some(self.routing.as_ref()?.routes(index, parent))
    }

    pub(super) fn set_active_buses(&self, count: usize, used: &[bool]) {
        if let Some(routing) = &self.routing {
            routing.set_active_buses(count, used);
        }
    }
    pub(super) fn publish_bus(&self, index: usize, parent: Option<usize>) {
        if let Some(routing) = &self.routing {
            routing.publish_bus(index, parent);
        }
    }

    pub(super) fn capacity(&self) -> usize {
        self.slots.len()
    }

    pub(super) fn contains(&self, id: &AudioSendId) -> bool {
        self.names.contains_key(id)
    }

    pub(super) fn definitions(&self) -> Vec<crate::ReverbSendDef> {
        self.names
            .iter()
            .map(|(name, &i)| crate::ReverbSendDef {
                name: name.to_string(),
                config: self.slots[i].config,
            })
            .collect()
    }

    /// Reserve surviving names first. Removed returns can lend their slots
    /// to new names, but their revisions change only at commit.
    pub(super) fn plan(&self, defs: &[crate::ReverbSendDef]) -> Result<SendPlan, AudioError> {
        if defs.len() > self.capacity() || (!defs.is_empty() && self.routing.is_none()) {
            return Err(AudioError::SendTrackCapacity);
        }
        let mut names = self.names.clone();
        names.retain(|id, _| defs.iter().any(|d| d.name == id.as_str()));
        for def in defs {
            def.config.validate()?;
            if !names.contains_key(def.name.as_str()) {
                let slot = (0..self.capacity())
                    .find(|i| !names.values().any(|v| v == i))
                    .ok_or(AudioError::SendTrackCapacity)?;
                names.insert(AudioSendId::new(def.name.clone()), slot);
            }
        }
        Ok(SendPlan(names))
    }

    pub(super) fn commit(
        &mut self,
        plan: SendPlan,
        source: &crate::AudioMixSource,
        buses: &mut BTreeMap<AudioBusId, super::AudioBus>,
        format: DspFormat,
    ) {
        let old = std::mem::replace(&mut self.names, plan.0);
        for (id, index) in old {
            if !self.names.contains_key(&id) {
                let revision = self.clear_slot(index, format);
                for bus in buses.values_mut() {
                    if let Some(routes) = &mut bus.send_routes {
                        routes.set(index, revision, 0., tween(Duration::ZERO));
                    }
                }
            }
        }
        for send in &source.reverb_sends {
            let index = self.names[send.name.as_str()];
            let revision = self.configure_slot(index, send.config, format);
            for bus in &source.buses {
                let level = bus.send_levels.get(&send.name).copied().unwrap_or_default();
                if let Some(routes) = buses
                    .get_mut(bus.name.as_str())
                    .and_then(|b| b.send_routes.as_mut())
                {
                    routes.set(index, revision, level, tween(Duration::ZERO));
                }
            }
        }
    }

    pub(super) fn replacement_bytes(
        &self,
        name: &str,
        config: ReverbSendConfig,
        format: DspFormat,
    ) -> usize {
        let (configs, start) = send_chain(config);
        if let Some(&index) = self.names.get(name) {
            self.slots[index]
                .effects
                .replacement_bytes(&configs[start..], format)
        } else {
            chain_memory_bytes(configs.into_iter().skip(start), format)
        }
    }

    pub(super) fn configure(
        &mut self,
        id: AudioSendId,
        config: ReverbSendConfig,
        format: DspFormat,
    ) -> Result<(), AudioError> {
        if self.routing.is_none() {
            return Err(AudioError::SendTrackCapacity);
        }
        let index = if let Some(&index) = self.names.get(&id) {
            index
        } else {
            (0..self.slots.len())
                .find(|index| !self.names.values().any(|assigned| assigned == index))
                .ok_or(AudioError::SendTrackCapacity)?
        };
        self.configure_slot(index, config, format);
        self.names.insert(id, index);
        Ok(())
    }

    fn configure_slot(&mut self, index: usize, config: ReverbSendConfig, format: DspFormat) -> u64 {
        let slot = &mut self.slots[index];
        let (configs, start) = send_chain(config);
        let revision = slot.revision.load(Ordering::Relaxed);
        slot.effects.configure(&configs[start..], format, || {
            self.routing
                .as_ref()
                .and_then(|routing| send_input(routing, index, revision))
        });
        slot.config = config;
        slot.gain.store(config.gain.to_bits(), Ordering::Release);
        revision
    }

    pub(super) fn remove(
        &mut self,
        id: &AudioSendId,
        format: DspFormat,
    ) -> Result<(usize, u64), AudioError> {
        let index = self
            .names
            .remove(id)
            .ok_or_else(|| AudioError::UnknownSend(id.clone()))?;
        Ok((index, self.clear_slot(index, format)))
    }

    fn clear_slot(&mut self, index: usize, format: DspFormat) -> u64 {
        let slot = &mut self.slots[index];
        // A new revision invalidates every level targeting the old name, including fades,
        // and prevents the old return from running before the renderer adopts its replacement.
        let revision = slot.revision.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        slot.effects.configure(&[], format, || None);
        slot.gain.store(0, Ordering::Release);
        revision
    }

    pub(super) fn route(&self, id: &AudioSendId) -> Result<(usize, u64), AudioError> {
        self.route_named(id.as_str())
            .ok_or_else(|| AudioError::UnknownSend(id.clone()))
    }

    pub(super) fn route_named(&self, name: &str) -> Option<(usize, u64)> {
        let &index = self.names.get(name)?;
        Some((index, self.slots[index].revision.load(Ordering::Relaxed)))
    }

    pub(super) fn reap(&mut self) {
        for slot in &mut self.slots {
            slot.effects.reap();
        }
    }

    pub(super) fn discard_stale_pending(&mut self, format: DspFormat) {
        for slot in &mut self.slots {
            slot.effects.discard_stale_pending(format);
        }
    }

    pub(super) fn reprepare_bytes(&self, format: DspFormat) -> usize {
        self.slots
            .iter()
            .map(|slot| slot.effects.reprepare_bytes(format))
            .fold(0, usize::saturating_add)
    }

    pub(super) fn reprepare(&mut self, format: DspFormat) {
        if let Some(routing) = &self.routing {
            for &index in self.names.values() {
                let slot = &mut self.slots[index];
                let revision = slot.revision.load(Ordering::Relaxed);
                slot.effects
                    .reprepare(format, || send_input(routing, index, revision));
            }
        }
    }
}

fn send_input(routing: &Arc<SendRouting>, slot: usize, revision: u64) -> Option<Box<dyn Effect>> {
    Some(Box::new(SendInput {
        routing: routing.clone(),
        slot,
        revision,
    }))
}

impl AudioMixer {
    pub(crate) fn has_reverb_sends(&self) -> bool {
        !self.sends.names.is_empty()
    }

    pub(crate) fn spatial_send_route(&self, name: &str) -> Option<(usize, u64)> {
        self.sends.route_named(name)
    }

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
        if self.sends.names.len() == self.sends.capacity() {
            return Err(AudioError::SendTrackCapacity);
        }
        config.validate()?;
        self.reap_dsp();
        let budget = self.master.effects.budget();
        let format = budget.format();
        budget.check(self.sends.replacement_bytes(id.as_str(), config, format))?;
        self.sends.configure(id, config, format)
    }

    /// Silences all routes to the return, discards its tail, and frees its reserved slot.
    pub fn remove_reverb_send(&mut self, id: &AudioSendId) -> Result<(), AudioError> {
        let (slot, revision) = self
            .sends
            .remove(id, self.master.effects.budget().format())?;
        for bus in self.buses.values_mut() {
            if let Some(routes) = &mut bus.send_routes {
                routes.set(slot, revision, 0., tween(Duration::ZERO));
            }
        }
        Ok(())
    }

    /// Sets a post-fader send gain in `0.0..=2.0`. The level also follows ancestor bus gains.
    /// Reverb already in the return continues to decay after the input fades out. The master
    /// fader applies to the combined dry signal and returns.
    pub fn set_bus_send_level(
        &mut self,
        bus: &AudioBusId,
        send: &AudioSendId,
        level: f32,
        fade: Duration,
    ) -> Result<(), AudioError> {
        finite_range("send level", level, 0.0..=2.0)?;
        let (slot, revision) = self.sends.route(send)?;
        self.sound_bus(bus)?
            .send_routes
            .as_mut()
            .and_then(|routes| routes.set(slot, revision, level, tween(fade)))
            .ok_or_else(|| AudioError::MissingSendRoute {
                bus: bus.clone(),
                send: send.clone(),
            })
    }
}

struct SendReturn {
    effect: Box<dyn Effect>,
    gain: Arc<std::sync::atomic::AtomicU32>,
}
impl Effect for SendReturn {
    fn init(&mut self, rate: u32, block: usize) {
        self.effect.init(rate, block);
    }
    fn on_change_sample_rate(&mut self, rate: u32) {
        self.effect.on_change_sample_rate(rate);
    }
    fn on_start_processing(&mut self) {
        self.effect.on_start_processing();
    }
    fn process(&mut self, frames: &mut [Frame], dt: f64, info: &Info) {
        self.effect.process(frames, dt, info);
        let gain = f32::from_bits(self.gain.load(Ordering::Acquire));
        for frame in frames {
            *frame *= gain;
        }
    }
}
