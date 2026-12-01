use std::{borrow::Cow, collections::HashMap, fmt, ops::ControlFlow, time::Duration};

use bevy_ecs::{
    change_detection::DetectChangesMut,
    component::{Component, ComponentMutability},
    entity::Entity,
    error::{BevyError, warn},
    prelude::{
        Commands, Local, Message, Messages, Or, Query, QueryState, Res, ResMut, Resource, With,
        Without, World,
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
use nara_core::{AssetId, EntityUuid, Vec2};
use nara_reflect::{
    __macro_support::PersistentFieldCodec, ComponentCodecError, ComponentFieldPath,
    ComponentFieldPathSegment, ComponentTypeId, ComponentValue, ComponentValueKind,
    ComponentValueShape, Schema,
};

use crate::{
    SceneManager, SceneMember, SceneRegistry, SceneUpdateSet,
    components::{AnimationSource, Camera2dSource, TilemapSource},
    cooked::{PreparedScene, PreparedSceneRow},
    spatial::{MorphWeights3d, Transform2d, Transform3d, Visibility},
};

use super::{
    AnimationTargetEntities, AnimationTargetScope, KeyframeValue, PropertyAnimationClip,
    PropertyAnimationLoader, PropertyMarker, PropertyPlaybackMode,
    graph::{self, AnimationEvent, AnimationGraph, AnimationGraphPlayer},
};

mod blend;
mod playback;
mod property3d;
mod rest;
mod staging;
#[cfg(test)]
mod tests;

pub(super) use blend::BlendValue;
use playback::Playback;
use property3d::{TransformField3d, morph_weight_index, prepare_morph_weight};
pub(crate) use rest::{ReadSchemaProperty, read_schema_field};
pub(super) use rest::{
    read_component_field, read_registered_rest, read_rest_property, read_transform3d_rest,
};
pub(super) use staging::CommitProperty;
use staging::{CommitCallback, PropertyBatch};

const ID: PluginId = PluginId::new("nara.property-animation");
const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(ID, PluginCategory::Runtime).requires_plugins(&[ASSET_PLUGIN_ID]);
const MARKER_LIMIT_PER_TICK: usize = 1024;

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
    #[error("animation blending requires a prepared property applier for '{0}'")]
    UnpreparedBlendApplier(ComponentTypeId),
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

/// Registers the property loader, field writers, and fixed and virtual clocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct AnimationPlugin;

impl Plugin for AnimationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        PropertyAnimationLoader::register(app)?
            .init_resource::<PropertyAppliers>()?
            .init_resource::<Messages<PropertyAnimationEvent>>()?
            .init_resource::<Assets<AnimationGraph>>()?
            .init_resource::<Messages<AnimationEvent>>()?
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

/// The result of a custom writer, which can leave an unhandled field to the scene Schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropertyWrite {
    Applied,
    /// The target is valid but has not been hydrated yet. Playback will retry.
    Waiting,
    Unhandled,
}

/// Typed animation field writer, registered under a stable component ID.
/// A sample that uses custom writers applies tracks in order, so callbacks can observe earlier
/// writes. Returning `Waiting` stops the sample at that track. Earlier writes remain visible and
/// must be safe to retry. Time and events commit after every track succeeds.
pub type ApplyProperty = fn(
    &mut World,
    Entity,
    &ComponentFieldPath,
    &KeyframeValue,
) -> Result<PropertyWrite, PropertyAnimationError>;

/// The result of preparing a typed property write against an immutable world.
pub enum PreparedPropertyWrite {
    /// A validated write that only updates the addressed property.
    Ready(CommitCallback),
    /// The addressed property already has the requested value.
    Unchanged,
    /// The target component has yet to hydrate.
    Waiting,
    /// The field is left to the scene Schema.
    Unhandled,
}

type PrepareProperty = fn(
    &World,
    Entity,
    &ComponentFieldPath,
    &KeyframeValue,
) -> Result<PreparedPropertyWrite, PropertyAnimationError>;

type ValidateProperty = fn(
    &PreparedSceneRow<'_>,
    &ComponentFieldPath,
    &KeyframeValue,
) -> Result<bool, PropertyAnimationError>;

/// Reads the current runtime value for a layer's rest pose. A value must use the same
/// [`KeyframeValue`] variant as the authored keyframe. Return `Ok(None)` for paths handled
/// by the scene Schema, or an error for an invalid value or missing component.
pub type ReadPropertyRest = fn(
    &World,
    Entity,
    &ComponentFieldPath,
    &KeyframeValue,
) -> Result<Option<KeyframeValue>, PropertyAnimationError>;

#[derive(Clone, Copy)]
enum PropertyApplier {
    Custom(ApplyProperty),
    Prepared {
        prepare: PrepareProperty,
        validate: ValidateProperty,
        read_rest: Option<ReadPropertyRest>,
        native_transform: bool,
    },
}

/// Typed field writers registered by runtime plugins. Writers borrow existing track values.
#[derive(Resource)]
pub struct PropertyAppliers(HashMap<&'static str, PropertyApplier>);

impl fmt::Debug for PropertyAppliers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PropertyAppliers")
            .field("count", &self.0.len())
            .finish()
    }
}

