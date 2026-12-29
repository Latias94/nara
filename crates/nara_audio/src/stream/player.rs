use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use kira::Tween;
use nara_app::tasks::{Task, block_on, io_pool};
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
    AudioStream, AudioStreamOptions, AudioStreamSettings, ResidentStreamOpenError, StreamDecoder,
    StreamPlayback, StreamSource, open_resident_stream, probe_decoder, start_stream,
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
    asset: Option<StreamAsset>,
    source: Option<Arc<StreamSource>>,
    terminal_source: Option<Weak<StreamSource>>,
    #[cfg(not(target_family = "wasm"))]
    terminal_file: Option<std::path::PathBuf>,
    opening: Option<Opening>,
    voice: Option<PlayerVoice>,
    request: Option<Request>,
    state: PlaybackState,
    error: Option<AudioError>,
}

struct Opening {
    task: Task<Result<StreamDecoder, AudioError>>,
    output: OutputIdentity,
    epoch: crate::AudioEpoch,
    generation: u64,
}

impl AudioStreamPlayback {
    /// Starts from the beginning using the player's current settings.
    pub fn play(&mut self) {
        self.request = Some(Request::Play);
    }

    /// Stops playback and relinquishes the voice.
    pub fn stop(&mut self) {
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
        .then(|| (self.generation, playback.position()))
    }
    /// Returns the most recent start, transport, or decode failure.
    #[must_use]
    pub fn error(&self) -> Option<&AudioError> {
        self.error.as_ref()
    }

