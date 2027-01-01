use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use nara_asset::{AssetServer, RuntimeAssetSource};
use nara_core::AssetId;
use nara_ecs::{
    Changed, Commands, Component, Entity, Query, Res, ResMut,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_reflect::Schema;

use crate::{
    AudioBusId, AudioClockMode, AudioError, AudioMixer, PlaybackState, mixer::OutputIdentity,
};

use super::{AudioStream, StreamPlayback, StreamSource};

mod asset;
mod candidate;
#[cfg(test)]
mod tests;
mod transport;
mod voice;
use voice::rejection;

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
    stream: crate::sync_cell::SyncCell<PreparedStream>,
}
struct Opening {
    task: super::cooperative::OpenTask<PreparedStream>,
    output: OutputIdentity,
    epoch: crate::AudioEpoch,
    generation: u64,
}

struct StreamAsset {
    key: (AssetId, u64),
    state: StreamAssetState,
}

enum StreamAssetState {
    Pending { retiring_probe: Weak<()> },
    Loading(StreamRequest),
    Ready(AudioStream),
    Released,
    Failed,
    Stopped,
}

struct StreamRequest {
    probe: Weak<()>,
    output: OutputIdentity,
    epoch: crate::AudioEpoch,
    task: Option<super::cooperative::OpenTask<AudioStream>>,
    #[cfg(feature = "cooked")]
    cancel: nara_asset::SegmentCancellation,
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

struct PlayerVoice {
    playback: StreamPlayback,
    controls: Controls,
}

struct PreparedStream {
    lease: Arc<()>,
    input: super::StreamInput,
    settings: super::StreamSettings,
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
