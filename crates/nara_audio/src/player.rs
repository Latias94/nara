use std::time::Duration;

use bevy_ecs::{
    lifecycle::HookContext,
    prelude::{Component, Entity, EntityEvent, Query, Res, ResMut, With, World},
    system::Commands,
    world::DeferredWorld,
};
use kira::{
    Panning, PlaybackRate, Tween,
    sound::{PlaybackState as KiraPlaybackState, static_sound::StaticSoundHandle},
};
use nara_asset::{AssetStates, Assets, Handle, LoadState};
use nara_core::{Vec2, Vec3};
use nara_scene::spatial::{GlobalTransform2d, GlobalTransform3d};

use crate::{
    AudioBusId, AudioClip, AudioError, AudioMixer,
    mixer::{RoutedVoice, VoiceSettings, decibels, loop_region, tween, validate_volume},
};

/// A clip and the controls for its ECS-owned playback.
///
/// The clip and bus are selected at start. Changing the clip handle replaces the current
/// playback and applies `autoplay` again. Call [`AudioPlayback::play`] to change the route of
/// a sound already playing. Volume, pitch, looping, and spatial controls update during playback.
#[derive(Component, Clone, Debug)]
#[require(AudioPlayback)]
#[component(on_remove = clear_playback)]
pub struct AudioPlayer {
    pub clip: Handle<AudioClip>,
    pub bus: AudioBusId,
    pub volume: f32,
    pub pitch: f32,
    pub looping: bool,
    pub autoplay: bool,
    pub despawn_on_finish: bool,
}

impl AudioPlayer {
    /// Creates an autoplaying, non-looping SFX player.
    #[must_use]
    pub fn new(clip: Handle<AudioClip>) -> Self {
        Self {
            clip,
            bus: AudioBusId::SFX,
            volume: 1.0,
            pitch: 1.0,
            looping: false,
            autoplay: true,
            despawn_on_finish: false,
        }
    }

    /// Plays once and removes the emitter when playback finishes.
    #[must_use]
    pub fn one_shot(clip: Handle<AudioClip>) -> Self {
        Self {
            despawn_on_finish: true,
            ..Self::new(clip)
        }
    }

    fn voice_settings(&self, spatial: SpatialMix) -> Result<VoiceSettings, AudioError> {
        validate_volume(self.volume)?;
        if !(0.25..=4.0).contains(&self.pitch) {
            return Err(AudioError::InvalidPitch);
        }
        Ok(VoiceSettings {
            gain: self.volume * spatial.gain,
            pitch: self.pitch,
            pan: spatial.pan,
            looping: self.looping,
        })
    }
}

fn clear_playback(mut world: DeferredWorld<'_>, context: HookContext) {
    if let Some(mut playback) = world.get_mut::<AudioPlayback>(context.entity) {
        *playback = AudioPlayback::default();
    }
}

/// The world position of a spatial emitter or listener, in scene units.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioPosition2d(pub Vec2);

/// Marks the active 2D listener. If several have finite positions, the lowest entity ID wins.
#[derive(Component, Clone, Copy, Debug, Default)]
#[require(AudioPosition2d)]
pub struct AudioListener;

/// Marks a 3D listener. Among listeners with valid world poses, the lowest entity ID wins.
///
/// Add a scene transform to the listener entity. Its propagated local +X axis defines the right
/// channel direction.
#[derive(Component, Clone, Copy, Debug, Default)]
pub struct AudioListener3d;

/// Adds linear distance attenuation and horizontal panning to an [`AudioPlayer`].
///
/// Inside `min_distance` the sound keeps its full gain. At and beyond `max_distance` it is
/// silent. A spatial player stays silent while it has no valid listener or position.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[require(AudioPosition2d)]
pub struct SpatialAudio {
    pub min_distance: f32,
    pub max_distance: f32,
}

impl SpatialAudio {
    fn mix(self, emitter: Option<Vec2>, listener: Option<Vec2>) -> SpatialMix {
        let (Some(emitter), Some(listener)) = (emitter, listener) else {
            return SpatialMix::SILENT;
        };
        let min = self.min_distance;
        let max = self.max_distance;
        if !emitter.is_finite() || !min.is_finite() || !max.is_finite() || min < 0.0 || max <= min {
            return SpatialMix::SILENT;
        }
        let offset = emitter - listener;
        let distance = offset.x.hypot(offset.y);
        SpatialMix {
            gain: ((max - distance) / (max - min)).clamp(0.0, 1.0),
            pan: (offset.x / max).clamp(-1.0, 1.0),
        }
    }
}

