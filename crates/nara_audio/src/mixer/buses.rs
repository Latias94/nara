use super::*;

impl AudioMixer {
    /// Adds a named bus routed to master.
    pub fn add_bus(&mut self, id: AudioBusId) -> Result<(), AudioError> {
        self.create_sub_bus(id, AudioBusId::MASTER)
    }

    /// Adds an immutable route through an existing parent bus. A parent's gain, mute and pause
    /// apply to all its descendants. Soloing a bus also selects its subtree.
    pub fn create_sub_bus(
        &mut self,
        id: AudioBusId,
        parent: impl Borrow<AudioBusId>,
    ) -> Result<(), AudioError> {
        self.create_sub_bus_with_effects(id, parent, &[])
    }

    /// Adds a child bus with ordered DSP inserts before its fader and send routes.
    pub fn create_sub_bus_with_effects(
        &mut self,
        id: AudioBusId,
        parent: impl Borrow<AudioBusId>,
        effects: &[BusEffectConfig],
    ) -> Result<(), AudioError> {
        if self.graph_change_pending() {
            return Err(AudioError::GraphReleaseTimeout);
        }
        if id.as_str().is_empty() {
            return Err(AudioError::EmptyBusName);
        }
        if id == AudioBusId::MASTER || self.buses.contains_key(&id) {
            return Err(AudioError::DuplicateBus(id));
        }
        if self.buses.len() >= MAX_AUDIO_BUSES {
            return Err(AudioError::BusCapacity);
        }
        dsp::validate_chain(effects)?;

        let parent = parent.borrow();
        self.mix(parent)?;
        if self.graph.is_some() {
            let mut source = self.live_source();
            source.buses.push(crate::AudioBusDef {
                name: id.to_string(),
                parent: parent.to_string(),
                effects: effects.to_vec(),
                ..Default::default()
            });
            return self.install_topology(AudioMixGraph::compile(&source)?, Some(id));
        }
        self.reap_dsp();
        let budget = self.master.effects.budget();
        let format = budget.format();
        budget.check(chain_memory_bytes(effects.iter().copied(), format))?;
        self.install_bus(id, parent, effects, format)
    }

    fn install_bus(
        &mut self,
        id: AudioBusId,
        parent: &AudioBusId,
        effects: &[BusEffectConfig],
        format: DspFormat,
    ) -> Result<(), AudioError> {
        let audible = !self.any_soloed() || self.soloed_branch(parent);
        let index = self.buses.len();
        let parent_index = self.buses.get(parent).map(|bus| bus.index);
        let parent_gate = self
            .buses
            .get(parent)
            .map(|bus| bus.voices.pause_gate.clone());
        let BusControls {
            mut mix,
            parent: parent_slot,
            routes: send_routes,
            voice_sends,
        } = self.spare.pop().ok_or(AudioError::BusCapacity)?;
        parent_slot.store(parent_index.unwrap_or(usize::MAX), Ordering::Relaxed);
        mix.effects.configure(effects, format, || None);
        let pause_gate = PauseGate::new(
            self.paused.clone(),
            self.clock.clone(),
            parent_gate.as_ref(),
        );
        let voices = VoiceSlots::new(
            self.render.0.clone(),
            self.pool.clone(),
            index,
            pause_gate,
            audible,
            voice_sends,
        );
        self.buses.insert(
            id,
            AudioBus {
                binding: Arc::new(AtomicBool::new(true)),
                authored: false,
                mix,
                parent: parent.clone(),
                voices,
                index,
                send_routes,
            },
        );
        self.refresh_routes();
        self.sends.publish_bus(index, parent_index);
        self.active.store(index + 1, Ordering::Release);
        Ok(())
    }

    /// Returns the bus that directly receives this bus's output.
    #[must_use]
    pub fn bus_parent(&self, id: &AudioBusId) -> Option<&AudioBusId> {
        self.bus(id).map(AudioBus::parent)
    }

    /// Looks up a named child bus. Use [`Self::bus_settings`] for the master output settings.
    #[must_use]
    pub fn bus(&self, id: &AudioBusId) -> Option<&AudioBus> {
        self.buses.get(id)
    }

    /// Sets or clears the target bus's sidechain. The attack and release run on the output
    /// sample clock. The trigger is measured after its own gain and before its parent gain.
    pub fn set_bus_ducking(
        &mut self,
        target: &AudioBusId,
        ducking: impl Into<Option<BusDucking>>,
    ) -> Result<(), AudioError> {
        self.mix(target)?;
        let ducking = ducking
            .into()
            .map(|settings| {
                if settings.trigger == *target
                    || !settings.threshold.is_finite()
                    || settings.threshold < 0.0
                    || !(0.0..=1.0).contains(&settings.duck_gain)
                {
                    return Err(AudioError::InvalidDucking);
                }
                self.mix(&settings.trigger)?;
                Ok(crate::BusDuckingDef {
                    trigger: settings.trigger.to_string(),
                    threshold: settings.threshold,
                    duck_gain: settings.duck_gain,
                    attack_ms: settings.attack.as_secs_f32() * 1000.,
                    release_ms: settings.release.as_secs_f32() * 1000.,
                })
            })
            .transpose()?;
        let mut source = self.live_source();
        let bus = source
            .buses
            .iter_mut()
            .find(|b| b.name == target.as_str())
            .ok_or(AudioError::InvalidDucking)?;
        if bus.ducking == ducking {
            return Ok(());
        }
        bus.ducking = ducking;
        self.install_graph(AudioMixGraph::compile(&source)?)
    }

