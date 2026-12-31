use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use kira::Tween;
use nara_app::tasks::io_pool;
use nara_asset::{AssetLoadError, AssetProductRef, AssetServer, RuntimeAssetSource};
use nara_core::AssetId;
use nara_ecs::{
    Changed, Commands, Component, Entity, Query, Res, ResMut,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_reflect::Schema;

use crate::{
    AudioBusId, AudioClockMode, AudioError, AudioMixer, PlaybackState,
    mixer::{OutputIdentity, validate_pitch, validate_volume},
};

use super::{
    AudioStream, AudioStreamOptions, AudioStreamSettings, ResidentStreamOpenError, StreamPlayback,
    StreamSource, open_resident_stream, probe_decoder, start_stream,
};

/// Stream selection and controls for a seekable Vorbis or Opus track.
///
/// A newly attached stream applies `autoplay` once. Selecting a different clip or live source
/// applies `autoplay` again. The bus is selected at start. Call [`AudioStreamPlayback::play`]
/// to play manually, restart the same source, or apply a different route. Volume, pitch, looping,
/// and local pause update during playback.
#[derive(Component, Clone, Debug, Schema)]
#[schema(
    id = "nara.AudioStreamPlayer",
    version = 1,
    group = "Audio",
    default,
    authoring_initial
)]
#[require(AudioStreamPlayback)]
#[component(on_remove = clear_playback)]
pub struct AudioStreamPlayer {
    /// Vorbis or Opus source resolved on demand by the streaming player.
    #[schema(asset_demand = deferred)]
    pub clip: Option<AssetId>,
    pub bus: AudioBusId,
    #[schema(range(min_inclusive = 0.0, max_inclusive = 2.0))]
    pub volume: f32,
    #[schema(range(min_inclusive = 0.25, max_inclusive = 4.0))]
    pub pitch: f32,
    pub looping: bool,
    pub paused: bool,
    pub autoplay: bool,
    pub priority: u8,
    pub clock_mode: AudioClockMode,
    pub despawn_on_finish: bool,
    /// A code-provided source. When present, it takes precedence over `clip`.
    #[schema(skip)]
    pub stream: Option<AudioStream>,
    /// Native path opened by the IO pool when no explicit stream or clip is selected.
    #[schema(skip)]
    pub file: Option<std::path::PathBuf>,
}

impl Default for AudioStreamPlayer {
    fn default() -> Self {
        Self {
            clip: None,
            bus: AudioBusId::SFX,
            volume: 1.0,
            pitch: 1.0,
            looping: false,
            paused: false,
            autoplay: true,
            priority: 0,
            clock_mode: AudioClockMode::Gameplay,
            despawn_on_finish: false,
            stream: None,
            file: None,
        }
    }
}

impl AudioStreamPlayer {
    /// Creates an autoplaying player using a durable clip ID.
    #[must_use]
    pub fn new(clip: AssetId) -> Self {
        Self {
            clip: Some(clip),
            ..Self::default()
        }
    }

    /// Defers file IO and initial metadata probing until playback. Errors are published
    /// on the associated `AudioStreamPlayback` component.
    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn from_file(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            file: Some(path.into()),
            ..Self::default()
        }
    }

    /// Creates an autoplaying, non-looping SFX stream player.
    #[must_use]
    pub fn from_stream(stream: AudioStream) -> Self {
        Self {
            stream: Some(stream),
            ..Self::default()
        }
    }

    /// Plays the entire track on the BGM bus and repeats it on completion.
    #[must_use]
    pub fn music(stream: AudioStream) -> Self {
        Self::from_stream(stream)
            .with_bus(AudioBusId::BGM)
            .with_looping(true)
    }

    /// Plays once and despawns when the track finishes.
    #[must_use]
    pub fn one_shot(stream: AudioStream) -> Self {
        Self::from_stream(stream).with_despawn_on_finish(true)
    }

    /// Sets the linear gain in `0.0..=2.0`.
    #[must_use]
    pub fn with_volume(mut self, volume: f32) -> Self {
        self.volume = volume;
        self
    }

    /// Selects the bus for the next playback.
    #[must_use]
    pub fn with_bus(mut self, bus: AudioBusId) -> Self {
        self.bus = bus;
        self
    }

    #[must_use]
    pub fn with_looping(mut self, looping: bool) -> Self {
        self.looping = looping;
        self
    }

    /// Sets the playback rate in `0.25..=4.0`.
    #[must_use]
    pub fn with_pitch(mut self, pitch: f32) -> Self {
        self.pitch = pitch;
        self
    }

    #[must_use]
    pub fn with_paused(mut self, paused: bool) -> Self {
        self.paused = paused;
        self
    }

    #[must_use]
    pub fn with_autoplay(mut self, autoplay: bool) -> Self {
        self.autoplay = autoplay;
        self
    }

    #[must_use]
    pub fn with_priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }

    #[must_use]
    pub fn with_clock_mode(mut self, clock_mode: AudioClockMode) -> Self {
        self.clock_mode = clock_mode;
        self
    }

    #[must_use]
    pub fn with_despawn_on_finish(mut self, despawn_on_finish: bool) -> Self {
        self.despawn_on_finish = despawn_on_finish;
        self
    }
}

fn clear_playback(mut world: DeferredWorld<'_>, context: HookContext) {
    if let Some(mut playback) = world.get_mut::<AudioStreamPlayback>(context.entity) {
        *playback = AudioStreamPlayback::default();
    }
}

/// Transport and status attached to an [`AudioStreamPlayer`].
///
/// Play and stop are applied on the player's next clock update. The last request wins.
/// Change the player's `paused` field to hold or resume its current voice.
#[derive(Component, Default)]
pub struct AudioStreamPlayback {
    generation: u64,
    active_generation: u64,
    asset: Option<StreamAsset>,
    source: Option<Arc<StreamSource>>,
    terminal_source: Option<Weak<StreamSource>>,
    #[cfg(not(target_family = "wasm"))]
    terminal_file: Option<std::path::PathBuf>,
    opening: Option<Opening>,
    preparing: Option<Preparing>,
    voice: Option<PlayerVoice>,
    request: Option<Request>,
    deferred_play_candidate: bool,
    state: PlaybackState,
    error: Option<AudioError>,
    control_error: Option<AudioError>,
}

