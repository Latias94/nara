use nara_scene::spatial::SpatialFixedSet;
use std::time::Duration;

use nara_app::{
    App, CoreStage, FixedSimSet, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, SimClock,
};
use nara_asset::{
    ASSET_PLUGIN_ID, AssetError, AssetLoadSet, AssetProductRef, AssetResolver, AssetServer,
    AssetSlot, AssetSlotRevision, AssetStates, Assets, Handle,
};
use nara_core::EntityUuid;
use nara_ecs::{
    Commands, Component, DetectChangesMut, Entity, EntityWorldMut, IntoScheduleConfigs, Local,
    Message, Or, Query, QueryState, Res, ResMut, SystemSet, With, Without, World,
    bevy_ecs::error::warn, error::BevyError,
};
use nara_reflect::{ComponentCodecError, ComponentFieldPath, ComponentTypeId, SchemaPropertyError};
use nara_scene::{
    SceneManager, SceneMember, SceneUpdateSet,
    components::{AnimationSource, SceneAssetLinks},
    register_scene_dependency_kinds,
};

use super::{
    AnimationTargetEntities, AnimationTargetScope, ClockDeltas, KeyframeValue,
    PropertyAnimationClip, PropertyAnimationLoader, PropertyMarker, PropertyPlaybackMode,
    graph::{
        self, AnimationEvent, AnimationGraphAssetLoader, AnimationGraphPlayer, AnimationStateEvent,
    },
};

mod blend;
mod markers;
mod playback;
mod properties;
pub(crate) mod property3d;
mod rest;
mod schema;
pub(crate) mod staging;
#[cfg(test)]
#[path = "../tests/unit/animation/player/tests.rs"]
mod tests;

pub(super) use crate::clip::sample_time;
pub(super) use blend::BlendValue;
#[cfg(test)]
use markers::visit_markers;
pub(super) use markers::{MarkerBudget, MarkerTracks, scan_markers};
use playback::Playback;
use properties::{PrepareProperty, PropertyApplier};
pub use properties::{
    PreparedPropertyWrite, PropertyAppliers, ReadPropertyRest, SPRITE_COMPONENT_ID,
    validate_prepared_animation,
};
pub(super) use properties::{
    PropertySample, apply_sample, is_native_transform_track, stage_properties,
};
pub(super) use property3d::TransformField3d;
pub(super) use rest::{read_registered_rest, read_rest_property, read_transform3d_rest};
pub use schema::validate_schema_keyframe;
pub(super) use staging::{CommitProperty, commit_properties};

const ID: PluginId = PluginId::new("nara.property-animation");
const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Runtime)
    .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
    .requires_plugins(&[ASSET_PLUGIN_ID]);

/// Property animation, graph sampling, and tweens for the fixed and frame schedules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum AnimationSet {
    Fixed,
    Frame,
}

/// Hydrates authored players after scene and asset publication in `TaskUpdate`, and before
/// fixed sampling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub struct AnimationHydrationSet;

/// Finish exclusive IK and spring updates before independent graph and tween histories shift.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub(crate) struct RebasePoseTargets;

#[derive(Clone, Debug, PartialEq, Eq, Message)]
pub enum PropertyAnimationEvent {
    Marker {
        entity: Entity,
        clip: Handle<PropertyAnimationClip>,
        clock: SimClock,
        name: String,
    },
    Completed {
        entity: Entity,
        clip: Handle<PropertyAnimationClip>,
        clock: SimClock,
    },
}

/// Plays a property animation on this entity and other rows in its scene instance.
#[derive(Component, Clone)]
#[component(on_discard = crate::material::discard_clip)]
pub struct AnimationPlayer {
    playback: Playback,
    pub clock: SimClock,
    speed: f32,
    playing: bool,
    release_materials: bool,
    error: Option<PropertyAnimationError>,
    generated_by_source: bool,
    following_source: bool,
    asset_revision: Option<AssetSlotRevision>,
    // A custom callback can replace or restart this player during a sample.
    sampling: bool,
}

impl AnimationPlayer {
    #[must_use]
    pub const fn new(clip: Handle<PropertyAnimationClip>) -> Self {
        Self {
            playback: Playback::new(clip),
            clock: SimClock::Fixed,
            speed: 1.0,
            playing: true,
            release_materials: false,
            error: None,
            generated_by_source: false,
            following_source: false,
            asset_revision: None,
            sampling: false,
        }
    }