impl Default for PropertyAppliers {
    fn default() -> Self {
        let mut writers = Self(HashMap::new());
        writers.0.insert(
            Transform2d::COMPONENT_ID,
            PropertyApplier::Prepared {
                prepare: transform_property,
                validate: |row, path, value| {
                    validate_typed_property::<Transform2d>(
                        transform_field(path, value)?.is_some(),
                        || {
                            // Both source types require a transform when inserted by Bevy.
                            row.get::<Transform2d>().is_some()
                                || row.get::<Camera2dSource>().is_some()
                                || row.get::<TilemapSource>().is_some()
                        },
                    )
                },
                read_rest: None,
                native_transform: true,
            },
        );
        writers.register_prepared(
            Visibility::COMPONENT_ID,
            visibility_property,
            |row, path, value| {
                validate_typed_property::<Visibility>(
                    visibility_field(path, value)?.is_some(),
                    || row.get::<Visibility>().is_some(),
                )
            },
        );
        writers
    }
}

impl PropertyAppliers {
    pub fn register(&mut self, component: &'static str, write: ApplyProperty) {
        self.0.insert(component, PropertyApplier::Custom(write));
    }

    /// Registers a side-effect-free preparer and a validator for a decoded scene row.
    /// The validator returns `false` for paths handled by the scene Schema.
    pub fn register_prepared(
        &mut self,
        component: &'static str,
        prepare: PrepareProperty,
        validate: ValidateProperty,
    ) {
        self.0.insert(
            component,
            PropertyApplier::Prepared {
                prepare,
                validate,
                read_rest: None,
                native_transform: false,
            },
        );
    }

    /// Registers a preparer and validator together with a reader for layered animation.
    /// The reader should handle the same runtime paths as the preparer.
    pub fn register_prepared_with_rest(
        &mut self,
        component: &'static str,
        prepare: PrepareProperty,
        validate: ValidateProperty,
        read_rest: ReadPropertyRest,
    ) {
        self.0.insert(
            component,
            PropertyApplier::Prepared {
                prepare,
                validate,
                read_rest: Some(read_rest),
                native_transform: false,
            },
        );
    }

    fn get(&self, component: &ComponentTypeId) -> Option<PropertyApplier> {
        self.0.get(component.as_str()).copied()
    }

    pub(super) fn has_transform_override(&self, component: &ComponentTypeId) -> bool {
        self.get(component).is_some_and(|applier| {
            !matches!(
                applier,
                PropertyApplier::Prepared {
                    native_transform: true,
                    ..
                }
            )
        })
    }
}

/// Component ID for runtime sprite fields supplied by the 2D renderer.
pub const SPRITE_COMPONENT_ID: &str = "nara.Sprite";

