use std::time::Duration;

use bevy_ecs::{
    change_detection::DetectChangesMut,
    component::Component,
    entity::Entity,
    error::{BevyError, warn},
    prelude::{
        Commands, Local, Message, Messages, Or, Query, QueryState, Res, ResMut, With, Without,
        World,
    },
    schedule::{IntoScheduleConfigs, SystemSet},
    world::EntityWorldMut,
};
use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, FrameCleanup, Plugin, PluginCategory,
    PluginDeclaration, PluginError, PluginId, VirtualTime,
};
use nara_asset::{
    ASSET_PLUGIN_ID, AssetError, AssetLoadSet, AssetProductRef, AssetServer, AssetSlotRevision,
    AssetStates, AssetVersion, Assets, Handle, ImportedProductId,
};
use nara_core::{AssetId, EntityUuid};
use nara_reflect::{ComponentCodecError, ComponentFieldPath, ComponentTypeId};
use nara_scene::{
    SceneManager, SceneMember, SceneUpdateSet, SchemaPropertyError, components::AnimationSource,
};

use super::{
    AnimationTargetEntities, AnimationTargetScope, KeyframeValue, PropertyAnimationClip,
    PropertyAnimationLoader, PropertyMarker, PropertyPlaybackMode,
    graph::{
        self, AnimationEvent, AnimationGraphAssetLoader, AnimationGraphPlayer, AnimationStateEvent,
    },
};

mod blend;
mod markers;
mod playback;
mod properties;
mod property3d;
mod rest;
mod schema;
mod staging;
#[cfg(test)]
#[path = "../tests/unit/animation/player/tests.rs"]
mod tests;

pub(super) use blend::BlendValue;
#[cfg(test)]
use markers::visit_markers;
use markers::write_markers;
pub(super) use markers::{MarkerBudget, scan_markers};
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
pub(super) use rest::{
    read_component_field, read_registered_rest, read_rest_property, read_transform3d_rest,
};
pub use schema::validate_schema_keyframe;
pub(super) use staging::{CommitProperty, commit_properties};

const ID: PluginId = PluginId::new("nara.property-animation");
const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(ID, PluginCategory::Runtime).requires_plugins(&[ASSET_PLUGIN_ID]);

/// Which clock advances an animation. Fixed animation can drive simulation components.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnimationClock {
    #[default]
    Fixed,
    Virtual,
}

/// Property animation and tweening run before step consumers or frame extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum AnimationSet {
    Fixed,
    Virtual,
}

/// Hydrates authored players after scene and asset publication in `TaskUpdate`, and before
/// sampling in the fixed prepare stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub struct AnimationHydrationSet;

#[derive(Clone, Debug, PartialEq, Eq, Message)]
pub enum PropertyAnimationEvent {
    Marker {
        entity: Entity,
        clip: Handle<PropertyAnimationClip>,
        name: String,
    },
    Completed {
        entity: Entity,
        clip: Handle<PropertyAnimationClip>,
    },
}

/// Plays a property animation on this entity and other rows in its scene instance.
#[derive(Component)]
pub struct AnimationPlayer {
    playback: Playback,
    pub clock: AnimationClock,
    speed: f32,
    playing: bool,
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
            clock: AnimationClock::Fixed,
            speed: 1.0,
            playing: true,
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

    pub fn pause(&mut self) {
        self.playing = false;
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

#[derive(Debug, thiserror::Error)]
pub enum PropertyAnimationError {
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

/// Registers the property loader, field writers, and fixed and virtual clocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct AnimationPlugin;

impl Plugin for AnimationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        PropertyAnimationLoader::register(app)?;
        AnimationGraphAssetLoader::register(app)?
            .init_resource::<PropertyAppliers>()?
            .init_resource::<Messages<PropertyAnimationEvent>>()?
            .init_resource::<Messages<AnimationEvent>>()?
            .init_resource::<Messages<AnimationStateEvent>>()?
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
                    AnimationSet::Fixed.in_set(FixedUpdateSet::Prepare),
                    AnimationHydrationSet
                        .in_set(FixedUpdateSet::Prepare)
                        .before(AnimationSet::Fixed),
                ),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                hydrate_players.in_set(AnimationHydrationSet),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (advance_fixed, graph::advance_fixed)
                    .chain()
                    .in_set(AnimationSet::Fixed),
            )?
            .add_systems(
                CoreStage::Update,
                (advance_virtual, graph::advance_virtual)
                    .chain()
                    .in_set(AnimationSet::Virtual),
            )?
            .add_systems(FrameCleanup, |world: &mut World| {
                world
                    .resource_mut::<Messages<PropertyAnimationEvent>>()
                    .update();
                world.resource_mut::<Messages<AnimationEvent>>().update();
                world
                    .resource_mut::<Messages<AnimationStateEvent>>()
                    .update();
            })?;
        Ok(())
    }
}