struct Preparing {
    output: OutputIdentity,
    epoch: crate::AudioEpoch,
    generation: u64,
    stream: std::sync::Mutex<PreparedStream>,
}
struct Opening {
    task: super::cooperative::OpenTask<PreparedStream>,
    output: OutputIdentity,
    epoch: crate::AudioEpoch,
    generation: u64,
}

impl AudioStreamPlayback {
    pub(crate) fn cancel_open(&mut self) {
        self.deferred_play_candidate = false;
        self.opening = None;
        self.preparing = None;
        self.asset = None;
    }
    /// Starts from the beginning using the player's current settings.
    pub fn play(&mut self) {
        self.request = Some(Request::Play);
    }

    /// Stops playback and relinquishes the voice.
    pub fn stop(&mut self) {
        self.deferred_play_candidate = false;
        self.request = Some(Request::Stop);
    }

    #[must_use]
    pub fn state(&self) -> PlaybackState {
        self.voice
            .as_ref()
            .map_or(self.state, |voice| voice.playback.state())
    }

    /// Returns the last published source position of an active playback.
    #[must_use]
    pub fn position(&self) -> Option<Duration> {
        self.voice.as_ref().map(|voice| voice.playback.position())
    }

    /// Requests a seek. The returned epoch becomes observable at the mixer boundary.
    pub fn seek(&mut self, position: Duration) -> Result<u64, super::AudioStreamError> {
        let next = self
            .generation
            .checked_add(1)
            .ok_or(super::AudioStreamError::InvalidSeek)?;
        let voice = self
            .voice
            .as_mut()
            .filter(|_| self.request.is_none())
            .ok_or(super::AudioStreamError::InvalidSeek)?;
        if voice.playback.stopping
            || !voice.playback.voice.current()
            || !matches!(
                voice.playback.state(),
                PlaybackState::Playing | PlaybackState::Paused
            )
        {
            return Err(super::AudioStreamError::InvalidSeek);
        }
        voice.playback.seek(position)?;
        self.generation = next;
        self.active_generation = next;
        Ok(next)
    }
    /// Applied source clock (generation, position). Pending seeks have no sample.
    pub fn clock_sample(&self) -> Option<(u64, Duration)> {
        let playback = &self.voice.as_ref()?.playback;
        (self.request.is_none()
            && playback.voice.current()
            && playback.voice.handle.applied()
            && matches!(
                playback.state(),
                PlaybackState::Playing | PlaybackState::Paused
            ))
        .then(|| (self.active_generation, playback.position()))
    }
    /// Returns the most recent start, transport, or decode failure.
    #[must_use]
    pub fn error(&self) -> Option<&AudioError> {
        self.error.as_ref()
    }

    /// A rejected active-voice parameter, independent of candidate loading.
    pub fn control_error(&self) -> Option<&AudioError> {
        self.control_error.as_ref()
    }

    fn reset(&mut self, state: PlaybackState) {
        self.control_error = None;
        self.opening = None;
        self.preparing = None;
        self.voice = None;
        self.state = state;
        self.error = None;
    }

    fn release_backing(&mut self, terminal_state: PlaybackState) {
        if let Some(source) = self.source.take() {
            #[cfg(not(target_family = "wasm"))]
            if let StreamSource::File(path) = &*source {
                self.terminal_file = Some(path.clone());
            }
            self.terminal_source = Some(Arc::downgrade(&source));
        }
        if let Some(asset) = &mut self.asset
            && matches!(asset.state, StreamAssetState::Ready(_))
        {
            asset.state = match terminal_state {
                PlaybackState::Failed => StreamAssetState::Failed,
                PlaybackState::Stopped => StreamAssetState::Stopped,
                _ => StreamAssetState::Released,
            };
        }
    }

    fn begin_candidate(&mut self, state: PlaybackState) {
        self.opening = None;
        self.preparing = None;
        self.error = None;
        self.state = state;
    }
    fn candidate_failed(&mut self, error: AudioError) {
        self.release_backing(PlaybackState::Failed);
        self.opening = None;
        self.preparing = None;
        self.state = PlaybackState::Failed;
        self.error = Some(error);
    }
    fn fail(&mut self, error: AudioError) {
        self.release_backing(PlaybackState::Failed);
        self.reset(PlaybackState::Failed);
        self.error = Some(error);
    }