/// Validates every track target and keyframe against decoded scene rows before publishing a clip.
/// Custom `ApplyProperty` writers check their fields at runtime. Their target rows are still
/// resolved and checked here.
pub fn validate_prepared_animation(
    scene: &PreparedScene<'_>,
    owner: EntityUuid,
    clip: &PropertyAnimationClip,
    appliers: &PropertyAppliers,
) -> Result<(), PropertyAnimationError> {
    let owner = scene
        .row(owner)
        .ok_or(PropertyAnimationError::MissingTarget(owner))?;
    for track in clip.tracks() {
        let target = track
            .target_child
            .map(|authored| {
                scene
                    .row(owner.resolve_animation_target(authored))
                    .ok_or(PropertyAnimationError::MissingTarget(authored))
            })
            .transpose()?;
        let target = target.as_ref().unwrap_or(&owner);
        let validate = match appliers.get(&track.component) {
            Some(PropertyApplier::Custom(_)) => continue,
            Some(PropertyApplier::Prepared { validate, .. }) => Some(validate),
            None => None,
        };
        for keyframe in track.keyframes() {
            if let Some(validate) = validate
                && validate(target, &track.path, &keyframe.value)?
            {
                continue;
            }
            if validate_property3d(target, &track.component, &track.path, &keyframe.value)? {
                continue;
            }
            target.validate_schema_animation(&track.component, &track.path, &keyframe.value)?;
        }
    }
    Ok(())
}

fn validate_property3d(
    row: &PreparedSceneRow<'_>,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<bool, PropertyAnimationError> {
    match component.as_str() {
        Transform3d::COMPONENT_ID if let Some(field) = TransformField3d::parse(path) => {
            let transform =
                row.get::<Transform3d>()
                    .ok_or(PropertyAnimationError::MissingComponent(
                        Transform3d::COMPONENT_ID,
                    ))?;
            field.prepare(transform, path, value)?;
        }
        MorphWeights3d::COMPONENT_ID if let Some(index) = morph_weight_index(path) => {
            let morph =
                row.get::<MorphWeights3d>()
                    .ok_or(PropertyAnimationError::MissingComponent(
                        MorphWeights3d::COMPONENT_ID,
                    ))?;
            prepare_morph_weight(morph, index, path, value)?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub(super) struct PropertySample<'a, T = Option<EntityUuid>> {
    pub(super) target: T,
    pub(super) component: &'a ComponentTypeId,
    pub(super) path: &'a ComponentFieldPath,
    pub(super) value: Cow<'a, KeyframeValue>,
}

pub(super) fn apply_sample<'a>(
    world: &mut World,
    owner: Entity,
    samples: impl Iterator<Item = PropertySample<'a>>,
) -> Result<bool, PropertyAnimationError> {
    let samples: Vec<_> = samples.collect();
    let has_custom = world
        .get_resource::<PropertyAppliers>()
        .is_some_and(|appliers| {
            samples.iter().any(|sample| {
                matches!(
                    appliers.get(sample.component),
                    Some(PropertyApplier::Custom(_))
                )
            })
        });
    apply_properties(
        world,
        samples.into_iter(),
        has_custom,
        |world, target| match target {
            Some(id) => scene_target(world, owner, id).map(|(_, entity)| Some(entity)),
            None => Ok(world.get_entity(owner).ok().map(|_| owner)),
        },
    )
}

fn apply_properties<'a, T: Copy>(
    world: &mut World,
    samples: impl Iterator<Item = PropertySample<'a, T>>,
    immediate: bool,
    resolve_target: impl Fn(&World, T) -> Result<Option<Entity>, PropertyAnimationError>,
) -> Result<bool, PropertyAnimationError> {
    if !immediate {
        let Some(writes) = stage_properties(world, samples, resolve_target, |_| false)? else {
            return Ok(false);
        };
        for write in writes {
            write.commit(world);
        }
        return Ok(true);
    }
    let mut staged = PropertyBatch::default();
    for sample in samples {
        let Some(target) = resolve_target(world, sample.target)? else {
            return Ok(false);
        };
        // Custom callbacks can change components and registered writers between tracks.
        let applier = world
            .get_resource::<PropertyAppliers>()
            .and_then(|appliers| appliers.get(sample.component));
        if let Some(PropertyApplier::Custom(write)) = applier {
            match write(world, target, sample.path, sample.value.as_ref())? {
                PropertyWrite::Applied => continue,
                PropertyWrite::Waiting => return Ok(false),
                PropertyWrite::Unhandled => {}
            }
        }
        if !staged.stage(world, target, &sample, applier)? {
            return Ok(false);
        }
        staged.commit_and_clear(world);
    }
    Ok(true)
}

