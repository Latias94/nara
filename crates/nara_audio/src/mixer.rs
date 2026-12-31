use std::{
    borrow::{Borrow, Cow},
    collections::BTreeMap,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use kira::{
    Decibels, Frame, Panning, PlaybackRate, Tween,
    effect::Effect,
    info::Info,
    sound::{
        Region, SoundData,
        static_sound::{StaticSoundHandle, StaticSoundSettings},
    },
    track::MainTrackBuilder,
};
use nara_ecs::Resource;

use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, ComponentValueShape,
    PostcardElementBudget, PostcardField, SchemaValue,
};

use crate::{
    AudioClip, BusEffectConfig, DspParameterError, LookaheadLimiterHandle, MasteringProfile,
    backend::{BLOCK_FRAMES, OutputBackend},
    dsp::{
        ChainKind, DspBudget, DspFormat, EffectChainControl, chain_memory_bytes,
        limiter_memory_bytes,
    },
    one_shot::AudioRandom,
    realtime::{
        AudioRenderControl, AudioRenderEffect, MockOutputTimeline,
        routing::{Node, Routing},
    },
    spatial::OcclusionLowPass,
};

mod admission;
mod close;
#[cfg(all(test, not(target_family = "wasm")))]
mod concurrency_tests;
use close::ExitGuard;
pub(crate) use close::{AudioClose, OutputGenerations};
mod dsp;
mod graph;
pub use admission::{VoiceAdmissionLimits, VoiceAdmissionPool, VoicePoolTotals};
mod compile;
mod plan;
pub(crate) mod routing;
mod snapshots;
pub use graph::*;
pub use plan::RenderPlan;
pub use snapshots::SnapshotLayer;
mod ducking;
mod mix;
mod sends;
pub(crate) mod voice;
#[derive(Debug, thiserror::Error)]
pub(crate) enum VoiceError<E> {
    #[error("voice capacity reached")]
    SoundLimitReached,
    #[error("sound preparation failed")]
    IntoSoundError(E),
    #[error(transparent)]
    Output(#[from] AudioError),
}

pub use ducking::BusDucking;
use ducking::{BusFader, BusFaderControl};
pub use sends::{AudioSendId, MAX_SEND_TRACKS, ReverbSendConfig, SendPoolConfig};
use sends::{SendPool, SendRouteControls, SendTap};
pub use voice::AudioClockMode;
use voice::{ClockGate, PauseGate, VoiceConfig, VoiceSlots};
pub(super) use voice::{RoutedVoice, VoiceActivity};

/// Maximum number of buses below master, including the three built-in buses.
pub const MAX_AUDIO_BUSES: usize = 128;
pub(crate) const DEFAULT_BUSES: [AudioBusId; 3] =
    [AudioBusId::SFX, AudioBusId::BGM, AudioBusId::VOICE];

/// The name of a mixer bus. Gameplay sounds default to [`Self::SFX`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AudioBusId(Cow<'static, str>);

impl AudioBusId {
    pub const MASTER: Self = Self(Cow::Borrowed("master"));
    pub const SFX: Self = Self(Cow::Borrowed("sfx"));
    pub const BGM: Self = Self(Cow::Borrowed("bgm"));
    pub const VOICE: Self = Self(Cow::Borrowed("voice"));

    #[must_use]
    pub fn new(name: impl Into<Cow<'static, str>>) -> Self {
        Self(name.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for AudioBusId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl From<&'static str> for AudioBusId {
    fn from(name: &'static str) -> Self {
        Self::new(name)
    }
}

impl Default for AudioBusId {
    fn default() -> Self {
        Self::SFX
    }
}

impl SchemaValue for AudioBusId {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        String::value_shape()
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        String::decode(value, field).map(Self::new)
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::String(self.as_str().to_owned()))
    }
}

impl PostcardField for AudioBusId {
    fn write<S: serde::Serializer>(
        &self,
        serializer: S,
        _: usize,
        _: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }

    fn read<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        String::read(deserializer, depth, budget).map(Self::new)
    }
}

impl fmt::Display for AudioBusId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioOutput {
    Device,
    Mock,
}

/// The target controls of a bus. `volume` is linear gain in `0.0..=2.0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioBusSettings {
    pub volume: f32,
    pub muted: bool,
    pub soloed: bool,
}