    #[must_use]
    pub fn bus_settings(&self, id: &AudioBusId) -> Option<AudioBusSettings> {
        if *id == AudioBusId::MASTER {
            Some(self.master.settings)
        } else {
            self.mix(id).ok().map(|m| m.settings)
        }
    }

    pub fn set_bus_volume(&mut self, id: &AudioBusId, volume: f32) -> Result<(), AudioError> {
        self.fade_bus_volume(id, volume, Duration::ZERO)
    }

    /// Fades to the target volume on the audio clock. Muted or excluded buses stay silent and
    /// retain the target volume for when they become audible.
    pub fn fade_bus_volume(
        &mut self,
        id: &AudioBusId,
        volume: f32,
        duration: Duration,
    ) -> Result<(), AudioError> {
        validate_volume(volume)?;
        let mix = self.mix_mut(id)?;
        mix.settings.volume = volume;
        mix.apply_gain(Some(duration));
        Ok(())
    }

    pub fn set_bus_muted(&mut self, id: &AudioBusId, muted: bool) -> Result<(), AudioError> {
        let mix = self.mix_mut(id)?;
        mix.settings.muted = muted;
        mix.apply_gain(None);
        Ok(())
    }

    /// Pauses playback on this bus, including sounds started while it is paused.
    /// The master bus pauses the entire mixer.
    pub fn pause_bus(&mut self, id: &AudioBusId) -> Result<(), AudioError> {
        self.set_bus_paused(id, true)
    }

    /// Clears this bus's pause. A mixer-wide pause or a sound's own pause still applies.
    /// The master bus clears the mixer-wide pause.
    pub fn resume_bus(&mut self, id: &AudioBusId) -> Result<(), AudioError> {
        self.set_bus_paused(id, false)
    }

    /// Sets the pause requested for this bus. The renderer applies it at the next buffer boundary.
    pub fn set_bus_paused(&mut self, id: &AudioBusId, paused: bool) -> Result<(), AudioError> {
        if *id == AudioBusId::MASTER {
            self.set_paused(paused);
        } else {
            let bus = self.sound_bus(id)?;
            bus.voices.pause_gate.set_local(paused);
            self.refresh_routes();
        }
        Ok(())
    }

    /// Pauses playback across all buses at its current position.
    pub fn pause_all(&mut self) {
        self.set_paused(true);
    }

    /// Resumes buses whose individual pause is clear.
    pub fn resume_all(&mut self) {
        self.set_paused(false);
    }

    pub(crate) fn media_paused(&self, id: &AudioBusId) -> bool {
        self.bus(id)
            .is_some_and(|bus| bus.voices.pause_gate.media_paused())
    }

    /// Returns whether playback is paused by mixer, bus or media policy.
    #[must_use]
    pub fn bus_paused(&self, id: &AudioBusId) -> Option<bool> {
        if *id == AudioBusId::MASTER {
            Some(self.paused.load(Ordering::Relaxed))
        } else {
            self.bus(id).map(AudioBus::is_paused)
        }
    }

