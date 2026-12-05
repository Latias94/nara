use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Excluded, Included, Unbounded},
};

use bevy_ecs::{
    entity::EntityHashSet,
    entity_disabling::Disabled,
    hierarchy::{ChildOf, Children},
    prelude::{Component, Entity, Message, Messages, Mut, Resource, World},
    query::Allow,
    world::WorldId,
};
use nara_asset::{
    AssetError, AssetHandleId, AssetLoadError, AssetProductRef, AssetServer, AssetSlotRevision,
    AssetStates, Assets, Handle, LoadState, NpakEntryKind, RuntimeAssetSource,
    is_runtime_asset_resident, load_asset_sync, load_product_dependency_sync,
    tilemap::TileSetAsset,
};
use nara_core::{AssetId, EntityUuid};
use thiserror::Error;

use crate::{
    components::TilemapSourceError,
    cooked::{
        CookedScene, CookedSceneError, PreparedScene, SkippedComponent, UnknownComponentPolicy,
    },
};

use super::{SceneAsset, SceneAssetError, SceneDependencyValidators, SceneRegistry};

/// An instance identifier scoped to the current world. Persist only the authored UUIDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct SceneInstanceId(u64);

impl SceneInstanceId {
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Constructs a candidate instance ID to resolve in the receiving world.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

/// A live entity address valid only in the originating world or bridge session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(deny_unknown_fields)
)]
pub struct LiveEntityAddress {
    pub instance: SceneInstanceId,
    pub entity: EntityUuid,
}

/// Identifies an entity owned by a loaded scene, including its true ECS roots.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct SceneMember(pub SceneInstanceId);

#[derive(Component)]
struct SceneEntityIdentity(LiveEntityAddress);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneLoadState {
    LoadingScene,
    LoadingDependencies { loaded: usize, total: usize },
    Ready,
    Failed(String),
}

/// Identifies one preload request before it is consumed by an activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScenePreloadId(u64);

/// Asset preparation progress reported after each scene update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneLoadProgress {
    LoadingScene,
    LoadingDependencies {
        loaded: usize,
        total: usize,
    },
    /// The scene and its dependencies are resident. Activation still validates native components.
    Ready,
    /// The asset mount or scene revision changed, or a ready dependency lost residency.
    Stale,
    Failed(String),
}

impl SceneLoadProgress {
    fn from_load_state(state: SceneLoadState) -> Self {
        match state {
            SceneLoadState::LoadingScene => Self::LoadingScene,
            SceneLoadState::LoadingDependencies { loaded, total } => {
                Self::LoadingDependencies { loaded, total }
            }
            SceneLoadState::Ready => Self::Ready,
            SceneLoadState::Failed(message) => Self::Failed(message),
        }
    }
}

#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub enum SceneEvent {
    Ready {
        instance: SceneInstanceId,
        scene_id: AssetId,
    },
    Unloaded {
        instance: SceneInstanceId,
        scene_id: AssetId,
    },
    Failed {
        instance: SceneInstanceId,
        scene_id: AssetId,
        message: String,
    },
}