/// Peak linear amplitudes from the most recent rendered block, after the bus's own gain.
///
/// Levels can exceed `1.0` before device clipping. A child bus is measured before master gain.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioBusMeter {
    pub peak_left: f32,
    pub peak_right: f32,
}

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("music prefetch cancelled under critical memory pressure")]
    PrefetchCancelled,
    #[error(transparent)]
    Music(#[from] crate::MusicError),
    #[error("audio output epoch is quarantined")]
    OutputQuarantined,
    #[error("audio output changed during preparation")]
    OutputChanged,
    #[error("audio output generation capacity reached")]
    OutputCapacity,
    #[error("audio output reclaimer could not start")]
    ReclaimerUnavailable,
    #[error("audio graph release timed out")]
    GraphReleaseTimeout,
    #[error("browser audio is waiting for a trusted gesture")]
    PendingGesture,
    #[error("audio output epoch exhausted")]
    EpochExhausted,
    #[error(transparent)]
    Graph(#[from] crate::AudioMixError),
    #[error("could not load audio clip ({0})")]
    ClipLoadFailed(String),
    #[error("audio bus '{0}' is not registered")]
    UnknownBus(AudioBusId),
    #[error("audio bus '{0}' already exists")]
    DuplicateBus(AudioBusId),
    #[error("audio bus names must not be empty")]
    EmptyBusName,
    #[error("the master bus controls the final output only")]
    MasterIsOutputOnly,
    #[error("the audio mixer has reached its bus capacity")]
    BusCapacity,
    #[error(transparent)]
    InvalidDspEffect(#[from] DspParameterError),
    #[error("a bus can have at most {} DSP inserts", crate::MAX_EFFECTS_PER_BUS)]
    EffectCapacity,
    #[error(
        "audio mixer DSP needs {requested_bytes} bytes, exceeding the {limit_bytes}-byte budget"
    )]
    DspMemoryBudgetExceeded {
        requested_bytes: usize,
        limit_bytes: usize,
    },
    #[error("DSP insert {index} on audio bus '{bus}' does not match the snapshot's mix")]
    BusEffectLayoutMismatch { bus: AudioBusId, index: usize },
    #[error("audio bus '{bus}' has no DSP insert at index {index}")]
    UnknownBusEffect { bus: AudioBusId, index: usize },
    #[error("DSP insert {index} on audio bus '{bus}' is not a filter")]
    NotAFilter { bus: AudioBusId, index: usize },
    #[error("DSP insert {index} on audio bus '{bus}' is not a lookahead limiter")]
    NotALimiter { bus: AudioBusId, index: usize },
    #[error("no final master limiter is installed")]
    MissingMasterLimiter,
    #[error("audio send '{0}' is not registered")]
    UnknownSend(AudioSendId),
    #[error("audio send '{0}' already exists")]
    DuplicateSend(AudioSendId),
    #[error("audio send names must contain a non-whitespace character")]
    EmptySendName,
    #[error("the audio mixer has reached its send track capacity")]
    SendTrackCapacity,
    #[error("audio bus '{bus}' has no route to audio send '{send}'")]
    MissingSendRoute { bus: AudioBusId, send: AudioSendId },
    #[error("the audio mix has no snapshot named '{0}'")]
    UnknownSnapshot(String),
    #[error("audio bus '{0}' has reached its sound capacity")]
    SoundCapacity(AudioBusId),
    #[error("could not initialize a sound on audio bus '{0}'")]
    SoundInitialization(AudioBusId),
    #[error("volume must be finite and between 0.0 and 2.0")]
    InvalidVolume,
    #[error("pitch must be finite and between 0.25 and 4.0")]
    InvalidPitch,
    #[error("pan must be finite and between -1.0 and 1.0")]
    InvalidPan,
    #[error("audio variation needs finite, non-negative jitter and cooldown, and ordered ranges")]
    InvalidVariation,
    #[error(
        "bus ducking requires distinct buses, a non-negative finite threshold, and gain in 0.0..=1.0"
    )]
    InvalidDucking,
    #[error(transparent)]
    Stream(#[from] crate::AudioStreamError),
}