/// Adds 3D spatialization to an [`AudioPlayer`] using its scene world transform.
///
/// Distance attenuation is linear from `min_distance` to `max_distance`. Stereo panning uses
/// the direction to the emitter relative to the listener's right axis. Missing or invalid world
/// poses produce silence. With both spatial components present, this component takes precedence.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct SpatialAudio3d {
    pub min_distance: f32,
    pub max_distance: f32,
}

impl SpatialAudio3d {
    fn mix(
        self,
        emitter: Option<&GlobalTransform3d>,
        listener: Option<ListenerPose3d>,
    ) -> SpatialMix {
        let (Some(emitter), Some(listener)) = (emitter, listener) else {
            return SpatialMix::SILENT;
        };
        let min = self.min_distance;
        let max = self.max_distance;
        let offset = emitter.translation() - listener.position;
        let distance = offset.x.hypot(offset.y).hypot(offset.z);
        if !distance.is_finite() || !min.is_finite() || !max.is_finite() || min < 0.0 || max <= min
        {
            return SpatialMix::SILENT;
        }
        let pan = if distance > 0.0 {
            listener.right.dot(offset / distance).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        SpatialMix {
            gain: ((max - distance) / (max - min)).clamp(0.0, 1.0),
            pan,
        }
    }
}

#[derive(Clone, Copy)]
struct ListenerPose3d {
    position: Vec3,
    right: Vec3,
}

impl ListenerPose3d {
    fn from_global(global: &GlobalTransform3d) -> Option<Self> {
        let position = global.translation();
        let right = Vec3::from(global.affine().matrix3.x_axis).try_normalize()?;
        position.is_finite().then_some(Self { position, right })
    }
}

#[derive(Clone, Copy)]
struct SpatialMix {
    gain: f32,
    pan: f32,
}

impl SpatialMix {
    const CENTER: Self = Self {
        gain: 1.0,
        pan: 0.0,
    };
    const SILENT: Self = Self {
        gain: 0.0,
        pan: 0.0,
    };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackState {
    #[default]
    Idle,
    WaitingForClip,
    Playing,
    Paused,
    Stopped,
    Finished,
    Failed,
}

/// Transport and status for an [`AudioPlayer`], inserted automatically with the player.
///
/// Transport methods set the next update's command. When called several times between updates,
/// the last command wins. `Paused` also reflects mixer and bus pauses. The audio renderer applies
/// commands at its next processing boundary.
#[derive(Component, Default)]
pub struct AudioPlayback {
    clip: Option<Handle<AudioClip>>,
    voice: Option<PlayerVoice>,
    command: Option<PlaybackCommand>,
    state: PlaybackState,
    error: Option<AudioError>,
    failed_while_paused: bool,
}

impl AudioPlayback {
    #[must_use]
    pub fn state(&self) -> PlaybackState {
        if self.state == PlaybackState::Playing
            && self
                .voice
                .as_ref()
                .is_some_and(|voice| voice.routed.is_paused())
        {
            return PlaybackState::Paused;
        }
        self.state
    }

    /// Returns the last published position of the active voice.
    #[must_use]
    pub fn position(&self) -> Option<Duration> {
        self.voice
            .as_ref()
            .map(|voice| Duration::from_secs_f64(voice.routed.handle.position()))
    }

    #[must_use]
    pub fn error(&self) -> Option<&AudioError> {
        self.error.as_ref()
    }

    /// Starts the current clip from the beginning, replacing any current playback.
    pub fn play(&mut self) {
        self.command = Some(PlaybackCommand::Play);
    }

    /// Pauses active playback at its current position.
    pub fn pause(&mut self) {
        self.command = Some(PlaybackCommand::Pause);
    }

    /// Resumes active, paused playback.
    pub fn resume(&mut self) {
        self.command = Some(PlaybackCommand::Resume);
    }

    /// Cancels current playback or a start waiting for its clip.
    pub fn stop(&mut self) {
        self.command = Some(PlaybackCommand::Stop);
    }

    fn reset(&mut self, state: PlaybackState) {
        self.voice = None;
        self.state = state;
        self.error = None;
        self.failed_while_paused = false;
    }

    pub(super) fn fail(&mut self, error: AudioError) {
        let paused = self.failed_while_paused || self.state == PlaybackState::Paused;
        self.reset(PlaybackState::Failed);
        self.error = Some(error);
        self.failed_while_paused = paused;
    }