    fn set_paused(&mut self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// Auditions one or more child buses together. Mute still takes precedence on each bus.
    pub fn set_bus_soloed(&mut self, id: &AudioBusId, soloed: bool) -> Result<(), AudioError> {
        if *id == AudioBusId::MASTER {
            return Err(AudioError::MasterIsOutputOnly);
        }
        let bus = self
            .buses
            .get_mut(id)
            .ok_or_else(|| AudioError::UnknownBus(id.clone()))?;
        bus.mix.settings.soloed = soloed;
        let any_soloed = self.any_soloed();
        for (id, bus) in &self.buses {
            bus.voices
                .audible
                .store(!any_soloed || self.soloed_branch(id), Ordering::Relaxed);
        }
        Ok(())
    }
    // Publish the inherited state to the same gate held by already-playing voices.
    fn refresh_routes(&self) {
        if let Ok(mut pool) = self.admission() {
            self.refresh_routes_with_pool(&mut pool);
        }
    }

    pub(super) fn refresh_routes_with_pool(&self, pool: &mut VoiceAdmissionPool) {
        use super::admission::BusRole;
        let mut roles = [BusRole::Other; MAX_AUDIO_BUSES];
        let solo = self.any_soloed();
        for (id, bus) in &self.buses {
            let mut role = BusRole::of(id);
            let mut next = &bus.parent;
            let mut paused = false;
            while let Some(parent) = self.bus(next) {
                if role == BusRole::Other {
                    role = BusRole::of(next);
                }
                paused |= parent.voices.pause_gate.local_paused();
                next = &parent.parent;
            }
            roles[bus.index] = role;
            bus.voices
                .pause_gate
                .media_bus
                .store(role != BusRole::Other, Ordering::Relaxed);
            bus.voices.pause_gate.set_inherited(paused);
            bus.voices
                .audible
                .store(!solo || self.soloed_branch(id), Ordering::Relaxed);
        }
        pool.set_roles(roles);
    }
    fn any_soloed(&self) -> bool {
        self.buses.values().any(|bus| bus.mix.settings.soloed)
    }

    fn soloed_branch(&self, id: &AudioBusId) -> bool {
        let mut next = self.buses.get(id);
        while let Some(bus) = next {
            if bus.mix.settings.soloed {
                return true;
            }
            next = self.buses.get(&bus.parent);
        }
        false
    }

    pub(super) fn mix(&self, id: &AudioBusId) -> Result<&BusMix, AudioError> {
        if *id == AudioBusId::MASTER {
            Ok(&self.master)
        } else {
            self.buses
                .get(id)
                .map(|bus| &bus.mix)
                .or_else(|| self.graph.as_ref()?.auxes.get(id))
                .ok_or_else(|| AudioError::UnknownBus(id.clone()))
        }
    }

    pub(super) fn mix_mut(&mut self, id: &AudioBusId) -> Result<&mut BusMix, AudioError> {
        if *id == AudioBusId::MASTER {
            Ok(&mut self.master)
        } else {
            self.buses
                .get_mut(id)
                .map(|b| &mut b.mix)
                .or_else(|| self.graph.as_mut()?.auxes.get_mut(id))
                .ok_or_else(|| AudioError::UnknownBus(id.clone()))
        }
    }

    /// Target path gain, including solo routing and every ancestor up to master.
    pub(crate) fn voice_route(&self, id: &AudioBusId) -> Result<(usize, f32), AudioError> {
        if *id == AudioBusId::MASTER {
            return Err(AudioError::MasterIsOutputOnly);
        }
        let bus = self
            .bus(id)
            .ok_or_else(|| AudioError::UnknownBus(id.clone()))?;
        let mut gain = if bus.voices.audible.load(Ordering::Relaxed) {
            1.0
        } else {
            0.0
        };
        let mut current = id;
        loop {
            let settings = self.mix(current)?.settings;
            if settings.muted {
                gain = 0.0;
                break;
            }
            gain *= settings.volume;
            let Some(parent) = self.bus_parent(current) else {
                break;
            };
            current = parent;
        }
        Ok((bus.index, gain))
    }
    pub(crate) fn sound_bus(&mut self, id: &AudioBusId) -> Result<&mut AudioBus, AudioError> {
        if self.pending_graph.as_ref().is_some_and(|p| p.removes(id)) && *id != AudioBusId::MASTER {
            self.rejected(id, crate::VoiceDecisionReason::InvalidRoute);
            return Err(AudioError::UnknownBus(id.clone()));
        }
        if *id == AudioBusId::MASTER || !self.buses.contains_key(id) {
            self.rejected(id, crate::VoiceDecisionReason::InvalidRoute);
        }
        if *id == AudioBusId::MASTER {
            return Err(AudioError::MasterIsOutputOnly);
        }
        self.buses
            .get_mut(id)
            .ok_or_else(|| AudioError::UnknownBus(id.clone()))
    }
}

impl AudioBus {
    #[must_use]
    pub fn parent(&self) -> &AudioBusId {
        &self.parent
    }

    #[must_use]
    pub fn settings(&self) -> AudioBusSettings {
        self.mix.settings
    }

    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.voices.pause_gate.is_paused()
    }
}

impl BusMix {
    pub(super) fn new(
        chain: &mut Vec<Box<dyn Effect>>,
        kind: ChainKind,
        send_tap: Option<SendTap>,
        budget: &DspBudget,
    ) -> Self {
        let (mix, inserts, mut fader) = Self::build(kind, budget);
        fader.send_tap = send_tap;
        chain.push(inserts);
        chain.push(Box::new(fader));
        chain.push(Box::new(mix.meter.clone()));
        mix
    }

    pub(super) fn build(kind: ChainKind, budget: &DspBudget) -> (Self, Box<dyn Effect>, BusFader) {
        let (inserts, effects) = EffectChainControl::new(kind, budget);
        let (fader, control) = BusFader::build();
        let mix = Self {
            fader: control,
            meter: PeakMeter::default(),
            effects,
            settings: AudioBusSettings {
                volume: 1.0,
                muted: false,
                soloed: false,
            },
            audible: true,
        };
        (mix, inserts, fader)
    }

    pub(super) fn apply_gain(&mut self, fade: Option<Duration>) {
        let audible = !self.settings.muted;
        if self.audible != audible || (audible && fade.is_some()) {
            let target = if audible { self.settings.volume } else { 0.0 };
            self.fader
                .set_volume(decibels(target), tween(fade.unwrap_or_default()));
            self.audible = audible;
        }
    }
}
