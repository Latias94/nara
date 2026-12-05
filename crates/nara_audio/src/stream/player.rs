use std::{sync::Arc, time::Duration};

use bevy_ecs::{
    lifecycle::HookContext,
    prelude::{Component, Query, ResMut},
    world::DeferredWorld,
};
use kira::Tween;

use crate::{
    AudioBusId, AudioError, AudioMixer, PlaybackState,
    mixer::{validate_pitch, validate_volume},
};

use super::{
    AudioStream, AudioStreamOptions, AudioStreamSettings, StreamPlayback, StreamSource,
    start_stream,
};

/// A bounded stream and its controls on the gameplay clock.
///
/// A newly attached stream applies `autoplay` once. Replacing `stream` with a different source
/// applies `autoplay` again. The bus is selected at start. Call [`AudioStreamPlayback::play`]
/// to play manually, restart the same source, or apply a different route. Volume, pitch, looping,
/// and local pause update during playback.
#[derive(Component, Clone, Debug)]
#[require(AudioStreamPlayback)]
#[component(on_remove = clear_playback)]
pub struct AudioStreamPlayer {
    pub stream: AudioStream,
    pub bus: AudioBusId,
    pub volume: f32,
    pub pitch: f32,
    pub looping: bool,
    pub paused: bool,
    pub autoplay: bool,
}

impl AudioStreamPlayer {
    /// Creates an autoplaying, non-looping stream player on SFX.
    #[must_use]
    pub fn new(stream: AudioStream) -> Self {
        Self {
            stream,
            bus: AudioBusId::SFX,
            volume: 1.0,
            pitch: 1.0,
            looping: false,
            paused: false,
            autoplay: true,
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
pub struct AudioStreamPlayback {
    source: Option<Arc<StreamSource>>,
    voice: Option<PlayerVoice>,
    request: Option<Request>,
    state: PlaybackState,
    error: Option<AudioError>,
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

    fn update(&mut self, player: &AudioStreamPlayer, mixer: &mut AudioMixer) {
        let changed = self
            .source
            .as_ref()
            .is_none_or(|source| !Arc::ptr_eq(source, &player.stream.source));
        if changed {
            self.source = Some(player.stream.source.clone());
            self.reset(PlaybackState::Idle);
        }

        let request = self.request.take();
        if request == Some(Request::Stop) {
            self.reset(PlaybackState::Stopped);
        } else if request == Some(Request::Play) || (changed && player.autoplay) {
            self.reset(PlaybackState::Idle);
            match PlayerVoice::start(player, mixer) {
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
    fn start(player: &AudioStreamPlayer, mixer: &mut AudioMixer) -> Result<Self, AudioError> {
        let controls = Controls::from(player);
        let mut settings = AudioStreamSettings {
            volume: controls.volume,
            ..AudioStreamSettings::default()
        }
        .resolve(player.stream.info)?
        .with_options(AudioStreamOptions {
            pitch: controls.pitch,
            paused: controls.paused,
        })?;
        settings.loop_region = controls.looping.then_some(0..player.stream.info.frames);
        let route = mixer.sound_bus(&player.bus)?;
        let playback = start_stream(&player.stream, &player.bus, settings, |data| {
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
) {
    for (player, mut playback) in &mut players {
        playback.update(player, &mut mixer);
    }
}
