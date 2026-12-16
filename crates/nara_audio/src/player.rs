use std::{fmt, time::Duration};

use kira::{
    Panning, PlaybackRate, Tween,
    sound::{PlaybackState as KiraPlaybackState, static_sound::StaticSoundHandle},
};
use nara_app::{FixedTime, RealTime, RuntimeFrameStatus, RuntimeTimeSettings};
use nara_asset::{AssetStates, Assets, Handle, LoadState};
use nara_ecs::{
    Changed, Commands, Component, Entity, EntityEvent, Has, IntoScheduleConfigs, Local, Query, Res,
    ResMut, SystemParam, With, World,
    bevy_ecs::{lifecycle::HookContext, schedule::Schedules, world::DeferredWorld},
};
use nara_scene::{
    WorldOriginRebase, WorldOriginRebaseSet,
    spatial::{ChildOf, GlobalTransform2d, GlobalTransform3d, InheritedVisibility, Transform2d},
};

use crate::{
    AudioAttenuation, AudioBusId, AudioClip, AudioClockMode, AudioCone3d, AudioDopplerSettings,
    AudioError, AudioListener2d, AudioListener3d, AudioMixer, AudioOcclusion, AudioOcclusion3d,
    AudioReverbZone3d, AudioVelocity3d, SpatialAudio2d, SpatialAudio3d,
    mixer::{
        MAX_PITCH, MIN_PITCH, RoutedVoice, SpatialSendLevels, VoiceSettings, decibels, loop_region,
        tween, validate_pitch, validate_volume,
    },
    select_audio_listener_3d,
    spatial::{
        ListenerPose2d, ListenerPose3d, OcclusionLowPass, ResolvedReverbZone, SpatialMix,
        origin::{DopplerHistory, rebase_doppler},
        resolve_reverb_zones, reverb_sends,
    },
};

mod budget;
mod rollback;
pub use budget::{AudioVoiceBudget, AudioVoiceDiagnostics, VoiceVirtualization};
use budget::{Candidate, Residency, Transport};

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
    /// Base playback rate. Spatial Doppler multiplies this within the supported rate range.
    pub pitch: f32,
    pub looping: bool,
    /// By default spatial loops virtualize and other clips use the kill policy.
    pub virtualization: Option<VoiceVirtualization>,
    pub autoplay: bool,
    pub despawn_on_finish: bool,
    /// Larger values can replace lower-priority voices on the selected bus when it is full.
    pub priority: u8,
    /// Selects the clock for both the current voice and future playback.
    pub clock_mode: AudioClockMode,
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
            virtualization: None,
            autoplay: true,
            despawn_on_finish: false,
            priority: 0,
            clock_mode: AudioClockMode::Gameplay,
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

    /// Creates an autoplaying, looping player on the background music bus.
    #[must_use]
    pub fn music(clip: Handle<AudioClip>) -> Self {
        Self::new(clip).with_bus(AudioBusId::BGM).with_looping(true)
    }

    #[must_use]
    pub fn with_despawn_on_finish(mut self, enabled: bool) -> Self {
        self.despawn_on_finish = enabled;
        self
    }

    /// Sets the linear gain in `0.0..=2.0`. Playback validates the gain when applied.
    #[must_use]
    pub fn with_volume(mut self, volume: f32) -> Self {
        self.volume = volume;
        self
    }

    /// Sets whether to restart the clip when it reaches the end.
    #[must_use]
    pub fn with_looping(mut self, looping: bool) -> Self {
        self.looping = looping;
        self
    }

    /// Sets the base playback rate in `0.25..=4.0`. Playback validates the rate when applied.
    #[must_use]
    pub fn with_pitch(mut self, pitch: f32) -> Self {
        self.pitch = pitch;
        self
    }

    /// Selects the bus for the next playback.
    #[must_use]
    pub fn with_bus(mut self, bus: AudioBusId) -> Self {
        self.bus = bus;
        self
    }

    /// Sets whether playback starts automatically when the clip is ready.
    #[must_use]
    pub fn with_autoplay(mut self, autoplay: bool) -> Self {
        self.autoplay = autoplay;
        self
    }

    #[must_use]
    pub fn with_clock_mode(mut self, clock_mode: AudioClockMode) -> Self {
        self.clock_mode = clock_mode;
        self
    }

    #[must_use]
    pub fn with_priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }

    #[must_use]
    pub fn with_virtualization(mut self, policy: VoiceVirtualization) -> Self {
        self.virtualization = Some(policy);
        self
    }

    pub(crate) fn virtualizes(&self, spatial: bool) -> bool {
        self.virtualization.map_or(self.looping && spatial, |p| {
            p == VoiceVirtualization::Virtualize
        })
    }

    fn voice_settings(
        &self,
        spatial: SpatialMix,
        occlusion: AudioOcclusion,
        occlusion_3d: Option<&AudioOcclusion3d>,
        spatial_sends: SpatialSendLevels,
    ) -> Result<VoiceSettings, AudioError> {
        validate_volume(self.volume)?;
        validate_pitch(self.pitch)?;
        let (occlusion_gain, manual_filter) = occlusion.mix();
        let (spatial_occlusion_gain, occlusion) =
            occlusion_3d.map_or((1.0, manual_filter), |occlusion| {
                let (gain, filter) = occlusion.mix();
                let low_pass = match manual_filter {
                    Some(manual) if !filter.enabled || manual.cutoff_hz <= filter.cutoff_hz => {
                        manual
                    }
                    _ => filter,
                };
                (gain, Some(low_pass))
            });
        Ok(VoiceSettings {
            gain: self.volume * spatial.gain * occlusion_gain * spatial_occlusion_gain,
            pitch: (self.pitch * spatial.pitch_ratio).clamp(MIN_PITCH, MAX_PITCH),
            pan: spatial.pan,
            looping: self.looping,
            priority: self.priority,
            clock_mode: Some(self.clock_mode),
            occlusion,
            spatial_sends,
            ..VoiceSettings::default()
        })
    }
}