    /// Starts the selected clip from zero and gives playback ownership to the caller.
    /// Track UUIDs still resolve through the entity's authored scope when present.
    pub fn play(&mut self, clip: Handle<PropertyAnimationClip>) {
        self.release_materials = true;
        self.playback = Playback::new(clip);
        self.start_manual_playback();
    }

    /// Starts the supplied clips from zero and gives playback ownership to the caller.
    /// Positive weights are normalized per field over the clips that animate it. Discrete
    /// values use the highest weight, with ties going to the first supplied clip. Zero
    /// weights are ignored. Weights must be finite and nonnegative, with at least one
    /// positive weight and a distinct handle for each positive entry.
    /// Two rotations use shortest-arc spherical interpolation. Three or more use a
    /// normalized weighted sum aligned to the hemisphere of the first rotation.
    ///
    /// A mix of multiple clips requires prepared property writers. Successful samples
    /// emit events in clip order. Each clip uses its own playback mode and the player
    /// stops once all clips have completed. Invalid weights leave playback unchanged.
    pub fn play_weighted(
        &mut self,
        clips: impl IntoIterator<Item = (Handle<PropertyAnimationClip>, f32)>,
    ) -> Result<(), PropertyAnimationError> {
        self.playback = Playback::weighted(clips)?;
        self.release_materials = true;
        self.start_manual_playback();
        Ok(())
    }

    /// Linearly transfers the current clip weights to `clip` over the given duration.
    /// An already active destination keeps its time. A new clip starts at zero. A fade
    /// interrupted by a new destination starts at the last applied weights. A request
    /// for the sole clip or the current fade destination keeps the current playback.
    /// Redirecting to the only contributing clip continues it as a single clip.
    ///
    /// This takes playback ownership and starts playback, like [`Self::play`]. Clip
    /// clocks and fade progress use the selected clock and playback speed. Pause or an
    /// unavailable contributing clip holds the current sample. Only positive weights
    /// contribute, so a field holds its last value after its last writer fades out.
    /// Fades require prepared property writers. Zero duration calls [`Self::play`].
    pub fn cross_fade_to(&mut self, clip: Handle<PropertyAnimationClip>, duration: Duration) {
        if duration.is_zero() {
            self.play(clip);
        } else if self.playback.cross_fade_to(clip, duration) {
            self.start_manual_playback();
            self.playing = !self.playback.completed();
        }
    }

    /// Resets each configured clip and any active fade to its start.
    pub fn restart(&mut self) {
        self.release_materials = true;
        self.playback.restart();
        self.start_playback();
    }

    /// Seeks the active playback clock to `time`. The new pose is applied on the next update tick.
    pub fn seek(&mut self, time: Duration) {
        self.playback.seek(time);
        self.error = None;
        self.sampling = false;
    }

    fn start_playback(&mut self) {
        self.playing = true;
        self.error = None;
        self.sampling = false;
    }

    fn start_manual_playback(&mut self) {
        self.generated_by_source = false;
        self.following_source = false;
        self.asset_revision = None;
        self.start_playback();
    }

    /// Rewinds playback and restores transient material bindings on the next clock tick.
    pub fn stop(&mut self) {
        self.restart();
        self.pause();
    }

    pub fn pause(&mut self) {
        self.playing = false;
        self.sampling = false;
    }

    pub fn resume(&mut self) {
        if !self.playback.completed() {
            self.playing = true;
            self.error = None;
        }
    }

    pub fn set_speed(&mut self, speed: f32) -> Result<(), PropertyAnimationError> {
        if !speed.is_finite() || speed < 0.0 {
            return Err(PropertyAnimationError::InvalidSpeed);
        }
        self.speed = speed;
        self.sampling = false;
        Ok(())
    }

    /// Returns the sole clip, the first positive-weight clip, or the fade destination.
    #[must_use]
    pub const fn clip(&self) -> Handle<PropertyAnimationClip> {
        self.playback.clip()
    }