type RenderControl = Arc<OutputControl>;
/// Weak identity keeps asynchronous requests from extending renderer lifetime.
pub(crate) struct OutputIdentity(std::sync::Weak<OutputControl>);
impl OutputIdentity {
    pub(crate) fn matches(&self, target: &Self, epoch: crate::AudioEpoch) -> bool {
        self.same_output(target)
            && self.0.upgrade().is_some_and(|output| {
                output.epoch.load(Ordering::Acquire) == epoch.non_zero().get()
            })
    }
    pub(crate) fn same_output(&self, target: &Self) -> bool {
        self.0.ptr_eq(&target.0)
    }
}
struct OutputControl {
    permit: close::OutputPermit,
    #[cfg(test)]
    change_epoch_after_prepare: AtomicBool,
    render: std::sync::Mutex<AudioRenderControl>,
    fatal: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
}
impl OutputControl {
    fn new(control: AudioRenderControl, permit: close::OutputPermit) -> Self {
        Self {
            permit,
            #[cfg(test)]
            change_epoch_after_prepare: AtomicBool::new(false),
            fatal: control.fault_flag(),
            epoch: control.epoch_counter(),
            render: std::sync::Mutex::new(control),
        }
    }
    fn quarantine(&self) -> AudioError {
        self.fatal.store(true, Ordering::Release);
        AudioError::OutputQuarantined
    }
    fn lock<'a, T>(
        &self,
        mutex: &'a std::sync::Mutex<T>,
    ) -> Result<std::sync::MutexGuard<'a, T>, AudioError> {
        let guard = mutex.lock().map_err(|_| self.quarantine())?;
        if self.fatal.load(Ordering::Acquire) {
            return Err(AudioError::OutputQuarantined);
        }
        Ok(guard)
    }
    fn control(&self) -> Result<std::sync::MutexGuard<'_, AudioRenderControl>, AudioError> {
        self.lock(&self.render)
    }
    fn reclaim(&self) -> Result<(), AudioError> {
        let retired = self.control()?.take_retired();
        drop(retired);
        Ok(())
    }
}
struct BusControls {
    mix: BusMix,
    parent: Arc<AtomicUsize>,
    routes: Option<SendRouteControls>,
    voice_sends: Option<sends::VoiceSendBus>,
}
struct MainControls {
    dry: routing::DryControl,
    graph_sender: crate::handoff::AudioSender<plan::ActiveGraph>,
    profile: MasteringProfile,
    master: BusMix,
    limiter: LookaheadLimiterHandle,
    control: RenderControl,
    sends: SendPool,
    active: Arc<AtomicUsize>,
    spare: Vec<BusControls>,
}