    fn update(
        &mut self,
        player: &AudioStreamPlayer,
        mixer: &mut AudioMixer,
        assets: Option<(&RuntimeAssetSource, u64)>,
    ) {
        self.update_candidate(player, mixer, assets);
        self.update_active(player);
        if self.voice.is_none() {
            self.control_error = None;
        }
    }
    fn update_candidate(
        &mut self,
        player: &AudioStreamPlayer,
        mixer: &mut AudioMixer,
        assets: Option<(&RuntimeAssetSource, u64)>,
    ) {
        // A speculative music replacement can be retried once pressure eases.
        // Explicit stop, initial playback and dialogue must still make progress.
        if mixer.pcm_pressure() == nara_core::MemoryPressureLevel::Critical
            && player.bus == AudioBusId::BGM
            && self.voice.is_some()
            && self.request != Some(Request::Stop)
            && (player.stream.is_some() || player.clip.is_some() || player.file.is_some())
        {
            let manual = self.request.take() == Some(Request::Play);
            if self.opening.is_some()
                || self.preparing.is_some()
                || self
                    .asset
                    .as_ref()
                    .is_some_and(|asset| matches!(asset.state, StreamAssetState::Loading(_)))
            {
                self.cancel_open();
                self.source = None;
                self.deferred_play_candidate = !player.autoplay;
            }
            self.deferred_play_candidate |= manual;
            return;
        }
        if std::mem::take(&mut self.deferred_play_candidate) && self.request.is_none() {
            self.request = Some(Request::Play);
        }
        let selected = if let Some(stream) = player.stream.clone() {
            self.asset = None;
            #[cfg(not(target_family = "wasm"))]
            {
                self.terminal_file = None;
            }
            Some((stream.source, Some(stream.info)))
        } else if let Some(clip) = player.clip {
            #[cfg(not(target_family = "wasm"))]
            {
                self.terminal_file = None;
            }
            let Some(stream) = self.resolve_asset(clip, assets, mixer, &player.bus) else {
                return;
            };
            Some((stream.source, Some(stream.info)))
        } else {
            #[cfg(not(target_family = "wasm"))]
            let file = player.file.as_ref().map(|path| {
                self.asset = None;
                let source = match self.source.as_deref() {
                    Some(StreamSource::File(current)) if current == path => {
                        self.source.clone().unwrap()
                    }
                    _ => Arc::new(StreamSource::File(path.clone())),
                };
                (source, None)
            });
            #[cfg(target_family = "wasm")]
            let file = None;
            file
        };
        let Some((selected, expected)) = selected else {
            self.cancel_open();
            self.source = None;
            self.terminal_source = None;
            #[cfg(not(target_family = "wasm"))]
            {
                self.terminal_file = None;
            }
            if self.request == Some(Request::Stop) {
                self.request = None;
                self.reset(PlaybackState::Stopped);
            } else if self.state != PlaybackState::Stopped || self.voice.is_some() {
                self.reset(PlaybackState::Idle);
            }
            return;
        };
        let matches_terminal = self
            .terminal_source
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|previous| Arc::ptr_eq(&previous, &selected))
            || {
                #[cfg(not(target_family = "wasm"))]
                {
                    matches!(&*selected, StreamSource::File(path) if self.terminal_file.as_ref() == Some(path))
                }
                #[cfg(target_family = "wasm")]
                {
                    false
                }
            };
        let changed = match &self.source {
            Some(source) => !Arc::ptr_eq(source, &selected),
            None => !matches_terminal,
        };
        if changed {
            self.terminal_source = None;
            #[cfg(not(target_family = "wasm"))]
            {
                self.terminal_file = None;
            }
            self.source = Some(selected.clone());
            self.begin_candidate(PlaybackState::Idle);
        }