pub(super) fn stage_properties<'a, T: Copy>(
    world: &World,
    samples: impl Iterator<Item = PropertySample<'a, T>>,
    resolve_target: impl Fn(&World, T) -> Result<Option<Entity>, PropertyAnimationError>,
    mut skip_waiting: impl FnMut(T) -> bool,
) -> Result<Option<Vec<CommitProperty>>, PropertyAnimationError> {
    let mut staged = PropertyBatch::default();
    let appliers = world.get_resource::<PropertyAppliers>();
    for sample in samples {
        let Some(target) = resolve_target(world, sample.target)? else {
            return Ok(None);
        };
        let applier = appliers.and_then(|appliers| appliers.get(sample.component));
        if matches!(applier, Some(PropertyApplier::Custom(_))) {
            return Err(PropertyAnimationError::UnpreparedBlendApplier(
                sample.component.clone(),
            ));
        }
        if !staged.stage(world, target, &sample, applier)? && !skip_waiting(sample.target) {
            return Ok(None);
        }
    }
    Ok(Some(staged.into_writes()))
}

fn prepare_schema_property<T>(
    world: &World,
    entity: Entity,
    sample: &PropertySample<'_, T>,
    staged: &mut Option<ComponentValue>,
) -> Result<PreparedPropertyWrite, PropertyAnimationError> {
    let prepare = world
        .get_resource::<SceneRegistry>()
        .and_then(|registry| registry.property_applier(sample.component))
        .or_else(|| match sample.component.as_str() {
            Transform3d::COMPONENT_ID => Some(prepare_schema_field::<Transform3d>),
            MorphWeights3d::COMPONENT_ID => Some(prepare_schema_field::<MorphWeights3d>),
            _ => None,
        })
        .ok_or_else(|| PropertyAnimationError::MissingApplier(sample.component.clone()))?;
    prepare(world, entity, sample.path, sample.value.as_ref(), staged)
}

pub(crate) type PrepareSchemaProperty = fn(
    &World,
    Entity,
    &ComponentFieldPath,
    &KeyframeValue,
    &mut Option<ComponentValue>,
)
    -> Result<PreparedPropertyWrite, PropertyAnimationError>;

pub(crate) fn prepare_schema_field<T: Schema>(
    world: &World,
    entity: Entity,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
    staged: &mut Option<ComponentValue>,
) -> Result<PreparedPropertyWrite, PropertyAnimationError> {
    let component = world
        .get::<T>(entity)
        .ok_or(PropertyAnimationError::MissingComponent(T::COMPONENT_ID))?;
    let schema = T::type_schema()?;
    let value = schema_value(component, &schema, path, value)?;
    let Some(write) = component.prepare_field_write(path, value, &schema, staged)? else {
        return Ok(PreparedPropertyWrite::Unchanged);
    };
    Ok(PreparedPropertyWrite::Ready(Box::new(move |world| {
        if T::Mutability::MUTABLE {
            if let Ok(mut entity) = world.get_entity_mut(entity) {
                // SAFETY: this branch is only used for a mutable Bevy component.
                if let Some(mut component) = unsafe { entity.get_mut_assume_mutable::<T>() } {
                    write(&mut component);
                }
            }
        } else {
            let _ = world.modify_component(entity, write);
        }
    })))
}

