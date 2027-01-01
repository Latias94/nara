use super::*;

impl Drop for AudioMixer {
    fn drop(&mut self) {
        self.pump.begin_close();
    }
}

impl AudioMixer {
    /// Opens the default output when the `device` feature is enabled.
    /// A device startup failure leaves a working [`AudioOutput::Mock`] mixer.
    /// Native streams retry on a control thread. The same graph and audio epoch
    /// survive route changes, including a temporary silent startup clock.
    pub fn new() -> Result<Self, AudioError> {
        Self::with_send_pool(SendPoolConfig::default())
    }

    /// Opens the default output with a fixed number of available send slots.
    pub fn with_send_pool(sends: SendPoolConfig) -> Result<Self, AudioError> {
        #[cfg(feature = "device")]
        {
            Self::open_device(
                sends,
                MasteringProfile::ProductionSafe,
                crate::FIRST_EPOCH,
                OutputBackend::device,
            )
        }
        #[cfg(not(feature = "device"))]
        Self::mock_with_send_pool(sends)
    }

    #[cfg(feature = "device")]
    pub(super) fn open_device(
        sends: SendPoolConfig,
        profile: MasteringProfile,
        epoch: crate::AudioEpoch,
        open: impl FnOnce(MainTrackBuilder, usize) -> Result<OutputBackend, String>,
    ) -> Result<Self, AudioError> {
        sends.validate()?;
        let (builder, controls) = Self::main_track(sends, profile, epoch)?;
        match open(builder, sends.capacity) {
            Ok(backend) => Self::with_backend(backend, controls),
            Err(error) => {
                drop(ExitGuard::new(controls.control));
                let (builder, controls) = Self::main_track(sends, profile, epoch)?;
                let mut mixer =
                    Self::with_backend(OutputBackend::mock(builder, sends.capacity), controls)?;
                mixer.device_error = Some(error);
                Ok(mixer)
            }
        }
    }

    /// Creates a silent mixer driven only by [`Self::advance_mock`].
    pub fn mock() -> Result<Self, AudioError> {
        Self::mock_with_send_pool(SendPoolConfig::default())
    }

    /// Creates a mock mixer with a fixed number of available send slots.
    pub fn mock_with_send_pool(sends: SendPoolConfig) -> Result<Self, AudioError> {
        sends.validate()?;
        let (builder, controls) =
            Self::main_track(sends, MasteringProfile::Measurement, crate::FIRST_EPOCH)?;
        Self::with_backend(OutputBackend::mock(builder, sends.capacity), controls)
    }