/// Owns audio output and routes sounds through the SFX, BGM, voice, and custom buses.
#[derive(Resource)]
pub struct AudioMixer {
    pub(crate) music: std::sync::Weak<crate::music::LiveMusic>,
    pub(crate) rollback: crate::AudioRollbackSnapshot,
    pub(crate) rollback_duplicates: Arc<AtomicU64>,
    pub(crate) acoustics: crate::AudioAcousticsSnapshot,
    pool: admission::SharedPool,
    dry: routing::DryControl,
    graph_sender: crate::handoff::AudioSender<plan::ActiveGraph>,
    graph: Option<plan::GraphControls>,
    pending_graph: Option<mix::PendingGraph>,
    pub(crate) backend: OutputBackend,
    pub(crate) lifecycle: crate::backend::Lifecycle,
    pub(crate) intents: crate::PendingAudioIntents,
    pub(crate) pump: crate::stream::PcmPump,
    active: Arc<AtomicUsize>,
    spare: Vec<BusControls>,
    timeline: MockOutputTimeline,
    base_profile: MasteringProfile,
    profile: MasteringProfile,
    pub(crate) manual_delta: Duration,
    pub(super) cue_time: Duration,
    master: BusMix,
    master_limiter: LookaheadLimiterHandle,
    buses: BTreeMap<AudioBusId, AudioBus>,
    sends: SendPool,
    paused: Arc<AtomicBool>,
    clock: Arc<ClockGate>,
    pub(super) random: AudioRandom,
    // Only the voice holds PCM. Control observes its retirement without pinning frames.
    static_pcm: Vec<(VoiceActivity, (usize, u64))>,
    pub(super) bgm: Option<crate::StreamPlayback>,
    pub(super) preparing_bgm: Option<std::sync::Mutex<crate::stream::PreparingBgm>>,
    pub(super) bgm_error: Option<AudioError>,
    device_error: Option<String>,
    dsp_error: Option<String>,
    // Last so the backend requests shutdown before retirement starts.
    render: ExitGuard,
}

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
    fn open_device(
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

    fn main_track(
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
    fn with_backend(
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

    /// Read device health without touching the renderer or blocking the audio callback.
    #[must_use]
    pub fn backend_diagnostics(&self) -> crate::AudioBackendDiagnostics {
        let budget = self.master.effects.budget();
        self.backend
            .diagnostics(budget.format().sample_rate(), budget.rendered_frames())
    }

    /// Set the WebAudio high watermark in stereo frames. Rounds up to 1,024-frame chunks
    /// and clamps to 4,096..=12,288. The default 12,288 covers three 4,096-frame quanta.
    /// Smaller targets trade refill headroom for latency. Reductions drain without dropping
    /// PCM. Returns the effective target, or None when unavailable (including off-owner calls).
    pub fn set_web_target_buffer_frames(&mut self, frames: usize) -> Option<usize> {
        self.backend.set_web_target(frames)
    }

    /// Returns the device diagnostic when startup fell back to silent playback.
    #[must_use]
    pub fn device_error(&self) -> Option<&str> {
        self.device_error
            .as_deref()
            .or_else(|| self.backend.device_error())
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

    pub(super) fn advance_clock(&mut self, elapsed: Duration, clock: AudioClockMode) {
        if clock == AudioClockMode::Gameplay {
            self.cue_time = self.cue_time.saturating_add(elapsed);
        }
        let _ = self.sync_dsp();
        let delta = self.timeline.advance_clock(clock, elapsed);
        self.backend
            .advance_mock(delta, self.master.effects.budget().format().sample_rate());
        self.reap_voices();
    }
    fn reap_voices(&self) {
        let _ = self.render.0.reclaim();
        self.pump.reap();
        close::retry_late_reclaim(false);
    }
    pub(crate) fn graph_latency_frames(&self) -> u64 {
        self.graph.as_ref().map_or(0, |g| g.latency_frames as u64)
    }
    pub fn master_meter(&self) -> crate::MasterMeterSnapshot {
        self.render_control().map(|r| r.meter()).unwrap_or_default()
    }
    pub fn mastering_profile(&self) -> MasteringProfile {
        self.profile
    }
    pub fn set_mastering_profile(&mut self, profile: MasteringProfile) -> Result<(), AudioError> {
        self.apply_profile(profile)?;
        self.base_profile = profile;
        Ok(())
    }
    fn apply_profile(&mut self, profile: MasteringProfile) -> Result<(), AudioError> {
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
    fn rebuild_with(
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

    pub(super) fn set_media_policy(&self, policy: nara_app::MediaPolicy) {
        self.clock.media.store(policy as u8, Ordering::Relaxed);
    }
    pub(super) fn pause_gameplay(&self, paused: bool) {
        self.clock.pause_gameplay(paused);
    }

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

    #[must_use]
    pub fn meter_snapshot(&self) -> BTreeMap<AudioBusId, AudioBusMeter> {
        std::iter::once((AudioBusId::MASTER, self.master.meter.read()))
            .chain(
                self.buses
                    .iter()
                    .map(|(id, bus)| (id.clone(), bus.mix.meter.read())),
            )
            .chain(
                self.graph
                    .iter()
                    .flat_map(|g| g.auxes.iter().map(|(id, m)| (id.clone(), m.meter.read()))),
            )
            .collect()
    }

    // Publish the inherited state to the same gate held by already-playing voices.
    fn refresh_routes(&self) {
        let solo = self.any_soloed();
        for (id, bus) in &self.buses {
            let is_media = |id: &AudioBusId| *id == AudioBusId::BGM || *id == AudioBusId::VOICE;
            let mut media = is_media(id) || is_media(&bus.parent);
            let mut next = self.bus(&bus.parent);
            let mut paused = false;
            while let Some(parent) = next {
                media |= is_media(&parent.parent);
                paused |= parent.voices.pause_gate.local_paused();
                next = self.bus(&parent.parent);
            }
            bus.voices
                .pause_gate
                .media_bus
                .store(media, Ordering::Relaxed);
            bus.voices.pause_gate.set_inherited(paused);
            bus.voices
                .audible
                .store(!solo || self.soloed_branch(id), Ordering::Relaxed);
        }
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

    fn mix(&self, id: &AudioBusId) -> Result<&BusMix, AudioError> {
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

    fn mix_mut(&mut self, id: &AudioBusId) -> Result<&mut BusMix, AudioError> {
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

    pub(super) fn track_static_pcm<'a>(
        &mut self,
        activity: VoiceActivity,
        clips: impl IntoIterator<Item = &'a AudioClip>,
    ) {
        self.static_pcm.retain(|(voice, _)| voice.resident());
        self.static_pcm.extend(
            clips
                .into_iter()
                .map(|clip| (activity.clone(), clip.pcm_allocation())),
        );
    }
    pub(super) fn retained_pcm(&self) -> impl Iterator<Item = (usize, u64)> {
        self.static_pcm
            .iter()
            .filter_map(|(voice, pcm)| voice.resident().then_some(*pcm))
    }
    pub(super) fn start_sound(
        &mut self,
        clip: &AudioClip,
        id: &AudioBusId,
        settings: VoiceSettings,
    ) -> Result<RoutedVoice<StaticSoundHandle>, AudioError> {
        self.start_gated_sound(clip, id, settings, Arc::default())
    }
    pub(super) fn start_gated_sound(
        &mut self,
        clip: &AudioClip,
        id: &AudioBusId,
        settings: VoiceSettings,
        gate: Arc<nara_app::CueStartGate>,
    ) -> Result<RoutedVoice<StaticSoundHandle>, AudioError> {
        let gain = self.voice_route(id).map_or(0., |(_, g)| g * settings.gain);
        let bus = self.sound_bus(id)?;
        let sound = clip.0.with_settings(
            StaticSoundSettings::new()
                .volume(decibels(settings.gain))
                .playback_rate(PlaybackRate(f64::from(settings.pitch)))
                .panning(Panning(settings.pan))
                .start_position(settings.start.as_secs_f64())
                .fade_in_tween((!settings.fade_in.is_zero()).then(|| tween(settings.fade_in)))
                .loop_region(loop_region(settings.looping)),
        );
        let config = VoiceConfig {
            priority: Some(settings.priority),
            gain: Some(gain),
            source: settings.source,
            fallback: settings.fallback,
            promotion: settings.promotion,
            stream: false,
            stems: 0,
            clock_mode: settings.clock_mode,
            occlusion: settings
                .clock_mode
                .map(|_| settings.occlusion.unwrap_or(OcclusionLowPass::BYPASSED)),
            spatial_sends: settings.clock_mode.map(|_| settings.spatial_sends),
        };
        let voice = bus
            .voices
            .play_gated(|| sound, config, gate)
            .map_err(|error| match error {
                VoiceError::Output(error) => error,
                VoiceError::SoundLimitReached => AudioError::SoundCapacity(id.clone()),
                VoiceError::IntoSoundError(()) => AudioError::SoundInitialization(id.clone()),
            })?;
        self.track_static_pcm(voice.activity(), [clip]);
        Ok(voice)
    }

    pub(super) fn sound_bus(&mut self, id: &AudioBusId) -> Result<&mut AudioBus, AudioError> {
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

/// A named routing node in the mixer. Change its controls through [`AudioMixer`].
pub struct AudioBus {
    binding: Arc<AtomicBool>,
    authored: bool,
    mix: BusMix,
    parent: AudioBusId,
    voices: VoiceSlots,
    index: usize,
    send_routes: Option<SendRouteControls>,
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

    pub(super) fn play_music<D: SoundData>(
        &mut self,
        data: impl FnOnce() -> D,
        stems: usize,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.voices.play_prepared(
            data,
            VoiceConfig {
                clock_mode: Some(AudioClockMode::Realtime),
                stems,
                ..Default::default()
            },
        )
    }
    pub(super) fn play_stream<D: SoundData<Error = crate::AudioStreamError>>(
        &mut self,
        data: D,
        gain: f32,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.play_reserved_stream(data, gain, None)
    }
    pub(super) fn play_reserved_stream<D: SoundData<Error = crate::AudioStreamError>>(
        &mut self,
        data: D,
        gain: f32,
        lease: Option<Arc<()>>,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.voices.play_classified(
            || data,
            VoiceConfig {
                stream: true,
                gain: Some(gain),
                ..Default::default()
            },
            Arc::default(),
            lease,
            crate::AudioStreamError::rejection,
        )
    }
    #[cfg(test)]
    pub(super) fn play<D: SoundData>(
        &mut self,
        data: D,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.voices.play(data, VoiceConfig::default())
    }

    pub(super) fn play_ecs_stream<D: SoundData>(
        &mut self,
        data: D,
        clock_mode: AudioClockMode,
        priority: u8,
        gain: f32,
        lease: Option<Arc<()>>,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.voices.play_classified(
            || data,
            VoiceConfig {
                clock_mode: Some(clock_mode),
                gain: Some(gain),
                stream: true,
                priority: Some(priority),
                ..VoiceConfig::default()
            },
            Arc::default(),
            lease,
            |_| crate::VoiceDecisionReason::SoundPreparationFailed,
        )
    }
}

struct BusMix {
    fader: BusFaderControl,
    meter: PeakMeter,
    effects: EffectChainControl,
    settings: AudioBusSettings,
    audible: bool,
}

impl BusMix {
    fn new(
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

    fn build(kind: ChainKind, budget: &DspBudget) -> (Self, Box<dyn Effect>, BusFader) {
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

    fn apply_gain(&mut self, fade: Option<Duration>) {
        let audible = !self.settings.muted;
        if self.audible != audible || (audible && fade.is_some()) {
            let target = if audible { self.settings.volume } else { 0.0 };
            self.fader
                .set_volume(decibels(target), tween(fade.unwrap_or_default()));
            self.audible = audible;
        }
    }
}

#[derive(Clone, Default)]
struct PeakMeter(Arc<AtomicU64>);

impl PeakMeter {
    fn read(&self) -> AudioBusMeter {
        let peaks = self.0.load(Ordering::Relaxed);
        AudioBusMeter {
            peak_left: f32::from_bits(peaks as u32),
            peak_right: f32::from_bits((peaks >> 32) as u32),
        }
    }
}

impl Effect for PeakMeter {
    fn process(&mut self, frames: &mut [Frame], _: f64, _: &Info) {
        let (left, right) = frames
            .iter()
            .fold((0.0_f32, 0.0_f32), |(left, right), frame| {
                (left.max(frame.left.abs()), right.max(frame.right.abs()))
            });
        self.0.store(
            u64::from(left.to_bits()) | (u64::from(right.to_bits()) << 32),
            Ordering::Relaxed,
        );
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct VoiceSettings {
    pub(super) source: Option<crate::AudioSourceKey>,
    pub(super) fallback: Option<crate::VoiceAdmissionOutcome>,
    pub(super) promotion: bool,
    pub(super) gain: f32,
    pub(super) pitch: f32,
    pub(super) pan: f32,
    pub(super) looping: bool,
    pub(super) priority: u8,
    pub(super) clock_mode: Option<AudioClockMode>,
    pub(super) occlusion: Option<OcclusionLowPass>,
    pub(super) spatial_sends: SpatialSendLevels,
    pub(super) start: Duration,
    pub(super) fade_in: Duration,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            gain: 1.0,
            source: None,
            fallback: None,
            promotion: false,
            pitch: 1.0,
            pan: 0.0,
            looping: false,
            priority: 0,
            clock_mode: None,
            occlusion: None,
            spatial_sends: SpatialSendLevels::default(),
            start: Duration::ZERO,
            fade_in: Duration::ZERO,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct SpatialSend {
    pub(super) revision: u64,
    pub(super) level: f32,
}

pub(super) type SpatialSendLevels = [SpatialSend; MAX_SEND_TRACKS];

pub(super) fn validate_volume(volume: f32) -> Result<(), AudioError> {
    if (0.0..=2.0).contains(&volume) {
        Ok(())
    } else {
        Err(AudioError::InvalidVolume)
    }
}

pub(super) fn validate_pitch(pitch: f32) -> Result<(), AudioError> {
    if (MIN_PITCH..=MAX_PITCH).contains(&pitch) {
        Ok(())
    } else {
        Err(AudioError::InvalidPitch)
    }
}

pub(super) const MIN_PITCH: f32 = 0.25;
pub(super) const MAX_PITCH: f32 = 4.0;

pub(super) fn decibels(volume: f32) -> Decibels {
    if volume > 0.0 {
        Decibels(20.0 * volume.log10())
    } else {
        Decibels::SILENCE
    }
}

pub(super) fn loop_region(looping: bool) -> Option<Region> {
    looping.then(|| Region::from(..))
}

pub(super) fn tween(duration: Duration) -> Tween {
    Tween {
        duration,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn priority_replacement_and_completion_audit_the_entire_main_track() {
        use crate::test_allocations::{CallbackCounts, measure_callback};
        let mut mixer = AudioMixer::mock().unwrap();
        mixer
            .set_mastering_profile(MasteringProfile::ProductionSafe)
            .unwrap();
        let clip = AudioClip::from_mono_f32(48000, &[0.5; 512]).unwrap();
        let mut voices = Vec::new();
        for _ in 0..128 {
            voices.push(mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap());
        }
        let audit = |mixer: &mut AudioMixer, samples: &mut [f32]| {
            let renderer = mixer.backend.mock_renderer();
            assert_eq!(
                measure_callback(|| {
                    renderer.on_start_processing();
                    renderer.process(samples, 2);
                    renderer.on_start_processing();
                }),
                CallbackCounts::default()
            );
        };
        audit(&mut mixer, &mut [0.; 256]);
        assert!(mixer.master_meter().pre_limiter_peak > 1.);
        let replacement = mixer
            .play_one_shot_with(&clip, crate::OneShotOptions::default().with_priority(1))
            .unwrap();
        assert_eq!(voices[0].state(), crate::PlaybackState::Stopped);
        audit(&mut mixer, &mut [0.; 2048]);
        assert_eq!(replacement.state(), crate::PlaybackState::Finished);
        assert_eq!(mixer.render_control().unwrap().reclaim(), 129);
        assert_eq!(mixer.master_meter().hard_clip_samples, 0);
    }
    #[test]
    fn both_clock_modes_share_one_master_history_and_sidechain() {
        let setup = || {
            let mut mixer = AudioMixer::mock().unwrap();
            mixer
                .set_mastering_profile(MasteringProfile::LowLatency)
                .unwrap();
            mixer
                .set_bus_ducking(
                    &AudioBusId::SFX,
                    BusDucking {
                        threshold: 0.1,
                        attack: Duration::from_millis(6),
                        ..Default::default()
                    },
                )
                .unwrap();
            let clip = AudioClip::from_mono_f32(48000, &[0.8; 4096]).unwrap();
            let voices = [
                (AudioBusId::SFX, AudioClockMode::Gameplay),
                (AudioBusId::VOICE, AudioClockMode::Realtime),
            ]
            .map(|(bus, clock)| {
                mixer
                    .start_sound(
                        &clip,
                        &bus,
                        VoiceSettings {
                            clock_mode: Some(clock),
                            ..Default::default()
                        },
                    )
                    .unwrap()
            });
            (mixer, voices)
        };
        let (mut host, voices) = setup();
        let (mut device, reference) = setup();
        for (ticks, ms) in [(2, 10), (1, 0), (0, 5), (3, 7)] {
            let before = host.master_meter().rendered_frame;
            for _ in 0..ticks {
                host.advance_clock(Duration::from_millis(5), AudioClockMode::Gameplay);
            }
            assert_eq!(host.master_meter().rendered_frame, before);
            host.advance_clock(Duration::from_millis(ms), AudioClockMode::Realtime);
            let renderer = device.backend.mock_renderer();
            renderer.on_start_processing();
            renderer.process(&mut vec![0.; ms as usize * 96], 2);
            renderer.on_start_processing();
            assert_eq!(host.master_meter(), device.master_meter());
            assert_eq!(host.meter_snapshot(), device.meter_snapshot());
            for i in 0..2 {
                assert_eq!(voices[i].handle.position(), reference[i].handle.position());
            }
        }
        let snapshot = host.causal_snapshot();
        assert_eq!(snapshot.master.rendered_frame, 1056);
        assert_eq!(snapshot.master.limiter_delay_frames, 48);
        assert!(snapshot.master.gain_reduction_db > 0.);
        assert_eq!(
            snapshot.transport.rendered_frame,
            host.backend_diagnostics().rendered_frames
        );
    }

    #[test]
    fn spatial_send_taps_reserve_budget_lazily_and_release_it_after_reclaim() {
        let mut mixer = AudioMixer::mock().unwrap();
        let room = AudioSendId::new("room");
        mixer
            .add_reverb_send(room, ReverbSendConfig::default())
            .unwrap();
        let (slot, revision) = mixer.spatial_send_route("room").unwrap();
        let mut wet = SpatialSendLevels::default();
        wet[slot] = SpatialSend {
            revision,
            level: 1.0,
        };
        let budget = mixer.master.effects.budget().clone();
        let baseline = budget.used_bytes();
        let clip = AudioClip::from_data(kira::sound::static_sound::StaticSoundData {
            sample_rate: 48_000,
            frames: [Frame::from_mono(0.5); 48].into(),
            settings: Default::default(),
            slice: None,
        });
        let settings = VoiceSettings {
            clock_mode: Some(AudioClockMode::Gameplay),
            looping: true,
            ..Default::default()
        };
        let mut voice = mixer
            .start_sound(&clip, &AudioBusId::SFX, settings)
            .unwrap();
        assert!(voice.set_spatial_sends(SpatialSendLevels::default()));
        assert!(!voice.has_spatial_send_tap());
        assert_eq!(budget.used_bytes(), baseline);

        let limit = crate::MAX_MIXER_DSP_MEMORY_BYTES;
        let rest = budget.reserve(limit - baseline);
        assert!(!voice.set_spatial_sends(wet));
        assert!(!voice.has_spatial_send_tap());
        assert_eq!(budget.used_bytes(), limit);
        drop(rest);

        assert!(voice.set_spatial_sends(wet));
        assert!(voice.has_spatial_send_tap());
        let wet_bytes = budget.used_bytes();
        assert!(wet_bytes > baseline);
        assert!(budget.check(limit - baseline).is_err());
        mixer.advance_mock(Duration::from_millis(1));
        voice.release();
        drop(voice);
        assert_eq!(budget.used_bytes(), wet_bytes);
        mixer.advance_mock(Duration::ZERO);
        assert_eq!(budget.used_bytes(), baseline);

        // Also reclaim a published tap when its voice is removed before the callback adopts it.
        let mut voice = mixer
            .start_sound(&clip, &AudioBusId::SFX, settings)
            .unwrap();
        assert!(voice.set_spatial_sends(wet));
        assert_eq!(budget.used_bytes(), wet_bytes);
        voice.release();
        drop(voice);
        mixer.advance_mock(Duration::from_millis(1));
        assert_eq!(budget.used_bytes(), baseline);
    }

    #[test]
    fn master_limiter_sanitizes_nonfinite_input_and_recovers() {
        let mut mixer = AudioMixer::mock().unwrap();
        mixer
            .set_master_limiter(crate::LookaheadLimiterSettings::default())
            .unwrap();
        let frames = [Frame::new(f32::NAN, f32::INFINITY); 960]
            .into_iter()
            .chain([Frame::new(0.5, 0.25); 960]);
        mixer
            .sound_bus(&AudioBusId::SFX)
            .unwrap()
            .play(kira::sound::static_sound::StaticSoundData {
                sample_rate: 48_000,
                frames: frames.collect(),
                settings: Default::default(),
                slice: None,
            })
            .unwrap();
        for _ in 0..22 {
            mixer.advance_mock(Duration::from_millis(1));
            assert_eq!(
                mixer.meter_snapshot()[&AudioBusId::MASTER],
                AudioBusMeter::default()
            );
        }
        mixer.advance_mock(Duration::from_millis(10));
        assert_eq!(
            mixer.meter_snapshot()[&AudioBusId::MASTER],
            AudioBusMeter {
                peak_left: 0.5,
                peak_right: 0.25
            }
        );
        assert_eq!(mixer.master_limiter().gain_reduction_db(), 0.0);
    }

    #[test]
    #[cfg(feature = "device")]
    fn device_startup_failure_keeps_a_usable_mock_mixer() {
        let mut mixer = AudioMixer::open_device(
            SendPoolConfig::default(),
            MasteringProfile::Measurement,
            crate::FIRST_EPOCH,
            |_, _| Err(String::from("no output device")),
        )
        .unwrap();

        assert_eq!(mixer.output(), AudioOutput::Mock);
        assert_eq!(mixer.device_error(), Some("no output device"));
        mixer.set_bus_volume(&AudioBusId::SFX, 0.5).unwrap();
        mixer.advance_mock(Duration::from_millis(16));
        assert_eq!(mixer.bus_settings(&AudioBusId::SFX).unwrap().volume, 0.5);
    }

    #[test]
    fn asynchronous_worklet_rejection_exposes_fallback_and_keeps_voices() {
        let sends = SendPoolConfig::default();
        let (builder, controls) =
            AudioMixer::main_track(sends, MasteringProfile::Measurement, crate::FIRST_EPOCH)
                .unwrap();
        let failure = Arc::new(std::sync::OnceLock::new());
        let backend =
            OutputBackend::starting_web_audio(builder, sends.capacity, Arc::clone(&failure));
        let mut mixer = AudioMixer::with_backend(backend, controls).unwrap();
        let voice = mixer
            .sound_bus(&AudioBusId::SFX)
            .unwrap()
            .play(kira::sound::static_sound::StaticSoundData {
                sample_rate: 48_000,
                frames: vec![Frame::from_mono(0.5); 4_800].into(),
                settings: Default::default(),
                slice: None,
            })
            .unwrap();
        assert_eq!(mixer.output(), AudioOutput::Device);
        assert_eq!(mixer.device_error(), None);
        mixer.advance_mock(Duration::from_millis(20));
        assert_eq!(voice.handle.position(), 0.0);

        let diagnostic = "WebAudio loading the worklet module failed (CSP denied Blob URL)";
        failure.set(diagnostic.to_owned()).unwrap();
        assert_eq!(mixer.output(), AudioOutput::Mock);
        assert_eq!(mixer.device_error(), Some(diagnostic));
        mixer.advance_mock(Duration::from_millis(20));
        assert!((voice.handle.position() - 0.02).abs() < 0.001);
    }
}
