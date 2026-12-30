use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

use nara_app::{
    App, CoreStage, FixedSimSet, FixedTime, FixedUpdateSet, Plugin, PluginCategory,
    PluginDeclaration, PluginError, PluginId, RealTime, SimClock, VirtualTime,
};
use nara_asset::{
    AssetAppExt, AssetDependencyEdge, AssetDependencyKind, AssetLoadContext, AssetLoader,
    AssetSlotRevision, Assets, Handle, NpakEntryKind, RuntimeAssetMode,
};
use nara_core::EntityUuid;
use nara_ecs::query_including_disabled;
use nara_ecs::{
    Component, Disabled, Entity, FromWorld, IntoScheduleConfigs, Local, Message, Mut, QueryState,
    Resource, SystemSet, With, World, bevy_ecs::lifecycle::HookContext,
    bevy_ecs::world::DeferredWorld,
};

use crate::{AnimationHydrationSet, AnimationPlugin, AnimationSet, AnimationTargetScope};
use nara_scene::{LiveEntityAddress, SceneManager, SceneMember};
use nara_scene_data::spatial::{SpatialFixedSet, SpatialRestoreSet};

use super::{
    AudioCueMarker, CameraCutMarker, SignalMarker, TimelineAsset, TimelineError, TimelineTarget,
    TimelineTrack, asset::MAX_MESSAGE_BYTES_PER_UPDATE,
};

mod activation;
mod clock;
mod fixed;
mod output;
mod portable;
mod pose;
pub use fixed::{FixedTimelineCursor, TimelineSeek};
use output::assets;
pub use output::{
    StrictTimelinePlugin, TimelineOccurrence, TimelineOutput, TimelineOutputs,
    timeline_activation_owner,
};
pub use portable::{TimelinePortableError, TimelinePortableSnapshot};
use std::time::Duration;

const ACTIVATION_BYTES: usize = 96;
const FINISHED_BYTES: usize = 64;

use activation::{Activation, ActivationDisables, Activations};
use clock::{ClockStep, Crossing, CrossingKind, Cursor, active_at};
use pose::PoseDriver;

pub(super) use clock::EventIndex;

#[derive(Clone, Copy, Debug, Default)]
pub struct TimelineLoader;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TimelineLoaderError {
    #[error(transparent)]
    Cooked(#[from] TimelineError),
    #[cfg(feature = "authoring")]
    #[error(transparent)]
    Source(#[from] super::TimelineSourceError),
    #[error("loading source timelines requires the 'authoring' feature")]
    SourceDisabled,
}

impl AssetLoader for TimelineLoader {
    type Asset = TimelineAsset;
    type Error = TimelineLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Timeline)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        let asset = match context.mode() {
            RuntimeAssetMode::Cooked => TimelineAsset::from_cooked(bytes)?,
            #[cfg(feature = "authoring")]
            RuntimeAssetMode::Source => super::TimelineSource::from_bytes(bytes)?.compile()?,
            #[cfg(not(feature = "authoring"))]
            RuntimeAssetMode::Source => return Err(TimelineLoaderError::SourceDisabled),
        };
        for &dependency in asset.asset_dependencies() {
            context.record_dependency(AssetDependencyEdge::new(
                dependency,
                Some(NpakEntryKind::Audio),
                AssetDependencyKind::Weak,
            ));
        }
        Ok(asset)
    }
}

/// Explicit entity bindings for a player. UUID bindings override the player's scene scope.
#[derive(Debug, Default, Clone, Component, PartialEq)]
pub struct TimelineBindings {
    pub entities: BTreeMap<EntityUuid, Entity>,
    pub named: BTreeMap<String, Entity>,
}

