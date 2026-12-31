use std::{
    fmt,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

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
    EntityIdentity, EntityOrderKey, WorldOriginRebase,
    spatial::OriginRebaseHandlerSet,
    spatial::{
        AudioListenerPoses3d, ChildOf, GlobalTransform, InheritedVisibility, SpatialAffineOverride,
        Transform,
    },
};

use crate::{
    AudioAttenuation, AudioBusId, AudioClip, AudioClockMode, AudioCone3d, AudioDopplerSettings,
    AudioError, AudioListener2d, AudioListener3d, AudioMixer, AudioOcclusion, AudioOcclusion3d,
    AudioReverbZone3d, AudioVelocity3d, SpatialAudio2d, SpatialAudio3d,
    mixer::{
        MAX_PITCH, MIN_PITCH, RoutedVoice, SpatialSendLevels, VoiceSettings, decibels, loop_region,
        tween, validate_pitch, validate_volume,
    },
    spatial::ordered_listener_3d,
    spatial::{
        ListenerPose2d, ListenerPose3d, OcclusionLowPass, ResolvedReverbZone, SpatialMix,
        origin::{DopplerHistory, rebase_doppler},
        resolve_reverb_zones, reverb_sends,
    },
};

mod budget;
mod controls;
mod rollback;
mod systems;
mod voice;

pub use budget::{AudioVoiceBudget, AudioVoiceDiagnostics, VoiceVirtualization};
use budget::{Candidate, Residency, Transport};
pub use systems::{reconcile_audio_voices, setup_audio, update_audio_players};

/// A clip and the controls for its ECS-owned playback.
///
/// The clip and bus are selected at start. Changing the clip handle replaces the current
/// playback and applies `autoplay` again. Call [`AudioPlayback::play`] to change the route of
/// a sound already playing. Volume, pitch, looping, and spatial controls update during playback.
#[derive(Component, Clone, Debug, PartialEq)]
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
}