#[derive(Component)]
struct AnimationRequest {
    id: AssetId,
    generation: u64,
    handle: Option<Handle<PropertyAnimationClip>>,
    requested_version: Option<AssetVersion>,
    applied_clip: Option<Handle<PropertyAnimationClip>>,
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
    let generation = server.runtime_source_generation();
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
        let new_request = cached.is_none();
        let mut next = None;
        let request = cached
            .as_mut()
            .map(|cached| cached.bypass_change_detection())
            .unwrap_or_else(|| {
                next.insert(AnimationRequest {
                    id: source.clip,
                    generation,
                    handle: None,
                    requested_version: None,
                    applied_clip: None,
                })
            });
        let same_id = request.id == source.clip;
        let resident = same_id
            && request
                .handle
                .is_some_and(|handle| assets.get(handle).is_some());
        let evicted_version = request
            .handle
            .and_then(|handle| states.missing_asset_load_version(handle.id()));
        // Both schedules can see an eviction before TaskUpdate consumes the first request.
        let refresh = !resident
            && (!same_id
                || request.generation != generation
                || evicted_version
                    .is_some_and(|version| request.requested_version != Some(version)));
        // A new request starts with no handle and no prior load attempt.
        if refresh || new_request {
            request.handle = resident_clip(&server, &assets, source.clip).or_else(|| match server
                .load_id(source.clip)
            {
                Ok(handle) => Some(handle),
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
            });
            request.id = source.clip;
            request.requested_version = request
                .handle
                .and_then(|handle| states.missing_asset_load_version(handle.id()));
        }
        request.generation = generation;
        if let Some(handle) = request
            .handle
            .filter(|&handle| assets.get(handle).is_some())
        {
            request.requested_version = None;
            let revision = assets.slot_revision(handle);
            if let Some(mut player) = player {
                if request.applied_clip != Some(handle) {
                    player.apply_source(handle);
                }
                if player.following_source
                    && player.clip() == handle
                    && player.asset_revision.as_ref() != Some(&revision)
                {
                    player.observe_revision(revision);
                }
            } else {
                let mut player = AnimationPlayer::new(handle);
                player.generated_by_source = true;
                player.apply_source(handle);
                player.observe_revision(revision);
                commands.entity(entity).try_insert_if_new(player);
            }
            request.applied_clip = Some(handle);
        }
        if let Some(next) = next {
            commands.entity(entity).try_insert(next);
        }
    }
}

fn resident_clip(
    server: &AssetServer,
    assets: &Assets<PropertyAnimationClip>,
    id: AssetId,
) -> Option<Handle<PropertyAnimationClip>> {
    let product = AssetProductRef::new(id.into(), ImportedProductId::PRIMARY).ok()?;
    server
        .get_product_handle(product)
        .filter(|&handle| assets.get(handle).is_some())
}

type ActivePlayers = QueryState<Entity, (With<AnimationPlayer>, Without<AnimationGraphPlayer>)>;

pub(super) fn advance_fixed(
    world: &mut World,
    query: &mut ActivePlayers,
    scratch: Local<Vec<Entity>>,
) {
    let delta = world.resource::<FixedTime>().delta();
    advance_players(world, query, scratch, AnimationClock::Fixed, delta);
}

pub(super) fn advance_virtual(
    world: &mut World,
    query: &mut ActivePlayers,
    scratch: Local<Vec<Entity>>,
) {
    let delta = world.resource::<VirtualTime>().delta;
    advance_players(world, query, scratch, AnimationClock::Virtual, delta);
}

fn advance_players(
    world: &mut World,
    query: &mut ActivePlayers,
    mut scratch: Local<Vec<Entity>>,
    clock: AnimationClock,
    delta: Duration,
) {
    scratch.clear();
    scratch.extend(query.iter(world));
    for &entity in scratch.iter() {
        let Some(player) = world.get::<AnimationPlayer>(entity) else {
            continue;
        };
        if !player.playing || player.clock != clock {
            continue;
        }
        let scaled_delta =
            Duration::try_from_secs_f64(delta.as_secs_f64() * f64::from(player.speed))
                .unwrap_or(Duration::MAX);
        let assets = world.resource::<Assets<PropertyAnimationClip>>();
        let Some(step) = player.playback.step(assets, scaled_delta) else {
            continue;
        };
        let Some(mut player) = world.get_mut::<AnimationPlayer>(entity) else {
            continue;
        };
        player.bypass_change_detection().sampling = true;
        let applied = step.apply(world, entity);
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
                continue;
            }
        }
        step.commit(&mut player.playback);
        if player.playback.completed() {
            player.playing = false;
        }
        step.write_events(
            &mut world.resource_mut::<Messages<PropertyAnimationEvent>>(),
            entity,
        );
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

pub(super) fn sample_time(
    elapsed: Duration,
    duration: Duration,
    mode: PropertyPlaybackMode,
) -> Duration {
    let length = duration.as_nanos();
    if length == 0 || mode == PropertyPlaybackMode::Once {
        return elapsed.min(duration);
    }
    let cycle = if mode == PropertyPlaybackMode::PingPong {
        length * 2
    } else {
        length
    };
    let phase = elapsed.as_nanos() % cycle;
    let nanos = if phase > length { cycle - phase } else { phase };
    Duration::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    )
}