fn resolve_target(world: &World, owner: Entity, target: &TimelineTarget) -> Option<Entity> {
    let bindings = world.get::<TimelineBindings>(owner);
    let entity = match target {
        TimelineTarget::SelfEntity => owner,
        TimelineTarget::Named(name) => *bindings?.named.get(name)?,
        TimelineTarget::EntityUuid(id) => {
            if let Some(&entity) = bindings.and_then(|bindings| bindings.entities.get(id)) {
                entity
            } else {
                let instance = world.get::<SceneMember>(owner)?.0;
                let manager = world.get_resource::<SceneManager>()?;
                let uuid = world.get::<AnimationTargetScope>(owner).map_or_else(
                    || manager.resolve_prefab_target(instance, owner, *id),
                    |scope| scope.resolve(*id),
                );
                manager.resolve_live_entity(
                    world,
                    LiveEntityAddress {
                        instance,
                        entity: uuid,
                    },
                )?
            }
        }
    };
    world.get_entity(entity).ok().map(|_| entity)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TimelinePlaybackState {
    #[default]
    Stopped,
    Playing,
    Paused,
    Finished,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TimelineLoopMode {
    #[default]
    Once,
    Loop,
    PingPong,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
#[derive(Clone)]
pub enum TimelinePlaybackError {
    #[error("timeline time and speed must be finite")]
    NonFiniteClock,
    #[error("fixed timeline clock or playback rate exceeds the supported integer range")]
    FixedClockOverflow,
    #[error("timeline duration collapses on the fixed clock")]
    CollapsedDuration,
    #[error("track {track} has collapsed fixed property keys or activation boundaries")]
    CollapsedTrack { track: usize },
    #[error("strict timeline playback requires the fixed clock")]
    NonFixedClock,
    #[error("strict timeline property track {track} has no rollback coverage")]
    UncoveredProperty { track: usize },
    #[error("strict timeline playback requires an EntityIdentity")]
    MissingIdentity,
    #[error("timeline is absent from the strict catalog")]
    MissingTimeline,
    #[error("timeline target {0:?} is unresolved")]
    MissingTarget(TimelineTarget),
    #[error("the timeline step crosses too many events to publish in one update")]
    CrossingLimit,
    #[error("timeline messages exceed the byte budget for one update")]
    MessageByteLimit,
    #[error("the timeline property batch was not committed")]
    PoseRejected,
    #[error("timeline property write failed: {0}")]
    PropertyWrite(String),
    #[error(transparent)]
    Clip(#[from] crate::PropertyAnimationClipError),
    #[error(transparent)]
    Asset(#[from] nara_asset::AssetError),
}

#[derive(Clone, Copy, PartialEq)]
struct Seek {
    time: f64,
    fire_events: bool,
}

/// External `Disabled` suspends playback. A player's own activation track can disable and
/// re-enable its entity while the timeline advances.
#[derive(Component)]
#[component(on_discard = discard_player)]
#[derive(Clone)]
pub struct TimelinePlayer {
    pub timeline: Handle<TimelineAsset>,
    pub state: TimelinePlaybackState,
    /// Published playhead in seconds. An external edit is treated as a silent seek.
    pub time_secs: f32,
    pub speed: f32,
    pub loop_mode: TimelineLoopMode,
    pub clock: SimClock,
    /// Stable spawn generation of this source, supplied by the host.
    pub incarnation: u32,
    fixed: Option<FixedTimelineCursor>,
    rate: Option<(i32, u32)>,
    ordinals: BTreeMap<(u32, u32), u64>,
    cursor: Option<Cursor>,
    seek: Option<Seek>,
    revision: Option<(Handle<TimelineAsset>, AssetSlotRevision)>,
    error: Option<TimelinePlaybackError>,
    sampling: bool,
}

impl TimelinePlayer {
    /// Starts at zero for nonnegative speed and at the asset duration for negative speed.
    #[must_use]
    pub const fn new(timeline: Handle<TimelineAsset>) -> Self {
        Self {
            timeline,
            state: TimelinePlaybackState::Playing,
            time_secs: 0.0,
            speed: 1.0,
            loop_mode: TimelineLoopMode::Once,
            clock: SimClock::Virtual,
            incarnation: 0,
            fixed: None,
            rate: None,
            ordinals: BTreeMap::new(),
            cursor: None,
            seek: None,
            revision: None,
            error: None,
            sampling: false,
        }
    }

    pub fn play(&mut self, timeline: Handle<TimelineAsset>) {
        self.timeline = timeline;
        self.restart();
    }

    pub fn restart(&mut self) {
        self.stop();
        self.state = TimelinePlaybackState::Playing;
    }

    pub fn stop(&mut self) {
        self.state = TimelinePlaybackState::Stopped;
        self.time_secs = 0.0;
        self.cursor = None;
        self.fixed = None;
        self.seek = None;
        self.revision = None;
        self.error = None;
        self.sampling = false;
    }

    pub fn pause(&mut self) {
        if self.state == TimelinePlaybackState::Playing {
            self.state = TimelinePlaybackState::Paused;
            self.sampling = false;
        }
    }

    pub fn resume(&mut self) {
        if self.state == TimelinePlaybackState::Paused {
            self.state = TimelinePlaybackState::Playing;
            self.sampling = false;
        }
    }

    /// Samples the clamped playhead on the next update of this player's clock. Eventful seeks
    /// traverse directly from the committed position. A silent seek still applies activation.
    /// Seeking a stopped or finished player starts a paused preview.
    pub fn seek(&mut self, time_secs: impl Into<f64>, fire_events: bool) {
        self.seek = Some(Seek {
            time: time_secs.into(),
            fire_events,
        });
        if matches!(
            self.state,
            TimelinePlaybackState::Stopped | TimelinePlaybackState::Finished
        ) {
            self.state = TimelinePlaybackState::Paused;
        }
        self.sampling = false;
    }

    #[must_use]
    pub fn position_secs(&self) -> f64 {
        self.cursor
            .map_or(f64::from(self.time_secs), |cursor| cursor.time)
    }

    /// The reason the most recent sample failed. Playback retries from the last committed pose.
    #[must_use]
    pub const fn error(&self) -> Option<&TimelinePlaybackError> {
        self.error.as_ref()
    }
}

#[derive(Debug, Clone, Message)]
pub struct TimelineSignalEvent {
    pub entity: Entity,
    pub timeline: Handle<TimelineAsset>,
    pub track: String,
    pub marker: SignalMarker,
}

#[derive(Debug, Clone, Message)]
pub struct TimelineAudioCueEvent {
    pub entity: Entity,
    pub timeline: Handle<TimelineAsset>,
    pub target: Option<Entity>,
    pub marker: AudioCueMarker,
}

#[derive(Debug, Clone, Message)]
pub struct TimelineCameraCutEvent {
    pub entity: Entity,
    pub timeline: Handle<TimelineAsset>,
    pub camera: Option<Entity>,
    pub marker: CameraCutMarker,
    /// Fixed cuts are also published as `FixedMessage<Self>` during timeline commit.
    pub clock: SimClock,
}

#[derive(Debug, Clone, Copy, Message)]
pub struct TimelineActivationEvent {
    pub entity: Entity,
    pub timeline: Handle<TimelineAsset>,
    pub target: Entity,
    pub track: usize,
    pub time_secs: f64,
    pub active: bool,
}

#[derive(Debug, Clone, Copy, Message)]
pub struct TimelineFinished {
    pub entity: Entity,
    pub timeline: Handle<TimelineAsset>,
    pub time_secs: f64,
}

/// Timeline systems prepare samples before animation and commit the pose and state afterward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum TimelineUpdateSet {
    Prepare,
    Commit,
}

pub const TIMELINE_PLUGIN_ID: PluginId = PluginId::new("nara.timeline");

/// Requires [`AnimationPlugin`] and its asset plugin dependency.
#[derive(Debug, Clone, Copy, Default)]
pub struct TimelinePlugin;

impl Plugin for TimelinePlugin {
    fn declaration() -> &'static PluginDeclaration {
        static REQUIRES: LazyLock<[PluginId; 1]> =
            LazyLock::new(|| [AnimationPlugin::declaration().id]);
        static DECLARATION: LazyLock<PluginDeclaration> = LazyLock::new(|| {
            PluginDeclaration::new(TIMELINE_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
                .requires_plugins(&*REQUIRES)
        });
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        install_fixed(app)?;
        crate::events::register::<TimelineSignalEvent>(app)?;
        crate::events::register::<TimelineAudioCueEvent>(app)?;
        crate::events::register::<TimelineCameraCutEvent>(app)?;
        crate::events::register::<TimelineActivationEvent>(app)?;
        crate::events::register::<TimelineFinished>(app)?;
        app.register_asset_loader(TimelineLoader)?
            .configure_sets(
                CoreStage::Update,
                (
                    TimelineUpdateSet::Prepare.before(AnimationSet::Frame),
                    TimelineUpdateSet::Commit.after(AnimationSet::Frame),
                ),
            )?
            .add_systems(
                CoreStage::Update,
                (
                    prepare_frame.in_set(TimelineUpdateSet::Prepare),
                    commit.in_set(TimelineUpdateSet::Commit),
                ),
            )?
            .add_systems(
                CoreStage::PostUpdate,
                clean_up.in_set(SpatialRestoreSet::TimelineCleanup),
            )?;
        Ok(())
    }
}

fn install_fixed(app: &mut App) -> Result<(), PluginError> {
    app.register_fixed_checkpoint_for_plugin::<TimelinePlayer>(TIMELINE_PLUGIN_ID)?
        .init_resource::<TimelineRuntime>()?
        .init_resource::<DiscardedPlayers>()?
        .init_resource::<ActivationDisables>()?
        .add_observer(ActivationDisables::inserted)?
        .add_observer(ActivationDisables::removed)?
        .configure_sets(
            CoreStage::FixedUpdate,
            (
                TimelineUpdateSet::Prepare
                    .in_set(SpatialFixedSet::TimelinePrepare)
                    .in_set(FixedSimSet::AnimationSample)
                    .after(AnimationHydrationSet)
                    .before(AnimationSet::Fixed),
                TimelineUpdateSet::Commit
                    .in_set(SpatialFixedSet::TimelineCommit)
                    .in_set(FixedSimSet::AnimationSample)
                    .after(AnimationSet::Fixed),
            ),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (
                prepare_fixed.in_set(TimelineUpdateSet::Prepare),
                commit.in_set(TimelineUpdateSet::Commit),
                clean_up
                    .in_set(SpatialFixedSet::TimelineCleanup)
                    .in_set(FixedUpdateSet::Finalize),
            ),
        )?;
    Ok(())
}

#[derive(Default, Resource, Clone)]
struct DiscardedPlayers(BTreeSet<Entity>);

fn discard_player(mut world: DeferredWorld, context: HookContext) {
    if let Some(mut pending) = world.get_resource_mut::<DiscardedPlayers>() {
        pending.0.insert(context.entity);
    }
}

#[derive(Default, Resource)]
struct TimelineRuntime {
    players: BTreeMap<Entity, RuntimePlayer>,
    cleanup_order: Vec<Entity>,
    activations: Activations,
    pending: Vec<PendingStep>,
    fixed_messages: MessageBudget,
    frame_messages: MessageBudget,
}

#[derive(Default)]
struct MessageBudget {
    period: Option<u64>,
    remaining: usize,
}

impl MessageBudget {
    fn begin(&mut self, period: u64) {
        if self.period != Some(period) {
            self.period = Some(period);
            self.remaining = MAX_MESSAGE_BYTES_PER_UPDATE;
        }
    }
}

struct RuntimePlayer {
    clock: SimClock,
    timeline: Handle<TimelineAsset>,
    pose: Option<PoseDriver>,
    activations: BTreeSet<Entity>,
}

#[derive(Clone, Copy, PartialEq)]
struct Controls {
    timeline: Handle<TimelineAsset>,
    state: TimelinePlaybackState,
    time_secs: f32,
    speed: f32,
    loop_mode: TimelineLoopMode,
    clock: SimClock,
    incarnation: u32,
}

impl From<&TimelinePlayer> for Controls {
    fn from(player: &TimelinePlayer) -> Self {
        Self {
            timeline: player.timeline,
            state: player.state,
            time_secs: player.time_secs,
            speed: player.speed,
            loop_mode: player.loop_mode,
            clock: player.clock,
            incarnation: player.incarnation,
        }
    }
}

#[derive(Clone, Copy)]
enum InitialActivation {
    Fixed(FixedTimelineCursor),
    Frame(f64),
}

struct PendingStep {
    source: Option<EntityUuid>,
    entity: Entity,
    controls: Controls,
    asset: TimelineAsset,
    revision: AssetSlotRevision,
    step: ClockStep,
    initial_activation: Option<InitialActivation>,
}

impl PendingStep {
    fn new(
        world: &World,
        entity: Entity,
        player: &TimelinePlayer,
        delta: Duration,
    ) -> Result<Option<Self>, TimelinePlaybackError> {
        let assets = assets(world);
        let strict = world.contains_resource::<TimelineOutputs>();
        let Some(asset) = assets.get(player.timeline) else {
            if strict {
                return Err(TimelinePlaybackError::MissingTimeline);
            }
            return Ok(None);
        };
        let revision = assets.slot_revision(player.timeline);
        let duration = f64::from(asset.duration());
        let first = player.cursor.is_none();
        let published = player.cursor.map_or(0.0, |cursor| cursor.time as f32);
        let seek = player.seek.or_else(|| {
            (player.time_secs != published).then_some(Seek {
                time: f64::from(player.time_secs),
                fire_events: false,
            })
        });
        if player.state == TimelinePlaybackState::Paused
            && seek.is_none()
            && (first
                || player.revision.as_ref().is_some_and(|(handle, prior)| {
                    *handle == player.timeline && *prior == revision
                }))
        {
            return Ok(None);
        }
        if !player.speed.is_finite()
            || !player.time_secs.is_finite()
            || seek.is_some_and(|seek| !seek.time.is_finite())
        {
            return Err(TimelinePlaybackError::NonFiniteClock);
        }
        if player.clock == SimClock::Fixed {
            let source = if strict {
                Some(
                    world
                        .get::<nara_scene_data::EntityIdentity>(entity)
                        .ok_or(TimelinePlaybackError::MissingIdentity)?
                        .0,
                )
            } else {
                None
            };
            let (step, initial_activation) = fixed::plan(
                player,
                asset,
                delta,
                seek,
                player.revision == Some((player.timeline, revision)),
            )?;
            return Ok(Some(Self {
                source,
                entity,
                controls: player.into(),
                asset: asset.clone(),
                revision,
                step,
                initial_activation: initial_activation.map(InitialActivation::Fixed),
            }));
        }
        let mut cursor = player.cursor.unwrap_or_else(|| {
            Cursor::new(if seek.is_some() {
                player.position_secs()
            } else if player.speed < 0.0 {
                duration
            } else {
                0.0
            })
        });
        if cursor.time > duration && seek.is_none_or(|seek| !seek.fire_events) {
            cursor.seek(duration);
        }
        let mut step = ClockStep::new(cursor);
        let initial_activation = if first && seek.is_none_or(|seek| seek.fire_events) {
            step.initial_markers(&asset.events)?;
            Some(InitialActivation::Frame(cursor.time))
        } else {
            None
        };
        if let Some(seek) = seek {
            step.seek(
                &asset.events,
                seek.time.clamp(0.0, duration),
                seek.fire_events,
            )?;
        } else if player.state == TimelinePlaybackState::Playing {
            step.advance(
                &asset.events,
                duration,
                player.loop_mode,
                delta.as_secs_f64() * f64::from(player.speed),
            )?;
        }
        Ok(Some(Self {
            source: None,
            entity,
            controls: player.into(),
            asset: asset.clone(),
            revision,
            step,
            initial_activation,
        }))
    }

    fn is_current(&self, world: &World) -> bool {
        let assets = assets(world);
        world
            .get::<TimelinePlayer>(self.entity)
            .is_some_and(|player| player.sampling && Controls::from(player) == self.controls)
            && !world
                .resource::<DiscardedPlayers>()
                .0
                .contains(&self.entity)
            && !ActivationDisables::suspends(world, self.entity)
            && assets.slot_revision(self.controls.timeline) == self.revision
    }

    fn remaining_message_bytes(&self, available: usize) -> Option<usize> {
        let initial = self.initial_activation.map_or(0, |_| {
            self.asset
                .tracks()
                .iter()
                .filter(|track| matches!(track, TimelineTrack::Activation { .. }))
                .count()
        });
        let available = available.checked_sub(
            initial * ACTIVATION_BYTES + usize::from(self.step.finished) * FINISHED_BYTES,
        )?;
        self.step
            .crossings
            .iter()
            .try_fold(available, |remaining, crossing| {
                let bytes = match crossing.kind {
                    CrossingKind::Marker(index) => {
                        self.asset.tracks()[crossing.track].marker_message_bytes(index)
                    }
                    CrossingKind::Activation(_) => ACTIVATION_BYTES,
                };
                remaining.checked_sub(bytes)
            })
    }
}

struct Players(QueryState<Entity, With<TimelinePlayer>>);

impl FromWorld for Players {
    fn from_world(world: &mut World) -> Self {
        Self(query_including_disabled(world))
    }
}

fn prepare_fixed(world: &mut World, mut query: Local<Players>, scratch: Local<Vec<Entity>>) {
    let time = world.resource::<FixedTime>();
    let (tick, delta) = (time.tick(), time.delta());
    output::reset(world);
    world
        .resource_mut::<TimelineRuntime>()
        .fixed_messages
        .begin(tick);
    prepare(world, &mut query.0, scratch, true, |clock| {
        (clock == SimClock::Fixed).then_some(delta)
    });
}

fn prepare_frame(world: &mut World, mut query: Local<Players>, scratch: Local<Vec<Entity>>) {
    let virtual_delta = world.resource::<VirtualTime>().delta;
    let real = world.resource::<RealTime>();
    let (frame, real_delta) = (real.frame, real.delta);
    world
        .resource_mut::<TimelineRuntime>()
        .frame_messages
        .begin(frame);
    prepare(world, &mut query.0, scratch, false, |clock| match clock {
        SimClock::Virtual => Some(virtual_delta),
        SimClock::Real => Some(real_delta),
        SimClock::Fixed => None,
    });
}

fn prepare(
    world: &mut World,
    query: &mut QueryState<Entity, With<TimelinePlayer>>,
    mut scratch: Local<Vec<Entity>>,
    fixed: bool,
    delta: impl Fn(SimClock) -> Option<Duration>,
) {
    clean_up(world);
    scratch.clear();
    scratch.extend(query.iter(world));
    scratch.sort_unstable_by_key(|&e| crate::animation_order(world, e));
    world.resource_scope(|world, mut runtime: Mut<TimelineRuntime>| {
        let runtime = &mut *runtime;
        let budget = if fixed {
            &mut runtime.fixed_messages
        } else {
            &mut runtime.frame_messages
        };
        for &entity in scratch.iter() {
            let Some(player) = world.get::<TimelinePlayer>(entity) else {
                continue;
            };
            if player.clock != SimClock::Fixed && world.contains_resource::<TimelineOutputs>() {
                record_error(world, entity, TimelinePlaybackError::NonFixedClock);
                continue;
            }
            if !matches!(
                player.state,
                TimelinePlaybackState::Playing | TimelinePlaybackState::Paused
            ) || ActivationDisables::suspends(world, entity)
            {
                continue;
            }
            let Some(delta) = delta(player.clock) else {
                continue;
            };
            let sample = match PendingStep::new(world, entity, player, delta) {
                Ok(Some(sample)) => sample,
                Ok(None) => continue,
                Err(error) => {
                    record_error(world, entity, error);
                    continue;
                }
            };
            let Some(remaining) = sample.remaining_message_bytes(budget.remaining) else {
                record_error(world, entity, TimelinePlaybackError::MessageByteLimit);
                continue;
            };
            let entry = runtime
                .players
                .entry(entity)
                .or_insert_with(|| RuntimePlayer {
                    clock: sample.controls.clock,
                    timeline: sample.controls.timeline,
                    pose: None,
                    activations: BTreeSet::new(),
                });
            entry.clock = sample.controls.clock;
            if sample.asset.properties.is_empty() {
                entry.pose = None;
            } else if let Err(error) = prepare_pose(world, entry, &sample) {
                record_error(world, entity, error);
                continue;
            }
            budget.remaining = remaining;
            if let Some(mut player) = world.get_mut::<TimelinePlayer>(entity) {
                player.sampling = true;
            }
            runtime.pending.push(sample);
        }
    });
}

fn prepare_pose(
    world: &mut World,
    entry: &mut RuntimePlayer,
    sample: &PendingStep,
) -> Result<(), TimelinePlaybackError> {
    let driver = match &mut entry.pose {
        Some(driver) => driver,
        slot => slot.insert(PoseDriver::default()),
    };
    driver.launch(world, sample.entity, &sample.asset)
}

fn commit(world: &mut World) {
    world.resource_scope(|world, mut runtime: Mut<TimelineRuntime>| {
        let runtime = &mut *runtime;
        for sample in runtime.pending.drain(..) {
            let Some(entry) = runtime.players.get_mut(&sample.entity) else {
                continue;
            };
            if !sample.is_current(world) {
                continue;
            }
            // Finish the pose and publish the clock in one exclusive operation. Each property
            // setter can invalidate the live TimelinePlayer before the batch commits.
            let pose = if sample.asset.properties.is_empty() {
                crate::MaterialAnimationSource::Timeline(sample.entity).release(world);
                Ok(())
            } else {
                entry
                    .pose
                    .as_ref()
                    .ok_or(TimelinePlaybackError::PoseRejected)
                    .and_then(|pose| {
                        crate::MaterialAnimationSource::Timeline(sample.entity).during(
                            world,
                            sample.controls.clock,
                            |world| {
                                pose.commit(
                                    world,
                                    sample.entity,
                                    &sample.asset,
                                    &sample.step,
                                    |world| sample.is_current(world),
                                )
                            },
                        )
                    })
            };
            if !sample.is_current(world) {
                continue;
            }
            let Some(mut player) = world.get_mut::<TimelinePlayer>(sample.entity) else {
                continue;
            };
            player.sampling = false;
            if let Err(error) = pose {
                player.error = Some(error);
                continue;
            }
            player.fixed = sample.step.fixed;
            player.cursor = Some(sample.step.cursor);
            player.time_secs = sample.step.cursor.time as f32;
            player.seek = None;
            player.error = None;
            player.revision = Some((sample.controls.timeline, sample.revision));
            if sample.step.finished {
                player.state = TimelinePlaybackState::Finished;
            }
            sample.apply(world, &mut runtime.activations, &mut entry.activations);
        }
    });
    clean_up(world);
}

fn record_error(world: &mut World, entity: Entity, error: TimelinePlaybackError) {
    if let Some(mut player) = world.get_mut::<TimelinePlayer>(entity) {
        player.error = Some(error);
    }
}

fn clean_up(world: &mut World) {
    let discarded = std::mem::take(&mut world.resource_mut::<DiscardedPlayers>().0);
    world.resource_scope(|world, mut runtime: Mut<TimelineRuntime>| {
        let runtime = &mut *runtime;
        // Releasing a non-restoring claim changes the baseline. Release simultaneous
        // owners in the same order used for activation arbitration.
        runtime.cleanup_order.clear();
        runtime
            .cleanup_order
            .extend(runtime.players.keys().copied());
        runtime
            .cleanup_order
            .sort_unstable_by_key(|&owner| crate::animation_order(world, owner));
        for entity in runtime.cleanup_order.drain(..) {
            let entry = &runtime.players[&entity];
            let playing = world.get::<TimelinePlayer>(entity).filter(|player| {
                matches!(
                    player.state,
                    TimelinePlaybackState::Playing | TimelinePlaybackState::Paused
                )
            });
            if playing.is_some_and(|player| {
                player.timeline == entry.timeline
                    && player.clock == entry.clock
                    && assets(world).get(player.timeline).is_some()
                    && !ActivationDisables::suspends(world, entity)
            }) && !discarded.contains(&entity)
            {
                continue;
            }
            if playing.is_some()
                && let Some(mut player) = world.get_mut::<TimelinePlayer>(entity)
            {
                // A paused player needs to sample again when its asset or entity becomes available.
                player.revision = None;
            }
            crate::MaterialAnimationSource::Timeline(entity).release(world);
            if let Some(entry) = runtime.players.remove(&entity) {
                runtime
                    .activations
                    .release_all(world, entity, entry.activations);
            }
        }
    });
}

impl PendingStep {
    fn apply(
        self,
        world: &mut World,
        activations: &mut Activations,
        current: &mut BTreeSet<Entity>,
    ) {
        let mut desired = BTreeMap::new();
        let time = self.step.cursor.time;
        for (track, data) in self.asset.tracks().iter().enumerate() {
            if let TimelineTrack::Activation {
                target,
                intervals,
                restore_on_stop,
            } = data
                && let Some(target) = resolve_target(world, self.entity, target)
            {
                if let Some(start) = self.initial_activation {
                    let (start, active) = match start {
                        InitialActivation::Fixed(cursor) => (
                            Duration::from_nanos(cursor.nanos).as_secs_f64(),
                            cursor.active(intervals),
                        ),
                        InitialActivation::Frame(time) => (time, active_at(intervals, time)),
                    };
                    if active == world.get::<Disabled>(target).is_some() {
                        self.emit_activation(world, track, u32::MAX, target, start, active);
                    }
                }
                desired.insert(
                    target,
                    Activation {
                        active: self
                            .step
                            .fixed
                            .map_or_else(|| active_at(intervals, time), |c| c.active(intervals)),
                        restore: *restore_on_stop,
                    },
                );
            }
        }
        activations.apply(world, self.entity, current, desired);
        for &crossing in &self.step.crossings {
            self.emit_crossing(world, crossing);
        }
        if self.step.finished {
            self.emit(
                world,
                u32::MAX,
                0,
                TimelineOutput::Finished(TimelineFinished {
                    entity: self.entity,
                    timeline: self.controls.timeline,
                    time_secs: time,
                }),
            );
        }
    }

    fn emit_activation(
        &self,
        world: &mut World,
        track: usize,
        marker_index: u32,
        target: Entity,
        time_secs: f64,
        active: bool,
    ) {
        self.emit(
            world,
            track as u32,
            marker_index,
            TimelineOutput::Activation(TimelineActivationEvent {
                entity: self.entity,
                timeline: self.controls.timeline,
                track,
                target,
                time_secs,
                active,
            }),
        );
    }

    fn emit_crossing(&self, world: &mut World, crossing: Crossing) {
        let entity = self.entity;
        let timeline = self.controls.timeline;
        match (&self.asset.tracks()[crossing.track], crossing.kind) {
            (TimelineTrack::Signal { name, markers }, CrossingKind::Marker(index)) => {
                self.emit(
                    world,
                    crossing.track as u32,
                    crossing.marker_index,
                    TimelineOutput::Signal(TimelineSignalEvent {
                        entity,
                        timeline,
                        track: name.clone(),
                        marker: markers[index].clone(),
                    }),
                );
            }
            (TimelineTrack::AudioCue { markers }, CrossingKind::Marker(index)) => {
                let marker = markers[index].clone();
                let target = resolve_target(world, entity, &marker.target);
                self.emit(
                    world,
                    crossing.track as u32,
                    crossing.marker_index,
                    TimelineOutput::AudioCue(TimelineAudioCueEvent {
                        entity,
                        timeline,
                        target,
                        marker,
                    }),
                );
            }
            (TimelineTrack::CameraCut { markers }, CrossingKind::Marker(index)) => {
                let marker = markers[index].clone();
                let camera = resolve_target(world, entity, &marker.camera);
                self.emit(
                    world,
                    crossing.track as u32,
                    crossing.marker_index,
                    TimelineOutput::CameraCut(TimelineCameraCutEvent {
                        entity,
                        timeline,
                        camera,
                        marker,
                        clock: self.controls.clock,
                    }),
                );
            }
            (TimelineTrack::Activation { target, .. }, CrossingKind::Activation(active)) => {
                if let Some(target) = resolve_target(world, entity, target) {
                    self.emit_activation(
                        world,
                        crossing.track,
                        crossing.marker_index,
                        target,
                        crossing.time,
                        active,
                    );
                }
            }
            _ => {}
        }
    }
}

impl nara_app::FixedCheckpoint for TimelinePlayer {
    const KEY: &'static str = "nara.timeline.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        let seek = |seek: Seek| ((seek.time + 0.0).to_bits(), seek.fire_events);
        self.clock == saved.clock
            && self.timeline == saved.timeline
            && self.state == saved.state
            && (self.time_secs + 0.0).to_bits() == (saved.time_secs + 0.0).to_bits()
            && (self.speed + 0.0).to_bits() == (saved.speed + 0.0).to_bits()
            && self.loop_mode == saved.loop_mode
            && self.sampling == saved.sampling
            && self.revision == saved.revision
            && self.fixed == saved.fixed
            && self.rate == saved.rate
            && self.incarnation == saved.incarnation
            && self.ordinals == saved.ordinals
            && self.cursor == saved.cursor
            && self.seek.map(seek) == saved.seek.map(seek)
            && self.error.as_ref().map(ToString::to_string)
                == saved.error.as_ref().map(ToString::to_string)
    }
    fn fixed(&self) -> bool {
        self.clock == SimClock::Fixed
    }
    fn related(&self, w: &World, e: Entity, out: &mut Vec<Entity>) {
        if let Some(b) = w.get::<TimelineBindings>(e) {
            out.extend(b.entities.values().chain(b.named.values()).copied());
        }
        if let Some(asset) = assets(w).get(self.timeline) {
            for track in asset.tracks() {
                if let TimelineTrack::Activation { target, .. }
                | TimelineTrack::Property { target, .. } = track
                    && let Some(target) = resolve_target(w, e, target)
                {
                    out.push(target);
                }
            }
        }
    }
    fn encode(&self, w: &World, e: Entity, out: &mut nara_app::FixedBytes<'_>) {
        crate::checkpoint::asset(w, self.timeline, out);
        out.option(assets(w).get(self.timeline), |o, a| {
            o.cached_asset_bytes(crate::checkpoint::key(w, self.timeline), |o| {
                o.encoded_bytes(a.encode_cooked());
            })
        });
        out.u64(self.incarnation.into());
        out.option(self.fixed, |o, c| c.encode(o));
        out.option(self.rate, |o, (n, d)| {
            o.u64(n as u64);
            o.u64(d.into());
        });
        out.len_prefix(self.ordinals.len());
        for (&(track, marker), &next) in &self.ordinals {
            out.u64(track.into());
            out.u64(marker.into());
            out.u64(next);
        }
        out.tag(self.state as u8);
        out.f32(self.time_secs);
        out.f32(self.speed);
        out.tag(self.loop_mode as u8);
        out.flag(self.sampling);
        out.flag(self.revision.is_some());
        out.option(self.cursor, |o, c| {
            o.f64(c.time);
            o.flag(c.ping_forward);
            o.f64(c.correction);
        });
        out.option(self.seek, |o, s| {
            o.f64(s.time);
            o.flag(s.fire_events);
        });
        out.option(self.error.as_ref(), |o, e| o.text(&e.to_string()));
        out.option(w.get::<TimelineBindings>(e), |o, b| {
            o.len_prefix(b.entities.len());
            for (id, &target) in &b.entities {
                o.bytes(id.as_uuid().as_bytes());
                o.entity(target);
            }
            o.len_prefix(b.named.len());
            for (name, &target) in &b.named {
                o.text(name);
                o.entity(target);
            }
        });
        w.resource::<TimelineRuntime>()
            .activations
            .encode(w, e, out);
    }
    fn encode_shared(w: &World, out: &mut nara_app::FixedBytes<'_>) {
        out.option(w.get_resource::<TimelineOutputs>(), |o, v| v.encode(o));
    }
    fn capture_related_restore(w: &World, owners: &[Entity]) -> nara_app::FixedComponentRestore {
        use nara_app::FixedRestorePhase;

        let outputs = w.get_resource::<TimelineOutputs>().cloned();
        let bindings = crate::checkpoint::save_components::<TimelineBindings>(w, owners);
        let runtime = w.resource::<TimelineRuntime>();
        let mut fixed: BTreeSet<_> = owners.iter().copied().collect();
        fixed.extend(
            runtime
                .players
                .iter()
                .filter(|(_, p)| p.clock == SimClock::Fixed)
                .map(|(&e, _)| e),
        );
        let activations = runtime.activations.snapshot(w, &fixed);
        let discarded = w
            .resource::<DiscardedPlayers>()
            .0
            .intersection(&fixed)
            .copied()
            .collect::<Vec<_>>();
        let players: Vec<_> = runtime
            .players
            .iter()
            .filter(|(e, _)| fixed.contains(e))
            .map(|(&e, p)| (e, p.timeline, p.activations.clone()))
            .collect();
        Box::new(move |world, phase, extra| {
            bindings(world, phase);
            if phase == FixedRestorePhase::Finalize {
                world.resource_mut::<DiscardedPlayers>().0.retain(|entity| {
                    extra.binary_search(entity).is_err() || discarded.binary_search(entity).is_ok()
                });
            }
            if phase != FixedRestorePhase::Write {
                return Ok(());
            }
            if let Some(outputs) = &outputs {
                output::reset(world);
                world.insert_resource(outputs.clone());
            }
            world.resource_scope(|world, mut runtime: Mut<TimelineRuntime>| {
                // Pose bindings are transient. Only rebuild fixed players.
                let mut replaced = fixed.clone();
                runtime.players.retain(|&e, p| {
                    if p.clock != SimClock::Fixed && !fixed.contains(&e) {
                        return true;
                    }
                    replaced.insert(e);
                    p.pose = None;
                    false
                });
                for (e, timeline, claims) in &players {
                    runtime.players.insert(
                        *e,
                        RuntimePlayer {
                            clock: SimClock::Fixed,
                            timeline: *timeline,
                            pose: None,
                            activations: claims.clone(),
                        },
                    );
                }
                runtime.activations.restore(world, &replaced, &activations);
                runtime.fixed_messages = MessageBudget::default();
                runtime
                    .pending
                    .retain(|p| p.controls.clock != SimClock::Fixed);
                let mut pending = world.resource_mut::<DiscardedPlayers>();
                pending.0.retain(|e| !replaced.contains(e));
                pending.0.extend(discarded.iter().copied());
            });
            Ok(())
        })
    }
}