fn clear_playback(mut world: DeferredWorld<'_>, context: HookContext) {
    if !world.contains_resource::<nara_app::FixedSimulation>()
        && let Some(mut live) = world.get_resource_mut::<PhysicalVoices>()
    {
        live.0.remove(&context.entity);
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum FinishedClipId {
    Product(nara_asset::AssetProductRef),
    Anonymous(u64),
}
// Keep only the most recent rollback window of unpresented one-shots.
const FINISH_WINDOW: usize = 256;
#[derive(Clone, Copy, PartialEq, Eq)]
struct PendingFinish {
    identity: FinishedClipId,
    clip: Handle<AudioClip>,
    content: u64,
    generation: u64,
    despawn: bool,
}

/// Transport and status for an [`AudioPlayer`], inserted automatically with the player.
///
/// Transport methods set the next update's command. When called several times between updates,
/// the last command wins. `Paused` also reflects mixer and bus pauses. The audio renderer applies
/// commands at its next processing boundary.
#[derive(Component, Default)]
pub struct AudioPlayback {
    clip: Option<Handle<AudioClip>>,
    // Only presentation owns strong references. Replacing a component during replay
    // cannot issue commands or drop a Kira handle.
    voice: Option<Weak<Mutex<PlayerVoice>>>,
    residency: Residency,
    resync: bool,
    pub(super) clock_paused: bool,
    media_paused: bool,
    generation: u64,
    finishes: std::collections::VecDeque<PendingFinish>,
    // Presentation only. Ordered generations collapse delivered tombstones
    // into one watermark, independent of fixed checkpoint restoration.
    delivered_through: u64,
    sends: SpatialSendLevels,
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

#[derive(nara_ecs::Resource, Default)]
struct PhysicalVoices(nara_ecs::EntityHashMap<Arc<Mutex<PlayerVoice>>>);

impl AudioPlayback {
    pub(crate) fn retained_clip(&self) -> Option<&crate::AudioClip> {
        self.transport.as_ref().map(|t| &t.clip)
    }
    fn reset(&mut self, state: PlaybackState) {
        self.voice = None;
        self.residency = Residency::Pending;
        self.resync = false;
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
}

#[derive(Clone, Copy, PartialEq)]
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

/// Fired once per playback generation before optional despawn. Replaying an
/// already delivered generation does not repeat presentation side effects.
/// Simulation-only runs retain the most recent 256 unpresented finishes per player.
#[derive(EntityEvent, Clone, Copy, Debug)]
pub struct AudioFinished {
    pub entity: Entity,
    pub clip: Handle<AudioClip>,
}

type PlayerQuery = (
    Entity,
    &'static AudioPlayer,
    &'static mut AudioPlayback,
    Option<&'static SpatialAudio2d>,
    Option<PoseQuery2d>,
    Option<&'static SpatialAudio3d>,
    Option<&'static GlobalTransform>,
    Option<&'static AudioVelocity3d>,
    Option<&'static AudioAttenuation>,
    Option<&'static AudioCone3d>,
    Option<&'static AudioOcclusion>,
    Option<&'static AudioOcclusion3d>,
);

type PoseQuery2d = (
    &'static Transform,
    &'static GlobalTransform,
    Has<ChildOf>,
    Option<&'static SpatialAffineOverride>,
);

fn pose_2d(
    (local, global, parented, exact): (
        &Transform,
        &GlobalTransform,
        bool,
        Option<&SpatialAffineOverride>,
    ),
) -> GlobalTransform {
    if parented {
        *global
    } else if let Some(exact) = exact {
        GlobalTransform::from_affine(exact.0.as_affine3a())
    } else {
        // Root emitters also work in an audio-only app without a propagation schedule.
        GlobalTransform::from_transform(*local)
    }
}

type ListenerQuery3d = (
    Entity,
    &'static GlobalTransform,
    Option<&'static AudioVelocity3d>,
);

type ReverbZoneQuery = (
    &'static AudioReverbZone3d,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

#[derive(SystemParam)]
pub struct AudioPlayerUpdate<'w, 's> {
    commands: Commands<'w, 's>,
    mixer: ResMut<'w, AudioMixer>,
    acoustic_budget: Res<'w, crate::AudioAcousticBudget>,
    acoustic_cache: Res<'w, crate::acoustics::AcousticCache>,
    blends:
        Local<'s, std::collections::HashMap<Entity, crate::ZoneBlend<{ crate::MAX_SEND_TRACKS }>>>,
    budget: Res<'w, AudioVoiceBudget>,
    diagnostics: ResMut<'w, AudioVoiceDiagnostics>,
    live: ResMut<'w, PhysicalVoices>,
    identities: Query<'w, 's, &'static EntityIdentity>,
    candidates: Local<'s, Vec<Candidate>>,
    simulation: Option<Res<'w, nara_app::FixedSimulation>>,
    clips: Res<'w, Assets<AudioClip>>,
    states: Option<Res<'w, AssetStates>>,
    server: Option<Res<'w, nara_asset::AssetServer>>,
    listeners: Query<'w, 's, (Entity, PoseQuery2d), With<AudioListener2d>>,
    listeners_3d: Query<'w, 's, ListenerQuery3d, With<AudioListener3d>>,
    listener_poses_3d: Option<Res<'w, AudioListenerPoses3d>>,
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

fn lock_voice(
    voice: &Mutex<PlayerVoice>,
) -> Result<std::sync::MutexGuard<'_, PlayerVoice>, AudioError> {
    voice.lock().map_err(|poisoned| {
        // Only touch the immutable shutdown latch. Never reuse poisoned controls.
        poisoned.get_ref().routed.quarantine();
        AudioError::OutputQuarantined
    })
}

pub(super) fn sync_player_clocks(
    players: Query<(&AudioPlayer, &AudioPlayback), Changed<AudioPlayer>>,
) {
    for (player, playback) in &players {
        if let Some(voice) = playback.live()
            && let Ok(voice) = lock_voice(&voice)
        {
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
mod tests;

#[test]
fn a15_a16_retained_transport_survives_asset_eviction() {
    use nara_asset::{AssetServer, Assets, MemoryLedgerResource};
    use nara_core::{MemoryDomain, MemoryLedger};
    use nara_ecs::bevy_ecs::schedule::Schedule;
    let mut world = nara_ecs::World::new();
    let ledger = MemoryLedger::default();
    world.insert_resource(MemoryLedgerResource::new(ledger.clone()));
    world.init_resource::<crate::AudioClipPcmTracker>();
    let mut assets = Assets::<AudioClip>::default();
    let mut server = AssetServer::new();
    let id = server.reserve_anonymous().unwrap();
    let clip = AudioClip::from_mono_f32(48000, &[0.5; 64]).unwrap();
    let size = clip.pcm_byte_len();
    let player = AudioPlayer::new(id);
    let playback = AudioPlayback {
        transport: Some(Transport::new(&clip, &player)),
        ..Default::default()
    };
    assets.insert(id, clip);
    world.insert_resource(assets);
    let entity = world.spawn(playback).id();
    let mut schedule = Schedule::default();
    schedule.add_systems(crate::clip::sync_audio_clip_memory_ledger);
    schedule.run(&mut world);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuAudioPcm), size);
    world.resource_mut::<Assets<AudioClip>>().remove(id);
    schedule.run(&mut world);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuAudioPcm), size);
    world.despawn(entity);
    schedule.run(&mut world);
    assert_eq!(ledger.domain_used(MemoryDomain::CpuAudioPcm), 0);
}