    /// Returns the last committed elapsed time of the clip reported by [`Self::clip`].
    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.playback.elapsed()
    }

    #[must_use]
    pub const fn is_playing(&self) -> bool {
        self.playing
    }

    #[must_use]
    pub const fn error(&self) -> Option<&PropertyAnimationError> {
        self.error.as_ref()
    }

    fn apply_source(&mut self, clip: Handle<PropertyAnimationClip>) {
        let changed_clip = !self.playback.is_single_clip(clip);
        if changed_clip {
            self.release_materials = true;
            self.playback = Playback::new(clip);
            self.start_playback();
        }
        if changed_clip || !self.following_source {
            self.asset_revision = None;
        }
        self.following_source = true;
    }

    fn observe_revision(&mut self, revision: AssetSlotRevision) {
        if self.asset_revision.is_some() {
            let paused = !self.playing && !self.playback.completed() && self.error.is_none();
            self.restart();
            self.playing = !paused;
        }
        self.asset_revision = Some(revision);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PropertyAnimationError {
    #[error("competing rotation representation families on {entity}")]
    CompetingRotationTracks { entity: Entity },
    #[error("animation speed must be finite and nonnegative")]
    InvalidSpeed,
    #[error("animation blend weights must be finite and nonnegative")]
    InvalidWeight,
    #[error("an animation blend requires at least one positive weight")]
    EmptyBlend,
    #[error("positive animation blend entries must use distinct clips")]
    DuplicateBlendClip,
    #[error("the animation target {0} is absent from this scene instance")]
    MissingTarget(EntityUuid),
    #[error("the animation target does not have component '{0}'")]
    MissingComponent(&'static str),
    #[error("no property applier is registered for '{0}'")]
    MissingApplier(ComponentTypeId),
    #[error("animation cannot restore field '{path}' of '{component}' after an interrupted write")]
    UnrestorableProperty {
        component: ComponentTypeId,
        path: ComponentFieldPath,
    },
    #[error("the animation value is incompatible with field '{0}'")]
    WrongValue(ComponentFieldPath),
    #[error("tween endpoints must be finite")]
    InvalidTweenEndpoints,
    #[error(transparent)]
    Schema(#[from] ComponentCodecError),
}

impl From<SchemaPropertyError> for PropertyAnimationError {
    fn from(error: SchemaPropertyError) -> Self {
        match error {
            SchemaPropertyError::MissingSchema(component) => Self::MissingApplier(component),
            SchemaPropertyError::MissingComponent(component) => Self::MissingComponent(component),
            SchemaPropertyError::Codec(error) => Self::Schema(error),
        }
    }
}

/// Registers the animation loaders, field writers, and playback systems.
#[derive(Clone, Copy, Debug, Default)]
pub struct AnimationPlugin;

impl Plugin for AnimationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        crate::pose2d::install_if_spatial(app)?;
        app.add_systems(
            nara_scene::WorldOriginRebase,
            graph::rebase_graphs
                .after(RebasePoseTargets)
                .in_set(nara_scene::spatial::OriginRebaseHandlerSet::Animation),
        )?;
        app.register_resource_checkpoint::<crate::TimeScaleBank>()?;
        app.register_fixed_checkpoint::<crate::TimeScaleChannel>()?;
        app.register_fixed_checkpoint::<AnimationPlayer>()?;
        app.register_fixed_checkpoint::<crate::graph::AnimationGraphPlayer>()?;
        PropertyAnimationLoader::register(app)?;
        register_scene_dependency_kinds(app, AnimationSource::visit_asset_links)?;
        crate::events::register::<PropertyAnimationEvent>(app)?;
        crate::events::register::<AnimationEvent>(app)?;
        crate::events::register::<AnimationStateEvent>(app)?;
        crate::events::register::<crate::graph::AnimNotifyStateEvent>(app)?;
        #[cfg(feature = "skeletal-3d")]
        {
            crate::register_skeletal_asset_loaders(app)?;
        }
        AnimationGraphAssetLoader::register(app)?
            .init_resource::<PropertyAppliers>()?
            .init_resource::<crate::AnimationIds>()?
            .configure_sets(
                CoreStage::TaskUpdate,
                AnimationHydrationSet.in_set(nara_scene::spatial::SpatialTaskSet::Animation),
            )?
            .add_systems(
                CoreStage::TaskUpdate,
                hydrate_players
                    .in_set(AnimationHydrationSet)
                    .after(AssetLoadSet::Publish)
                    .after(SceneUpdateSet),
            )?
            .configure_sets(
                CoreStage::FixedUpdate,
                (
                    AnimationSet::Fixed.in_set(FixedSimSet::AnimationSample),
                    AnimationHydrationSet
                        .in_set(SpatialFixedSet::AnimationHydration)
                        .in_set(FixedUpdateSet::Prepare)
                        .before(AnimationSet::Fixed),
                    graph::AnimationRootMotionSet
                        .in_set(SpatialFixedSet::AnimationRootMotion)
                        .in_set(FixedSimSet::RootMotion),
                ),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                hydrate_players.in_set(AnimationHydrationSet),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    advance_players::<true>.in_set(SpatialFixedSet::AnimationPlayer),
                    graph::advance::<true>.in_set(SpatialFixedSet::AnimationGraph),
                )
                    .chain()
                    .in_set(AnimationSet::Fixed),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                graph::publish_fixed_root_motion.in_set(graph::AnimationRootMotionSet),
            )?
            .add_systems(
                CoreStage::Update,
                (advance_players::<false>, graph::advance::<false>)
                    .chain()
                    .in_set(AnimationSet::Frame),
            )?;
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        crate::pose2d::install_if_spatial(app)
    }
}