    pub(super) fn main_track(
        config: SendPoolConfig,
        profile: MasteringProfile,
        epoch: crate::AudioEpoch,
    ) -> Result<(MainTrackBuilder, MainControls), AudioError> {
        let permit = close::OutputPermit::reserve()?;
        let mut builder = MainTrackBuilder::new();
        let budget =
            DspBudget::new(limiter_memory_bytes() + SendPool::memory_bytes(config.capacity));
        let mut routing = Routing::default();
        let (graph_sender, rx) = crate::handoff::handoff();
        routing.graph.receiver = Some(rx);
        routing.budget = Some(budget.clone());
        let (dry, tree) = routing::DryControl::new();
        routing.graph.dry = Some(tree);
        let master = BusMix::new(&mut routing.master, ChainKind::Master, None, &budget);
        routing.meter = routing.master.pop();
        let sends = SendPool::new(&mut routing.sends, config, &budget);
        let mut spare = Vec::with_capacity(MAX_AUDIO_BUSES);
        for index in 0..MAX_AUDIO_BUSES {
            let (tap, routes) = sends.bus_routes(index, None).unzip();
            let voice_sends = tap.as_ref().map(|tap| tap.voice_bus(&budget));
            let parent = Arc::new(AtomicUsize::new(usize::MAX));
            let mut effects = Vec::new();
            let mix = BusMix::new(&mut effects, ChainKind::Bus, tap, &budget);
            routing.buses.push(Node {
                effects,
                parent: parent.clone(),
                samples: [Frame::ZERO; BLOCK_FRAMES],
            });
            spare.push(BusControls {
                mix,
                parent,
                routes,
                voice_sends,
            });
        }
        spare.reverse();
        let active = routing.active.clone();
        let (control, limiter) = AudioRenderEffect::build(&mut builder, routing, profile, epoch);
        Ok((
            builder,
            MainControls {
                dry,
                graph_sender,
                profile,
                master,
                limiter,
                control: Arc::new(OutputControl::new(control, permit)),
                sends,
                active,
                spare,
            },
        ))
    }
    pub(super) fn with_backend(
        mut backend: OutputBackend,
        controls: MainControls,
    ) -> Result<Self, AudioError> {
        let pump = crate::stream::PcmPump::default();
        backend.attach_pump(pump.clone());
        #[cfg(all(feature = "device", target_arch = "wasm32", target_os = "unknown"))]
        backend.bind_epoch(controls.control.epoch.clone());
        let mut mixer = Self {
            music: Default::default(),
            rollback: Default::default(),
            rollback_duplicates: Default::default(),
            acoustics: Default::default(),
            pool: Default::default(),
            dry: controls.dry,
            graph_sender: controls.graph_sender,
            graph: None,
            pending_graph: None,
            pump,
            backend,
            lifecycle: Default::default(),
            intents: Default::default(),
            render: ExitGuard::new(controls.control),
            master: controls.master,
            master_limiter: controls.limiter,
            active: controls.active,
            spare: controls.spare,
            sends: controls.sends,
            timeline: MockOutputTimeline::default(),
            base_profile: controls.profile,
            profile: controls.profile,
            buses: BTreeMap::new(),
            paused: Arc::default(),
            clock: Arc::default(),
            manual_delta: Duration::ZERO,
            cue_time: Duration::ZERO,
            random: AudioRandom::default(),
            static_pcm: Vec::new(),
            bgm: None,
            preparing_bgm: None,
            bgm_error: None,
            device_error: None,
            dsp_error: None,
        };
        for bus in DEFAULT_BUSES {
            mixer.add_bus(bus)?;
        }
        Ok(mixer)
    }

    #[must_use]
    pub fn output(&self) -> AudioOutput {
        self.backend.output()
    }
    /// Set the WebAudio high watermark in stereo frames. Rounds up to 1,024-frame chunks
    /// and clamps to 4,096..=12,288. The default 12,288 covers three 4,096-frame quanta.
    /// Smaller targets trade refill headroom for latency. Reductions drain without dropping
    /// PCM. Returns the effective target, or None when unavailable (including off-owner calls).
    pub fn set_web_target_buffer_frames(&mut self, frames: usize) -> Option<usize> {
        self.backend.set_web_target(frames)
    }
    /// Renders and discards elapsed mock audio using the mixer's sample rate. Device output owns
    /// its clock and ignores this call. Duration shorter than one sample carries into the next call.
    /// Mock streaming voices decode on demand as this clock advances.
    /// Also maintains DSP state for device-backed mixers.
    pub fn advance_mock(&mut self, elapsed: Duration) {
        let _ = self.sync_dsp();
        if self.output() == AudioOutput::Mock {
            self.advance_logical(elapsed);
            if elapsed.is_zero()
                && let Ok(control) = self.render_control()
            {
                control.request_maintenance();
            }
        }
        self.backend
            .advance_mock(elapsed, self.master.effects.budget().format().sample_rate());
        self.reap_voices();
    }