    fn reset(&mut self, state: PlaybackState) {
        self.opening = None;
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
            let Some(stream) = self.resolve_asset(clip, assets) else {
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
            let had_asset = self.asset.take().is_some();
            let had_source = self.source.take().is_some();
            self.terminal_source = None;
            #[cfg(not(target_family = "wasm"))]
            {
                self.terminal_file = None;
            }
            if self.request == Some(Request::Stop) {
                self.request = None;
                self.reset(PlaybackState::Stopped);
            } else if had_asset || had_source || self.state == PlaybackState::WaitingForClip {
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
            self.reset(PlaybackState::Idle);
        }

        let stale = self.opening.as_ref().is_some_and(|open| {
            open.generation != self.generation
                || !open.output.matches(&mixer.output_identity(), open.epoch)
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
            self.reset(PlaybackState::Idle);
            let Some(generation) = self.generation.checked_add(1) else {
                return self.fail(AudioError::EpochExhausted);
            };
            self.generation = generation;
            // Mock byte streams remain synchronous so exact headless ticks need no wall clock.
            #[cfg(not(target_family = "wasm"))]
            if matches!(&*selected, StreamSource::File(_))
                || mixer.output() == crate::AudioOutput::Device
            {
                self.state = PlaybackState::WaitingForClip;
                self.open_async(selected, expected, mixer);
                return;
            }
            self.start(player, mixer, probe_decoder(&selected, expected));
        } else if self
            .opening
            .as_ref()
            .is_some_and(|opening| opening.task.is_finished())
        {
            let opening = self.opening.take().expect("completed open");
            self.start(player, mixer, block_on(opening.task));
        } else if let Some(voice) = &mut self.voice {
            let state = voice.playback.state();
            if let Some(error) = voice.playback.take_error() {
                self.fail(error.into());
            } else if matches!(state, PlaybackState::Playing | PlaybackState::Paused) {
                if let Err(error) = voice.update(Controls::from(player)) {
                    self.fail(error);
                }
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
    ) {
        self.opening = Some(Opening {
            output: mixer.output_identity(),
            epoch: mixer.audio_epoch(),
            generation: self.generation,
            task: io_pool().spawn(async move { probe_decoder(&selected, expected) }),
        });
    }

    fn start(
        &mut self,
        player: &AudioStreamPlayer,
        mixer: &mut AudioMixer,
        decoder: Result<StreamDecoder, AudioError>,
    ) {
        match decoder
            .inspect_err(|_| mixer.rejected(&player.bus, crate::VoiceDecisionReason::DecoderLimit))
            .and_then(|decoder| PlayerVoice::start(player, decoder, mixer))
        {
            Ok(voice) => {
                self.voice = Some(voice);
            }
            Err(error) => self.fail(error),
        }
    }

    fn resolve_asset(
        &mut self,
        clip: AssetId,
        assets: Option<(&RuntimeAssetSource, u64)>,
    ) -> Option<AudioStream> {
        let Some((source, generation)) = assets else {
            self.asset = None;
            self.source = None;
            self.reset(if self.request == Some(Request::Stop) {
                PlaybackState::Stopped
            } else {
                PlaybackState::WaitingForClip
            });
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
            asset.key != key
                || matches!(
                    asset.state,
                    StreamAssetState::Failed
                        | StreamAssetState::Stopped
                        | StreamAssetState::Released
                ) && self.request == Some(Request::Play)
        }) {
            self.asset = Some(StreamAsset {
                key,
                state: StreamAssetState::Loading(StreamRequest::new(source.clone(), clip)),
            });
            self.source = None;
            self.terminal_source = None;
            self.reset(PlaybackState::WaitingForClip);
        }
        let asset = self.asset.as_mut()?;
        if let StreamAssetState::Loading(request) = &mut asset.state
            && request.task.as_ref().is_some_and(Task::is_finished)
            && let Some(task) = request.task.take()
        {
            match block_on(task) {
                Ok(stream) => asset.state = StreamAssetState::Ready(stream),
                Err(error) => {
                    asset.state = StreamAssetState::Failed;
                    self.request = None;
                    self.fail(error);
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
    task: Option<Task<Result<AudioStream, AudioError>>>,
    #[cfg(feature = "cooked")]
    cancel: nara_asset::SegmentCancellation,
}

impl StreamRequest {
    fn new(source: RuntimeAssetSource, clip: AssetId) -> Self {
        #[cfg(feature = "cooked")]
        let cancel = nara_asset::SegmentCancellation::default();
        #[cfg(feature = "cooked")]
        let request_cancel = cancel.clone();
        let task = io_pool().spawn(async move {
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
        Self {
            task: Some(task),
            #[cfg(feature = "cooked")]
            cancel,
        }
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

impl PlayerVoice {
    fn start(
        player: &AudioStreamPlayer,
        decoder: StreamDecoder,
        mixer: &mut AudioMixer,
    ) -> Result<Self, AudioError> {
        let controls = Controls::from(player);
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
        let output = (mixer.output(), mixer.pump.clone());
        let gain = settings.volume * mixer.voice_route(&player.bus).map_or(0., |(_, g)| g);
        let route = mixer.sound_bus(&player.bus)?;
        let playback = start_stream(
            super::StreamInput::Ready(decoder),
            &player.bus,
            settings,
            output,
            |data| route.play_ecs_stream(data, controls.clock_mode, controls.priority, gain),
        )?;
        Ok(Self { playback, controls })
    }

    fn update(&mut self, controls: Controls) -> Result<(), AudioError> {
        if controls == self.controls {
            return Ok(());
        }
        validate_volume(controls.volume)?;
        validate_pitch(controls.pitch)?;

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
        Ok(())
    }
}

#[derive(nara_ecs::SystemParam)]
pub(crate) struct StreamPlayerUpdate<'w, 's> {
    commands: Commands<'w, 's>,
    mixer: ResMut<'w, AudioMixer>,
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
        let assets = self.source.as_deref().zip(
            self.server
                .as_deref()
                .map(AssetServer::runtime_source_generation),
        );
        for (entity, player, mut playback) in &mut self.players {
            if player.clock_mode != clock_mode {
                continue;
            }
            if self.mixer.backend.waiting() && playback.voice.is_none() {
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
        playback.open_async(stream.source.clone(), Some(wrong), &mixer);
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
