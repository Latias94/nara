use std::{sync::Arc, time::Duration};

use bevy_ecs::{
    entity::{ComponentCloneCtx, SourceComponent},
    lifecycle::HookContext,
    prelude::{Component, Query, Res, ResMut},
    world::DeferredWorld,
};
use kira::Tween;
use nara_app::tasks::{Task, block_on, io_pool};
use nara_asset::{
    AssetProductRef, AssetServer, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
};
use nara_core::AssetId;
use nara_reflect::Schema;

use crate::{
    AudioBusId, AudioError, AudioMixer, PlaybackState,
    mixer::{validate_pitch, validate_volume},
};

use super::{
    AudioStream, AudioStreamOptions, AudioStreamSettings, StreamPlayback, StreamSource,
    start_stream,
};

/// Authored stream selection and controls on the gameplay clock.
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
}

fn clear_playback(mut world: DeferredWorld<'_>, context: HookContext) {
    if let Some(mut playback) = world.get_mut::<AudioStreamPlayback>(context.entity) {
        *playback = AudioStreamPlayback::default();
    }
}

/// Transport and status attached to an [`AudioStreamPlayer`].
///
/// Play and stop are applied on the next fixed update. The last request before the update wins.
/// Change the player's `paused` field to hold or resume its current voice.
#[derive(Component, Default)]
#[component(clone_behavior = Custom(clone_stream_source))]
pub struct AudioStreamPlayback {
    stream: Option<AudioStream>,
    asset: Option<StreamAsset>,
    source: Option<Arc<StreamSource>>,
    voice: Option<PlayerVoice>,
    request: Option<Request>,
    state: PlaybackState,
    error: Option<AudioError>,
}

fn clone_stream_source(source: &SourceComponent, context: &mut ComponentCloneCtx) {
    let cloned = source
        .read::<AudioStreamPlayback>()
        .and_then(|playback| playback.stream.clone())
        .map(AudioStreamPlayback::with_stream)
        .unwrap_or_default();
    context.write_target_component(cloned);
}

impl AudioStreamPlayback {
    /// Supplies an in-memory or file stream for a code-first player.
    #[must_use]
    pub fn with_stream(stream: AudioStream) -> Self {
        Self {
            stream: Some(stream),
            ..Self::default()
        }
    }

    /// Overrides the authored clip until cleared. A new source applies autoplay again.
    pub fn set_stream(&mut self, stream: Option<AudioStream>) {
        self.stream = stream;
    }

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

    /// Returns the most recent start, transport, or decode failure observed by a fixed update.
    #[must_use]
    pub fn error(&self) -> Option<&AudioError> {
        self.error.as_ref()
    }

    fn reset(&mut self, state: PlaybackState) {
        self.voice = None;
        self.state = state;
        self.error = None;
    }

    fn fail(&mut self, error: AudioError) {
        self.reset(PlaybackState::Failed);
        self.error = Some(error);
    }

    fn update(
        &mut self,
        player: &AudioStreamPlayer,
        mixer: &mut AudioMixer,
        assets: Option<(&RuntimeAssetSource, u64)>,
    ) {
        let stream = if let Some(stream) = self.stream.clone() {
            self.asset = None;
            stream
        } else if let Some(clip) = player.clip {
            let Some(stream) = self.resolve_asset(clip, assets) else {
                return;
            };
            stream
        } else {
            let had_asset = self.asset.take().is_some();
            let had_source = self.source.take().is_some();
            if self.request == Some(Request::Stop) {
                self.request = None;
                self.reset(PlaybackState::Stopped);
            } else if had_asset || had_source || self.state == PlaybackState::WaitingForClip {
                self.reset(PlaybackState::Idle);
            }
            return;
        };
        let changed = self
            .source
            .as_ref()
            .is_none_or(|source| !Arc::ptr_eq(source, &stream.source));
        if changed {
            self.source = Some(stream.source.clone());
            self.reset(PlaybackState::Idle);
        }

        let request = self.request.take();
        if request == Some(Request::Stop) {
            self.reset(PlaybackState::Stopped);
        } else if request == Some(Request::Play) || (changed && player.autoplay) {
            self.reset(PlaybackState::Idle);
            match PlayerVoice::start(player, &stream, mixer) {
                Ok(voice) => self.voice = Some(voice),
                Err(error) => self.fail(error),
            }
        } else if let Some(voice) = &mut self.voice {
            let state = voice.playback.state();
            if let Some(error) = voice.playback.take_error() {
                self.fail(error.into());
            } else if matches!(state, PlaybackState::Playing | PlaybackState::Paused) {
                if let Err(error) = voice.update(Controls::from(player)) {
                    self.fail(error);
                }
            } else {
                self.reset(state);
            }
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
                    StreamAssetState::Failed | StreamAssetState::Stopped
                ) && self.request == Some(Request::Play)
        }) {
            self.asset = Some(StreamAsset {
                key,
                state: StreamAssetState::Loading(StreamRequest::new(source.clone(), clip)),
            });
            self.source = None;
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
            let backend = source.backend();
            let payload = backend.read_resident(reference, Some(NpakEntryKind::Audio));
            #[cfg(feature = "cooked")]
            let payload = if matches!(payload, Err(nara_asset::AssetLoadError::NotResident { .. }))
            {
                source
                    .request_product(reference, &request_cancel)
                    .await
                    .and_then(|()| backend.read_resident(reference, Some(NpakEntryKind::Audio)))
            } else {
                payload
            };
            let payload = payload.map_err(|error| AudioError::ClipLoadFailed(error.to_string()))?;
            match payload.mode {
                RuntimeAssetMode::Cooked => AudioStream::from_cooked(payload.bytes),
                RuntimeAssetMode::Source => AudioStream::from_bytes(payload.bytes),
            }
            .map_err(AudioError::from)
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
}

impl From<&AudioStreamPlayer> for Controls {
    fn from(player: &AudioStreamPlayer) -> Self {
        Self {
            volume: player.volume,
            pitch: player.pitch,
            looping: player.looping,
            paused: player.paused,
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
        stream: &AudioStream,
        mixer: &mut AudioMixer,
    ) -> Result<Self, AudioError> {
        let controls = Controls::from(player);
        let mut settings = AudioStreamSettings {
            volume: controls.volume,
            ..AudioStreamSettings::default()
        }
        .resolve(stream.info)?
        .with_options(AudioStreamOptions {
            pitch: controls.pitch,
            paused: controls.paused,
        })?;
        settings.loop_region = controls.looping.then_some(0..stream.info.frames);
        let output = mixer.output();
        let route = mixer.sound_bus(&player.bus)?;
        let playback = start_stream(stream, &player.bus, settings, output, |data| {
            route.play_gameplay(data)
        })?;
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
        self.controls = controls;
        Ok(())
    }
}

pub(crate) fn update_stream_players(
    mut mixer: ResMut<AudioMixer>,
    mut players: Query<(&AudioStreamPlayer, &mut AudioStreamPlayback)>,
    source: Option<Res<RuntimeAssetSource>>,
    server: Option<Res<AssetServer>>,
) {
    let assets = source.as_deref().zip(
        server
            .as_deref()
            .map(AssetServer::runtime_source_generation),
    );
    for (player, mut playback) in &mut players {
        playback.update(player, &mut mixer, assets);
    }
}