    /// Render interleaved stereo samples on a mock output for offline verification.
    pub fn render_mock_pcm(&mut self, out: &mut [f32]) -> bool {
        if !self.backend.is_mock() || !out.len().is_multiple_of(2) {
            return false;
        }
        let _ = self.sync_dsp();
        let renderer = self.backend.mock_renderer();
        renderer.on_start_processing();
        let mut work = crate::stream::DecodeBudget::default();
        for chunk in out.chunks_mut(crate::backend::BLOCK_FRAMES * 2) {
            self.pump.fill_with(&mut work);
            renderer.process(chunk, 2);
        }
        renderer.on_start_processing();
        self.reap_voices();
        true
    }
    pub fn set_mock_sample_rate(&mut self, rate: u32) -> bool {
        if !self.backend.is_mock() || !(8000..=192000).contains(&rate) {
            return false;
        }
        self.backend.mock_renderer().on_change_sample_rate(rate);
        self.sync_dsp().is_ok()
    }
    /// Supplies elapsed time to the next directly scheduled player update on any
    /// output device. Mock hosts already supply it through advance_mock.
    pub fn advance_logical(&mut self, delta: Duration) {
        self.manual_delta = self.manual_delta.saturating_add(delta);
        self.cue_time = self.cue_time.saturating_add(delta);
    }

    pub(crate) fn advance_clock(&mut self, elapsed: Duration, clock: AudioClockMode) {
        if clock == AudioClockMode::Gameplay {
            self.cue_time = self.cue_time.saturating_add(elapsed);
        }
        let _ = self.sync_dsp();
        let delta = self.timeline.advance_clock(clock, elapsed);
        self.backend
            .advance_mock(delta, self.master.effects.budget().format().sample_rate());
        self.reap_voices();
    }
    pub(super) fn reap_voices(&self) {
        let _ = self.render.0.reclaim();
        self.pump.reap();
        close::retry_late_reclaim(false);
    }
    pub fn mastering_profile(&self) -> MasteringProfile {
        self.profile
    }
    pub fn set_mastering_profile(&mut self, profile: MasteringProfile) -> Result<(), AudioError> {
        self.apply_profile(profile)?;
        self.base_profile = profile;
        Ok(())
    }
    pub(super) fn apply_profile(&mut self, profile: MasteringProfile) -> Result<(), AudioError> {
        self.apply_limiter(profile.settings())?;
        self.profile = profile;
        Ok(())
    }
    pub fn emergency_silence(&self, silent: bool) {
        if let Ok(render) = self.render_control() {
            render.emergency_silence(silent);
        }
    }
    pub(crate) fn render_control(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, AudioRenderControl>, AudioError> {
        self.render.0.control()
    }
    pub fn audio_epoch(&self) -> crate::AudioEpoch {
        crate::AudioEpoch::new(
            std::num::NonZeroU64::new(self.render.0.epoch.load(Ordering::Acquire))
                .expect("nonzero output epoch"),
        )
    }
    pub(crate) fn output_identity(&self) -> OutputIdentity {
        OutputIdentity(Arc::downgrade(&self.render.0))
    }
    #[cfg(test)]
    pub(crate) fn change_epoch_after_prepare(&self) {
        self.render
            .0
            .change_epoch_after_prepare
            .store(true, Ordering::Release);
    }

    /// Retire the old mixer with bounded waiting, then open a fresh output.
    /// Voices and bus authoring state belong to the previous output epoch.
    #[cfg(all(feature = "device", not(target_family = "wasm")))]
    pub fn rebuild_output(self) -> Result<Self, AudioError> {
        self.rebuild_with(OutputBackend::device)
    }
    #[cfg(all(feature = "device", not(target_family = "wasm")))]
    pub(super) fn rebuild_with(
        self,
        open: impl FnOnce(MainTrackBuilder, usize) -> Result<OutputBackend, String>,
    ) -> Result<Self, AudioError> {
        let config = SendPoolConfig {
            capacity: self.sends.capacity(),
        };
        let profile = self.base_profile;
        let epoch = crate::next_epoch(self.audio_epoch()).ok_or(AudioError::EpochExhausted)?;
        drop(self);
        Self::open_device(config, profile, epoch, open)
    }

    pub(crate) fn set_media_policy(&self, policy: nara_app::MediaPolicy) {
        self.clock.media.store(policy as u8, Ordering::Relaxed);
    }
    pub(crate) fn pause_gameplay(&self, paused: bool) {
        self.clock.pause_gameplay(paused);
    }
}