fn clear_playback(mut world: DeferredWorld<'_>, context: HookContext) {
    if let Some(mut playback) = world.get_mut::<AudioPlayback>(context.entity) {
        *playback = AudioPlayback::default();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackState {
    #[default]
    Idle,
    WaitingForClip,
    Playing,
    /// The logical clip is running without an output voice.
    Virtual,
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
    transport: Option<Transport>,
    command: Option<PlaybackCommand>,
    seek: Option<Duration>,
    fade_in: Duration,
    state: PlaybackState,
    error: Option<std::sync::Arc<AudioError>>,
    failed_while_paused: bool,
}

impl fmt::Debug for AudioPlayback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioPlayback")
            .field("clip", &self.clip)
            .field("state", &self.state())
            .field("position", &self.position())
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl AudioPlayback {
    #[must_use]
    pub fn state(&self) -> PlaybackState {
        if let Some(voice) = &self.voice {
            if voice.routed.was_stolen() && !self.transport.as_ref().is_some_and(|t| t.virtualizes)
            {
                return PlaybackState::Stopped;
            }
            if self.state == PlaybackState::Playing && voice.routed.is_paused() {
                return PlaybackState::Paused;
            }
        }
        if self.state == PlaybackState::Playing
            && let Some(track) = &self.transport
        {
            if track.bus_paused {
                return PlaybackState::Paused;
            }
            if self.is_virtual() {
                return PlaybackState::Virtual;
            }
        }
        self.state
    }

    /// True also for a paused virtual clip.
    #[must_use]
    pub fn is_virtual(&self) -> bool {
        self.transport.as_ref().is_some_and(|t| {
            t.residency == Residency::Virtual
                || (t.virtualizes && self.voice.as_ref().is_some_and(|v| v.routed.was_stolen()))
        })
    }

    #[must_use]
    pub fn is_playing(&self) -> bool {
        matches!(
            self.state(),
            PlaybackState::Playing | PlaybackState::Virtual
        )
    }

    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.state() == PlaybackState::Paused
    }

    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.state() == PlaybackState::Finished
    }

    /// Virtualizable clips publish their logical phase on both sides of a transition.
    #[must_use]
    pub fn position(&self) -> Option<Duration> {
        if let Some(track) = &self.transport
            && track.virtualizes
        {
            return Some(track.position);
        }
        self.voice.as_ref().map(PlayerVoice::position)
    }

    /// Returns the active voice's last submitted linear gain target, including distance, cone,
    /// and occlusion. Playback fades, bus effects, and bus gain apply separately.
    #[must_use]
    pub fn effective_gain(&self) -> Option<f32> {
        self.active_settings().map(|settings| settings.gain)
    }

    /// Returns the active voice's occlusion cutoff target in Hz, before sample-rate limits.
    /// A 20 kHz target from [`AudioOcclusion3d`] represents bypass. Returns `None` when the voice
    /// has no configured cutoff or playback has ended.
    #[must_use]
    pub fn occlusion_cutoff_hz(&self) -> Option<f32> {
        self.active_settings()
            .and_then(|settings| settings.occlusion)
            .map(|low_pass| low_pass.cutoff_hz as f32)
    }

    fn active_settings(&self) -> Option<&VoiceSettings> {
        if let Some(track) = &self.transport
            && track.virtualizes
        {
            return Some(&track.settings);
        }
        self.voice
            .as_ref()
            .filter(|voice| {
                !voice.routed.was_stolen()
                    && voice.routed.handle.state() != KiraPlaybackState::Stopped
            })
            .map(|v| &v.settings)
    }

    #[must_use]
    pub fn error(&self) -> Option<&AudioError> {
        self.error.as_deref()
    }

    /// Starts the current clip from the beginning, replacing any current playback.
    pub fn play(&mut self) {
        self.play_with_fade(Duration::ZERO);
    }

    /// Starts the clip with a fade-in on its playback clock.
    pub fn play_with_fade(&mut self, duration: Duration) {
        self.command = Some(PlaybackCommand::Play(duration));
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
        self.stop_with_fade(Duration::ZERO);
    }

    /// Stops after fading an active voice. A clip waiting to load is canceled immediately.
    pub fn stop_with_fade(&mut self, duration: Duration) {
        self.command = Some(PlaybackCommand::Stop(duration));
    }

    /// Seeks the active voice or sets the next start position, independently of play and pause
    /// commands. Positions beyond the clip clamp to its end (the start for a looping clip).
    pub fn seek(&mut self, position: Duration) {
        self.seek = Some(position);
    }

    fn reset(&mut self, state: PlaybackState) {
        self.voice = None;
        self.transport = None;
        self.state = state;
        self.error = None;
        self.failed_while_paused = false;
    }

    pub(super) fn fail(&mut self, error: AudioError) {
        let paused = self.failed_while_paused || self.state == PlaybackState::Paused;
        self.reset(PlaybackState::Failed);
        self.error = Some(error.into());
        self.failed_while_paused = paused;
    }

    pub(super) fn fail_clip_switch(&mut self, error: AudioError) {
        *self = Self {
            state: PlaybackState::Failed,
            error: Some(error.into()),
            ..Self::default()
        };
    }

    pub(super) fn fail_same_clip_request(&mut self, error: AudioError) {
        // Keep the command for the player that will be installed when the clip recovers.
        match self.command {
            Some(PlaybackCommand::Stop(_)) => self.reset(PlaybackState::Stopped),
            Some(PlaybackCommand::Play(_)) => {
                self.reset(PlaybackState::WaitingForClip);
                self.fail(error);
            }
            _ if self.state != PlaybackState::Stopped => self.fail(error),
            _ => (),
        }
    }

    pub(super) fn needs_clip(&self) -> bool {
        match self.command {
            Some(PlaybackCommand::Play(_)) => true,
            Some(PlaybackCommand::Stop(_)) => false,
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

    fn prepare(
        &mut self,
        player: &AudioPlayer,
        settings: impl FnOnce(&AudioMixer) -> Result<VoiceSettings, AudioError>,
        clips: &Assets<AudioClip>,
        states: Option<&AssetStates>,
        mixer: &AudioMixer,
        tick: budget::Tick,
    ) -> Option<PlaybackEnd> {
        if self.clip != Some(player.clip) {
            self.clip = Some(player.clip);
            self.fade_in = Duration::ZERO;
            self.reset(if player.autoplay {
                PlaybackState::WaitingForClip
            } else {
                PlaybackState::Idle
            });
        }
        let command = self.command.take();
        match command {
            Some(PlaybackCommand::Play(fade)) => {
                self.reset(PlaybackState::WaitingForClip);
                self.fade_in = fade;
            }
            Some(PlaybackCommand::Stop(fade)) => {
                self.seek = None;
                if let Some(voice) = &mut self.voice
                    && !fade.is_zero()
                    && !voice.paused
                    && !voice.routed.is_paused()
                {
                    if !voice.stopping {
                        voice.routed.handle.stop(tween(fade));
                        voice.stopping = true;
                    }
                } else {
                    self.reset(PlaybackState::Stopped);
                }
            }
            Some(PlaybackCommand::Resume)
                if self.transport.is_none()
                    && (self.state == PlaybackState::Paused || self.failed_while_paused) =>
            {
                self.reset(PlaybackState::WaitingForClip)
            }
            _ => (),
        }
        if let Some(voice) = &self.voice {
            let stolen = voice.routed.was_stolen();
            if stolen || voice.routed.handle.state() == KiraPlaybackState::Stopped {
                if voice.stopping {
                    self.reset(PlaybackState::Stopped);
                    return None;
                }
                if !self.transport.as_ref().is_some_and(|t| t.virtualizes) {
                    if stolen {
                        self.reset(PlaybackState::Stopped);
                        return Some(PlaybackEnd::Stolen);
                    }
                    self.reset(PlaybackState::Finished);
                    return Some(PlaybackEnd::Natural);
                }
                self.voice = None;
            } else if voice.stopping {
                return None;
            }
        }
        if let Some(track) = &mut self.transport {
            track.bus_paused = mixer.bus_paused(&track.bus).unwrap_or(false);
            if self.state != PlaybackState::Paused && !track.bus_paused && track.advance(tick.delta)
            {
                self.reset(PlaybackState::Finished);
                return Some(PlaybackEnd::Natural);
            }
        } else if self.state == PlaybackState::WaitingForClip {
            let Some(clip) = clips.get(player.clip) else {
                if let Some(LoadState::Failed { message }) = states
                    .and_then(|s| s.state(player.clip.id()))
                    .map(|s| s.load_state())
                {
                    self.fail(AudioError::ClipLoadFailed(message.clone()));
                }
                return None;
            };
            self.transport = Some(Transport::new(clip, player, mixer));
            self.state = PlaybackState::Playing;
        } else {
            return None;
        }
        self.state = match command {
            Some(PlaybackCommand::Pause) => PlaybackState::Paused,
            Some(PlaybackCommand::Resume) => PlaybackState::Playing,
            _ => self.state,
        };
        let settings = match settings(mixer) {
            Ok(settings) => settings,
            Err(error) => {
                self.fail(error);
                return None;
            }
        };
        let track = self.transport.as_mut().unwrap();
        if tick.virtualizes
            && !track.virtualizes
            && let Some(voice) = &self.voice
        {
            track.position = voice.position();
        }
        track.settings = settings;
        track.virtualizes = tick.virtualizes;
        if let Some(voice) = &mut self.voice {
            voice.update(
                settings,
                player.clock_mode,
                self.state == PlaybackState::Paused,
            );
        }
        if let Some(seek) = self.seek.take() {
            track.position = seek_position(seek, track.duration, settings.looping);
            if let Some(voice) = &mut self.voice {
                voice.seek(track.position);
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
enum PlaybackCommand {
    Play(Duration),
    Pause,
    Resume,
    Stop(Duration),
}

enum PlaybackEnd {
    Natural,
    Stolen,
}

struct PlayerVoice {
    routed: RoutedVoice<StaticSoundHandle>,
    settings: VoiceSettings,
    duration: Duration,
    paused: bool,
    stopping: bool,
    paused_seek: Option<Duration>,
}

impl PlayerVoice {
    fn position(&self) -> Duration {
        if (self.paused || self.routed.is_paused())
            && let Some(position) = self.paused_seek
        {
            return position;
        }
        Duration::from_secs_f64(self.routed.handle.position())
    }

    fn seek(&mut self, position: Duration) {
        let position = seek_position(position, self.duration, self.settings.looping);
        self.routed.handle.seek_to(position.as_secs_f64());
        self.paused_seek = (self.paused || self.routed.is_paused()).then_some(position);
    }

    fn update(&mut self, mut settings: VoiceSettings, clock_mode: AudioClockMode, paused: bool) {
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
        if settings.priority != self.settings.priority {
            self.routed.set_priority(settings.priority);
        }
        if settings.clock_mode != self.settings.clock_mode {
            self.routed.set_clock_mode(clock_mode);
        }
        if settings.occlusion != self.settings.occlusion {
            self.routed.set_occlusion(
                settings.occlusion.unwrap_or(OcclusionLowPass::BYPASSED),
                smooth,
            );
        }
        if settings.spatial_sends != self.settings.spatial_sends
            && !self.routed.set_spatial_sends(settings.spatial_sends)
        {
            settings.spatial_sends = self.settings.spatial_sends;
        }
        if !self.paused && !self.routed.is_paused() {
            self.paused_seek = None;
        }
        self.settings = settings;
    }
}

impl Drop for PlayerVoice {
    fn drop(&mut self) {
        self.routed.release();
    }
}

fn seek_position(position: Duration, duration: Duration, looping: bool) -> Duration {
    if looping && position >= duration {
        Duration::ZERO
    } else {
        position.min(duration)
    }
}

/// Fired when an ECS player's clip reaches its end, before optional despawn.
#[derive(EntityEvent, Clone, Copy, Debug)]
pub struct AudioFinished {
    pub entity: Entity,
    pub clip: Handle<AudioClip>,
}

/// Installs audio resources and the Doppler origin-rebase handler during world setup.
/// An existing clip store is retained.
pub fn setup_audio(world: &mut World, mixer: AudioMixer) {
    world.init_resource::<Assets<AudioClip>>();
    world.init_resource::<AudioDopplerSettings>();
    world.init_resource::<AudioVoiceBudget>();
    world.init_resource::<AudioVoiceDiagnostics>();
    if !world.contains_resource::<DopplerHistory>() {
        world.init_resource::<DopplerHistory>();
        world.get_resource_or_init::<Schedules>().add_systems(
            WorldOriginRebase,
            rebase_doppler.in_set(WorldOriginRebaseSet),
        );
    }
    world.insert_resource(mixer);
}

type PlayerQuery = (
    Entity,
    &'static AudioPlayer,
    &'static mut AudioPlayback,
    Option<&'static SpatialAudio2d>,
    Option<PoseQuery2d>,
    Option<&'static SpatialAudio3d>,
    Option<&'static GlobalTransform3d>,
    Option<&'static AudioVelocity3d>,
    Option<&'static AudioAttenuation>,
    Option<&'static AudioCone3d>,
    Option<&'static AudioOcclusion>,
    Option<&'static AudioOcclusion3d>,
);

type PoseQuery2d = (
    &'static Transform2d,
    &'static GlobalTransform2d,
    Has<ChildOf>,
);

fn pose_2d(
    (local, global, parented): (&Transform2d, &GlobalTransform2d, bool),
) -> GlobalTransform2d {
    if parented {
        *global
    } else {
        // Root emitters also work in an audio-only app without a propagation schedule.
        GlobalTransform2d::from_transform(*local)
    }
}

type ListenerQuery3d = (
    Entity,
    &'static GlobalTransform3d,
    Option<&'static AudioVelocity3d>,
);

type ReverbZoneQuery = (
    &'static AudioReverbZone3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
);

#[derive(SystemParam)]
pub struct AudioPlayerUpdate<'w, 's> {
    commands: Commands<'w, 's>,
    mixer: ResMut<'w, AudioMixer>,
    budget: Res<'w, AudioVoiceBudget>,
    diagnostics: ResMut<'w, AudioVoiceDiagnostics>,
    candidates: Local<'s, Vec<Candidate>>,
    simulation: Option<Res<'w, nara_app::FixedSimulation>>,
    clips: Res<'w, Assets<AudioClip>>,
    states: Option<Res<'w, AssetStates>>,
    listeners: Query<'w, 's, (Entity, PoseQuery2d), With<AudioListener2d>>,
    listeners_3d: Query<'w, 's, ListenerQuery3d, With<AudioListener3d>>,
    zones: Query<'w, 's, ReverbZoneQuery>,
    resolved_zones: Local<'s, Vec<ResolvedReverbZone>>,
    doppler: Res<'w, AudioDopplerSettings>,
    position_history: ResMut<'w, DopplerHistory>,
    fixed_time: Option<Res<'w, FixedTime>>,
    real_time: Option<Res<'w, RealTime>>,
    time_settings: Option<Res<'w, RuntimeTimeSettings>>,
    frame_status: Option<Res<'w, RuntimeFrameStatus>>,
    players: Query<'w, 's, PlayerQuery>,
}

impl AudioPlayerUpdate<'_, '_> {
    fn gameplay_elapsed(&mut self) -> Option<Duration> {
        let time = self.fixed_time.as_ref()?;
        let paused_frame = self.frame_status.as_ref().filter(|status| {
            status.simulation_paused
                || (!status.real_delta.is_zero() && status.virtual_delta.is_zero())
        });
        let paused = time.delta().is_zero()
            && (self
                .time_settings
                .as_ref()
                .is_some_and(|settings| settings.paused() || settings.time_scale() == 0.0)
                || paused_frame.is_some_and(|status| {
                    self.real_time
                        .as_ref()
                        .is_none_or(|real| status.frame == real.frame)
                }));
        let first_tick_after_pause = paused_frame
            .is_some_and(|status| time.tick().checked_sub(status.fixed_tick) == Some(1));
        if paused || first_tick_after_pause {
            self.position_history
                .for_clock(AudioClockMode::Gameplay)
                .clear();
        }
        (!paused).then_some(time.elapsed())
    }

    fn run(&mut self, clock: Option<AudioClockMode>) {
        use AudioClockMode::{Gameplay, Realtime};

        let gameplay_elapsed = self.gameplay_elapsed();
        let manual = std::mem::take(&mut self.mixer.manual_delta);
        // A directly scheduled host owns both mock clocks. Plugin schedules advance
        // exactly one clock, even when no physical voices need rendering.
        let (gameplay_delta, realtime_delta) = if clock.is_none() {
            (manual, manual)
        } else {
            (
                self.fixed_time.as_ref().map_or(manual, |t| t.delta()),
                self.real_time.as_ref().map_or(manual, |t| t.delta),
            )
        };
        self.candidates.clear();
        let realtime_elapsed = self.real_time.as_ref().map(|time| time.elapsed);
        let listener = self
            .listeners
            .iter()
            .filter_map(|(entity, transforms)| {
                ListenerPose2d::from_pose(pose_2d(transforms)).map(|pose| (entity, pose))
            })
            .min_by_key(|(entity, _)| entity.to_bits())
            .map(|(_, pose)| pose);
        let listener_3d = select_audio_listener_3d(
            self.listeners_3d
                .iter()
                .map(|(entity, global, _)| (entity, global)),
        )
        .and_then(|(entity, global)| {
            let (_, _, velocity) = self.listeners_3d.get(entity).ok()?;
            Some((entity, global, velocity))
        });
        let [gameplay_listener, realtime_listener] =
            [(Gameplay, gameplay_elapsed), (Realtime, realtime_elapsed)].map(|(mode, elapsed)| {
                if clock.is_some_and(|clock| clock != mode) {
                    return None;
                }
                let (entity, global, velocity) = listener_3d?;
                let estimated = elapsed.and_then(|elapsed| {
                    self.position_history.for_clock(mode).sample(
                        entity,
                        global.translation(),
                        elapsed,
                    )
                });
                ListenerPose3d::from_global(global, velocity.or(estimated.as_ref()))
            });
        let zones_active = self.mixer.has_reverb_sends();
        let mut zones_resolved = false;

        for (
            entity,
            player,
            mut playback,
            spatial,
            transforms,
            spatial_3d,
            global_3d,
            velocity,
            attenuation,
            cone,
            occlusion,
            occlusion_3d,
        ) in &mut self.players
        {
            let virtualizes = player.virtualizes(spatial.is_some() || spatial_3d.is_some());
            if self.simulation.is_some() && (!virtualizes || player.clock_mode == Realtime) {
                // Replay never kills, despawns or retargets a live presentation voice.
                continue;
            }
            if clock.is_some_and(|mode| player.clock_mode != mode) {
                // Share the budget across both clocks without ticking the other transport.
                playback.enqueue(entity, &self.mixer, &self.budget, &mut self.candidates);
                continue;
            }
            let (listener_3d, elapsed) = match player.clock_mode {
                Gameplay => (gameplay_listener, gameplay_elapsed),
                Realtime => (realtime_listener, realtime_elapsed),
            };
            let estimated = spatial_3d
                .filter(|spatial| spatial.doppler_factor > 0.0)
                .and(global_3d)
                .and_then(|pose| {
                    self.position_history.for_clock(player.clock_mode).sample(
                        entity,
                        pose.translation(),
                        elapsed?,
                    )
                });
            let velocity = velocity.or(estimated.as_ref());
            let settings = |mixer: &AudioMixer| {
                let attenuation = attenuation.copied().unwrap_or_default();
                let spatial = if let Some(spatial_3d) = spatial_3d {
                    SpatialMix::spatial_3d(
                        *spatial_3d,
                        attenuation,
                        cone,
                        global_3d,
                        listener_3d,
                        velocity,
                        *self.doppler,
                    )
                } else {
                    spatial.map_or(SpatialMix::CENTER, |spatial| {
                        SpatialMix::spatial_2d(
                            *spatial,
                            attenuation,
                            transforms
                                .map(|transforms| pose_2d(transforms).translation())
                                .filter(|position| position.is_finite()),
                            listener,
                        )
                    })
                };
                let sends = match (spatial_3d, global_3d, listener_3d) {
                    (Some(_), Some(emitter), Some(listener)) if zones_active => {
                        if !zones_resolved {
                            resolve_reverb_zones(
                                mixer,
                                self.zones.iter(),
                                listener,
                                &mut self.resolved_zones,
                            );
                            zones_resolved = true;
                        }
                        reverb_sends(&self.resolved_zones, emitter.translation())
                    }
                    _ => SpatialSendLevels::default(),
                };
                player.voice_settings(
                    spatial,
                    occlusion.copied().unwrap_or_default(),
                    spatial_3d.and(occlusion_3d),
                    sends,
                )
            };
            let delta = match player.clock_mode {
                Gameplay => gameplay_delta,
                Realtime => realtime_delta,
            };
            if let Some(end) = playback.prepare(
                player,
                settings,
                &self.clips,
                self.states.as_deref(),
                &self.mixer,
                budget::Tick { delta, virtualizes },
            ) {
                if matches!(end, PlaybackEnd::Natural) {
                    self.commands.trigger(AudioFinished {
                        entity,
                        clip: player.clip,
                    });
                }
                if player.despawn_on_finish {
                    self.commands.entity(entity).try_despawn();
                }
            }
            playback.enqueue(entity, &self.mixer, &self.budget, &mut self.candidates);
        }
        self.allocate();
        for mode in [Gameplay, Realtime] {
            if clock.is_none_or(|clock| clock == mode) {
                self.position_history.for_clock(mode).commit();
            }
        }
    }
}

/// Submits commands and observes natural completion for all players when scheduled directly.
/// Run after scene propagation and any host-owned mock audio clock advance. When present,
/// [`FixedTime`] and [`RealTime`] supply the Doppler sample times for gameplay and realtime
/// players, respectively. Without those clocks, spatial audio still uses explicit velocities.
pub fn update_audio_players(mut players: AudioPlayerUpdate) {
    players.run(None);
}

pub(super) fn sync_player_clocks(
    players: Query<(&AudioPlayer, &AudioPlayback), Changed<AudioPlayer>>,
) {
    for (player, playback) in &players {
        if let Some(voice) = &playback.voice {
            voice.routed.set_clock_mode(player.clock_mode);
        }
    }
}

pub(super) fn update_gameplay_players(mut players: AudioPlayerUpdate) {
    players.run(Some(AudioClockMode::Gameplay));
}

pub(super) fn update_realtime_players(mut players: AudioPlayerUpdate) {
    players.run(Some(AudioClockMode::Realtime));
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use kira::{Frame, sound::static_sound::StaticSoundData};
    use nara_asset::allocate_anonymous_handle;
    use nara_core::Vec3;
    use nara_ecs::bevy_ecs::system::RunSystemOnce;

    use crate::{AudioSendId, ReverbSendConfig};

    use super::*;

    const IMPULSE_DURATION: Duration = Duration::from_millis(1);

    fn impulse() -> AudioClip {
        let mut frames = [Frame::ZERO; 48];
        frames[0] = Frame::from_mono(0.5);
        AudioClip(StaticSoundData {
            sample_rate: 48_000,
            frames: frames.into(),
            settings: Default::default(),
            slice: None,
        })
    }

    #[test]
    fn promotion_seeks_kira_to_the_wrapped_mock_clock_phase() {
        let mut world = World::new();
        setup_audio(&mut world, AudioMixer::mock().unwrap());
        let clip = allocate_anonymous_handle().unwrap();
        world.resource_mut::<Assets<AudioClip>>().insert(
            clip,
            AudioClip(StaticSoundData {
                sample_rate: 48000,
                frames: vec![Frame::from_mono(0.5); 4800].into(),
                settings: Default::default(),
                slice: None,
            }),
        );
        let emitter = world
            .spawn(
                AudioPlayer::new(clip)
                    .with_looping(true)
                    .with_virtualization(VoiceVirtualization::Virtualize),
            )
            .id();
        world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 0;
        world.run_system_once(update_audio_players).unwrap();
        assert!(world.get::<AudioPlayback>(emitter).unwrap().voice.is_none());
        world
            .resource_mut::<AudioMixer>()
            .advance_mock(Duration::from_millis(243));
        world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 1;
        world.run_system_once(update_audio_players).unwrap();
        world
            .resource_mut::<AudioMixer>()
            .advance_mock(Duration::from_millis(10));
        let voice = world
            .get::<AudioPlayback>(emitter)
            .unwrap()
            .voice
            .as_ref()
            .unwrap();
        assert_eq!(voice.settings.fade_in, Duration::from_millis(5));
        assert_eq!(voice.settings.start, Duration::from_millis(43));
        assert!(voice.position().abs_diff(Duration::from_millis(53)) < Duration::from_millis(1));
        assert!(world.resource::<AudioMixer>().meter_snapshot()[&AudioBusId::SFX].peak_left > 0.4);
    }

    #[test]
    fn clip_bank_plays_on_its_configured_bus_and_reports_lifecycle() {
        use crate::{AudioClipBank, OneShotOptions, SpatialAudio2d};

        let clip = allocate_anonymous_handle().unwrap();
        let mut clips = Assets::default();
        clips.insert(clip, impulse());
        let bus = AudioBusId::from("footsteps");
        let mut bank = AudioClipBank::new([clip])
            .with_bus("footsteps")
            .with_pitch_range(1.25, 1.25)
            .with_volume_range(0.5, 0.5);
        assert_eq!(AudioClipBank::default().bus, AudioBusId::SFX);
        assert_eq!(
            bank.select().unwrap(),
            Some((
                clip,
                OneShotOptions::default()
                    .with_bus(bus.clone())
                    .with_pitch(1.25)
                    .with_volume(0.5)
            ))
        );
        let mut mixer = AudioMixer::mock().unwrap();
        mixer.add_bus(bus.clone()).unwrap();
        let shot = bank.play_one_shot(&mut mixer, &clips).unwrap().unwrap();
        assert!(shot.is_playing());
        mixer.pause_bus(&bus).unwrap();
        assert!(shot.is_paused());
        assert!(!shot.is_finished());
        mixer.resume_bus(&bus).unwrap();
        mixer.advance_mock(Duration::from_millis(10));
        assert!(shot.is_finished(), "{shot:?}");

        let music = AudioPlayer::music(clip).with_despawn_on_finish(true);
        assert_eq!(music.bus, AudioBusId::BGM);
        assert!(music.looping && music.despawn_on_finish);
        assert_eq!(
            SpatialAudio2d::default()
                .with_max_distance(20.0)
                .max_distance,
            20.0
        );
    }

    fn room_mixer() -> AudioMixer {
        let mut mixer = AudioMixer::mock().unwrap();
        mixer
            .add_reverb_send(
                AudioSendId::new("room"),
                ReverbSendConfig {
                    feedback: 0.0,
                    ..Default::default()
                },
            )
            .unwrap();
        mixer
    }

    fn room_zone() -> AudioReverbZone3d {
        AudioReverbZone3d {
            send_track: "room".into(),
            wet_level: 1.0,
            ..Default::default()
        }
    }

    #[test]
    fn player_builders_compose_with_existing_controls() {
        let clip = allocate_anonymous_handle().unwrap();
        let player = AudioPlayer::one_shot(clip)
            .with_volume(0.5)
            .with_looping(true)
            .with_pitch(1.25)
            .with_bus(AudioBusId::VOICE)
            .with_autoplay(false)
            .with_clock_mode(AudioClockMode::Realtime)
            .with_priority(7);

        assert_eq!(player.clip, clip);
        assert_eq!(player.bus, AudioBusId::VOICE);
        assert_eq!(player.volume, 0.5);
        assert!(player.looping);
        assert_eq!(player.pitch, 1.25);
        assert!(!player.autoplay);
        assert!(player.despawn_on_finish);
        assert_eq!(player.clock_mode, AudioClockMode::Realtime);
        assert_eq!(player.priority, 7);
    }

    #[test]
    fn repeated_origin_changes_preserve_pitch_attenuation_and_reverb_on_both_clocks() {
        use nara_app::{App, FixedTime};
        use nara_scene::{
            FloatingOrigin3d, WorldOriginOffset3d,
            spatial::{Spatial3dPlugin, Transform3d},
        };

        let mut app = App::new();
        app.add_plugins((Spatial3dPlugin, crate::AudioPlugin::mock()))
            .unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(room_mixer());
        let clip = allocate_anonymous_handle().unwrap();
        world
            .resource_mut::<Assets<AudioClip>>()
            .insert(clip, impulse());
        let anchor = world.spawn(FloatingOrigin3d).id();
        world.spawn((
            AudioListener3d,
            Transform3d::from_xyz(50_000.0, 0.0, 0.0),
            AudioVelocity3d(Vec3::ZERO),
        ));
        world.spawn((room_zone(), Transform3d::from_xyz(50_003.0, 0.0, 0.0)));
        let players = [AudioClockMode::Gameplay, AudioClockMode::Realtime].map(|clock| {
            world
                .spawn((
                    AudioPlayer {
                        looping: true,
                        ..AudioPlayer::new(clip).with_clock_mode(clock)
                    },
                    SpatialAudio3d {
                        doppler_factor: 1.0,
                        ..Default::default()
                    },
                    Transform3d::from_xyz(50_004.0, 0.0, 0.0),
                ))
                .id()
        });
        let step = FixedTime::DEFAULT_TIMESTEP;
        let settings = |app: &App, entity| {
            app.world()
                .get::<AudioPlayback>(entity)
                .unwrap()
                .voice
                .as_ref()
                .unwrap()
                .settings
        };
        app.update_with_delta(step).unwrap();
        let initial = players.map(|entity| settings(&app, entity));
        for voice in initial {
            assert_eq!(voice.pitch, 1.0);
            assert!((voice.gain - 2.0 / 3.0).abs() < 1e-6);
            assert!(voice.spatial_sends != SpatialSendLevels::default());
        }
        for delta in [10_000.0, 15_000.0, 25_000.0] {
            app.world_mut()
                .unwrap()
                .get_mut::<Transform3d>(anchor)
                .unwrap()
                .translation
                .x = delta;
            app.update_with_delta(step).unwrap();
            for (player, before) in players.into_iter().zip(initial) {
                let after = settings(&app, player);
                assert_eq!(after.pitch, before.pitch);
                assert_eq!(after.pan, before.pan);
                assert_eq!(after.gain, before.gain);
                assert!(after.spatial_sends == before.spatial_sends);
            }
        }
        assert_eq!(
            app.world()
                .resource::<WorldOriginOffset3d>()
                .accumulated_offset,
            [50_000.0, 0.0, 0.0]
        );
        // Real movement still changes pitch, so uniform rebases cannot pass by disabling Doppler.
        for player in players {
            app.world_mut()
                .unwrap()
                .get_mut::<Transform3d>(player)
                .unwrap()
                .translation
                .x -= 0.5;
        }
        app.update_with_delta(step).unwrap();
        for player in players {
            assert!(settings(&app, player).pitch > 1.05);
        }
    }

    #[test]
    fn one_millisecond_impulse_enters_the_zone_return_at_full_wet_gain() {
        let tail_peak = |use_zone: bool| {
            let mut world = World::new();
            let mut mixer = room_mixer();
            if !use_zone {
                mixer
                    .set_bus_send_level(
                        &AudioBusId::SFX,
                        &AudioSendId::new("room"),
                        1.0,
                        Duration::ZERO,
                    )
                    .unwrap();
            }
            setup_audio(&mut world, mixer);
            let clip = allocate_anonymous_handle().unwrap();
            world
                .resource_mut::<Assets<AudioClip>>()
                .insert(clip, impulse());
            let emitter = world.spawn(AudioPlayer::new(clip)).id();
            if use_zone {
                world.spawn((AudioListener3d, GlobalTransform3d::IDENTITY));
                world.spawn((
                    room_zone(),
                    GlobalTransform3d::IDENTITY,
                    InheritedVisibility::VISIBLE,
                ));
                world
                    .entity_mut(emitter)
                    .insert((SpatialAudio3d::default(), GlobalTransform3d::IDENTITY));
            }
            world.run_system_once(update_audio_players).unwrap();
            let mut mixer = world.resource_mut::<AudioMixer>();
            mixer.advance_mock(IMPULSE_DURATION);
            assert!(mixer.meter_snapshot()[&AudioBusId::SFX].peak_left > 0.25);
            (1..80)
                .map(|_| {
                    mixer.advance_mock(IMPULSE_DURATION);
                    mixer.meter_snapshot()[&AudioBusId::MASTER].peak_left
                })
                .fold(0.0, f32::max)
        };

        let reference = tail_peak(false);
        let spatial = tail_peak(true);
        assert!(reference > 0.001);
        assert!(
            (spatial - reference).abs() < 1e-6,
            "spatial {spatial}, reference {reference}"
        );
    }

    #[test]
    fn idle_and_finished_players_skip_zone_scans_and_send_updates() {
        let mut mixer = room_mixer();
        let mut clips = Assets::default();
        let clip = allocate_anonymous_handle().unwrap();
        let player = AudioPlayer {
            autoplay: false,
            ..AudioPlayer::new(clip)
        };
        let mut playback = AudioPlayback::default();
        let zone = room_zone();
        let pose = GlobalTransform3d::IDENTITY;
        let listener = ListenerPose3d::from_global(&pose, None).unwrap();
        let tick = || budget::Tick {
            delta: Duration::ZERO,
            virtualizes: false,
        };
        let scans = Cell::new(0);
        let settings = |mixer: &AudioMixer| {
            let zone = std::iter::once((&zone, &pose, &InheritedVisibility::VISIBLE))
                .inspect(|_| scans.set(scans.get() + 1));
            let mut zones = Vec::new();
            resolve_reverb_zones(mixer, zone, listener, &mut zones);
            player.voice_settings(
                SpatialMix::CENTER,
                AudioOcclusion::default(),
                None,
                reverb_sends(&zones, Vec3::ZERO),
            )
        };

        playback.prepare(&player, settings, &clips, None, &mixer, tick());
        assert_eq!(playback.state(), PlaybackState::Idle);
        assert_eq!(scans.get(), 0);

        playback.play();
        playback.prepare(&player, settings, &clips, None, &mixer, tick());
        assert_eq!(playback.state(), PlaybackState::WaitingForClip);
        assert_eq!(scans.get(), 0);
        clips.insert(clip, impulse());
        playback.prepare(&player, settings, &clips, None, &mixer, tick());
        playback.materialize(&mut mixer).unwrap();
        assert_eq!(playback.state(), PlaybackState::Playing);
        assert!(playback.is_playing());
        assert_eq!(scans.get(), 1);
        mixer.advance_mock(Duration::from_millis(2));

        let end = playback.prepare(&player, settings, &clips, None, &mixer, tick());
        assert!(matches!(end, Some(PlaybackEnd::Natural)));
        assert_eq!(playback.state(), PlaybackState::Finished);
        assert!(playback.is_finished());
        playback.prepare(&player, settings, &clips, None, &mixer, tick());
        assert_eq!(scans.get(), 1);
    }
}