        let stale = self.opening.as_ref().is_some_and(|open| {
            open.generation != self.generation
                || !open.output.matches(&mixer.output_identity(), open.epoch)
        });
        let stale = stale
            || self.preparing.as_ref().is_some_and(|p| {
                !p.output.matches(&mixer.output_identity(), p.epoch)
                    || self.generation != p.generation
            });
        let request = self.request.take();
        if request == Some(Request::Stop) {
            if self.source.is_none() {
                self.source = Some(selected);
            }
            self.release_backing(PlaybackState::Stopped);
            self.reset(PlaybackState::Stopped);
        } else if request == Some(Request::Play) || (changed && player.autoplay) || stale {
            self.terminal_source = None;
            #[cfg(not(target_family = "wasm"))]
            {
                self.terminal_file = None;
            }
            self.source = Some(selected.clone());
            self.begin_candidate(PlaybackState::Idle);
            let Some(generation) = self.generation.checked_add(1) else {
                mixer.rejected(&player.bus, crate::VoiceDecisionReason::StaleEpoch);
                return self.candidate_failed(AudioError::EpochExhausted);
            };
            self.generation = generation;
            // Mock byte streams remain synchronous so exact headless ticks need no wall clock.
            #[cfg(not(target_family = "wasm"))]
            if matches!(&*selected, StreamSource::File(_))
                || mixer.backend.stream_output() == crate::AudioOutput::Device
            {
                self.state = PlaybackState::WaitingForClip;
                self.open_async(selected, expected, mixer, player);
                return;
            }
            let prepared = mixer.reserve_stream_decoder(&player.bus).and_then(|lease| {
                PreparedStream::prepare(
                    &selected,
                    expected,
                    Controls::from(player),
                    (mixer.backend.stream_output(), mixer.pump.clone()),
                    lease,
                )
            });
            self.start(player, mixer, prepared);
        } else if self
            .opening
            .as_ref()
            .is_some_and(|opening| opening.task.is_finished())
        {
            let opening = self.opening.take().expect("completed open");
            self.start(player, mixer, opening.task.finish());
        } else if let Some(p) = self.preparing.take() {
            self.start(player, mixer, Ok(p.stream.into_inner().unwrap()));
        }
    }
    fn update_active(&mut self, player: &AudioStreamPlayer) {
        if let Some(voice) = &mut self.voice {
            let independent = self.active_generation != self.generation
                || self.opening.is_some()
                || self.source.is_none();
            let state = voice.playback.state();
            if let Some(error) = voice.playback.take_error() {
                if independent {
                    self.voice = None;
                } else {
                    self.fail(error.into());
                }
            } else if matches!(state, PlaybackState::Playing | PlaybackState::Paused) {
                self.control_error = voice.update(Controls::from(player)).err();
            } else if independent {
                self.voice = None;
            } else {
                self.release_backing(state);
                self.reset(state);
            }
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn open_async(
        &mut self,
        selected: Arc<StreamSource>,
        expected: Option<super::StreamInfo>,
        mixer: &AudioMixer,
        player: &AudioStreamPlayer,
    ) {
        let (lease, decoder) = match mixer.pump.task_lease().and_then(|lease| {
            mixer
                .reserve_stream_decoder(&player.bus)
                .map(|decoder| (lease, decoder))
        }) {
            Ok(leases) => leases,
            Err(error) => {
                mixer.rejected(&player.bus, rejection(&error));
                return self.candidate_failed(error);
            }
        };
        let controls = Controls::from(player);
        let output = (mixer.backend.stream_output(), mixer.pump.clone());
        self.opening = Some(Opening {
            output: mixer.output_identity(),
            epoch: mixer.audio_epoch(),
            generation: self.generation,
            task: mixer.pump.register_open(io_pool().spawn(async move {
                let _lease = lease;
                PreparedStream::prepare(&selected, expected, controls, output, decoder)
            })),
        });
    }

    fn start(
        &mut self,
        player: &AudioStreamPlayer,
        mixer: &mut AudioMixer,
        decoder: Result<PreparedStream, AudioError>,
    ) {
        let prepared = decoder.and_then(|mut p| {
            if p.input.ready()? {
                return Ok(Some(p));
            }
            self.preparing = Some(Preparing {
                generation: self.generation,
                output: mixer.output_identity(),
                epoch: mixer.audio_epoch(),
                stream: std::sync::Mutex::new(p),
            });
            self.state = PlaybackState::WaitingForClip;
            Ok(None)
        });
        match prepared
            .inspect_err(|e| mixer.rejected(&player.bus, rejection(e)))
            .and_then(|candidate| {
                candidate
                    .map(|p| PlayerVoice::start(player, p, mixer))
                    .transpose()
            }) {
            Ok(None) => (),
            Ok(Some(voice)) => {
                self.active_generation = self.generation;
                self.voice = Some(voice);
            }
            Err(error) => self.candidate_failed(error),
        }
    }

    fn resolve_asset(
        &mut self,
        clip: AssetId,
        assets: Option<(&RuntimeAssetSource, u64)>,
        mixer: &mut AudioMixer,
        bus: &AudioBusId,
    ) -> Option<AudioStream> {
        let Some((source, generation)) = assets else {
            self.asset = None;
            self.source = None;
            if self.request == Some(Request::Stop) {
                self.reset(PlaybackState::Stopped);
            } else {
                self.begin_candidate(PlaybackState::WaitingForClip);
            }
            return None;
        };
        let key = (clip, generation);
        if self.request == Some(Request::Stop) {
            self.request = None;
            self.asset = Some(StreamAsset {
                key,
                state: StreamAssetState::Stopped,
            });
            self.source = None;
            self.reset(PlaybackState::Stopped);
            return None;
        }
        if self.asset.as_ref().is_none_or(|asset| {
            let stale = matches!(&asset.state, StreamAssetState::Loading(r)
                if !r.output.matches(&mixer.output_identity(), r.epoch));
            asset.key != key
                || stale
                || matches!(
                    asset.state,
                    StreamAssetState::Failed
                        | StreamAssetState::Stopped
                        | StreamAssetState::Released
                ) && self.request == Some(Request::Play)
        }) {
            let request = match StreamRequest::new(source.clone(), clip, mixer, bus) {
                Ok(request) => request,
                Err(error) => {
                    mixer.rejected(bus, rejection(&error));
                    self.request = None;
                    self.asset = Some(StreamAsset {
                        key,
                        state: StreamAssetState::Failed,
                    });
                    self.candidate_failed(error);
                    return None;
                }
            };
            self.asset = Some(StreamAsset {
                key,
                state: StreamAssetState::Loading(request),
            });
            self.source = None;
            self.terminal_source = None;
            self.begin_candidate(PlaybackState::WaitingForClip);
        }
        let asset = self.asset.as_mut()?;
        if let StreamAssetState::Loading(request) = &mut asset.state
            && request.task.as_ref().is_some_and(|t| t.is_finished())
            && let Some(task) = request.task.take()
        {
            match task.finish() {
                Ok(stream) => asset.state = StreamAssetState::Ready(stream),
                Err(error) => {
                    mixer.rejected(bus, rejection(&error));
                    asset.state = StreamAssetState::Failed;
                    self.request = None;
                    self.candidate_failed(error);
                    return None;
                }
            }
        }
        match &asset.state {
            StreamAssetState::Ready(stream) => Some(stream.clone()),
            _ => None,
        }
    }
}

struct StreamAsset {
    key: (AssetId, u64),
    state: StreamAssetState,
}

enum StreamAssetState {
    Loading(StreamRequest),
    Ready(AudioStream),
    Released,
    Failed,
    Stopped,
}

struct StreamRequest {
    output: OutputIdentity,
    epoch: crate::AudioEpoch,
    task: Option<super::cooperative::OpenTask<AudioStream>>,
    #[cfg(feature = "cooked")]
    cancel: nara_asset::SegmentCancellation,
}

impl StreamRequest {
    fn new(
        source: RuntimeAssetSource,
        clip: AssetId,
        mixer: &AudioMixer,
        bus: &AudioBusId,
    ) -> Result<Self, AudioError> {
        let output = mixer.output_identity();
        let epoch = mixer.audio_epoch();
        let lease = mixer.pump.task_lease()?;
        let probe = mixer.reserve_stream_decoder(bus)?;
        #[cfg(feature = "cooked")]
        let cancel = nara_asset::SegmentCancellation::default();
        #[cfg(feature = "cooked")]
        let request_cancel = cancel.clone();
        let task = io_pool().spawn(async move {
            let _lease = lease;
            let _probe = probe;
            let reference = AssetProductRef::primary(clip);
            let first = open_resident_stream(&source, reference);
            #[cfg(feature = "cooked")]
            let opened = match first {
                Err(ResidentStreamOpenError::NotResident) => {
                    source
                        .request_product(reference, &request_cancel)
                        .await
                        .map_err(|error| AudioError::ClipLoadFailed(error.to_string()))?;
                    open_resident_stream(&source, reference)
                }
                other => other,
            };
            #[cfg(not(feature = "cooked"))]
            let opened = first;
            opened.map_err(|error| match error {
                ResidentStreamOpenError::NotResident => AudioError::ClipLoadFailed(
                    AssetLoadError::NotResident { reference }.to_string(),
                ),
                ResidentStreamOpenError::Load(error) => {
                    AudioError::ClipLoadFailed(error.to_string())
                }
                ResidentStreamOpenError::Stream(error) => AudioError::from(error),
            })
        });
        Ok(Self {
            output,
            epoch,
            task: Some(mixer.pump.register_open(task)),
            #[cfg(feature = "cooked")]
            cancel,
        })
    }
}

#[cfg(feature = "cooked")]
impl Drop for StreamRequest {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Play,
    Stop,
}

#[derive(Clone, Copy, PartialEq)]
struct Controls {
    volume: f32,
    pitch: f32,
    looping: bool,
    paused: bool,
    priority: u8,
    clock_mode: AudioClockMode,
}

impl From<&AudioStreamPlayer> for Controls {
    fn from(player: &AudioStreamPlayer) -> Self {
        Self {
            volume: player.volume,
            pitch: player.pitch,
            looping: player.looping,
            paused: player.paused,
            priority: player.priority,
            clock_mode: player.clock_mode,
        }
    }
}

struct PlayerVoice {
    playback: StreamPlayback,
    controls: Controls,
}

fn rejection(error: &AudioError) -> crate::VoiceDecisionReason {
    match error {
        AudioError::Stream(e) => e.rejection(),
        AudioError::SoundCapacity(_) => crate::VoiceDecisionReason::DecoderLimit,
        AudioError::ClipLoadFailed(_) => crate::VoiceDecisionReason::StreamOpenFailed,
        _ => crate::VoiceDecisionReason::InvalidStreamSettings,
    }
}

struct PreparedStream {
    lease: Arc<()>,
    input: super::StreamInput,
    settings: super::StreamSettings,
}
impl PreparedStream {
    fn prepare(
        source: &StreamSource,
        expected: Option<super::StreamInfo>,
        controls: Controls,
        mut output: (crate::AudioOutput, super::PcmPump),
        lease: Arc<()>,
    ) -> Result<Self, AudioError> {
        output.1.reservation = Some(lease.clone());
        use kira::sound::SoundData;
        let decoder = probe_decoder(source, expected)?;
        let mut settings = AudioStreamSettings {
            volume: controls.volume,
            ..AudioStreamSettings::default()
        }
        .resolve(decoder.info())?
        .with_options(AudioStreamOptions {
            pitch: controls.pitch,
            paused: controls.paused,
        })?;
        settings.loop_region = controls.looping.then_some(0..decoder.info().frames);
        let info = decoder.info();
        let (sound, handle) =
            super::StreamSoundData::new(decoder, settings.clone(), output).into_sound()?;
        Ok(Self {
            lease,
            input: super::StreamInput::Ready(info, sound, handle),
            settings,
        })
    }
}
impl PlayerVoice {
    fn start(
        player: &AudioStreamPlayer,
        prepared: PreparedStream,
        mixer: &mut AudioMixer,
    ) -> Result<Self, AudioError> {
        let latest = Controls::from(player);
        validate_volume(latest.volume)
            .and_then(|()| validate_pitch(latest.pitch))
            .inspect_err(|e| mixer.rejected(&player.bus, rejection(e)))?;
        let PreparedStream {
            mut input,
            mut settings,
            lease,
        } = prepared;
        if let super::StreamInput::Ready(info, sound, handle) = &mut input {
            let immediate = super::tween(Duration::ZERO);
            handle.set_volume(super::decibels(latest.volume), immediate);
            handle.set_pitch(kira::PlaybackRate(f64::from(latest.pitch)), immediate);
            handle.set_paused(latest.paused);
            if latest.looping != settings.loop_region.is_some() {
                handle.set_looping(latest.looping);
            }
            // Apply the command readers before the sound enters the render ring.
            sound.on_start_processing();
            settings.volume = latest.volume;
            settings.pitch = latest.pitch;
            settings.paused = latest.paused;
            settings.loop_region = latest.looping.then_some(0..info.frames);
        }
        let output = (mixer.backend.stream_output(), mixer.pump.clone());
        let gain = latest.volume * mixer.voice_route(&player.bus).map_or(0., |(_, g)| g);
        let route = mixer.sound_bus(&player.bus)?;
        let playback = start_stream(input, &player.bus, settings, output, |data| {
            route.play_ecs_stream(data, latest.clock_mode, latest.priority, gain, Some(lease))
        })?;
        Ok(Self {
            playback,
            controls: latest,
        })
    }

    fn update(&mut self, mut controls: Controls) -> Result<(), AudioError> {
        if controls == self.controls {
            return Ok(());
        }
        let volume = validate_volume(controls.volume);
        let pitch = validate_pitch(controls.pitch);
        if volume.is_err() {
            controls.volume = self.controls.volume;
        }
        if pitch.is_err() {
            controls.pitch = self.controls.pitch;
        }
        let duration = Tween::default().duration;
        if controls.volume != self.controls.volume {
            self.playback.set_volume(controls.volume, duration)?;
        }
        if controls.pitch != self.controls.pitch {
            self.playback.set_pitch(controls.pitch, duration)?;
        }
        if controls.looping != self.controls.looping {
            self.playback.loop_region = controls.looping.then_some(0..self.playback.frames);
            self.playback.voice.handle.set_looping(controls.looping);
        }
        if controls.paused != self.controls.paused {
            self.playback.set_paused(controls.paused);
        }
        if controls.priority != self.controls.priority {
            self.playback.voice.set_priority(controls.priority);
        }
        if controls.clock_mode != self.controls.clock_mode {
            self.playback.voice.set_clock_mode(controls.clock_mode);
        }
        self.controls = controls;
        volume.and(pitch)
    }
}

#[derive(nara_ecs::SystemParam)]
pub(crate) struct StreamPlayerUpdate<'w, 's> {
    commands: Commands<'w, 's>,
    mixer: ResMut<'w, AudioMixer>,
    generations: ResMut<'w, crate::mixer::OutputGenerations>,
    players: Query<
        'w,
        's,
        (
            Entity,
            &'static AudioStreamPlayer,
            &'static mut AudioStreamPlayback,
        ),
    >,
    source: Option<Res<'w, RuntimeAssetSource>>,
    server: Option<Res<'w, AssetServer>>,
}

impl StreamPlayerUpdate<'_, '_> {
    fn run(&mut self, clock_mode: AudioClockMode) {
        self.generations.track(&self.mixer.pump);
        let assets = self.source.as_deref().zip(
            self.server
                .as_deref()
                .map(AssetServer::runtime_source_generation),
        );
        for (entity, player, mut playback) in &mut self.players {
            if player.clock_mode != clock_mode {
                continue;
            }
            if self.mixer.backend.waiting()
                && playback.voice.is_none()
                && playback.request != Some(Request::Stop)
                && playback.opening.is_none()
                && playback.asset.is_none()
            {
                continue;
            }
            playback.update(player, &mut self.mixer, assets);
            if player.despawn_on_finish && playback.state == PlaybackState::Finished {
                self.commands.entity(entity).try_despawn();
            }
        }
    }
}

pub(crate) fn sync_stream_clocks(
    players: Query<(&AudioStreamPlayer, &AudioStreamPlayback), Changed<AudioStreamPlayer>>,
) {
    for (player, playback) in &players {
        if let Some(voice) = &playback.voice {
            voice.playback.voice.set_clock_mode(player.clock_mode);
        }
    }
}

pub(crate) fn update_gameplay_streams(mut players: StreamPlayerUpdate) {
    players.run(AudioClockMode::Gameplay);
}

pub(crate) fn update_realtime_streams(mut players: StreamPlayerUpdate) {
    players.run(AudioClockMode::Realtime);
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn completed_async_probe_is_reissued_for_replacement_epoch_or_generation() {
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    let stream = AudioStream::from_bytes(super::test_ogg::fixture()).unwrap();
    let mut player = AudioStreamPlayer::from_stream(stream.clone());
    player.autoplay = false;
    for change in 0..4 {
        let mut mixer = AudioMixer::mock().unwrap();
        let mut playback = AudioStreamPlayback {
            source: Some(stream.source.clone()),
            state: PlaybackState::WaitingForClip,
            ..Default::default()
        };
        // A completed error must not leak into a subsequent output's manual play.
        let mut wrong = stream.info;
        wrong.frames += 1;
        playback.open_async(stream.source.clone(), Some(wrong), &mixer, &player);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !playback.opening.as_ref().unwrap().task.is_finished() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        match change {
            0 => mixer = AudioMixer::mock().unwrap(),
            1 => {
                mixer
                    .render_control()
                    .unwrap()
                    .epoch_counter()
                    .fetch_add(1, Ordering::Release);
            }
            2 => playback.generation += 1,
            _ => {
                mixer = AudioMixer::mock().unwrap();
                playback.stop();
            }
        }
        playback.update(&player, &mut mixer, None);
        assert!(playback.error().is_none());
        assert!(playback.opening.is_none());
        if change == 3 {
            assert_eq!(playback.state(), PlaybackState::Stopped);
            assert_eq!(mixer.voice_totals().streaming, 0);
        } else {
            assert_eq!(playback.state(), PlaybackState::Playing);
            assert_eq!(mixer.voice_totals().streaming, 1);
            mixer.advance_mock(Duration::from_millis(10));
            assert!(playback.position().unwrap() > Duration::ZERO);
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn completed_open_owns_first_packet_before_publication() {
    let stream = AudioStream::from_bytes(super::test_ogg::fixture()).unwrap();
    let mut player = AudioStreamPlayer::from_stream(stream.clone());
    let mut mixer = AudioMixer::mock().unwrap();
    let mut playback = AudioStreamPlayback::default();
    playback.open_async(stream.source.clone(), Some(stream.info), &mixer, &player);
    let prepared = playback.opening.take().unwrap().task.finish().unwrap();
    assert!(matches!(prepared.input, super::StreamInput::Ready(..)));
    assert_eq!(mixer.voice_totals().streaming, 1);
    player.volume = 0.;
    player.pitch = 2.;
    player.paused = true;
    playback.start(&player, &mut mixer, Ok(prepared));
    assert!(playback.voice.as_ref().unwrap().controls.paused);
    assert_eq!(mixer.voice_decisions().last().unwrap().effective_gain, 0.);
    let mut pcm = [1.; 960];
    assert!(mixer.render_mock_pcm(&mut pcm));
    assert!(pcm.iter().all(|&x| x == 0.));
    assert_eq!(playback.position(), Some(Duration::ZERO));
    playback.voice.as_mut().unwrap().playback.resume();
    assert!(mixer.render_mock_pcm(&mut pcm));
    assert!(pcm.iter().all(|&x| x == 0.));
    assert_eq!(playback.position(), Some(Duration::from_millis(20)));
    assert_eq!(mixer.voice_totals().streaming, 1);
    assert_eq!(
        rejection(&super::AudioStreamError::SourceChanged.into()),
        crate::VoiceDecisionReason::StreamSourceChanged
    );
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn retired_preopen_cannot_publish_a_stale_error() {
    let mut mixer = AudioMixer::mock().unwrap();
    let empty = RuntimeAssetSource::from_memory(
        nara_asset::RuntimeAssetMode::Source,
        nara_core::vfs::MemoryAssetSource::new(),
    );
    let id = "0193a100-1111-7000-8000-000000000809".parse().unwrap();
    let mut files = nara_core::vfs::MemoryAssetSource::new();
    files
        .insert(
            &nara_asset::source::asset_id_path(id),
            super::test_ogg::fixture(),
        )
        .unwrap();
    let source = RuntimeAssetSource::from_memory(nara_asset::RuntimeAssetMode::Source, files);
    let mut playback = AudioStreamPlayback::default();
    let request = StreamRequest::new(empty, id, &mixer, &AudioBusId::BGM).unwrap();
    let old = request.epoch;
    playback.asset = Some(StreamAsset {
        key: (id, 1),
        state: StreamAssetState::Loading(request),
    });
    mixer
        .render_control()
        .unwrap()
        .epoch_counter()
        .fetch_add(1, std::sync::atomic::Ordering::Release);
    assert_ne!(old, mixer.audio_epoch());
    let start = std::time::Instant::now();
    while playback
        .resolve_asset(id, Some((&source, 1)), &mut mixer, &AudioBusId::BGM)
        .is_none()
    {
        assert!(playback.error().is_none());
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    assert!(mixer.voice_decisions().is_empty());
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn blocked_probe_keeps_close_pending_until_io_returns() {
    use nara_app::{App, RuntimeCandidateRetirementState, RuntimeClosePolicy, RuntimeInstance};
    use std::sync::{Mutex, mpsc};
    struct Blocked {
        entered: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    }
    impl nara_core::ReopenableBytes for Blocked {
        fn byte_len(&self) -> u64 {
            1
        }
        fn open_reader(&self) -> std::io::Result<Box<dyn nara_core::SeekableRead>> {
            self.entered.send(()).unwrap();
            self.resume
                .lock()
                .expect("probe channel")
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
            Err(std::io::Error::other("cancelled probe"))
        }
    }
    let mut app = App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    let (entered, started) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let source = Arc::new(StreamSource::AssetSlice(Arc::new(Blocked {
        entered,
        resume: Mutex::new(resume),
    })));
    let mut playback = AudioStreamPlayback::default();
    let player = AudioStreamPlayer::from_stream(
        AudioStream::from_bytes(super::test_ogg::fixture()).unwrap(),
    );
    let mixer = app.world().resource::<AudioMixer>();
    let pump = mixer.pump.clone();
    playback.open_async(source, None, mixer, &player);
    app.world_mut()
        .unwrap()
        .spawn((player, playback, nara_ecs::Disabled));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    app.world_mut()
        .unwrap()
        .insert_resource(AudioMixer::mock().unwrap());
    assert!(pump.task_lease().is_err());
    let runtime =
        RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
            .unwrap();
    let mut retirement = runtime.finish().unwrap_err();
    assert_eq!(
        retirement.drive_retirement(),
        RuntimeCandidateRetirementState::RetirementIncomplete
    );
    release.send(()).unwrap();
    let now = std::time::Instant::now();
    while pump.workers_pending() {
        assert!(now.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    assert_eq!(
        retirement.drive_retirement(),
        RuntimeCandidateRetirementState::Retired
    );
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn preopen_credits_precede_tasks_and_recover_on_cancel() {
    let stream = AudioStream::from_bytes(super::test_ogg::fixture()).unwrap();
    let player = AudioStreamPlayer::from_stream(stream.clone());
    let mut mixer = AudioMixer::mock().unwrap();
    let mut pending = AudioStreamPlayback::default();
    let mut other = AudioStreamPlayback::default();
    let open = |p: &mut AudioStreamPlayback, m: &AudioMixer| {
        p.open_async(stream.source.clone(), Some(stream.info), m, &player)
    };
    mixer
        .set_voice_limits(crate::VoiceAdmissionLimits {
            streams: 0,
            ..mixer.voice_limits()
        })
        .unwrap();
    open(&mut pending, &mixer);
    assert!(pending.opening.is_none());
    assert_eq!(mixer.voice_totals().streaming, 0);
    mixer
        .set_voice_limits(crate::VoiceAdmissionLimits {
            streams: 1,
            ..mixer.voice_limits()
        })
        .unwrap();
    open(&mut pending, &mixer);
    assert!(pending.opening.is_some());
    open(&mut other, &mixer);
    assert!(other.opening.is_none());
    assert_eq!(mixer.voice_totals().streaming, 1);
    assert_eq!(mixer.voice_decisions().len(), 2);
    assert!(
        mixer
            .voice_decisions()
            .iter()
            .all(|d| d.reason == crate::VoiceDecisionReason::DecoderLimit)
    );
    pending.cancel_open();
    let started = std::time::Instant::now();
    while mixer.voice_totals().streaming != 0 {
        mixer.pump.reap();
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    open(&mut other, &mixer);
    let prepared = other.opening.take().unwrap().task.finish();
    other.start(&player, &mut mixer, prepared);
    assert_eq!(other.state(), PlaybackState::Playing);
    assert_eq!(mixer.voice_totals().streaming, 1);
}
#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn invalid_starts_record_exactly_one_rejection_each() {
    let stream = AudioStream::from_bytes(super::test_ogg::fixture()).unwrap();
    let mut player = AudioStreamPlayer::from_stream(stream.clone());
    let mut m = AudioMixer::mock().unwrap();
    assert!(
        m.play_stream_with_options(
            &stream,
            &player.bus,
            Default::default(),
            AudioStreamOptions {
                pitch: 0.,
                paused: false
            }
        )
        .is_err()
    );
    assert!(
        m.crossfade_bgm(
            &stream,
            AudioStreamSettings {
                start_position: Duration::MAX,
                ..Default::default()
            },
            Duration::ZERO
        )
        .is_err()
    );
    let mut p = AudioStreamPlayback::default();
    p.open_async(stream.source.clone(), Some(stream.info), &m, &player);
    let prepared = p.opening.take().unwrap().task.finish().unwrap();
    player.pitch = f32::NAN;
    p.start(&player, &mut m, Ok(prepared));
    assert!(matches!(p.error(), Some(AudioError::InvalidPitch)));
    assert_eq!(m.voice_decisions().len(), 3);
    assert!(
        m.voice_decisions()
            .iter()
            .all(|d| d.reason == crate::VoiceDecisionReason::InvalidStreamSettings)
    );
}
#[cfg(test)]
#[test]
fn critical_pressure_defers_music_replacement_without_stalling_the_active_clock() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mut player =
        AudioStreamPlayer::music(AudioStream::from_bytes(super::test_ogg::fixture()).unwrap());
    let mut playback = AudioStreamPlayback::default();
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    let (generation, before) = playback.clock_sample().unwrap();
    mixer
        .pump
        .pressure
        .set(nara_core::MemoryPressureLevel::Critical);
    player.stream = Some(AudioStream::from_bytes(super::test_ogg::fixture()).unwrap());
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    let (current, now) = playback.clock_sample().unwrap();
    assert_eq!(current, generation);
    assert!(now > before);
    mixer
        .pump
        .pressure
        .set(nara_core::MemoryPressureLevel::Nominal);
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    assert!(playback.clock_sample().unwrap().0 > generation);
}
#[cfg(test)]
#[test]
fn corrupt_music_candidate_leaves_previous_generation_running() {
    let stream = AudioStream::from_bytes(super::test_ogg::fixture()).unwrap();
    let mut player = AudioStreamPlayer::music(stream.clone());
    let mut mixer = AudioMixer::mock().unwrap();
    let mut playback = AudioStreamPlayback::default();
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    let (g, before) = playback.clock_sample().unwrap();
    player.stream = Some(AudioStream {
        source: Arc::new(StreamSource::Bytes(super::EncodedBytes {
            bytes: Arc::from([0; 8]),
            offset: 0,
        })),
        info: stream.info,
    });
    playback.update(&player, &mut mixer, None);
    assert!(playback.error().is_some());
    assert_eq!(playback.state(), PlaybackState::Playing);
    mixer.advance_mock(Duration::from_millis(10));
    playback.update(&player, &mut mixer, None);
    let (generation, now) = playback.clock_sample().unwrap();
    assert_eq!(generation, g);
    assert!(now > before);
    player.paused = true;
    player.volume = 0.;
    let candidate = playback.error().unwrap().to_string();
    player.pitch = f32::NAN;
    player.looping = false;
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    assert_eq!(playback.state(), PlaybackState::Paused);
    let active = &playback.voice.as_ref().unwrap().controls;
    assert_eq!(active.pitch, 1.);
    assert_eq!(active.volume, 0.);
    assert!(!active.looping);
    assert!(playback.control_error().is_some());
    assert_eq!(playback.error().unwrap().to_string(), candidate);
    player.pitch = 1.25;
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    assert_eq!(playback.state(), PlaybackState::Paused);
    assert!(playback.voice.as_ref().unwrap().controls == Controls::from(&player));
    assert!(playback.control_error().is_none());
    assert!(playback.error().is_some());
    player.stream = None;
    playback.update(&player, &mut mixer, None);
    assert_eq!(playback.state(), PlaybackState::Idle);
    assert!(playback.position().is_none());
    player.stream = Some(stream);
    player.paused = false;
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(5));
    assert!(playback.clock_sample().unwrap().0 > g);
    assert!(playback.error().is_none());
    playback.stop();
    playback.update(&player, &mut mixer, None);
    assert_eq!(playback.state(), PlaybackState::Stopped);
    assert!(playback.voice.is_none());
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn custom_disabled_undelivered_open_is_cancelled_by_output_close() {
    #[derive(Component)]
    struct Hidden;
    let mut app = nara_app::App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    app.world_mut()
        .unwrap()
        .register_disabling_component::<Hidden>();
    let stream = AudioStream::from_bytes(super::test_ogg::fixture()).unwrap();
    let player = AudioStreamPlayer::music(stream.clone());
    let mixer = app.world().resource::<AudioMixer>();
    let pump = mixer.pump.clone();
    let mut playback = AudioStreamPlayback::default();
    let lease = mixer.reserve_stream_decoder(&player.bus).unwrap();
    let controls = Controls::from(&player);
    let worker_pump = pump.clone();
    let source = stream.clone();
    let task = pump.register_open(io_pool().spawn(async move {
        PreparedStream::prepare(
            &source.source,
            Some(source.info),
            controls,
            (crate::AudioOutput::Device, worker_pump),
            lease,
        )
    }));
    playback.opening = Some(Opening {
        task,
        output: mixer.output_identity(),
        epoch: mixer.audio_epoch(),
        generation: 0,
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !playback.opening.as_ref().unwrap().task.is_finished() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(pump.workers_pending());
    let mut outside = AudioStreamPlayback::default();
    outside.open_async(stream.source.clone(), Some(stream.info), mixer, &player);
    app.world_mut().unwrap().spawn((player, playback, Hidden));
    let runtime = nara_app::RuntimeInstance::start(app).unwrap();
    assert!(runtime.finish().is_ok());
    assert!(!pump.workers_pending());
    assert!(matches!(
        outside.opening.take().unwrap().task.finish(),
        Err(AudioError::OutputChanged)
    ));
}

#[test]
fn delayed_candidate_validates_before_replacement_and_stop_cancels() {
    for (corrupt, stop) in [(false, false), (true, false), (false, true)] {
        let mut m = AudioMixer::mock().unwrap();
        let valid = || AudioStream::from_bytes(super::test_ogg::fixture()).unwrap();
        let mut p = AudioStreamPlayer::music(valid());
        let mut playback = AudioStreamPlayback::default();
        playback.update(&p, &mut m, None);
        m.advance_mock(Duration::from_millis(5));
        let before = playback.clock_sample().unwrap();
        m.pump.defer_start();
        p.stream = Some(if corrupt {
            super::cooperative::tests::bad_packet()
        } else {
            valid()
        });
        playback.update(&p, &mut m, None);
        assert!(playback.preparing.is_some());
        assert_eq!(playback.clock_sample(), Some(before));
        if stop {
            playback.stop();
            playback.update(&p, &mut m, None);
        }
        m.advance_mock(Duration::from_millis(5));
        playback.update(&p, &mut m, None);
        assert!(playback.preparing.is_none());
        if stop {
            assert_eq!(playback.state(), PlaybackState::Stopped);
            assert!(playback.voice.is_none());
        } else if corrupt {
            assert!(playback.error().is_some());
            let after = playback.clock_sample().unwrap();
            assert_eq!(after.0, before.0);
            assert!(after.1 > before.1);
        } else {
            assert!(playback.active_generation > before.0);
            assert!(playback.error().is_none());
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn manual_async_music_replacement_keeps_seek_and_clock_under_pressure() {
    use nara_core::MemoryPressureLevel::{Critical, Nominal};
    let mut mixer = AudioMixer::mock().unwrap();
    let mut player =
        AudioStreamPlayer::music(AudioStream::from_bytes(super::test_ogg::fixture()).unwrap());
    player.autoplay = false;
    let mut playback = AudioStreamPlayback::default();
    playback.play();
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    let before = playback.clock_sample().unwrap();
    let path = std::env::temp_dir().join(format!("nara-manual-bgm-{}.ogg", std::process::id()));
    std::fs::write(&path, super::test_ogg::fixture()).unwrap();
    let next = AudioStream::from_file(&path).unwrap();
    player.stream = Some(next.clone());
    playback.play();
    playback.update(&player, &mut mixer, None);
    assert!(playback.opening.is_some());
    mixer.pump.pressure.set(Critical);
    playback.update(&player, &mut mixer, None);
    assert_eq!(playback.clock_sample(), Some(before));
    assert!(playback.opening.is_none());
    let seek = playback.seek(Duration::from_millis(50)).unwrap();
    assert!(playback.clock_sample().is_none());
    mixer.advance_mock(Duration::from_millis(10));
    playback.update(&player, &mut mixer, None);
    let (generation, position) = playback.clock_sample().unwrap();
    assert_eq!(generation, seek);
    assert!(position >= Duration::from_millis(50));
    mixer.pump.pressure.set(Nominal);
    playback.update(&player, &mut mixer, None);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while playback.opening.is_some() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
        playback.update(&player, &mut mixer, None);
    }
    mixer.advance_mock(Duration::from_millis(10));
    assert!(playback.clock_sample().unwrap().0 > seek);
    assert!(Arc::ptr_eq(playback.source.as_ref().unwrap(), &next.source));
    std::fs::remove_file(path).unwrap();
}
