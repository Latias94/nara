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
mod buses;
mod diagnostics;
mod ducking;
mod lifecycle;
mod mix;
mod playback;
mod sends;
#[cfg(test)]
mod tests;
pub(crate) mod voice;
use diagnostics::PeakMeter;
pub(crate) use playback::{
    MAX_PITCH, MIN_PITCH, SpatialSend, SpatialSendLevels, VoiceSettings, decibels, loop_region,
    tween, validate_pitch, validate_volume,
};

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
    pub(super) preparing_bgm: Option<crate::sync_cell::SyncCell<crate::stream::PreparingBgm>>,
    pub(super) bgm_error: Option<AudioError>,
    device_error: Option<String>,
    dsp_error: Option<String>,
    // Last so the backend requests shutdown before retirement starts.
    render: ExitGuard,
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

struct BusMix {
    fader: BusFaderControl,
    meter: PeakMeter,
    effects: EffectChainControl,
    settings: AudioBusSettings,
    audible: bool,
}