#[derive(Debug, Error)]
pub enum SceneError {
    #[error("install ScenePlugin before loading scenes")]
    MissingPlugin,
    #[error(transparent)]
    Asset(#[from] AssetLoadError),
    #[error(transparent)]
    Request(#[from] AssetError),
    #[error(transparent)]
    Source(#[from] SceneAssetError),
    #[error(transparent)]
    Cooked(#[from] CookedSceneError),
    #[error(transparent)]
    App(#[from] nara_app::PluginError),
    #[error(transparent)]
    Registration(#[from] nara_reflect::SchemaRegistrationError),
    #[error("scene asset or dependency '{reference}' failed: {message}")]
    LoadFailed {
        reference: AssetProductRef,
        message: String,
    },
    #[error("scene '{scene_id}' dependency '{reference}' is no longer resident")]
    DependencyNotResident {
        scene_id: AssetId,
        reference: AssetProductRef,
    },
    #[error(
        "scene '{scene_id}' entity {entity} SpriteSource.{field} refers to asset '{id}' of kind {actual:?}, expected {expected:?}"
    )]
    SpriteAssetKindMismatch {
        scene_id: AssetId,
        entity: EntityUuid,
        field: &'static str,
        id: AssetId,
        expected: NpakEntryKind,
        actual: NpakEntryKind,
    },
    #[error(
        "scene '{scene_id}' entity {entity} AudioClipSource.clip refers to asset '{id}' of kind {actual:?}, expected Audio"
    )]
    AudioClipAssetKindMismatch {
        scene_id: AssetId,
        entity: EntityUuid,
        id: AssetId,
        actual: NpakEntryKind,
    },
    #[error(
        "scene '{scene_id}' entity {entity} TilemapSource.tileset refers to '{id}' of kind {actual:?}, expected TileSet"
    )]
    TileSetAssetKindMismatch {
        scene_id: AssetId,
        entity: EntityUuid,
        id: AssetId,
        actual: NpakEntryKind,
    },
    #[error(
        "scene '{scene_id}' entity {entity} {component} refers to '{id}' of kind {actual:?}, expected {expected:?}"
    )]
    AnimationAssetKindMismatch {
        scene_id: AssetId,
        entity: EntityUuid,
        component: &'static str,
        id: AssetId,
        expected: NpakEntryKind,
        actual: NpakEntryKind,
    },
    #[error(
        "scene '{scene_id}' entity {entity} {field} refers to '{reference}' of kind {actual:?}, expected {expected:?}"
    )]
    Scene3dAssetKindMismatch {
        scene_id: AssetId,
        entity: EntityUuid,
        field: &'static str,
        reference: AssetProductRef,
        expected: NpakEntryKind,
        actual: NpakEntryKind,
    },
    #[error("scene '{scene_id}' has an invalid tilemap on {entity}: {source}")]
    Tilemap {
        scene_id: AssetId,
        entity: EntityUuid,
        #[source]
        source: TilemapSourceError,
    },
    #[error("scene '{scene_id}' failed dependency validation: {message}")]
    DependencyValidationFailed { scene_id: AssetId, message: String },
    #[error("scene '{scene_id}' failed application validation: {message}")]
    ValidationFailed { scene_id: AssetId, message: String },
    #[error("scene '{scene_id}' was cancelled during activation")]
    ActivationCancelled { scene_id: AssetId },
    #[error("scene preload {preload:?} is unknown, cancelled, or already consumed")]
    UnknownPreload { preload: ScenePreloadId },
    #[error("scene preload {preload:?} is still loading")]
    PreloadNotReady { preload: ScenePreloadId },
    #[error("preload for scene '{scene_id}' is stale")]
    PreloadStale { scene_id: AssetId },
    #[error("preload for scene '{scene_id}' failed: {message}")]
    PreloadFailed { scene_id: AssetId, message: String },
}