    pub(super) fn fail_clip_switch(&mut self, error: AudioError) {
        *self = Self {
            state: PlaybackState::Failed,
            error: Some(error),
            ..Self::default()
        };
    }

    pub(super) fn fail_same_clip_request(&mut self, error: AudioError) {
        // Keep the command for the player that will be installed when the clip recovers.
        match self.command {
            Some(PlaybackCommand::Stop) => self.reset(PlaybackState::Stopped),
            Some(PlaybackCommand::Play) => {
                self.reset(PlaybackState::WaitingForClip);
                self.fail(error);
            }
            _ if self.state != PlaybackState::Stopped => self.fail(error),
            _ => (),
        }
    }

    pub(super) fn needs_clip(&self) -> bool {
        match self.command {
            Some(PlaybackCommand::Play) => true,
            Some(PlaybackCommand::Stop) => false,
            _ => self.state == PlaybackState::WaitingForClip,
        }
    }

    pub(super) fn retry_after_failure(&mut self) {
        self.reset(if self.failed_while_paused {
            PlaybackState::Paused
        } else {
            PlaybackState::WaitingForClip
        });
    }

    fn update(
        &mut self,
        player: &AudioPlayer,
        spatial: SpatialMix,
        clips: &Assets<AudioClip>,
        states: Option<&AssetStates>,
        mixer: &mut AudioMixer,
    ) -> bool {
        if self.clip != Some(player.clip) {
            self.clip = Some(player.clip);
            self.reset(if player.autoplay {
                PlaybackState::WaitingForClip
            } else {
                PlaybackState::Idle
            });
        }

        let command = self.command.take();
        match command {
            Some(PlaybackCommand::Play) => self.reset(PlaybackState::WaitingForClip),
            Some(PlaybackCommand::Stop) => self.reset(PlaybackState::Stopped),
            Some(PlaybackCommand::Resume)
                if self.voice.is_none()
                    && (self.state == PlaybackState::Paused || self.failed_while_paused) =>
            {
                self.reset(PlaybackState::WaitingForClip);
            }
            _ => (),
        }

        if let Some(voice) = &mut self.voice {
            let native_state = voice.routed.handle.state();
            if native_state == KiraPlaybackState::Stopped {
                self.reset(PlaybackState::Finished);
                return true;
            }
            self.state = match command {
                Some(PlaybackCommand::Pause) => PlaybackState::Paused,
                Some(PlaybackCommand::Resume) => PlaybackState::Playing,
                _ => self.state,
            };
            let settings = match player.voice_settings(spatial) {
                Ok(settings) => settings,
                Err(error) => {
                    self.fail(error);
                    return false;
                }
            };
            voice.update(settings, self.state == PlaybackState::Paused);
        } else if self.state == PlaybackState::WaitingForClip {
            let Some(clip) = clips.get(player.clip) else {
                if let Some(LoadState::Failed { message }) = states
                    .and_then(|states| states.state(player.clip.id()))
                    .map(|state| state.load_state())
                {
                    self.fail(AudioError::ClipLoadFailed(message.clone()));
                }
                return false;
            };
            let started = player.voice_settings(spatial).and_then(|settings| {
                mixer
                    .start_sound(clip, &player.bus, settings)
                    .map(|routed| PlayerVoice {
                        routed,
                        settings,
                        paused: false,
                    })
            });
            match started {
                Ok(voice) => {
                    self.voice = Some(voice);
                    self.state = PlaybackState::Playing;
                }
                Err(error) => self.fail(error),
            }
        }
        false
    }
}

#[derive(Clone, Copy)]
enum PlaybackCommand {
    Play,
    Pause,
    Resume,
    Stop,
}

struct PlayerVoice {
    routed: RoutedVoice<StaticSoundHandle>,
    settings: VoiceSettings,
    paused: bool,
}

impl PlayerVoice {
    fn update(&mut self, settings: VoiceSettings, paused: bool) {
        let handle = &mut self.routed.handle;
        if self.paused != paused {
            if paused {
                handle.pause(tween(Duration::ZERO));
            } else {
                handle.resume(tween(Duration::ZERO));
            }
            self.paused = paused;
        }
        let smooth = Tween::default();
        if settings.gain != self.settings.gain {
            handle.set_volume(decibels(settings.gain), smooth);
        }
        if settings.pitch != self.settings.pitch {
            handle.set_playback_rate(PlaybackRate(f64::from(settings.pitch)), smooth);
        }
        if settings.pan != self.settings.pan {
            handle.set_panning(Panning(settings.pan), smooth);
        }
        if settings.looping != self.settings.looping {
            handle.set_loop_region(loop_region(settings.looping));
        }
        self.settings = settings;
    }
}

impl Drop for PlayerVoice {
    fn drop(&mut self) {
        if self.routed.handle.state() != KiraPlaybackState::Stopped {
            self.routed.handle.stop(tween(Duration::ZERO));
        }
    }
}

/// Fired when an ECS player's clip reaches its end, before optional despawn.
#[derive(EntityEvent, Clone, Copy, Debug)]
pub struct AudioFinished {
    pub entity: Entity,
    pub clip: Handle<AudioClip>,
}

/// Observes a one-shot. Dropping it leaves the sound playing on its bus.
pub struct OneShot(RoutedVoice<StaticSoundHandle>);

impl OneShot {
    #[must_use]
    pub fn state(&self) -> PlaybackState {
        if self.0.handle.state() == KiraPlaybackState::Stopped {
            PlaybackState::Finished
        } else if self.0.is_paused() {
            PlaybackState::Paused
        } else {
            PlaybackState::Playing
        }
    }