/// Checks one keyframe using the registered Schema and native field codec.
pub fn validate_schema_keyframe<T: Schema>(
    component: &T,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<(), PropertyAnimationError> {
    let schema = T::type_schema()?;
    let value = schema_value(component, &schema, path, value)?;
    let _ = component.prepare_field_write(path, value, &schema, &mut None)?;
    Ok(())
}

fn schema_value<T: Schema>(
    component: &T,
    schema: &nara_reflect::TypeSchema,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<ComponentValue, PropertyAnimationError> {
    let field = schema
        .fields()
        .iter()
        .find(|field| path.segments().starts_with(field.path().segments()))
        .ok_or_else(|| ComponentCodecError::missing_field(path.to_string()))?;
    if field.is_read_only() {
        return Err(ComponentCodecError::ReadOnlyField {
            field: field.path().to_string(),
        }
        .into());
    }
    if let KeyframeValue::I64(value) = value {
        let relative = &path.segments()[field.path().segments().len()..];
        let kind = leaf_value_kind(field.shape(), relative);
        if kind == Some(ComponentValueKind::U64)
            || kind.is_none() && matches!(component.get_field(path), Ok(ComponentValue::U64(_)))
        {
            let value = u64::try_from(*value)
                .map_err(|_| PropertyAnimationError::WrongValue(path.clone()))?;
            return Ok(ComponentValue::U64(value));
        }
    }
    Ok(match value {
        KeyframeValue::F32(value) => value.encode(),
        KeyframeValue::Vec2(value) => value.encode(),
        KeyframeValue::Vec3(value) => value.encode(),
        KeyframeValue::Vec4(value) => value.encode(),
        KeyframeValue::Quat(value) => value.encode(),
        KeyframeValue::Color(value) => value.encode(),
        KeyframeValue::Bool(value) => value.encode(),
        KeyframeValue::I64(value) => value.encode(),
        KeyframeValue::String(value) => value.encode(),
    }?)
}

fn leaf_value_kind(
    shape: &ComponentValueShape,
    path: &[ComponentFieldPathSegment],
) -> Option<ComponentValueKind> {
    use ComponentFieldPathSegment::{Field, Index};
    use ComponentValueShape::{KeyedList, List, Map, Optional, Record};
    match (shape, path) {
        (shape, []) => Some(shape.value_kind()),
        (Optional { value }, path) => leaf_value_kind(value, path),
        (Record { members }, [Field(name), rest @ ..]) => leaf_value_kind(
            &members.iter().find(|member| member.name == *name)?.shape,
            rest,
        ),
        (List { item } | KeyedList { item, .. }, [Index(_), rest @ ..]) => {
            leaf_value_kind(item, rest)
        }
        (Map { value }, [Field(_), rest @ ..]) => leaf_value_kind(value, rest),
        (shape, [Index(_)]) => match shape.value_kind() {
            ComponentValueKind::PackedU16
            | ComponentValueKind::PackedU32
            | ComponentValueKind::Bytes => Some(ComponentValueKind::U64),
            _ => None,
        },
        _ => None,
    }
}

fn validate_typed_property<T: Schema>(
    handled: bool,
    present: impl FnOnce() -> bool,
) -> Result<bool, PropertyAnimationError> {
    if handled && !present() {
        return Err(PropertyAnimationError::MissingComponent(T::COMPONENT_ID));
    }
    Ok(handled)
}

enum TransformField {
    Translation(Vec2),
    TranslationX(f32),
    TranslationY(f32),
    Rotation(f32),
    Scale(Vec2),
    ScaleX(f32),
    ScaleY(f32),
    Z(f32),
}

fn transform_field(
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<Option<TransformField>, PropertyAnimationError> {
    use ComponentFieldPathSegment::Field;
    let [Field(field), rest @ ..] = path.segments() else {
        return Ok(None);
    };
    let property = match (field.as_str(), rest, value) {
        ("translation", [], KeyframeValue::Vec2(value)) => TransformField::Translation(*value),
        ("rotation", [], KeyframeValue::F32(value)) => TransformField::Rotation(*value),
        ("scale", [], KeyframeValue::Vec2(value)) => TransformField::Scale(*value),
        ("z", [], KeyframeValue::F32(value)) => TransformField::Z(*value),
        (field @ ("translation" | "scale"), [Field(axis)], KeyframeValue::F32(value)) => {
            match (field, axis.as_str()) {
                ("translation", "x") => TransformField::TranslationX(*value),
                ("translation", "y") => TransformField::TranslationY(*value),
                ("scale", "x") => TransformField::ScaleX(*value),
                ("scale", "y") => TransformField::ScaleY(*value),
                _ => return Err(PropertyAnimationError::WrongValue(path.clone())),
            }
        }
        ("translation" | "rotation" | "scale" | "z", _, _) => {
            return Err(PropertyAnimationError::WrongValue(path.clone()));
        }
        _ => return Ok(None),
    };
    Ok(Some(property))
}

fn transform_property(
    world: &World,
    entity: Entity,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<PreparedPropertyWrite, PropertyAnimationError> {
    let Some(field) = transform_field(path, value)? else {
        return Ok(PreparedPropertyWrite::Unhandled);
    };
    if world.get::<Transform2d>(entity).is_none() {
        return Err(PropertyAnimationError::MissingComponent(
            Transform2d::COMPONENT_ID,
        ));
    }
    Ok(PreparedPropertyWrite::Ready(Box::new(move |world| {
        if let Some(mut transform) = world.get_mut::<Transform2d>(entity) {
            let mut next = *transform;
            match field {
                TransformField::Translation(value) => next.translation = value,
                TransformField::TranslationX(value) => next.translation.x = value,
                TransformField::TranslationY(value) => next.translation.y = value,
                TransformField::Rotation(value) => next.rotation = value,
                TransformField::Scale(value) => next.scale = value,
                TransformField::ScaleX(value) => next.scale.x = value,
                TransformField::ScaleY(value) => next.scale.y = value,
                TransformField::Z(value) => next.z = value,
            }
            transform.set_if_neq(next);
        }
    })))
}

fn visibility_field(
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<Option<Visibility>, PropertyAnimationError> {
    let [ComponentFieldPathSegment::Field(field), rest @ ..] = path.segments() else {
        return Ok(None);
    };
    if field != "mode" {
        return Ok(None);
    }
    if !rest.is_empty() {
        return Err(PropertyAnimationError::WrongValue(path.clone()));
    }
    let KeyframeValue::String(mode) = value else {
        return Err(PropertyAnimationError::WrongValue(path.clone()));
    };
    let next = match mode.as_str() {
        "inherited" => Visibility::Inherited,
        "visible" => Visibility::Visible,
        "hidden" => Visibility::Hidden,
        _ => return Err(PropertyAnimationError::WrongValue(path.clone())),
    };
    Ok(Some(next))
}

fn visibility_property(
    world: &World,
    entity: Entity,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<PreparedPropertyWrite, PropertyAnimationError> {
    let Some(next) = visibility_field(path, value)? else {
        return Ok(PreparedPropertyWrite::Unhandled);
    };
    if world.get::<Visibility>(entity).is_none() {
        return Err(PropertyAnimationError::MissingComponent(
            Visibility::COMPONENT_ID,
        ));
    }
    Ok(PreparedPropertyWrite::Ready(Box::new(move |world| {
        if let Some(mut visibility) = world.get_mut::<Visibility>(entity) {
            visibility.set_if_neq(next);
        }
    })))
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
        let target = world
            .get::<AnimationTargetScope>(entity)
            .map_or(authored, |scope| scope.resolve(authored));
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

fn write_markers(
    events: &mut Messages<PropertyAnimationEvent>,
    entity: Entity,
    clip_handle: Handle<PropertyAnimationClip>,
    clip: &PropertyAnimationClip,
    first: bool,
    before: Duration,
    after: Duration,
) {
    visit_markers(clip, clip.mode(), first, before, after, |_, marker| {
        events.write(PropertyAnimationEvent::Marker {
            entity,
            clip: clip_handle,
            name: marker.name.clone(),
        });
    });
}

pub(super) fn visit_markers(
    clip: &PropertyAnimationClip,
    mode: PropertyPlaybackMode,
    first: bool,
    before: Duration,
    after: Duration,
    mut visit: impl FnMut(u128, &PropertyMarker),
) {
    let mut budget = MarkerBudget::new(MARKER_LIMIT_PER_TICK, MARKER_LIMIT_PER_TICK);
    scan_markers(
        clip,
        mode,
        first,
        before,
        after,
        &mut budget,
        |offset, marker| {
            visit(offset, marker);
            ControlFlow::Continue(true)
        },
    );
}

/// Bounds accepted events and crossed marker candidates independently across scans.
pub(super) struct MarkerBudget {
    emissions_left: usize,
    scans_left: usize,
}

impl MarkerBudget {
    pub(super) const fn new(emissions: usize, scans: usize) -> Self {
        Self {
            emissions_left: emissions,
            scans_left: scans,
        }
    }

    fn available(&self) -> bool {
        self.emissions_left != 0 && self.scans_left != 0
    }
}

/// Visits crossed markers in clip traversal order. The visitor counts an emission or stops.
pub(super) fn scan_markers(
    clip: &PropertyAnimationClip,
    mode: PropertyPlaybackMode,
    first: bool,
    before: Duration,
    after: Duration,
    budget: &mut MarkerBudget,
    mut visit: impl FnMut(u128, &PropertyMarker) -> ControlFlow<(), bool>,
) {
    let markers = clip.markers();
    if markers.is_empty() || !budget.available() {
        return;
    }
    let from = before.as_nanos();
    let to = after.as_nanos();
    let end = clip.duration().as_nanos();
    let cycle = if mode == PropertyPlaybackMode::PingPong {
        end * 2
    } else {
        end
    };
    let (first_cycle, final_cycle) = if cycle != 0 && mode != PropertyPlaybackMode::Once {
        // A marker at a looping clip's end belongs to the preceding cycle.
        (from.saturating_sub(1) / cycle, to / cycle)
    } else {
        (0, 0)
    };
    let crosses_start = |offset| offset > from || first && offset == 0;
    let mut scan = |offset, marker: &PropertyMarker| {
        budget.scans_left -= 1;
        let ControlFlow::Continue(emitted) = visit(offset, marker) else {
            return false;
        };
        budget.emissions_left -= usize::from(emitted);
        budget.available()
    };
    for index in first_cycle..=final_cycle {
        let start = index * cycle;
        let forward = |marker: &PropertyMarker| start + marker.time.as_nanos();
        let lower = markers.partition_point(|marker| !crosses_start(forward(marker)));
        for marker in &markers[lower..] {
            let offset = forward(marker);
            if offset > to {
                break;
            }
            if !scan(offset, marker) {
                return;
            }
        }
        if mode == PropertyPlaybackMode::PingPong {
            let interior_start = markers.partition_point(|marker| marker.time.is_zero());
            let interior_end = markers.partition_point(|marker| marker.time < clip.duration());
            let interior = &markers[interior_start..interior_end];
            let backward = |marker: &PropertyMarker| start + cycle - marker.time.as_nanos();
            let upper = interior.partition_point(|marker| crosses_start(backward(marker)));
            for marker in interior[..upper].iter().rev() {
                let offset = backward(marker);
                if offset > to {
                    break;
                }
                if !scan(offset, marker) {
                    return;
                }
            }
        }
    }
}