type SceneValidator = Box<dyn FnOnce(&PreparedScene<'_>) -> Result<(), String> + Send + Sync>;

#[derive(Default)]
struct PendingScene {
    scene: Option<Handle<SceneAsset>>,
    prepared: Option<(SceneAsset, Vec<(AssetProductRef, AssetHandleId)>)>,
    preload_source: Option<RuntimeAssetSource>,
    preload: Option<PreloadStamp>,
    validate: Option<SceneValidator>,
}

struct PreloadStamp {
    source_generation: u64,
    scene_revision: Option<AssetSlotRevision>,
}

struct Preload {
    scene_id: AssetId,
    progress: SceneLoadProgress,
    request: Option<PendingScene>,
}

impl Preload {
    fn advance(&mut self, world: &mut World, source_generation: u64) {
        let Some(request) = &mut self.request else {
            return;
        };
        request.preload.get_or_insert(PreloadStamp {
            source_generation,
            scene_revision: None,
        });
        let result = if self.progress == SceneLoadProgress::Ready {
            request
                .ready_preload(world, self.scene_id)
                .map(|_| SceneLoadState::Ready)
        } else {
            request
                .advance(world, self.scene_id)
                .map(|progress| match progress {
                    Progress::Loading(state) => state,
                    Progress::Ready(_) => SceneLoadState::Ready,
                })
        };
        self.progress = match result {
            Ok(state) => SceneLoadProgress::from_load_state(state),
            Err(error) => {
                self.request = None;
                match error {
                    SceneError::PreloadStale { .. } => SceneLoadProgress::Stale,
                    error => SceneLoadProgress::Failed(error.to_string()),
                }
            }
        };
    }
}

struct Instance {
    scene_id: AssetId,
    state: SceneLoadState,
    entities: BTreeMap<EntityUuid, Entity>,
}

/// Loads independent instances and manages one main scene. A switch commits after the new scene's
/// dependencies and native component codecs have passed validation.
#[derive(Default, Resource)]
pub struct SceneManager {
    next: u64,
    world: Option<WorldId>,
    world_revision: u64,
    instances: BTreeMap<SceneInstanceId, Instance>,
    pending: BTreeMap<SceneInstanceId, PendingScene>,
    preloads: BTreeMap<ScenePreloadId, Preload>,
    unload: BTreeSet<SceneInstanceId>,
    main: Option<SceneInstanceId>,
    switching: Option<SceneInstanceId>,
}

impl SceneManager {
    /// Queues an additive scene instance to activate as soon as its assets pass validation.
    pub fn load_scene(&mut self, scene_id: AssetId) -> SceneInstanceId {
        let instance = self.reserve_instance(scene_id);
        self.pending.insert(instance, PendingScene::default());
        instance
    }

    /// Queues asset preparation against the mount in use when the scene update starts the request.
    /// An explicit activation is required to create an instance.
    #[must_use]
    pub fn preload_scene(&mut self, scene_id: AssetId) -> ScenePreloadId {
        let preload = ScenePreloadId(self.next_id());
        self.preloads.insert(
            preload,
            Preload {
                scene_id,
                progress: SceneLoadProgress::LoadingScene,
                request: Some(PendingScene::default()),
            },
        );
        preload
    }

    /// Reports the last observed progress. Failed and stale requests can be removed with
    /// [`Self::cancel_preload`].
    #[must_use]
    pub fn preload_progress(&self, preload: ScenePreloadId) -> Option<&SceneLoadProgress> {
        self.preloads.get(&preload).map(|entry| &entry.progress)
    }

    /// Removes the preload request. Asset loads already submitted to `AssetServer` may be shared
    /// by other callers and can still publish.
    pub fn cancel_preload(&mut self, preload: ScenePreloadId) -> bool {
        self.preloads.remove(&preload).is_some()
    }

    /// Consumes a ready preload and queues an additive instance for the next scene update.
    /// The scene update rechecks the preload and runs activation validation. Track the instance
    /// with [`Self::state`] and unload it with [`Self::despawn_scene`].
    pub fn add_preloaded_scene(
        &mut self,
        preload: ScenePreloadId,
    ) -> Result<SceneInstanceId, SceneError> {
        self.queue_preloaded(preload, false, None)
    }

    /// Consumes a ready preload and queues a replacement for the main scene. Like
    /// [`Self::switch_scene`], this preserves the current main scene until validation succeeds.
    /// Reports activation failures through the returned instance's [`Self::state`].
    pub fn switch_to_preloaded_scene(
        &mut self,
        preload: ScenePreloadId,
    ) -> Result<SceneInstanceId, SceneError> {
        self.queue_preloaded(preload, true, None)
    }

    /// Runs application validation on a preloaded replacement before committing the switch.
    pub fn switch_to_preloaded_scene_validated(
        &mut self,
        preload: ScenePreloadId,
        validate: impl FnOnce(&PreparedScene<'_>) -> Result<(), String> + Send + Sync + 'static,
    ) -> Result<SceneInstanceId, SceneError> {
        self.queue_preloaded(preload, true, Some(Box::new(validate)))
    }

    /// Replaces the main scene after the new scene is ready. A later request supersedes an earlier
    /// switch that is still pending.
    pub fn switch_scene(&mut self, scene_id: AssetId) -> SceneInstanceId {
        self.queue_switch(scene_id, None)
    }

    /// Runs application validation after the scene's dependencies, codecs, and asset kinds have
    /// passed validation. A rejection fails the pending instance and preserves the main scene.
    pub fn switch_scene_validated(
        &mut self,
        scene_id: AssetId,
        validate: impl FnOnce(&PreparedScene<'_>) -> Result<(), String> + Send + Sync + 'static,
    ) -> SceneInstanceId {
        self.queue_switch(scene_id, Some(Box::new(validate)))
    }

    fn queue_switch(
        &mut self,
        scene_id: AssetId,
        validate: Option<SceneValidator>,
    ) -> SceneInstanceId {
        let instance = self.reserve_instance(scene_id);
        self.pending.insert(
            instance,
            PendingScene {
                validate,
                ..PendingScene::default()
            },
        );
        self.begin_switch(instance);
        instance
    }

    fn queue_preloaded(
        &mut self,
        preload: ScenePreloadId,
        switch: bool,
        validate: Option<SceneValidator>,
    ) -> Result<SceneInstanceId, SceneError> {
        let entry = self
            .preloads
            .get_mut(&preload)
            .ok_or(SceneError::UnknownPreload { preload })?;
        let scene_id = entry.scene_id;
        match &entry.progress {
            SceneLoadProgress::Ready => {}
            SceneLoadProgress::Stale => return Err(SceneError::PreloadStale { scene_id }),
            SceneLoadProgress::Failed(message) => {
                return Err(SceneError::PreloadFailed {
                    scene_id,
                    message: message.clone(),
                });
            }
            SceneLoadProgress::LoadingScene | SceneLoadProgress::LoadingDependencies { .. } => {
                return Err(SceneError::PreloadNotReady { preload });
            }
        }
        let mut request = entry
            .request
            .take()
            .ok_or(SceneError::PreloadNotReady { preload })?;
        self.preloads.remove(&preload);
        let instance = self.reserve_instance(scene_id);
        request.validate = validate;
        self.pending.insert(instance, request);
        if switch {
            self.begin_switch(instance);
        }
        Ok(instance)
    }

    fn next_id(&mut self) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.next
    }

    fn reserve_instance(&mut self, scene_id: AssetId) -> SceneInstanceId {
        let instance = SceneInstanceId(self.next_id());
        self.instances.insert(
            instance,
            Instance {
                scene_id,
                state: SceneLoadState::LoadingScene,
                entities: BTreeMap::new(),
            },
        );
        instance
    }

    fn begin_switch(&mut self, instance: SceneInstanceId) {
        if let Some(previous) = self.switching.replace(instance) {
            self.despawn_scene(previous);
        }
    }

    pub fn despawn_scene(&mut self, instance: SceneInstanceId) {
        if self.instances.contains_key(&instance) {
            self.unload.insert(instance);
        }
    }

    #[must_use]
    pub fn state(&self, instance: SceneInstanceId) -> Option<&SceneLoadState> {
        self.instances.get(&instance).map(|entry| &entry.state)
    }

    #[must_use]
    pub const fn main_instance(&self) -> Option<SceneInstanceId> {
        self.main
    }

    /// Changes when a scene activation or unload commits.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.world_revision
    }

    /// Enumerates active instances in ascending instance ID order.
    pub fn ready_instances(&self) -> impl Iterator<Item = (SceneInstanceId, AssetId)> + '_ {
        self.instances.iter().filter_map(|(&instance, entry)| {
            (entry.state == SceneLoadState::Ready).then_some((instance, entry.scene_id))
        })
    }

    #[must_use]
    pub fn resolve_live_entity(&self, world: &World, address: LiveEntityAddress) -> Option<Entity> {
        if self.world != Some(world.id()) {
            return None;
        }
        let &entity = self.entities(address.instance)?.get(&address.entity)?;
        has_live_identity(world, address, entity).then_some(entity)
    }

    pub(super) fn live_entities_after<'a>(
        &'a self,
        world: &'a World,
        instance: Option<SceneInstanceId>,
        after: Option<LiveEntityAddress>,
    ) -> impl Iterator<Item = (LiveEntityAddress, Entity)> + 'a {
        let first = instance.max(after.map(|cursor| cursor.instance));
        let last = instance.map_or(Unbounded, Included);
        let in_range = instance.is_none_or(|instance| first <= Some(instance));
        let instances = (self.world == Some(world.id()) && in_range).then(|| {
            self.instances
                .range((first.map_or(Unbounded, Included), last))
        });
        instances
            .into_iter()
            .flatten()
            .filter(|(_, entry)| entry.state == SceneLoadState::Ready)
            .flat_map(move |(&instance, entry)| {
                let lower = after
                    .filter(|cursor| cursor.instance == instance)
                    .map_or(Unbounded, |cursor| Excluded(cursor.entity));
                entry
                    .entities
                    .range((lower, Unbounded))
                    .filter_map(move |(&uuid, &entity)| {
                        let address = LiveEntityAddress {
                            instance,
                            entity: uuid,
                        };
                        has_live_identity(world, address, entity).then_some((address, entity))
                    })
            })
    }

    #[must_use]
    pub fn address_of(&self, world: &World, entity: Entity) -> Option<LiveEntityAddress> {
        let address = world.get::<SceneEntityIdentity>(entity)?.0;
        (self.resolve_live_entity(world, address) == Some(entity)).then_some(address)
    }

    /// Returns the scene's initial entity mapping after it reaches `Ready`.
    #[must_use]
    pub fn entities(&self, instance: SceneInstanceId) -> Option<&BTreeMap<EntityUuid, Entity>> {
        let entry = self.instances.get(&instance)?;
        (entry.state == SceneLoadState::Ready).then_some(&entry.entities)
    }
}