    /// Returns the last published playback position on the audio clock.
    #[must_use]
    pub fn position(&self) -> Duration {
        Duration::from_secs_f64(self.0.handle.position())
    }
}

impl AudioMixer {
    /// Starts a non-looping clip immediately at normal volume and pitch.
    pub fn play_one_shot(
        &mut self,
        clip: &AudioClip,
        bus: &AudioBusId,
    ) -> Result<OneShot, AudioError> {
        self.start_sound(
            clip,
            bus,
            VoiceSettings {
                gain: 1.0,
                pitch: 1.0,
                pan: 0.0,
                looping: false,
            },
        )
        .map(OneShot)
    }
}

/// Installs audio resources during world setup. An existing clip store is retained.
pub fn setup_audio(world: &mut World, mixer: AudioMixer) {
    world.init_resource::<Assets<AudioClip>>();
    world.insert_resource(mixer);
}

type ListenerQuery2d = (
    Entity,
    Option<&'static GlobalTransform2d>,
    Option<&'static AudioPosition2d>,
);

type PlayerQuery = (
    Entity,
    &'static AudioPlayer,
    &'static mut AudioPlayback,
    Option<&'static SpatialAudio>,
    Option<&'static GlobalTransform2d>,
    Option<&'static AudioPosition2d>,
    Option<&'static SpatialAudio3d>,
    Option<&'static GlobalTransform3d>,
);

/// Submits player commands and observes natural completion. Run after scene position updates
/// and any mock audio clock advance.
pub fn update_audio_players(
    mut commands: Commands,
    mut mixer: ResMut<AudioMixer>,
    clips: Res<Assets<AudioClip>>,
    states: Option<Res<AssetStates>>,
    listeners: Query<ListenerQuery2d, With<AudioListener>>,
    listeners_3d: Query<(Entity, &GlobalTransform3d), With<AudioListener3d>>,
    mut players: Query<PlayerQuery>,
) {
    let listener = listeners
        .iter()
        .filter_map(|(entity, global, position)| {
            world_position(global, position).map(|position| (entity, position))
        })
        .min_by_key(|(entity, _)| entity.to_bits())
        .map(|(_, position)| position);
    let listener_3d = listeners_3d
        .iter()
        .filter_map(|(entity, global)| {
            ListenerPose3d::from_global(global).map(|pose| (entity, pose))
        })
        .min_by_key(|(entity, _)| entity.to_bits())
        .map(|(_, pose)| pose);

    for (entity, player, mut playback, spatial, global, position, spatial_3d, global_3d) in
        &mut players
    {
        let spatial = if let Some(spatial_3d) = spatial_3d {
            spatial_3d.mix(global_3d, listener_3d)
        } else {
            spatial.map_or(SpatialMix::CENTER, |spatial| {
                spatial.mix(world_position(global, position), listener)
            })
        };
        if playback.update(player, spatial, &clips, states.as_deref(), &mut mixer) {
            commands.trigger(AudioFinished {
                entity,
                clip: player.clip,
            });
            if player.despawn_on_finish {
                commands.entity(entity).try_despawn();
            }
        }
    }
}

fn world_position(
    global: Option<&GlobalTransform2d>,
    position: Option<&AudioPosition2d>,
) -> Option<Vec2> {
    global
        .map(GlobalTransform2d::translation)
        .or_else(|| position.map(|position| position.0))
        .filter(|position| position.is_finite())
}