#[derive(Component, Clone, PartialEq)]
struct AnimationRequest {
    applied_clip: Option<Handle<PropertyAnimationClip>>,
}

impl AnimationRequest {
    fn apply(
        &mut self,
        mut player: nara_ecs::Mut<'_, AnimationPlayer>,
        handle: Handle<PropertyAnimationClip>,
        revision: AssetSlotRevision,
    ) {
        if self.applied_clip != Some(handle) {
            player.apply_source(handle);
        }
        if player.following_source
            && player.clip() == handle
            && player.asset_revision != Some(revision)
        {
            player.observe_revision(revision);
        }
        self.applied_clip = Some(handle);
    }
}

type AuthoredPlayers<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static AnimationSource>,
        Option<&'static mut AnimationRequest>,
        Option<&'static mut AnimationPlayer>,
    ),
    Or<(With<AnimationSource>, With<AnimationRequest>)>,
>;

fn hydrate_players(
    mut commands: Commands,
    mut server: ResMut<AssetServer>,
    assets: Res<Assets<PropertyAnimationClip>>,
    states: Res<AssetStates>,
    mut sources: AuthoredPlayers,
) {
    for (entity, source, mut cached, player) in &mut sources {
        let Some(source) = source else {
            commands
                .entity(entity)
                .queue_silenced(|mut entity: EntityWorldMut| {
                    if entity.contains::<AnimationSource>() {
                        return;
                    }
                    if entity
                        .get::<AnimationPlayer>()
                        .is_some_and(|player| player.generated_by_source)
                    {
                        entity.remove::<AnimationPlayer>();
                    }
                    entity.remove::<AnimationRequest>();
                });
            continue;
        };
        let mut next = None;
        let request = cached
            .as_mut()
            .map(|cached| cached.bypass_change_detection())
            .unwrap_or_else(|| next.insert(AnimationRequest { applied_clip: None }));
        let slot = AssetSlot::Product(AssetProductRef::primary(source.clip));
        let handle = match AssetResolver::request_from(
            &slot,
            &mut server,
            Some(&states),
            Some(&assets),
            false,
        ) {
            Ok(handle) => handle,
            Err(AssetError::MissingRuntimeSource) => None,
            Err(error) => {
                commands.queue_handled(
                    move |_: &mut World| -> Result<(), BevyError> {
                        Err(BevyError::warning(format!(
                            "animation source on {entity} could not load its clip: {error}"
                        )))
                    },
                    warn,
                );
                None
            }
        };
        if let Some(handle) = handle.filter(|&handle| assets.get(handle).is_some()) {
            let revision = assets.slot_revision(handle);
            if let Some(player) = player {
                request.apply(player, handle, revision);
            } else {
                let mut player = AnimationPlayer::new(handle);
                player.generated_by_source = true;
                player.apply_source(handle);
                player.observe_revision(revision);
                request.applied_clip = Some(handle);
                commands.entity(entity).try_insert_if_new(player);
            }
        }
        if let Some(next) = next {
            commands.entity(entity).try_insert(next);
        }
    }
}

type ActivePlayers = QueryState<Entity, (With<AnimationPlayer>, Without<AnimationGraphPlayer>)>;