fn has_live_identity(world: &World, address: LiveEntityAddress, entity: Entity) -> bool {
    world.get_entity(entity).is_ok_and(|entry| {
        entry.get::<SceneMember>() == Some(&SceneMember(address.instance))
            && entry
                .get::<SceneEntityIdentity>()
                .is_some_and(|identity| identity.0 == address)
    })
}

/// Immediately loads and activates an entry scene during app setup. A validation or loading error
/// preserves the main scene and any pending switch.
pub fn switch_scene_sync(
    world: &mut World,
    scene_id: AssetId,
) -> Result<SceneInstanceId, SceneError> {
    require_plugin(world)?;
    let handle = load_asset_sync::<SceneAsset>(world, scene_id)?;
    let asset = resident_scene(world, scene_id, handle)?;
    switch_scene_asset_sync(world, scene_id, &asset)
}

/// Immediately activates a prepared scene, such as a supervised editor snapshot. Dependencies
/// still use the configured asset source and the same typed loaders as an asynchronous switch.
/// A validation or loading error preserves the main scene and any pending switch.
pub fn switch_scene_asset_sync(
    world: &mut World,
    scene_id: AssetId,
    asset: &SceneAsset,
) -> Result<SceneInstanceId, SceneError> {
    switch_scene_asset_sync_with_options(world, scene_id, asset, SceneSpawnOptions::default())
        .map(|outcome| outcome.instance)
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SceneSpawnOptions {
    pub unknown_components: UnknownComponentPolicy,
    /// Preview hosts may lack loaders for products used only by game systems.
    pub skip_unregistered_dependencies: bool,
}

/// Options for additive prefab-style scene instantiation without replacing the main scene.
#[derive(Debug, Default, Clone, Copy)]
pub struct SceneInstantiateOptions {
    /// Optional parent entity attached to every top-level root entity in the instantiated scene.
    pub parent: Option<Entity>,
    /// Optional 2D root transform composed onto top-level roots.
    pub transform_2d: Option<crate::spatial::Transform2d>,
    /// Optional 3D root transform composed onto top-level roots.
    pub transform_3d: Option<crate::spatial::Transform3d>,
    pub unknown_components: UnknownComponentPolicy,
    pub skip_unregistered_dependencies: bool,
}

impl SceneInstantiateOptions {
    #[must_use]
    pub const fn with_parent(mut self, parent: Entity) -> Self {
        self.parent = Some(parent);
        self
    }

    #[must_use]
    pub const fn with_transform_2d(mut self, transform: crate::spatial::Transform2d) -> Self {
        self.transform_2d = Some(transform);
        self
    }

    #[must_use]
    pub const fn with_transform_3d(mut self, transform: crate::spatial::Transform3d) -> Self {
        self.transform_3d = Some(transform);
        self
    }
}

#[derive(Debug)]
pub struct SceneSpawnOutcome {
    pub instance: SceneInstanceId,
    pub skipped_components: Vec<SkippedComponent>,
    pub skipped_dependencies: Vec<(AssetProductRef, NpakEntryKind)>,
}

/// Immediately loads and instantiates a scene additively (like a prefab) without unloading the
/// main scene. Top-level scene roots receive `options.parent` and root transform offsets.
pub fn instantiate_scene_sync(
    world: &mut World,
    scene_id: AssetId,
    options: SceneInstantiateOptions,
) -> Result<SceneSpawnOutcome, SceneError> {
    require_plugin(world)?;
    let handle = load_asset_sync::<SceneAsset>(world, scene_id)?;
    let asset = resident_scene(world, scene_id, handle)?;
    instantiate_scene_asset_sync(world, scene_id, &asset, options)
}

/// Immediately instantiates an already-resident [`SceneAsset`] additively without replacing the
/// main scene.
pub fn instantiate_scene_asset_sync(
    world: &mut World,
    scene_id: AssetId,
    asset: &SceneAsset,
    options: SceneInstantiateOptions,
) -> Result<SceneSpawnOutcome, SceneError> {
    require_plugin(world)?;
    let scene = CookedScene::parse(asset.bytes())?;
    let prepared = world.resource::<SceneRegistry>().prepare_with_policy(
        &scene,
        scene_id,
        world.get_resource::<RuntimeAssetSource>(),
        None,
        options.unknown_components,
    )?;
    let mut skipped_dependencies = Vec::new();
    for &reference in asset.asset_dependencies() {
        let handle = match load_product_dependency_sync(world, reference) {
            Err(AssetLoadError::Request(AssetError::MissingKindLoader(kind)))
                if options.skip_unregistered_dependencies =>
            {
                skipped_dependencies.push((reference, kind));
                continue;
            }
            result => result?,
        };
        if !is_runtime_asset_resident(world, handle) {
            return Err(SceneError::DependencyNotResident {
                scene_id,
                reference,
            });
        }
    }
    validate_resident_dependencies(world, scene_id, &prepared)?;
    if let Some(parent) = options.parent
        && world.get_entity(parent).is_err()
    {
        return Err(SceneError::ValidationFailed {
            scene_id,
            message: format!("instantiate parent entity {parent:?} does not exist"),
        });
    }
    let skipped_components = prepared.skipped_components().to_vec();
    let instance = world
        .resource_mut::<SceneManager>()
        .reserve_instance(scene_id);
    if !commit_scene(world, instance, scene_id, prepared) {
        return Err(SceneError::ActivationCancelled { scene_id });
    }
    apply_instantiate_root_overrides(world, instance, options);
    Ok(SceneSpawnOutcome {
        instance,
        skipped_components,
        skipped_dependencies,
    })
}

fn apply_instantiate_root_overrides(
    world: &mut World,
    instance: SceneInstanceId,
    options: SceneInstantiateOptions,
) {
    if options.parent.is_none() && options.transform_2d.is_none() && options.transform_3d.is_none()
    {
        return;
    }
    let Some(entities) = world
        .resource::<SceneManager>()
        .entities(instance)
        .map(|map| map.values().copied().collect::<Vec<_>>())
    else {
        return;
    };
    let roots: Vec<Entity> = entities
        .into_iter()
        .filter(|&entity| {
            world
                .get_entity(entity)
                .is_ok_and(|entry| !entry.contains::<ChildOf>())
        })
        .collect();
    let valid_parent = options
        .parent
        .filter(|&parent| world.get_entity(parent).is_ok());
    for root in roots {
        if let Some(parent) = valid_parent
            && parent != root
            && let Ok(mut entry) = world.get_entity_mut(root)
        {
            entry.insert(ChildOf(parent));
        }
        if let Some(offset_2d) = options.transform_2d
            && let Ok(mut entry) = world.get_entity_mut(root)
        {
            let combined = entry
                .get::<crate::spatial::Transform2d>()
                .copied()
                .map_or(offset_2d, |existing| offset_2d.mul_transform(existing));
            entry.insert(combined);
        }
        if let Some(offset_3d) = options.transform_3d
            && let Ok(mut entry) = world.get_entity_mut(root)
        {
            let combined = entry
                .get::<crate::spatial::Transform3d>()
                .copied()
                .map_or(offset_3d, |existing| offset_3d.mul_transform(existing));
            entry.insert(combined);
        }
    }
}

/// Synchronously activates a scene with explicit preview loading options.
pub fn switch_scene_asset_sync_with_options(
    world: &mut World,
    scene_id: AssetId,
    asset: &SceneAsset,
    options: SceneSpawnOptions,
) -> Result<SceneSpawnOutcome, SceneError> {
    require_plugin(world)?;
    let scene = CookedScene::parse(asset.bytes())?;
    let prepared = world.resource::<SceneRegistry>().prepare_with_policy(
        &scene,
        scene_id,
        world.get_resource::<RuntimeAssetSource>(),
        None,
        options.unknown_components,
    )?;
    let mut skipped_dependencies = Vec::new();
    for &reference in asset.asset_dependencies() {
        let handle = match load_product_dependency_sync(world, reference) {
            Err(AssetLoadError::Request(AssetError::MissingKindLoader(kind)))
                if options.skip_unregistered_dependencies =>
            {
                skipped_dependencies.push((reference, kind));
                continue;
            }
            result => result?,
        };
        if !is_runtime_asset_resident(world, handle) {
            return Err(SceneError::DependencyNotResident {
                scene_id,
                reference,
            });
        }
    }
    validate_resident_dependencies(world, scene_id, &prepared)?;
    let skipped_components = prepared.skipped_components().to_vec();
    // A synchronous switch enters the manager only after all fallible preparation succeeds.
    let mut manager = world.resource_mut::<SceneManager>();
    let instance = manager.reserve_instance(scene_id);
    manager.begin_switch(instance);
    if commit_scene(world, instance, scene_id, prepared) {
        Ok(SceneSpawnOutcome {
            instance,
            skipped_components,
            skipped_dependencies,
        })
    } else {
        Err(SceneError::ActivationCancelled { scene_id })
    }
}

fn require_plugin(world: &World) -> Result<(), SceneError> {
    if world.contains_resource::<SceneManager>()
        && world.contains_resource::<SceneRegistry>()
        && world.contains_resource::<Messages<SceneEvent>>()
    {
        Ok(())
    } else {
        Err(SceneError::MissingPlugin)
    }
}

pub(super) fn update_scenes(world: &mut World) {
    let retiring = std::mem::take(&mut world.resource_mut::<SceneManager>().unload);
    for instance in retiring {
        unload(world, instance);
    }
    if !world.resource::<SceneManager>().preloads.is_empty() {
        world.resource_scope(|world, mut manager: Mut<SceneManager>| {
            let source_generation = world.resource::<AssetServer>().runtime_source_generation();
            for preload in manager.preloads.values_mut() {
                preload.advance(world, source_generation);
            }
        });
    }
    let pending = std::mem::take(&mut world.resource_mut::<SceneManager>().pending);
    for (instance, mut request) in pending {
        let manager = world.resource::<SceneManager>();
        // Hooks run while earlier requests are committed and can cancel a request in this batch.
        if manager.unload.contains(&instance) {
            continue;
        }
        let Some(entry) = manager.instances.get(&instance) else {
            continue;
        };
        let scene_id = entry.scene_id;
        let progress = if request.preload.is_some() {
            request
                .ready_preload(world, scene_id)
                .map(|asset| Progress::Ready(asset.clone()))
        } else {
            request.advance(world, scene_id)
        };
        match progress {
            Ok(Progress::Loading(state)) => {
                let mut manager = world.resource_mut::<SceneManager>();
                if let Some(entry) = manager.instances.get_mut(&instance) {
                    entry.state = state;
                    manager.pending.insert(instance, request);
                }
            }
            Ok(Progress::Ready(asset)) => {
                if let Err(error) = instantiate_pending(world, instance, scene_id, &asset, request)
                {
                    fail(world, instance, scene_id, &error);
                }
            }
            Err(error) => fail(world, instance, scene_id, &error),
        }
    }
}

enum Progress {
    Loading(SceneLoadState),
    Ready(SceneAsset),
}

impl PendingScene {
    fn check_preload(&self, world: &World, scene_id: AssetId) -> Result<(), SceneError> {
        let Some(preload) = &self.preload else {
            return Ok(());
        };
        let source_generation = world.resource::<AssetServer>().runtime_source_generation();
        if source_generation != preload.source_generation
            || self
                .scene
                .zip(preload.scene_revision.as_ref())
                .is_some_and(|(handle, revision)| {
                    world.resource::<Assets<SceneAsset>>().slot_revision(handle) != *revision
                })
        {
            return Err(SceneError::PreloadStale { scene_id });
        }
        Ok(())
    }

    fn ready_preload(&self, world: &World, scene_id: AssetId) -> Result<&SceneAsset, SceneError> {
        self.check_preload(world, scene_id)?;
        self.prepared
            .as_ref()
            .filter(|(_, dependencies)| {
                dependencies
                    .iter()
                    .all(|&(_, handle)| is_runtime_asset_resident(world, handle))
            })
            .map(|(asset, _)| asset)
            .ok_or(SceneError::PreloadStale { scene_id })
    }

    fn advance(&mut self, world: &mut World, scene_id: AssetId) -> Result<Progress, SceneError> {
        self.check_preload(world, scene_id)?;
        let just_requested = self.prepared.is_none();
        let (asset, dependencies) = match &self.prepared {
            Some(prepared) => prepared,
            None => {
                let scene_requested_now = self.scene.is_none();
                let handle = match self.scene {
                    Some(handle) => handle,
                    None => *self
                        .scene
                        .insert(world.resource_mut::<AssetServer>().load_id(scene_id)?),
                };
                if !is_runtime_asset_resident(world, handle.id()) {
                    let reference = AssetProductRef::primary(scene_id);
                    if !scene_requested_now
                        && matches!(
                            load_state(world, reference, handle.id())?,
                            Some(LoadState::Loaded | LoadState::Removed)
                        )
                    {
                        return Err(SceneError::LoadFailed {
                            reference,
                            message: "the target scene is no longer resident".into(),
                        });
                    }
                    return Ok(Progress::Loading(SceneLoadState::LoadingScene));
                }
                let asset = resident_scene(world, scene_id, handle)?;
                if let Some(preload) = &mut self.preload {
                    preload.scene_revision =
                        Some(world.resource::<Assets<SceneAsset>>().slot_revision(handle));
                }
                self.preload_source = world.get_resource::<RuntimeAssetSource>().cloned();
                let mut server = world.resource_mut::<AssetServer>();
                let handles = asset
                    .asset_dependencies()
                    .iter()
                    .map(|&reference| Ok((reference, server.load_product_dependency(reference)?)))
                    .collect::<Result<Vec<_>, AssetError>>()?;
                self.prepared.insert((asset, handles))
            }
        };
        let total = dependencies.len();
        let mut loaded = 0;
        for &(reference, handle) in dependencies {
            if is_runtime_asset_resident(world, handle) {
                loaded += 1;
                continue;
            }
            match load_state(world, reference, handle)? {
                // A new request can republish an asset that was already removed.
                Some(LoadState::Loaded | LoadState::Removed) if !just_requested => {
                    return Err(SceneError::DependencyNotResident {
                        scene_id,
                        reference,
                    });
                }
                _ => {}
            }
        }
        if loaded == total {
            Ok(Progress::Ready(asset.clone()))
        } else {
            Ok(Progress::Loading(SceneLoadState::LoadingDependencies {
                loaded,
                total,
            }))
        }
    }
}

fn load_state(
    world: &World,
    reference: AssetProductRef,
    handle: AssetHandleId,
) -> Result<Option<&LoadState>, SceneError> {
    match world
        .resource::<AssetStates>()
        .state(handle)
        .map(|state| state.load_state())
    {
        Some(LoadState::Failed { message }) => Err(SceneError::LoadFailed {
            reference,
            message: message.clone(),
        }),
        state => Ok(state),
    }
}

fn resident_scene(
    world: &World,
    id: AssetId,
    handle: Handle<SceneAsset>,
) -> Result<SceneAsset, SceneError> {
    world
        .resource::<Assets<SceneAsset>>()
        .get(handle)
        .cloned()
        .ok_or_else(|| SceneError::LoadFailed {
            reference: AssetProductRef::primary(id),
            message: "the published scene is no longer resident".into(),
        })
}

fn instantiate_pending(
    world: &mut World,
    instance: SceneInstanceId,
    scene_id: AssetId,
    asset: &SceneAsset,
    request: PendingScene,
) -> Result<(), SceneError> {
    let scene = CookedScene::parse(asset.bytes())?;
    let prepared = world.resource::<SceneRegistry>().prepare(
        &scene,
        scene_id,
        world.get_resource::<RuntimeAssetSource>(),
        request.preload_source.as_ref(),
    )?;
    validate_resident_dependencies(world, scene_id, &prepared)?;
    if let Some(validate) = request.validate {
        validate(&prepared)
            .map_err(|message| SceneError::ValidationFailed { scene_id, message })?;
    }
    commit_scene(world, instance, scene_id, prepared);
    Ok(())
}

fn validate_resident_dependencies(
    world: &World,
    scene_id: AssetId,
    prepared: &PreparedScene<'_>,
) -> Result<(), SceneError> {
    for (entity, map) in prepared.tilemap_sources() {
        let reference = AssetProductRef::primary(map.tileset);
        let tileset = world
            .resource::<AssetServer>()
            .get_product_handle(reference)
            .and_then(|handle| world.resource::<Assets<TileSetAsset>>().get(handle))
            .ok_or(SceneError::DependencyNotResident {
                scene_id,
                reference,
            })?;
        map.validate_tile_indices(tileset.tiles.len())
            .map_err(|source| SceneError::Tilemap {
                scene_id,
                entity,
                source,
            })?;
    }
    if let Some(validators) = world.get_resource::<SceneDependencyValidators>() {
        for validate in &validators.0 {
            validate(world, prepared)
                .map_err(|message| SceneError::DependencyValidationFailed { scene_id, message })?;
        }
    }
    Ok(())
}

fn commit_scene(
    world: &mut World,
    instance: SceneInstanceId,
    scene_id: AssetId,
    prepared: PreparedScene<'_>,
) -> bool {
    let mut manager = world.resource_mut::<SceneManager>();
    if !manager.instances.contains_key(&instance) {
        return false;
    }
    let promote = manager.switching == Some(instance);
    if promote {
        let previous = manager.main;
        // Unload and spawn hooks can request the next switch.
        manager.switching = None;
        if let Some(previous) = previous {
            unload(world, previous);
        }
    }
    let manager = world.resource::<SceneManager>();
    if manager.unload.contains(&instance) || promote && manager.main.is_some() {
        unload(world, instance);
        return false;
    }
    if !manager.instances.contains_key(&instance) {
        return false;
    }
    let entities = prepared.spawn(world, |entity| {
        (
            SceneMember(instance),
            SceneEntityIdentity(LiveEntityAddress { instance, entity }),
        )
    });
    // Batch insertion invokes hooks but leaves their queued commands deferred.
    world.flush();
    let world_id = world.id();
    let mut manager = world.resource_mut::<SceneManager>();
    let cancelled = manager.unload.contains(&instance) || promote && manager.main.is_some();
    let Some(entry) = manager.instances.get_mut(&instance) else {
        despawn_members(world, instance);
        return false;
    };
    entry.entities = entities;
    if cancelled {
        unload(world, instance);
        return false;
    }
    entry.state = SceneLoadState::Ready;
    manager.world = Some(world_id);
    manager.world_revision = manager.world_revision.saturating_add(1);
    manager.pending.remove(&instance);
    if promote {
        manager.main = Some(instance);
    }
    emit(world, SceneEvent::Ready { instance, scene_id });
    true
}

fn fail(world: &mut World, instance: SceneInstanceId, scene_id: AssetId, error: &SceneError) {
    let message = error.to_string();
    let mut manager = world.resource_mut::<SceneManager>();
    manager.pending.remove(&instance);
    if let Some(entry) = manager.instances.get_mut(&instance) {
        entry.state = SceneLoadState::Failed(message.clone());
    }
    if manager.switching == Some(instance) {
        manager.switching = None;
    }
    emit(
        world,
        SceneEvent::Failed {
            instance,
            scene_id,
            message,
        },
    );
}

fn unload(world: &mut World, instance: SceneInstanceId) {
    let mut manager = world.resource_mut::<SceneManager>();
    manager.unload.remove(&instance);
    let Some(entry) = manager.instances.remove(&instance) else {
        return;
    };
    manager.world_revision = manager.world_revision.saturating_add(1);
    manager.pending.remove(&instance);
    if manager.main == Some(instance) {
        manager.main = None;
    }
    if manager.switching == Some(instance) {
        manager.switching = None;
    }
    if entry.state == SceneLoadState::Ready || !entry.entities.is_empty() {
        despawn_members(world, instance);
    }
    emit(
        world,
        SceneEvent::Unloaded {
            instance,
            scene_id: entry.scene_id,
        },
    );
}

fn despawn_members(world: &mut World, instance: SceneInstanceId) {
    let entities = world
        .query_filtered::<(Entity, &SceneMember), Allow<Disabled>>()
        .iter(world)
        .filter_map(|(entity, member)| (member.0 == instance).then_some(entity))
        .collect::<Vec<_>>();
    detach_other_instances(world, instance, &entities);
    for entity in entities {
        if let Ok(entity) = world.get_entity_mut(entity) {
            entity.despawn();
        }
    }
}

fn detach_other_instances(world: &mut World, instance: SceneInstanceId, entities: &[Entity]) {
    let mut visited = EntityHashSet::default();
    let mut pending = entities.to_vec();
    while let Some(entity) = pending.pop() {
        if !visited.insert(entity) {
            continue;
        }
        if world
            .get::<SceneMember>(entity)
            .is_some_and(|member| member.0 != instance)
        {
            world.entity_mut(entity).remove::<ChildOf>();
        } else if let Some(children) = world.get::<Children>(entity) {
            pending.extend(children);
        }
    }
}

fn emit(world: &mut World, event: SceneEvent) {
    world.resource_mut::<Messages<SceneEvent>>().write(event);
}