pub(super) struct PlayerScratch {
    pending: QueryState<(Entity, &'static AnimationPlayer)>,
    entities: Vec<Entity>,
}

impl nara_ecs::FromWorld for PlayerScratch {
    fn from_world(world: &mut World) -> Self {
        Self {
            pending: nara_ecs::query_including_disabled(world),
            entities: Vec::new(),
        }
    }
}

pub(super) fn scaled_delta(delta: Duration, speed: f32) -> Option<Duration> {
    Duration::try_from_secs_f64(delta.as_secs_f64() * f64::from(speed)).ok()
}

pub(super) fn playback_interval(
    before: Duration,
    delta: Option<Duration>,
    duration: Duration,
    mode: PropertyPlaybackMode,
) -> (Duration, Duration) {
    // A Once traversal clamps the raw end to its duration after computing crossing times.
    // Cyclic clocks must never commit an unrepresentable step as a saturated elapsed time.
    if mode == PropertyPlaybackMode::Once {
        return (
            before,
            before.saturating_add(delta.unwrap_or(Duration::MAX)),
        );
    }
    let Some(delta) = delta else {
        return (before, before);
    };
    if let Some(after) = before.checked_add(delta) {
        return (before, after);
    }
    // Rebase both ends together so marker offsets and PingPong direction survive overflow.
    let period = duration.as_nanos()
        * if mode == PropertyPlaybackMode::PingPong {
            2
        } else {
            1
        };
    let phase = Duration::from_nanos_u128(before.as_nanos() % period.max(1));
    (phase, phase.checked_add(delta).unwrap_or(phase))
}

pub(super) fn advance_players<const FIXED: bool>(
    world: &mut World,
    query: &mut ActivePlayers,
    mut scratch: Local<PlayerScratch>,
) {
    let deltas = ClockDeltas::read::<FIXED>(world);
    // A graph or a disabling component can suspend sampling after stop was requested.
    let PlayerScratch { pending, entities } = &mut *scratch;
    entities.clear();
    entities.extend(pending.iter(world).filter_map(|(entity, player)| {
        (player.release_materials && deltas.get(player.clock).is_some()).then_some(entity)
    }));
    entities.sort_unstable_by_key(|&e| crate::animation_order(world, e));
    for entity in entities.drain(..) {
        if let Some(mut player) = world.get_mut::<AnimationPlayer>(entity) {
            player.release_materials = false;
        }
        crate::MaterialAnimationSource::Clip(entity).release(world);
    }

    entities.extend(query.iter(world));
    entities.sort_unstable_by_key(|&e| crate::animation_order(world, e));
    for &entity in entities.iter() {
        let Some(player) = world.get::<AnimationPlayer>(entity) else {
            continue;
        };
        let Some(delta) = deltas.get(player.clock).filter(|_| player.playing) else {
            continue;
        };
        let clock = player.clock;
        let scaled_delta = crate::time_scale::playback_delta(world, entity, delta, player.speed);
        let assets = world.resource::<Assets<PropertyAnimationClip>>();
        let Some(step) = player.playback.step(assets, scaled_delta) else {
            continue;
        };
        let Some(mut player) = world.get_mut::<AnimationPlayer>(entity) else {
            continue;
        };
        player.bypass_change_detection().sampling = true;
        let applied = crate::MaterialAnimationSource::Clip(entity).during(world, clock, |world| {
            step.apply(world, entity, |world| {
                world.get::<AnimationGraphPlayer>(entity).is_none()
                    && world
                        .get::<AnimationPlayer>(entity)
                        .is_some_and(|player| player.sampling && player.clock == clock)
            })
        });
        let Some(mut player) = world.get_mut::<AnimationPlayer>(entity) else {
            continue;
        };
        if !player.sampling {
            continue;
        }
        player.bypass_change_detection().sampling = false;
        match applied {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                player.error = Some(error);
                player.playing = false;
                player.release_materials = true;
                continue;
            }
        }
        step.commit(&mut player.playback);
        if player.playback.completed() {
            player.playing = false;
            player.release_materials = true;
        }
        step.write_events(world, entity, clock);
    }
}

pub(super) fn scene_target(
    world: &World,
    entity: Entity,
    authored: EntityUuid,
) -> Result<(EntityUuid, Entity), PropertyAnimationError> {
    let (target, resolved) = if let Some(entities) = world.get::<AnimationTargetEntities>(entity) {
        (authored, entities.get(authored))
    } else {
        let target = if let Some(scope) = world.get::<AnimationTargetScope>(entity) {
            scope.resolve(authored)
        } else if let Some(member) = world.get::<SceneMember>(entity)
            && let Some(manager) = world.get_resource::<SceneManager>()
        {
            manager.resolve_prefab_target(member.0, entity, authored)
        } else {
            authored
        };
        let resolved = world
            .get::<SceneMember>(entity)
            .and_then(|member| world.get_resource::<SceneManager>()?.entities(member.0))
            .and_then(|entities| entities.get(&target).copied());
        (target, resolved)
    };
    resolved
        .filter(|&resolved| world.get_entity(resolved).is_ok())
        .map(|resolved| (target, resolved))
        .ok_or(PropertyAnimationError::MissingTarget(authored))
}
