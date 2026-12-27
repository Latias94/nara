use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Bound::{Excluded, Included, Unbounded},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use nara_asset::{
    AssetError, AssetLease, AssetLoadError, AssetPath, AssetPathError, AssetProductRef,
    AssetServer, Handle, NpakEntryKind, RuntimeAssetSource, is_runtime_asset_resident,
};
use nara_core::{AssetId, EntityUuid};
use nara_ecs::bevy_ecs::{lifecycle::HookContext, world::DeferredWorld};
use nara_ecs::{
    ChildOf, Children, Component, Entity, Message, Messages, Mut, Res, ResMut, Resource, World,
    bevy_ecs::entity::EntityHashMap, bevy_ecs::entity::EntityHashSet, bevy_ecs::world::WorldId,
};
use nara_scene_data::{AnimationTargetBindings, PersistentPlacementId, RegionId};
use thiserror::Error;

use crate::{
    WorldOriginOffset3d,
    cooked::{
        CookedScene, CookedSceneError, IncrementalPrepareStep, IncrementalScenePrepare,
        PreparedScene, SkippedComponent, UnknownComponentPolicy,
    },
    partition::{
        ChunkCoord2d, ChunkEntityPersistedState, MigratedInboundRecord, PartitionApplyContext,
        PartitionChunkLedger, PartitionEntityStateAppliers, PersistentPlacement,
        PersistentWorldMember,
    },
};

use super::{
    SceneActivationGate, SceneActivationKey, SceneAsset, SceneAssetError, SceneChunkLifecycleEvent,
    SceneChunkLifecyclePhase, ScenePrePublishContext, ScenePrePublishHooks, SceneRegistry,
    SceneWorkBudget, StepBudgetTracker,
};
pub(crate) use crate::SceneInstanceId;

mod dependencies;
mod migrate;
mod prefab;
mod preload;
mod spawn;
#[cfg(all(feature = "hot-reload", any(unix, windows)))]
pub(super) use spawn::{ReloadActivation, ReloadMode, prepare_reload_scene};
mod transition;

use dependencies::{SceneDependencies, SceneLease};
use migrate::{MigratedLeaseKey, PersistentWorldOwned};
pub use migrate::{MigrationReceipt, MigrationTarget};
use nara_asset::AssetPrefetches as Prefetches;
pub use prefab::{
    PrefabCommandsExt, PrefabInstantiateOptions, PrefabMember, PrefabOrigin,
    PrefabParentUnloadPolicy, PrefabReady, PrefabSpawnBuilder, PrefabSpawnFailed,
    PrefabSpawnOutcome, PrefabSpawnRequest, PrefabSpawnRequests, PrefabSpawnTicket,
    instantiate_prefab_asset_sync, instantiate_prefab_sync,
};
pub(crate) use preload::SceneRetryStamp;
use preload::{Preload, PreloadStamp, Progress};
pub use spawn::{
    instantiate_scene_asset_sync, instantiate_scene_sync, switch_scene_asset_sync,
    switch_scene_asset_sync_with_options, switch_scene_sync,
};
pub use transition::{
    SceneTransition, SceneTransitionClock, SceneTransitionEvent, SceneTransitionKind,
    SceneTransitionPhase, SceneTransitionRequest,
};

fn resolve_scene_path(source: &RuntimeAssetSource, path: &str) -> Result<AssetId, SceneError> {
    let path = AssetPath::new(path)?;
    if !source.supports_path_lookup() {
        return Err(SceneError::PathLookupUnsupported(path));
    }
    source
        .resolve_path(&path)
        .ok_or(SceneError::UnknownPath(path))
}

fn resolve_mounted_scene_path(world: &World, path: &str) -> Result<AssetId, SceneError> {
    spawn::require_plugin(world)?;
    let source = world
        .get_resource::<RuntimeAssetSource>()
        .ok_or(SceneError::MissingAssetSource)?;
    resolve_scene_path(source, path)
}

/// Immediately activates the scene at an asset-root-relative path in a source mount or
/// path-indexed NPAK. On segmented Web mounts without a path index, use [`switch_scene_sync`]
/// with the scene's UUID instead.
pub fn switch_scene_path_sync(
    world: &mut World,
    path: &str,
) -> Result<SceneInstanceId, SceneError> {
    let id = resolve_mounted_scene_path(world, path)?;
    switch_scene_sync(world, id)
}

/// Queues a main-scene replacement at an asset-root-relative path in a source mount or
/// path-indexed NPAK. On segmented Web mounts without a path index, use
/// [`SceneManager::switch_scene`] with the scene's UUID instead.
pub fn switch_scene_path(world: &mut World, path: &str) -> Result<SceneInstanceId, SceneError> {
    let id = resolve_mounted_scene_path(world, path)?;
    Ok(world.resource_mut::<SceneManager>().switch_scene(id))
}

/// Queues an additive scene at an asset-root-relative path in a source mount or path-indexed
/// NPAK. On segmented Web mounts without a path index, use [`SceneManager::load_scene`] with
/// the scene's UUID instead.
pub fn load_scene_path(world: &mut World, path: &str) -> Result<SceneInstanceId, SceneError> {
    let id = resolve_mounted_scene_path(world, path)?;
    Ok(world.resource_mut::<SceneManager>().load_scene(id))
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
/// Transfer ownership by inserting a replacement so lifecycle hooks update the index.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
#[component(immutable, on_insert = index_member, on_discard = unindex_member)]
pub struct SceneMember(pub SceneInstanceId);

#[derive(Resource)]
pub(super) struct SceneMemberIndex(HashMap<SceneInstanceId, EntityHashSet>);

impl nara_ecs::bevy_ecs::world::FromWorld for SceneMemberIndex {
    fn from_world(world: &mut World) -> Self {
        let mut index = Self(HashMap::new());
        // Include disabled entities, including those created before plugin installation.
        for entry in world.iter_entities() {
            if let Some(member) = entry.get::<SceneMember>() {
                index.0.entry(member.0).or_default().insert(entry.id());
            }
        }
        index
    }
}

fn index_member(mut world: DeferredWorld, ctx: HookContext) {
    let owner = world.get::<SceneMember>(ctx.entity).unwrap().0;
    if let Some(mut index) = world.get_resource_mut::<SceneMemberIndex>() {
        index.0.entry(owner).or_default().insert(ctx.entity);
    }
}

// Bevy calls discard before both replacement and removal, with the old value still present.
fn unindex_member(mut world: DeferredWorld, ctx: HookContext) {
    let owner = world.get::<SceneMember>(ctx.entity).unwrap().0;
    if let Some(mut index) = world.get_resource_mut::<SceneMemberIndex>()
        && let Some(set) = index.0.get_mut(&owner)
    {
        set.remove(&ctx.entity);
        if set.is_empty() {
            index.0.remove(&owner);
        }
    }
}

#[derive(Component)]
struct SceneEntityIdentity(LiveEntityAddress);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneLoadState {
    LoadingScene,
    LoadingDependencies {
        loaded: usize,
        total: usize,
    },
    /// Incrementally decoding columns and filtering suppressed rows off-world inside owned
    /// `PreparedScene<'static>` without spawning any ECS entities.
    Preparing {
        decoded_columns: usize,
        total_columns: usize,
        decoded_rows: usize,
        total_rows: usize,
    },
    /// Off-world preparation and validation finished; waiting for [`SceneActivationGate`]
    /// acknowledgements before atomic publish.
    PendingPublish,
    Ready,
    /// Detached from active partition indexes; awaiting retirement gate ack and bounded despawn.
    Retiring {
        remaining: usize,
        total: usize,
    },
    /// All entities finished despawning and leases have been released.
    Unloaded,
    Failed(String),
}

impl SceneLoadState {
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    #[must_use]
    pub const fn is_failed(&self) -> bool {
        matches!(self, Self::Failed(_))
    }

    #[must_use]
    pub const fn is_preparing(&self) -> bool {
        matches!(self, Self::Preparing { .. })
    }

    #[must_use]
    pub const fn is_pending_publish(&self) -> bool {
        matches!(self, Self::PendingPublish)
    }

    #[must_use]
    pub const fn is_retiring(&self) -> bool {
        matches!(self, Self::Retiring { .. })
    }

    #[must_use]
    pub const fn is_unloaded(&self) -> bool {
        matches!(self, Self::Unloaded)
    }

    /// Fraction of the scene and its required dependencies that have loaded.
    #[must_use]
    pub fn fraction(&self) -> f32 {
        match *self {
            Self::LoadingScene | Self::Retiring { .. } | Self::Unloaded | Self::Failed(_) => 0.0,
            Self::LoadingDependencies { loaded, total } => dependency_fraction(loaded, total),
            Self::Preparing {
                decoded_rows,
                total_rows,
                ..
            } => {
                if total_rows == 0 {
                    1.0
                } else {
                    (decoded_rows.min(total_rows) as f64 / total_rows as f64) as f32
                }
            }
            Self::PendingPublish | Self::Ready => 1.0,
        }
    }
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
    /// The asset mount, scene, or a prepared dependency changed.
    Stale,
    Failed(String),
}

impl SceneLoadProgress {
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// Reports a load error. An invalidated preload has the separate `Stale` state.
    #[must_use]
    pub const fn is_failed(&self) -> bool {
        matches!(self, Self::Failed(_))
    }

    /// Fraction of the scene and its required dependencies that have loaded.
    #[must_use]
    pub fn fraction(&self) -> f32 {
        match *self {
            Self::LoadingScene | Self::Stale | Self::Failed(_) => 0.0,
            Self::LoadingDependencies { loaded, total } => dependency_fraction(loaded, total),
            Self::Ready => 1.0,
        }
    }
}

fn dependency_fraction(loaded: usize, total: usize) -> f32 {
    ((loaded.min(total) as f64 + 1.0) / (total as f64 + 1.0)) as f32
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
    #[error("scene root {entity} has a non-finite or sheared transform offset")]
    InvalidTransformOffset { entity: EntityUuid },
    #[error("invalid prefab root override: {0}")]
    InvalidPrefabOverride(&'static str),
    #[error("install ScenePlugin before loading scenes")]
    MissingPlugin,
    #[error("mount a runtime asset source before loading a scene by path")]
    MissingAssetSource,
    #[error(transparent)]
    InvalidPath(#[from] AssetPathError),
    #[error("scene path '{0}' is not in the mounted asset index")]
    UnknownPath(AssetPath),
    #[error(
        "scene path '{0}' cannot be resolved because the mounted asset source has no path index; load scenes by UUID on segmented or pathless mounts"
    )]
    PathLookupUnsupported(AssetPath),
    #[error(transparent)]
    Asset(#[from] AssetLoadError),
    #[error(transparent)]
    ManagedAsset(Box<nara_asset::AssetRequestError>),
    #[error("dependency {reference} failed: {source}")]
    DependencyLoad {
        reference: AssetProductRef,
        source: std::sync::Arc<AssetLoadError>,
    },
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
    #[error("scene '{scene_id}' dependency '{reference}' changed during preparation")]
    DependencyChanged {
        scene_id: AssetId,
        reference: AssetProductRef,
    },
    #[error("dependency '{reference}' has conflicting expected kinds {first:?} and {second:?}")]
    ConflictingDependencyKinds {
        reference: AssetProductRef,
        first: NpakEntryKind,
        second: NpakEntryKind,
    },
    #[error(
        "scene '{scene_id}' entity {entity} {component}.{field} refers to '{reference}' of kind {actual:?}, expected {expected:?}"
    )]
    AssetKindMismatch {
        scene_id: AssetId,
        entity: EntityUuid,
        component: &'static str,
        field: &'static str,
        reference: Box<AssetProductRef>,
        expected: NpakEntryKind,
        actual: NpakEntryKind,
    },
    #[error("scene '{scene_id}' failed dependency validation: {message}")]
    DependencyValidationFailed { scene_id: AssetId, message: String },
    #[error("scene '{scene_id}' failed application validation: {message}")]
    ValidationFailed { scene_id: AssetId, message: String },
    #[error("parent entity {parent:?} of scene or prefab '{scene_id}' does not exist")]
    MissingParent { scene_id: AssetId, parent: Entity },
    #[error(
        "parent entity {parent:?} of scene or prefab '{scene_id}' belongs to a retiring hierarchy"
    )]
    RetiringParent { scene_id: AssetId, parent: Entity },
    #[error("prefab would reuse the UUID of a live entity: {0}")]
    PrefabUuidInUse(EntityUuid),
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
    #[error("a scene transition is already in progress")]
    TransitionInProgress,
    #[error("migration target scene instance {instance:?} is not Ready or is retiring")]
    InvalidMigrationTarget { instance: SceneInstanceId },
    #[error("migration source entity {entity:?} does not exist or is retiring")]
    MigrationSourceMissing { entity: Entity },
    #[error("migrating entity UUID {uuid} conflicts with an existing entity in {target:?}")]
    MigrationUuidConflict {
        uuid: EntityUuid,
        target: SceneInstanceId,
    },
    #[error("failed to preserve transform/origin domain during migration: {0}")]
    Reparent(#[from] crate::ReparentError),
}

type SceneValidator = Box<dyn FnOnce(&PreparedScene<'_>) -> Result<(), String> + Send + Sync>;

struct PreparedInboundSpawn {
    record: MigratedInboundRecord,
    prepared: PreparedScene<'static>,
    lease: SceneLease,
}

enum PendingPrepare {
    Decoding {
        decoder: IncrementalScenePrepare,
        suppressed_despawned: usize,
        suppressed_migrated: usize,
    },
    LoadingInboundTemplates {
        prepared: PreparedScene<'static>,
        suppressed_despawned: usize,
        suppressed_migrated: usize,
        inbound: Vec<MigratedInboundRecord>,
        template_handles: BTreeMap<AssetId, Handle<SceneAsset>>,
        template_pins: BTreeMap<AssetId, AssetLease>,
        template_deps: BTreeMap<AssetId, SceneDependencies>,
        next_inbound: usize,
        inbound_spawns: Vec<PreparedInboundSpawn>,
    },
    ReadyToPublish {
        prepared: PreparedScene<'static>,
        suppressed_despawned: usize,
        suppressed_migrated: usize,
        inbound_spawns: Vec<PreparedInboundSpawn>,
    },
}

#[derive(Default)]
struct PendingScene {
    authored_world_space: bool,
    region: Option<RegionId>,
    generation: u64,
    pre_publish_emitted: bool,
    scene: Option<Handle<SceneAsset>>,
    prepared: Option<(SceneAsset, SceneDependencies)>,
    prepare: Option<PendingPrepare>,
    root_pin: Option<AssetLease>,
    prefetches: Prefetches,
    preload_source: Option<RuntimeAssetSource>,
    preload: Option<PreloadStamp>,
    validate: Option<SceneValidator>,
    options: SceneInstantiateOptions,
}

struct Instance {
    scene_id: AssetId,
    region: Option<RegionId>,
    generation: u64,
    staged_in_world: bool,
    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    reload: Option<ReloadScene>,
    state: SceneLoadState,
    entities: BTreeMap<EntityUuid, Entity>,
    prefab_targets: Option<(Arc<AnimationTargetBindings>, EntityHashMap<EntityUuid>)>,
    migrated_prefab_targets: EntityHashMap<(Arc<AnimationTargetBindings>, EntityUuid)>,
    lease: Option<SceneLease>,
    migrated_leases: BTreeMap<MigratedLeaseKey, Vec<SceneLease>>,
    failed_inputs: Option<SceneRetryStamp>,
}

#[cfg(all(feature = "hot-reload", any(unix, windows)))]
#[derive(Clone)]
pub(super) struct ReloadScene {
    pub(super) scene_id: AssetId,
    pub(super) asset: SceneAsset,
    pub(super) options: SceneInstantiateOptions,
    pub(super) include_published_root: bool,
}

impl Instance {
    #[cfg(test)]
    fn loading(scene_id: AssetId) -> Self {
        Self::loading_region(scene_id, None, 0)
    }

    fn loading_region(scene_id: AssetId, region: Option<RegionId>, generation: u64) -> Self {
        Self {
            scene_id,
            region,
            generation,
            staged_in_world: false,
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            reload: None,
            state: SceneLoadState::LoadingScene,
            entities: BTreeMap::new(),
            prefab_targets: None,
            migrated_prefab_targets: EntityHashMap::default(),
            lease: None,
            migrated_leases: BTreeMap::new(),
            failed_inputs: None,
        }
    }
}

struct RetirementJob {
    entry: Instance,
    state: SceneLoadState,
    // Rollbacks were never published and must not emit Unloaded.
    notify_unloaded: bool,
    retire_event_emitted: bool,
    awaiting_retire_ack: bool,
    budget_or_gate_paused: bool,
    queue: Vec<Entity>,
    total_entities: usize,
    transferred_slots: EntityHashSet,
    owned_set: BTreeSet<Entity>,
}

impl RetirementJob {
    fn new(entry: Instance, notify_unloaded: bool) -> Self {
        let total = entry.entities.len();
        Self {
            entry,
            state: SceneLoadState::Retiring {
                remaining: total,
                total,
            },
            notify_unloaded,
            retire_event_emitted: false,
            awaiting_retire_ack: false,
            budget_or_gate_paused: false,
            queue: Vec::new(),
            total_entities: total,
            transferred_slots: EntityHashSet::default(),
            owned_set: BTreeSet::new(),
        }
    }
}

#[derive(Default)]
struct Retirement {
    entities: EntityHashSet,
    instances: BTreeSet<SceneInstanceId>,
}

/// A scene-local authored identity or an entity in the current runtime world.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SceneEntityRef {
    Local(EntityUuid),
    Runtime(Entity),
}

struct PrefabInstanceIds(nara_core::DeterministicRng);

impl Default for PrefabInstanceIds {
    fn default() -> Self {
        Self(nara_core::DeterministicRng::from_seed(0).fork_label("nara.scene.prefab"))
    }
}

/// Loads independent instances and manages one main scene. A switch commits after the new scene's
/// dependencies and native component codecs have passed validation.
#[derive(Default, Resource)]
pub struct SceneManager {
    next: u64,
    prefab_ids: PrefabInstanceIds,
    world: Option<WorldId>,
    world_revision: u64,
    lease_graph_revision: u64,
    switch_epoch: Arc<AtomicU64>,
    instances: BTreeMap<SceneInstanceId, Instance>,
    // Additive scenes can contribute multiple live or staged candidates for the same UUID.
    uuid_candidates: HashMap<EntityUuid, EntityHashMap<SceneInstanceId>>,
    pending: BTreeMap<SceneInstanceId, PendingScene>,
    preloads: BTreeMap<ScenePreloadId, Preload>,
    unload: BTreeSet<SceneInstanceId>,
    retiring: Retirement,
    unfinished_retirements: BTreeMap<SceneInstanceId, RetirementJob>,
    region_generations: BTreeMap<RegionId, u64>,
    persistent_world: BTreeMap<MigratedLeaseKey, migrate::PersistentWorldEntry>,
    main: Option<SceneInstanceId>,
    switching: Option<SceneInstanceId>,
}

impl SceneManager {
    /// Captures the ID generator for rollback or replay. Generated prefab attempts advance it.
    #[must_use]
    pub const fn prefab_instance_rng(&self) -> nara_core::DeterministicRng {
        self.prefab_ids.0
    }

    /// Restores a saved generator or selects a deterministic seed for a new simulation.
    pub fn set_prefab_instance_rng(&mut self, rng: nara_core::DeterministicRng) {
        self.prefab_ids.0 = rng;
    }

    fn next_prefab_uuid(&mut self) -> EntityUuid {
        let rng = &mut self.prefab_ids.0;
        let bits = (u128::from(rng.next_u64()) << 64) | u128::from(rng.next_u64());
        let uuid = uuid::Builder::from_custom_bytes(bits.to_be_bytes()).into_uuid();
        EntityUuid::try_from_uuid(uuid).expect("UUID version bits make the identity non-nil")
    }

    /// Resolves a live entity. Local references use the supplied instance's UUID mapping.
    #[must_use]
    pub fn resolve_entity_ref(
        &self,
        world: &World,
        instance: SceneInstanceId,
        reference: SceneEntityRef,
    ) -> Option<Entity> {
        match reference {
            SceneEntityRef::Local(uuid) => self.resolve_live_entity(
                world,
                LiveEntityAddress {
                    instance,
                    entity: uuid,
                },
            ),
            SceneEntityRef::Runtime(entity) => world.get_entity(entity).ok().map(|_| entity),
        }
    }

    /// Queues an additive scene instance to activate as soon as its assets pass validation.
    pub fn load_scene(&mut self, scene_id: AssetId) -> SceneInstanceId {
        let instance = self.reserve_instance(scene_id);
        self.pending.insert(instance, PendingScene::default());
        instance
    }

    /// Queues an additive instance using a path relative to the mounted asset root.
    pub fn load_scene_path(
        &mut self,
        source: &RuntimeAssetSource,
        path: &str,
    ) -> Result<SceneInstanceId, SceneError> {
        Ok(self.load_scene(resolve_scene_path(source, path)?))
    }

    /// Replaces the main scene after the new scene is ready. A later request supersedes an earlier
    /// switch that is still pending.
    pub fn switch_scene(&mut self, scene_id: AssetId) -> SceneInstanceId {
        self.queue_switch(scene_id, None)
    }

    /// Queues a main-scene switch using a path relative to the mounted asset root.
    pub fn switch_to_path(
        &mut self,
        source: &RuntimeAssetSource,
        path: &str,
    ) -> Result<SceneInstanceId, SceneError> {
        Ok(self.switch_scene(resolve_scene_path(source, path)?))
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

    fn next_id(&mut self) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.next
    }

    fn next_region_generation(&mut self, region: RegionId) -> u64 {
        let entry = self.region_generations.entry(region).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    fn reserve_instance(&mut self, scene_id: AssetId) -> SceneInstanceId {
        self.reserve_region_instance(scene_id, None, 0)
    }

    fn reserve_region_instance(
        &mut self,
        scene_id: AssetId,
        region: Option<RegionId>,
        generation: u64,
    ) -> SceneInstanceId {
        let instance = SceneInstanceId(self.next_id());
        self.instances.insert(
            instance,
            Instance::loading_region(scene_id, region, generation),
        );
        instance
    }

    /// Returns the immutable 3D [`RegionId`] captured for a partition-backed instance.
    #[must_use]
    pub fn region(&self, instance: SceneInstanceId) -> Option<RegionId> {
        self.instances
            .get(&instance)
            .and_then(|entry| entry.region)
            .or_else(|| {
                self.unfinished_retirements
                    .get(&instance)
                    .and_then(|job| job.entry.region)
            })
    }

    /// Returns the monotonic generation captured for a partition-backed instance.
    #[must_use]
    pub fn generation(&self, instance: SceneInstanceId) -> Option<u64> {
        self.instances
            .get(&instance)
            .map(|entry| entry.generation)
            .or_else(|| {
                self.unfinished_retirements
                    .get(&instance)
                    .map(|job| job.entry.generation)
            })
    }

    fn set_prefab_targets(
        &mut self,
        instance: SceneInstanceId,
        bindings: Arc<AnimationTargetBindings>,
    ) {
        if let Some(entry) = self.instances.get_mut(&instance) {
            let entity_uuids = entry
                .entities
                .iter()
                .map(|(&uuid, &live)| (live, uuid))
                .collect();
            entry.prefab_targets = Some((bindings, entity_uuids));
        }
    }

    /// Resolves an authored UUID from an entity's prefab scope or returns it unchanged.
    #[must_use]
    pub fn resolve_prefab_target(
        &self,
        instance: SceneInstanceId,
        entity: Entity,
        authored: EntityUuid,
    ) -> EntityUuid {
        let Some(entry) = self.instances.get(&instance) else {
            return authored;
        };
        if let Some((bindings, owner)) = entry.migrated_prefab_targets.get(&entity) {
            return bindings.resolve(*owner, authored);
        }
        let Some((bindings, entity_uuids)) = &entry.prefab_targets else {
            return authored;
        };
        let Some(&owner) = entity_uuids.get(&entity) else {
            return authored;
        };
        bindings.resolve(owner, authored)
    }

    pub(super) fn transition_controller(&self) -> SceneTransition {
        SceneTransition::with_epoch(self.switch_epoch.clone())
    }

    fn record_switch(&self) {
        next_switch_epoch(&self.switch_epoch);
    }

    fn sync_replacement(&self) -> ActivationKind {
        ActivationKind::Replace {
            sync_epoch: Some(self.switch_epoch.load(Ordering::Relaxed)),
        }
    }

    fn begin_switch(&mut self, instance: SceneInstanceId) {
        self.record_switch();
        if let Some(previous) = self.switching.replace(instance) {
            self.despawn_scene(previous);
        }
    }

    fn stage(&mut self, instance: SceneInstanceId, entities: BTreeMap<EntityUuid, Entity>) {
        for (&uuid, &live) in &entities {
            self.uuid_candidates
                .entry(uuid)
                .or_default()
                .insert(live, instance);
        }
        let entry = self
            .instances
            .get_mut(&instance)
            .expect("batch insertion does not flush commands");
        if let Some((_, entity_uuids)) = &mut entry.prefab_targets {
            *entity_uuids = entities.iter().map(|(&uuid, &live)| (live, uuid)).collect();
        }
        entry.entities = entities;
    }

    fn remove_uuid_candidates(
        &mut self,
        instance: SceneInstanceId,
        entities: impl IntoIterator<Item = (EntityUuid, Entity)>,
    ) {
        for (uuid, live) in entities {
            if let std::collections::hash_map::Entry::Occupied(mut entry) =
                self.uuid_candidates.entry(uuid)
            {
                if entry.get().get(&live) == Some(&instance) {
                    entry.get_mut().remove(&live);
                }
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }
    }

    fn uuid_in_use(
        &self,
        world: &World,
        entity: EntityUuid,
        except: Option<SceneInstanceId>,
    ) -> bool {
        self.uuid_candidates.get(&entity).is_some_and(|candidates| {
            candidates.iter().any(|(&live, &instance)| {
                Some(instance) != except
                    && has_live_identity(world, LiveEntityAddress { instance, entity }, live)
            })
        })
    }

    pub fn despawn_scene(&mut self, instance: SceneInstanceId) {
        if self.instances.contains_key(&instance) {
            self.unload.insert(instance);
        }
    }

    #[must_use]
    pub fn state(&self, instance: SceneInstanceId) -> Option<&SceneLoadState> {
        self.instances
            .get(&instance)
            .map(|entry| &entry.state)
            .or_else(|| {
                self.unfinished_retirements
                    .get(&instance)
                    .filter(|job| job.notify_unloaded && job.budget_or_gate_paused)
                    .map(|job| &job.state)
            })
    }

    /// Returns the live load state, or [`SceneLoadState::Unloaded`] after retirement finishes.
    #[must_use]
    pub fn lifecycle_state(&self, instance: SceneInstanceId) -> SceneLoadState {
        self.instances
            .get(&instance)
            .map(|entry| entry.state.clone())
            .or_else(|| {
                self.unfinished_retirements
                    .get(&instance)
                    .filter(|job| job.notify_unloaded)
                    .map(|job| job.state.clone())
            })
            .unwrap_or(SceneLoadState::Unloaded)
    }

    pub(crate) fn take_failed_activation_inputs(
        &mut self,
        instance: SceneInstanceId,
    ) -> Option<SceneRetryStamp> {
        self.despawn_scene(instance);
        self.instances.get_mut(&instance)?.failed_inputs.take()
    }

    /// Whether all currently requested scene instances have finished activation and retirement.
    pub fn content_ready(world: &World) -> bool {
        world.get_resource::<Self>().is_none_or(|manager| {
            manager.pending.is_empty()
                && manager
                    .instances
                    .values()
                    .all(|instance| instance.state.is_ready())
                && manager
                    .unfinished_retirements
                    .values()
                    .all(|job| !job.notify_unloaded)
        })
    }

    /// Returns the residency pins held by a committed scene or prefab instance.
    #[must_use]
    pub fn asset_lease(&self, instance: SceneInstanceId) -> Option<&AssetLease> {
        Some(&self.instances.get(&instance)?.lease.as_ref()?.lease)
    }

    #[must_use]
    pub const fn main_instance(&self) -> Option<SceneInstanceId> {
        self.main
    }

    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    pub(super) fn reload_target(&self) -> Option<(SceneInstanceId, AssetId)> {
        let instance = self.main?;
        if self.unload.contains(&instance) {
            return None;
        }
        Some((instance, self.instances.get(&instance)?.scene_id))
    }

    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    pub(super) fn reload_scene(&self, instance: SceneInstanceId) -> Option<&ReloadScene> {
        if self.unload.contains(&instance) {
            return None;
        }
        self.instances.get(&instance)?.reload.as_ref()
    }

    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    pub(super) fn reload_waits_for_switch(&self, world: &World) -> bool {
        self.switching.is_some()
            || world.resource::<SceneTransition>().phase() != SceneTransitionPhase::Idle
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

    pub(crate) fn ready_region_instances(
        &self,
    ) -> impl Iterator<Item = (RegionId, SceneInstanceId)> + '_ {
        self.instances.iter().filter_map(|(&instance, entry)| {
            (entry.state == SceneLoadState::Ready)
                .then_some(entry.region.map(|region| (region, instance)))
                .flatten()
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

fn next_switch_epoch(epoch: &AtomicU64) -> u64 {
    epoch.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

fn has_live_identity(world: &World, address: LiveEntityAddress, entity: Entity) -> bool {
    world.get_entity(entity).is_ok_and(|entry| {
        entry.get::<SceneMember>() == Some(&SceneMember(address.instance))
            && entry
                .get::<SceneEntityIdentity>()
                .is_some_and(|identity| identity.0 == address)
    })
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SceneSpawnOptions {
    /// Optional affine-composed offset for top-level scene roots.
    pub transform: Option<crate::spatial::Transform>,
    pub unknown_components: UnknownComponentPolicy,
    /// Preview hosts may lack loaders for products used only by game systems.
    pub skip_unregistered_dependencies: bool,
}

impl SceneSpawnOptions {
    #[must_use]
    pub const fn with_transform(mut self, transform: crate::spatial::Transform) -> Self {
        self.transform = Some(transform);
        self
    }

    #[must_use]
    pub const fn with_unknown_components(mut self, policy: UnknownComponentPolicy) -> Self {
        self.unknown_components = policy;
        self
    }

    #[must_use]
    pub const fn with_skip_unregistered_dependencies(mut self, skip: bool) -> Self {
        self.skip_unregistered_dependencies = skip;
        self
    }
}

/// Options for additive prefab-style scene instantiation without replacing the main scene.
#[derive(Debug, Default, Clone, Copy)]
pub struct SceneInstantiateOptions {
    /// Optional parent entity attached to every top-level root entity in the instantiated scene.
    pub parent: Option<Entity>,
    /// Optional affine-composed offset for top-level roots.
    pub transform: Option<crate::spatial::Transform>,
    pub unknown_components: UnknownComponentPolicy,
    pub skip_unregistered_dependencies: bool,
}

#[derive(Debug)]
pub struct SceneSpawnOutcome {
    pub instance: SceneInstanceId,
    pub skipped_components: Vec<SkippedComponent>,
    pub skipped_dependencies: Vec<(AssetProductRef, NpakEntryKind)>,
}

pub(super) fn refresh_scene_leases(server: Res<AssetServer>, mut manager: ResMut<SceneManager>) {
    let revision = server.dependency_graph().revision();
    if manager.lease_graph_revision != revision {
        for entry in manager.instances.values_mut() {
            if let Some(lease) = entry.lease.as_mut() {
                lease.refresh(&server);
            }
            for leases in entry.migrated_leases.values_mut() {
                for lease in leases {
                    lease.refresh(&server);
                }
            }
        }
        for entry in manager.persistent_world.values_mut() {
            for lease in &mut entry.leases {
                lease.refresh(&server);
            }
        }
        manager.lease_graph_revision = revision;
    }
}

pub(super) fn update_scenes(world: &mut World) {
    world.resource_scope(|world, mut manager: Mut<SceneManager>| {
        manager.prune_dead_persistent_world(world);
    });
    transition::start_or_cancel(world);
    let mut budget = StepBudgetTracker::from_budget(
        world
            .get_resource::<SceneWorkBudget>()
            .copied()
            .unwrap_or_default(),
    );

    let (retiring, retries) = {
        let mut manager = world.resource_mut::<SceneManager>();
        let retiring = std::mem::take(&mut manager.unload);
        let retries: Vec<_> = manager.unfinished_retirements.keys().copied().collect();
        (retiring, retries)
    };
    for instance in retries {
        let job = world
            .resource_mut::<SceneManager>()
            .unfinished_retirements
            .remove(&instance);
        if let Some(job) = job {
            retire_with_budget(world, instance, Some(job), &mut budget, true);
        }
    }
    for instance in retiring {
        retire_with_budget(world, instance, None, &mut budget, true);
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
            cancel_unpublished_request(world, instance, &mut request);
            continue;
        }
        let Some(entry) = manager.instances.get(&instance) else {
            cancel_unpublished_request(world, instance, &mut request);
            continue;
        };
        let scene_id = entry.scene_id;
        let kind = if manager.switching == Some(instance) {
            ActivationKind::Replace { sync_epoch: None }
        } else {
            ActivationKind::Additive
        };

        // 1. Advance asset & dependency loading if off-world preparation hasn't started yet.
        if request.prepare.is_none() {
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
                    continue;
                }
                Ok(Progress::Ready(asset)) => {
                    match begin_offworld_prepare(world, scene_id, &asset, &request) {
                        Ok(prepare) => {
                            request.prepare = Some(prepare);
                        }
                        Err(error) => {
                            fail(world, instance, scene_id, &request, &error);
                            continue;
                        }
                    }
                }
                Err(error) => {
                    fail(world, instance, scene_id, &request, &error);
                    continue;
                }
            }
        }

        // 2. Advance off-world Preparing / LoadingInboundTemplates / PendingPublish within the
        //    shared global SceneWorkBudget.
        match advance_offworld_prepare(world, instance, scene_id, &mut request, kind, &mut budget) {
            Ok(PrepareAdvance::KeepPending(state)) => {
                let cancelled = {
                    let mut manager = world.resource_mut::<SceneManager>();
                    if manager.unload.contains(&instance) {
                        Some(request)
                    } else {
                        if let Some(entry) = manager.instances.get_mut(&instance) {
                            entry.state = state;
                            manager.pending.insert(instance, request);
                        }
                        None
                    }
                };
                if let Some(mut request) = cancelled {
                    cancel_unpublished_request(world, instance, &mut request);
                }
            }
            Ok(PrepareAdvance::Published | PrepareAdvance::Cancelled) => {}
            Err(error) => fail(world, instance, scene_id, &request, &error),
        }
    }
    prefab::advance_requests(world);
    transition::advance(world);
}

enum PrepareAdvance {
    KeepPending(SceneLoadState),
    Published,
    Cancelled,
}

fn cancel_unpublished_request(
    world: &mut World,
    instance: SceneInstanceId,
    request: &mut PendingScene,
) {
    if let Some(region) = request.region {
        let key = SceneActivationKey::new(region, instance, request.generation);
        if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
            gate.cancel_publish(key);
        }
        if request.pre_publish_emitted {
            emit_lifecycle(
                world,
                SceneChunkLifecycleEvent {
                    region,
                    instance,
                    generation: request.generation,
                    phase: SceneChunkLifecyclePhase::Cancelled,
                },
            );
        }
    }
    let mut manager = world.resource_mut::<SceneManager>();
    manager.unload.remove(&instance);
    manager.pending.remove(&instance);
    if manager.switching == Some(instance) {
        manager.switching = None;
    }
    manager.instances.remove(&instance);
}

fn begin_offworld_prepare(
    world: &World,
    scene_id: AssetId,
    asset: &SceneAsset,
    request: &PendingScene,
) -> Result<PendingPrepare, SceneError> {
    let native = world.resource::<SceneRegistry>().native_registry()?;
    let (suppressed, suppressed_despawned, suppressed_migrated) = request
        .region
        .and_then(|region| {
            world
                .get_resource::<PartitionChunkLedger>()
                .map(|ledger| ledger.suppressed_authored_for_region(region))
        })
        .unwrap_or_default();
    let decoder = IncrementalScenePrepare::new(
        asset.bytes_arc(),
        &native,
        request.options.unknown_components,
        &suppressed,
    )?;
    let _ = scene_id;
    Ok(PendingPrepare::Decoding {
        decoder,
        suppressed_despawned,
        suppressed_migrated,
    })
}

fn advance_offworld_prepare(
    world: &mut World,
    instance: SceneInstanceId,
    scene_id: AssetId,
    request: &mut PendingScene,
    kind: ActivationKind,
    budget: &mut StepBudgetTracker,
) -> Result<PrepareAdvance, SceneError> {
    let asset = request
        .prepared
        .as_ref()
        .map(|(asset, _)| asset.clone())
        .ok_or(SceneError::ActivationCancelled { scene_id })?;

    // Phase A: Off-world incremental column/row decode.
    if let Some(PendingPrepare::Decoding {
        decoder,
        suppressed_despawned,
        suppressed_migrated,
    }) = request.prepare.as_mut()
    {
        if !budget.has_decode_budget() {
            let (decoded_columns, total_columns, decoded_rows, total_rows) = decoder.progress();
            return Ok(PrepareAdvance::KeepPending(SceneLoadState::Preparing {
                decoded_columns,
                total_columns,
                decoded_rows,
                total_rows,
            }));
        }
        let max_cols = budget.columns_remaining();
        let max_rows = budget.rows_remaining();
        let step_result = decoder.step(max_cols, max_rows, &mut || budget.wall_time_exceeded())?;
        match step_result {
            IncrementalPrepareStep::InProgress {
                decoded_columns,
                total_columns,
                decoded_rows,
                total_rows,
                columns_done,
                rows_done,
            } => {
                budget.consume_decode(columns_done, rows_done);
                return Ok(PrepareAdvance::KeepPending(SceneLoadState::Preparing {
                    decoded_columns,
                    total_columns,
                    decoded_rows,
                    total_rows,
                }));
            }
            IncrementalPrepareStep::Complete {
                mut prepared,
                columns_done,
                rows_done,
            } => {
                budget.consume_decode(columns_done, rows_done);
                let suppressed_despawned = *suppressed_despawned;
                let suppressed_migrated = *suppressed_migrated;
                spawn::offset_roots(&mut prepared, request.options.transform)?;
                world
                    .resource::<SceneRegistry>()
                    .validate_prepared_references(
                        scene_id,
                        world.get_resource::<RuntimeAssetSource>(),
                        request.preload_source.as_ref(),
                        &prepared,
                    )?;
                spawn::validate_activation_parent(
                    world,
                    scene_id,
                    request.options.parent,
                    kind.replaces_main(),
                )?;
                prepared.validate_origin_domains(world, request.options.parent, None)?;
                let (_, dependencies) = request
                    .prepared
                    .as_ref()
                    .ok_or(SceneError::ActivationCancelled { scene_id })?;
                spawn::validate_activation(
                    world,
                    scene_id,
                    &prepared,
                    request.options.parent,
                    kind.replaces_main(),
                    dependencies,
                )?;
                if let Some(validate) = request.validate.take() {
                    validate(&prepared)
                        .map_err(|message| SceneError::ValidationFailed { scene_id, message })?;
                }
                let inbound = request
                    .region
                    .and_then(|region| {
                        world
                            .get_resource::<PartitionChunkLedger>()
                            .map(|ledger| ledger.pending_inbound_for_region(region))
                    })
                    .unwrap_or_default();
                if inbound.is_empty() {
                    request.prepare = Some(PendingPrepare::ReadyToPublish {
                        prepared,
                        suppressed_despawned,
                        suppressed_migrated,
                        inbound_spawns: Vec::new(),
                    });
                } else {
                    request.prepare = Some(PendingPrepare::LoadingInboundTemplates {
                        prepared,
                        suppressed_despawned,
                        suppressed_migrated,
                        inbound,
                        template_handles: BTreeMap::new(),
                        template_pins: BTreeMap::new(),
                        template_deps: BTreeMap::new(),
                        next_inbound: 0,
                        inbound_spawns: Vec::new(),
                    });
                }
            }
        }
    }

    // Phase B: Ensure template scenes & dependencies for inbound MigratedInboundRecords are loaded
    // (enables B-first reload after save-while-both-unloaded!).
    if matches!(
        request.prepare,
        Some(PendingPrepare::LoadingInboundTemplates { .. })
    ) {
        let ready = advance_inbound_templates(
            world,
            scene_id,
            &asset,
            request.options,
            request.preload_source.as_ref(),
            &mut request.prefetches,
            &mut request.prepare,
            budget,
        )?;
        if !ready {
            let (done, total) = match request.prepare.as_ref() {
                Some(PendingPrepare::LoadingInboundTemplates {
                    inbound,
                    next_inbound,
                    ..
                }) => (*next_inbound, inbound.len()),
                _ => (0, 0),
            };
            return Ok(PrepareAdvance::KeepPending(SceneLoadState::Preparing {
                decoded_columns: done,
                total_columns: total,
                decoded_rows: done,
                total_rows: total,
            }));
        }
    }

    // Phase C: PrePublish lifecycle event & SceneActivationGate barrier.
    if matches!(request.prepare, Some(PendingPrepare::ReadyToPublish { .. })) {
        if let Some(region) = request.region {
            let key = SceneActivationKey::new(region, instance, request.generation);
            if !request.pre_publish_emitted {
                request.pre_publish_emitted = true;
                emit_lifecycle(
                    world,
                    SceneChunkLifecycleEvent {
                        region,
                        instance,
                        generation: request.generation,
                        phase: SceneChunkLifecyclePhase::PrePublish,
                    },
                );
                let gated = world
                    .get_resource_mut::<SceneActivationGate>()
                    .is_some_and(|mut gate| gate.prepare_publish(key));
                if gated {
                    return Ok(PrepareAdvance::KeepPending(SceneLoadState::PendingPublish));
                }
            } else if let Some(gate) = world.get_resource::<SceneActivationGate>() {
                if gate.is_aborted(key) {
                    world
                        .resource_mut::<SceneActivationGate>()
                        .cancel_publish(key);
                    return Err(SceneError::ActivationCancelled { scene_id });
                }
                if !gate.is_publish_acked(key) {
                    return Ok(PrepareAdvance::KeepPending(SceneLoadState::PendingPublish));
                }
                world
                    .resource_mut::<SceneActivationGate>()
                    .commit_publish(key);
            }
        }

        let Some(PendingPrepare::ReadyToPublish {
            prepared,
            suppressed_despawned,
            suppressed_migrated,
            inbound_spawns,
        }) = request.prepare.take()
        else {
            unreachable!()
        };
        let (_, dependencies) = request
            .prepared
            .as_mut()
            .ok_or(SceneError::ActivationCancelled { scene_id })?;
        if let Err(error) = commit_scene(
            world,
            Activation {
                instance,
                scene_id,
                region: request.region,
                generation: request.generation,
                #[cfg(all(feature = "hot-reload", any(unix, windows)))]
                reload: Some(ReloadScene {
                    scene_id,
                    asset,
                    options: request.options,
                    include_published_root: true,
                }),
                #[cfg(all(feature = "hot-reload", any(unix, windows)))]
                reload_batch: None,
                parent: request.options.parent,
                kind,
                preload: request.preload.as_ref(),
                retain_on_failure: true,
                suppressed_despawned,
                suppressed_migrated,
                inbound_spawns,
                apply_live_origin: true,
                authored_world_space: request.authored_world_space,
            },
            prepared,
            dependencies,
        ) {
            if !world
                .resource::<SceneManager>()
                .instances
                .contains_key(&instance)
            {
                cancel_unpublished_request(world, instance, request);
                return Ok(PrepareAdvance::Cancelled);
            }
            return Err(error);
        }
        return Ok(PrepareAdvance::Published);
    }

    Ok(PrepareAdvance::KeepPending(SceneLoadState::PendingPublish))
}

#[allow(clippy::too_many_arguments)]
fn advance_inbound_templates(
    world: &mut World,
    scene_id: AssetId,
    self_asset: &SceneAsset,
    options: SceneInstantiateOptions,
    preload_source: Option<&RuntimeAssetSource>,
    prefetches: &mut Prefetches,
    prepare_slot: &mut Option<PendingPrepare>,
    budget: &mut StepBudgetTracker,
) -> Result<bool, SceneError> {
    let Some(PendingPrepare::LoadingInboundTemplates {
        inbound,
        template_handles,
        template_pins,
        template_deps,
        next_inbound,
        inbound_spawns,
        ..
    }) = prepare_slot.as_mut()
    else {
        return Ok(true);
    };

    let template_scenes: BTreeSet<AssetId> = inbound.iter().map(|r| r.template_scene).collect();
    let mut all_ready = true;
    for &template_id in &template_scenes {
        if template_id == scene_id {
            continue;
        }
        let root = AssetProductRef::primary(template_id);
        template_pins
            .entry(template_id)
            .or_insert_with(|| world.resource::<AssetServer>().acquire_lease(root));
        let requested_now = !template_handles.contains_key(&template_id);
        let handle = match template_handles.get(&template_id).copied() {
            Some(handle) => handle,
            None => {
                let handle = world
                    .resource_mut::<AssetServer>()
                    .load_id::<SceneAsset>(template_id)?;
                template_handles.insert(template_id, handle);
                handle
            }
        };
        if !is_runtime_asset_resident(world, handle.id()) {
            match dependencies::load_state(world, root, handle.id())? {
                Some(nara_asset::LoadState::Loaded | nara_asset::LoadState::Removed)
                    if !requested_now =>
                {
                    return Err(SceneError::LoadFailed {
                        reference: root,
                        message: "the inbound template scene is no longer resident".into(),
                    });
                }
                Some(nara_asset::LoadState::NotResident { reference })
                    if prefetches.advance(world, *reference)? =>
                {
                    world
                        .resource_mut::<AssetServer>()
                        .load_id::<SceneAsset>(template_id)?;
                }
                _ => {}
            }
            all_ready = false;
            continue;
        }
        let template_asset = preload::resident_scene(world, template_id, handle)?;
        if let std::collections::btree_map::Entry::Vacant(slot) = template_deps.entry(template_id) {
            let pin = template_pins
                .remove(&template_id)
                .unwrap_or_else(|| world.resource::<AssetServer>().acquire_lease(root));
            let deps = SceneDependencies::new(
                world,
                root,
                template_asset.asset_dependencies(),
                true,
                options.skip_unregistered_dependencies,
                pin,
                crate::runtime::dependency_validation::optional_scene_products(
                    world,
                    &template_asset,
                )?,
            )?;
            slot.insert(deps);
        }
        let deps = template_deps.get_mut(&template_id).expect("template deps");
        let (loaded, total) = deps.advance(world, Some(prefetches))?;
        if loaded < total {
            all_ready = false;
        } else {
            deps.validate_ready(world)?;
        }
    }

    if !all_ready {
        return Ok(false);
    }

    let native = world.resource::<SceneRegistry>().native_registry()?;
    while *next_inbound < inbound.len() {
        if !budget.has_decode_budget() {
            return Ok(false);
        }
        let record = &inbound[*next_inbound];
        let template_asset = if record.template_scene == scene_id {
            self_asset.clone()
        } else {
            let handle = template_handles[&record.template_scene];
            preload::resident_scene(world, record.template_scene, handle)?
        };
        let cooked = CookedScene::parse(template_asset.bytes())?;
        let Some(mut prepared_subtree) =
            cooked.prepare_subtree(&native, record.template_entity, options.unknown_components)?
        else {
            return Err(SceneError::ValidationFailed {
                scene_id: record.template_scene,
                message: format!(
                    "missing template entity {} for inbound migrated record",
                    record.template_entity
                ),
            });
        };
        if let Some(ledger) = world.get_resource::<PartitionChunkLedger>() {
            let (mut suppressed, _, _) =
                ledger.suppressed_authored_for_region(record.placement.home_region);
            suppressed.remove(&record.template_entity);
            suppressed.remove(&record.placement.entity);
            prepared_subtree.filter_suppressed_rows(&suppressed);
        }
        world
            .resource::<SceneRegistry>()
            .validate_prepared_references(
                record.template_scene,
                world.get_resource::<RuntimeAssetSource>(),
                preload_source,
                &prepared_subtree,
            )?;
        crate::runtime::dependency_validation::validate_resident_dependencies(
            world,
            record.template_scene,
            &prepared_subtree,
        )?;
        let lease = if let Some(deps) = template_deps.get(&record.template_scene) {
            deps.build_lease(world)
        } else {
            SceneLease::acquire_closure(
                world.resource::<AssetServer>(),
                AssetProductRef::primary(record.template_scene),
                template_asset.asset_dependencies().to_vec(),
            )
        };
        let cols_done = prepared_subtree.column_count().max(1);
        let rows_done = prepared_subtree.rows().len().max(1);
        budget.consume_decode(cols_done, rows_done);
        inbound_spawns.push(PreparedInboundSpawn {
            record: record.clone(),
            prepared: prepared_subtree,
            lease,
        });
        *next_inbound += 1;
    }

    *prefetches = Default::default();
    let Some(PendingPrepare::LoadingInboundTemplates {
        prepared,
        suppressed_despawned,
        suppressed_migrated,
        inbound_spawns,
        ..
    }) = prepare_slot.take()
    else {
        unreachable!()
    };
    *prepare_slot = Some(PendingPrepare::ReadyToPublish {
        prepared,
        suppressed_despawned,
        suppressed_migrated,
        inbound_spawns,
    });
    Ok(true)
}

fn instantiate_pending(
    world: &mut World,
    instance: Option<SceneInstanceId>,
    scene_id: AssetId,
    asset: &SceneAsset,
    request: &mut PendingScene,
    kind: ActivationKind,
) -> Result<SceneInstanceId, SceneError> {
    let scene = CookedScene::parse(asset.bytes())?;
    let mut prepared = spawn::prepare_scene(
        world,
        scene_id,
        &scene,
        request.options,
        request.preload_source.as_ref(),
    )?;
    spawn::validate_activation_parent(
        world,
        scene_id,
        request.options.parent,
        kind.replaces_main(),
    )?;
    kind.prepare_origin(
        world,
        &mut prepared,
        request.options.parent,
        request.authored_world_space,
    )?;
    let (_, dependencies) = request
        .prepared
        .as_mut()
        .ok_or(SceneError::ActivationCancelled { scene_id })?;
    spawn::validate_activation(
        world,
        scene_id,
        &prepared,
        request.options.parent,
        kind.replaces_main(),
        dependencies,
    )?;
    if let Some(validate) = request.validate.take() {
        validate(&prepared)
            .map_err(|message| SceneError::ValidationFailed { scene_id, message })?;
    }
    let retain_on_failure = instance.is_some();
    let instance = instance.unwrap_or_else(|| {
        world
            .resource_mut::<SceneManager>()
            .reserve_instance(scene_id)
    });
    commit_scene(
        world,
        Activation {
            instance,
            scene_id,
            region: request.region,
            generation: request.generation,
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            reload: Some(ReloadScene {
                scene_id,
                asset: asset.clone(),
                options: request.options,
                include_published_root: true,
            }),
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            reload_batch: None,
            parent: request.options.parent,
            kind,
            preload: request.preload.as_ref(),
            retain_on_failure,
            suppressed_despawned: 0,
            suppressed_migrated: 0,
            inbound_spawns: Vec::new(),
            apply_live_origin: false,
            authored_world_space: request.authored_world_space,
        },
        prepared,
        dependencies,
    )?;
    Ok(instance)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActivationKind {
    Additive,
    Replace {
        sync_epoch: Option<u64>,
    },
    Transition,
    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    Reload {
        epoch: u64,
    },
}

impl ActivationKind {
    fn replaces_main(self) -> bool {
        self != Self::Additive
    }

    fn superseded(self, manager: &SceneManager) -> bool {
        let epoch = match self {
            Self::Replace { sync_epoch } => sync_epoch,
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            Self::Reload { epoch } => Some(epoch),
            _ => None,
        };
        epoch.is_some_and(|epoch| manager.switch_epoch.load(Ordering::Relaxed) != epoch)
    }

    fn prepare_origin(
        self,
        world: &mut World,
        scene: &mut PreparedScene<'_>,
        parent: Option<Entity>,
        absolute: bool,
    ) -> Result<(), SceneError> {
        let absolute = absolute
            || self.replaces_main()
                && scene
                    .component_rows::<crate::WorldPartitionGridSource>()
                    .next()
                    .is_some();
        let origin = world
            .get_resource::<crate::WorldOriginOffset3d>()
            .copied()
            .filter(|origin| absolute && origin.accumulated_offset != [0.0; 3]);
        scene.prepare_origin(world, parent, origin, None)?;
        Ok(())
    }
}

struct Activation<'a> {
    instance: SceneInstanceId,
    scene_id: AssetId,
    region: Option<RegionId>,
    generation: u64,
    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    reload: Option<ReloadScene>,
    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    reload_batch: Option<&'a mut nara_asset::ProjectReloadBatch>,
    parent: Option<Entity>,
    kind: ActivationKind,
    preload: Option<&'a PreloadStamp>,
    retain_on_failure: bool,
    suppressed_despawned: usize,
    suppressed_migrated: usize,
    inbound_spawns: Vec<PreparedInboundSpawn>,
    apply_live_origin: bool,
    authored_world_space: bool,
}

fn commit_scene(
    world: &mut World,
    activation: Activation<'_>,
    prepared: PreparedScene<'_>,
    dependencies: &mut SceneDependencies,
) -> Result<(), SceneError> {
    commit_instance(
        world,
        activation,
        prepared,
        dependencies,
        |_, _| {},
        |_, _| Ok(()),
    )
}

fn membership(instance: SceneInstanceId, entity: EntityUuid) -> (SceneMember, SceneEntityIdentity) {
    (
        SceneMember(instance),
        SceneEntityIdentity(LiveEntityAddress { instance, entity }),
    )
}

fn commit_instance(
    world: &mut World,
    activation: Activation<'_>,
    mut prepared: PreparedScene<'_>,
    dependencies: &mut SceneDependencies,
    initialize: impl FnOnce(&mut World, &[Entity]),
    validate: impl FnOnce(&World, &BTreeMap<EntityUuid, Entity>) -> Result<(), SceneError>,
) -> Result<(), SceneError> {
    let Activation {
        instance,
        scene_id,
        region,
        generation,
        #[cfg(all(feature = "hot-reload", any(unix, windows)))]
        reload,
        #[cfg(all(feature = "hot-reload", any(unix, windows)))]
        reload_batch,
        parent,
        kind,
        preload,
        retain_on_failure,
        mut suppressed_despawned,
        mut suppressed_migrated,
        mut inbound_spawns,
        apply_live_origin,
        authored_world_space,
    } = activation;
    let replace = kind.replaces_main();
    let cancelled = || SceneError::ActivationCancelled { scene_id };
    let mut manager = world.resource_mut::<SceneManager>();
    if !manager.instances.contains_key(&instance) {
        return Err(cancelled());
    }
    if manager.unload.contains(&instance) || kind.superseded(&manager) {
        unload(world, instance);
        return Err(cancelled());
    }
    let promotion = replace.then_some(manager.main);
    let superseded = replace.then_some(manager.switching).flatten();
    if superseded == Some(instance) {
        manager.switching = None;
    }

    // Re-filter against latest ledger right before atomic publish so mid-prepare despawns or
    // migrations never spawn even for a single tick, and refresh inbound records against any
    // mutations that occurred while paused in PendingPublish.
    if let Some(region) = region
        && let Some(ledger) = world.get_resource::<PartitionChunkLedger>()
    {
        let (latest_suppressed, latest_despawned, latest_migrated) =
            ledger.suppressed_authored_for_region(region);
        let newly_removed = prepared.filter_suppressed_rows(&latest_suppressed);
        if newly_removed > 0 {
            suppressed_despawned = latest_despawned;
            suppressed_migrated = latest_migrated;
        }
        inbound_spawns.retain_mut(|inbound| {
            if ledger.active_placement(inbound.record.placement).is_some() {
                return false;
            }
            let Some(latest) = ledger.inbound_record(region, inbound.record.placement) else {
                return false;
            };
            inbound.record = latest.clone();
            let (mut suppressed_descendants, _, _) =
                ledger.suppressed_authored_for_region(inbound.record.placement.home_region);
            suppressed_descendants.remove(&inbound.record.template_entity);
            suppressed_descendants.remove(&inbound.record.placement.entity);
            inbound
                .prepared
                .filter_suppressed_rows(&suppressed_descendants);
            true
        });
    }

    // Preflight UUID disjointness across surviving authored rows and all inbound subtrees
    // BEFORE spawning any entities into `world`.
    {
        let mut seen_uuids: BTreeSet<EntityUuid> = prepared.rows().map(|row| row.id()).collect();
        for inbound in &inbound_spawns {
            for row in inbound.prepared.rows() {
                if !seen_uuids.insert(row.id()) {
                    return Err(SceneError::MigrationUuidConflict {
                        uuid: row.id(),
                        target: instance,
                    });
                }
            }
        }
    }

    // Re-apply the live WorldOriginOffset3d atomically at publish time so any OriginRebase
    // occurring mid-prepare or while waiting on SceneActivationGate remains 100% coherent.
    if apply_live_origin {
        kind.prepare_origin(world, &mut prepared, parent, authored_world_space)?;
    }
    for inbound in &mut inbound_spawns {
        inbound
            .prepared
            .validate_origin_domains(world, parent, None)?;
    }

    let expected_ledger_revision = region.and_then(|_| {
        world
            .get_resource::<PartitionChunkLedger>()
            .map(PartitionChunkLedger::revision)
    });
    let mutated_authored = region
        .and_then(|r| {
            world
                .get_resource::<PartitionChunkLedger>()
                .map(|ledger| ledger.mutated_authored_for_region(r))
        })
        .unwrap_or_default();

    let source_generation = world.resource::<AssetServer>().runtime_source_generation();
    let lease = dependencies.take_lease(world);
    let parents: Vec<_> = prepared
        .rows()
        .map(|row| (row.id(), row.parent()))
        .collect();
    let required_components = prepared.expected_components();
    let mut entities =
        prepared.spawn_with(world, parent, |uuid| membership(instance, uuid), initialize);
    let authored_live: Vec<(EntityUuid, Entity)> = entities
        .iter()
        .map(|(&uuid, &entity)| (uuid, entity))
        .collect();
    if let Some(region) = region {
        for &(uuid, live) in &authored_live {
            if let Ok(mut entity_mut) = world.get_entity_mut(live) {
                entity_mut.insert(PersistentPlacement(PersistentPlacementId::new(
                    region, uuid,
                )));
            }
        }
    }

    // Spawn durable inbound migrated entities (and their authored subtrees) positioned against
    // the exact live WorldOriginOffset3d strictly before Ready!
    let live_origin = world
        .get_resource::<WorldOriginOffset3d>()
        .copied()
        .unwrap_or_default();
    let mut inbound_live: Vec<(
        PersistentPlacementId,
        Entity,
        Option<crate::partition::PersistedEntityState>,
    )> = Vec::with_capacity(inbound_spawns.len());
    let mut inbound_descendants: Vec<(PersistentPlacementId, Entity)> = Vec::new();
    let mut inbound_leases: Vec<(MigratedLeaseKey, SceneLease)> =
        Vec::with_capacity(inbound_spawns.len());
    for mut inbound in inbound_spawns {
        let root_uuid = inbound.record.template_entity;
        let Some(root_slot) = inbound
            .prepared
            .rows()
            .position(|row| row.id() == root_uuid)
        else {
            continue;
        };
        let (is_spatial, exempt) = inbound.prepared.slot_origin_flags(world, root_slot);
        if is_spatial {
            let local_transform = inbound.record.local_transform(live_origin, exempt);
            inbound
                .prepared
                .set_transform_rows(vec![(root_slot, local_transform)]);
        }
        let spawned_inbound = inbound.prepared.spawn_with(
            world,
            parent,
            |uuid| membership(instance, uuid),
            |_, _| {},
        );
        let root_entity = spawned_inbound[&root_uuid];
        for (&uuid, &entity) in &spawned_inbound {
            let placement = if uuid == root_uuid {
                inbound.record.placement
            } else {
                let desc_p = PersistentPlacementId::new(inbound.record.placement.home_region, uuid);
                inbound_descendants.push((desc_p, entity));
                desc_p
            };
            if let Ok(mut entity_mut) = world.get_entity_mut(entity) {
                entity_mut.insert(PersistentPlacement(placement));
            }
        }
        for (uuid, entity) in spawned_inbound {
            entities.insert(uuid, entity);
        }
        inbound_leases.push((
            MigratedLeaseKey::Placement(inbound.record.placement),
            inbound.lease,
        ));
        inbound_live.push((
            inbound.record.placement,
            root_entity,
            inbound.record.persisted_state,
        ));
    }

    {
        let mut manager = world.resource_mut::<SceneManager>();
        if let Some(entry) = manager.instances.get_mut(&instance) {
            entry.staged_in_world = true;
        }
        manager.stage(instance, entities);
    }
    world.flush();

    // Run pre-Ready persisted state attachment, typed appliers, and pre-publish hooks strictly
    // BEFORE emitting Ready or updating visit_count / live_entities!
    let mut restored_mutated = 0usize;
    let pre_publish_result: Result<(), SceneError> = (|| {
        if let Some(region) = region {
            for &(uuid, live_entity) in &authored_live {
                if let Some(persisted) = mutated_authored.get(&uuid) {
                    if let Ok(mut target) = world.get_entity_mut(live_entity) {
                        target.insert(ChunkEntityPersistedState {
                            chunk: ChunkCoord2d::from_grid_coord(region.coord()),
                            region,
                            entity: uuid,
                            revision: persisted.revision,
                            state: persisted.state.clone(),
                        });
                    }
                    let ctx = PartitionApplyContext {
                        region,
                        placement: PersistentPlacementId::new(region, uuid),
                        instance,
                        revision: persisted.revision,
                        state: &persisted.state,
                    };
                    PartitionEntityStateAppliers::apply_for_entity(world, live_entity, &ctx)
                        .map_err(|message| SceneError::ValidationFailed { scene_id, message })?;
                    restored_mutated += 1;
                }
            }
            for (placement, root_entity, persisted_opt) in &inbound_live {
                if let Some(persisted) = persisted_opt {
                    if let Ok(mut target) = world.get_entity_mut(*root_entity) {
                        target.insert(ChunkEntityPersistedState {
                            chunk: ChunkCoord2d::from_grid_coord(region.coord()),
                            region,
                            entity: placement.entity,
                            revision: persisted.revision,
                            state: persisted.state.clone(),
                        });
                    }
                    let ctx = PartitionApplyContext {
                        region,
                        placement: *placement,
                        instance,
                        revision: persisted.revision,
                        state: &persisted.state,
                    };
                    PartitionEntityStateAppliers::apply_for_entity(world, *root_entity, &ctx)
                        .map_err(|message| SceneError::ValidationFailed { scene_id, message })?;
                    restored_mutated += 1;
                }
            }
        }
        let staged_entities = world
            .resource::<SceneManager>()
            .instances
            .get(&instance)
            .map(|entry| entry.entities.clone())
            .unwrap_or_default();
        let hook_ctx = ScenePrePublishContext {
            region,
            instance,
            scene_id,
            generation,
        };
        ScenePrePublishHooks::run_all(world, &hook_ctx, &staged_entities)
            .map_err(|message| SceneError::ValidationFailed { scene_id, message })?;
        if let Some(expected_rev) = expected_ledger_revision
            && world
                .get_resource::<PartitionChunkLedger>()
                .map(PartitionChunkLedger::revision)
                != Some(expected_rev)
        {
            return Err(SceneError::ValidationFailed {
                scene_id,
                message: "partition ledger revision changed during pre-publish restoration".into(),
            });
        }
        Ok(())
    })();
    world.flush();

    let world_id = world.id();
    let manager = world.resource::<SceneManager>();
    let entry = manager.instances.get(&instance).ok_or_else(cancelled)?;
    let result = if let Err(error) = pre_publish_result {
        Err(error)
    } else if manager.unload.contains(&instance)
        || promotion.is_some_and(|previous| manager.main != previous)
        || kind.superseded(manager)
        || (kind == ActivationKind::Transition && transition::staging_cancelled(world))
        || spawn::validate_activation_parent(world, scene_id, parent, replace).is_err()
        || !parents.into_iter().all(|(entity, expected_parent)| {
            let live = entry.entities[&entity];
            let expected_parent = expected_parent.map(|uuid| entry.entities[&uuid]).or(parent);
            has_live_identity(world, LiveEntityAddress { instance, entity }, live)
                && world.get::<ChildOf>(live).map(ChildOf::parent) == expected_parent
        })
        || !required_components.into_iter().all(|(uuid, component)| {
            let Some(id) = world.components().get_id(component) else {
                return false;
            };
            world.get_entity(entry.entities[&uuid]).is_ok_and(|entity| {
                entity.contains_id(id)
                    && world
                        .get_required_components_by_id(id)
                        .is_some_and(|required| {
                            required.iter_ids().all(|id| entity.contains_id(id))
                        })
            })
        })
    {
        Err(cancelled())
    } else {
        (|| {
            crate::cooked::validate_live_origin_domains(world, &entry.entities, parent)?;
            if world.resource::<AssetServer>().runtime_source_generation() != source_generation {
                return Err(SceneError::PreloadStale { scene_id });
            }
            if let Some(preload) = preload {
                preload.validate(world, scene_id)?;
            }
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            let needs_dependency_check = reload_batch.is_none();
            #[cfg(not(all(feature = "hot-reload", any(unix, windows))))]
            let needs_dependency_check = true;
            if needs_dependency_check {
                dependencies.validate_ready(world)?;
            }
            validate(world, &entry.entities)
        })()
    };
    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    let result = result.and_then(|()| {
        if let Some(batch) = reload_batch {
            batch.commit(world)?;
        }
        Ok(())
    });
    if let Err(error) = result {
        if region.is_none() && !retain_on_failure && kind != ActivationKind::Transition {
            rollback_sync_staging(world, instance);
        } else if world.resource::<SceneManager>().unload.contains(&instance) {
            rollback_staging(world, instance, false);
        } else {
            rollback_staging(world, instance, retain_on_failure);
        }
        return Err(error);
    }

    // Commit ledger visit_count / live_entities strictly after all pre-publish checks pass.
    if let Some(region) = region
        && let Some(mut ledger) = world.get_resource_mut::<PartitionChunkLedger>()
    {
        let inbound_pairs: Vec<(PersistentPlacementId, Entity)> = inbound_live
            .iter()
            .map(|&(placement, entity, _)| (placement, entity))
            .collect();
        ledger.commit_region_publish(
            region,
            instance,
            generation,
            &authored_live,
            &inbound_pairs,
            &inbound_descendants,
            suppressed_despawned,
            suppressed_migrated,
            restored_mutated,
        );
    }

    // Publish the incoming instance before any retirement hook can run.
    if kind == ActivationKind::Transition {
        transition::mark_published(world);
    }
    let mut manager = world.resource_mut::<SceneManager>();
    let entry = manager
        .instances
        .get_mut(&instance)
        .expect("validated instance");
    entry.state = SceneLoadState::Ready;
    entry.lease = Some(lease);
    for (key, inbound_lease) in inbound_leases {
        entry.migrated_leases.insert(key, vec![inbound_lease]);
    }
    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    {
        entry.reload = reload;
    }
    manager.world = Some(world_id);
    manager.world_revision = manager.world_revision.saturating_add(1);
    manager.pending.remove(&instance);
    if promotion.is_some() {
        if matches!(
            kind,
            ActivationKind::Replace {
                sync_epoch: Some(_)
            }
        ) {
            manager.record_switch();
        }
        if let Some(superseded) = superseded.filter(|&previous| previous != instance)
            && manager.switching == Some(superseded)
        {
            manager.switching = None;
            manager.despawn_scene(superseded);
        }
        manager.main = Some(instance);
    }
    emit(world, SceneEvent::Ready { instance, scene_id });
    if let Some(region) = region {
        emit_lifecycle(
            world,
            SceneChunkLifecycleEvent {
                region,
                instance,
                generation,
                phase: SceneChunkLifecyclePhase::Ready,
            },
        );
    }

    if let Some(Some(previous)) = promotion {
        unload(world, previous);
        if world.resource::<SceneManager>().unload.contains(&instance) {
            unload(world, instance);
        }
    }
    Ok(())
}

fn fail(
    world: &mut World,
    instance: SceneInstanceId,
    scene_id: AssetId,
    request: &PendingScene,
    error: &SceneError,
) {
    let message = error.to_string();
    let failed_inputs = request
        .authored_world_space
        .then(|| request.retry_stamp(world));
    let still_present = {
        let mut manager = world.resource_mut::<SceneManager>();
        manager.pending.remove(&instance);
        if let Some(entry) = manager.instances.get_mut(&instance) {
            entry.state = SceneLoadState::Failed(message.clone());
            entry.failed_inputs = failed_inputs;
            if manager.switching == Some(instance) {
                manager.switching = None;
            }
            true
        } else {
            false
        }
    };
    if let Some(region) = request.region {
        let key = SceneActivationKey::new(region, instance, request.generation);
        if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
            gate.cancel_publish(key);
        }
        if still_present {
            emit_lifecycle(
                world,
                SceneChunkLifecycleEvent {
                    region,
                    instance,
                    generation: request.generation,
                    phase: SceneChunkLifecyclePhase::Failed,
                },
            );
        }
    }
    if still_present {
        emit(
            world,
            SceneEvent::Failed {
                instance,
                scene_id,
                message,
            },
        );
    }
}

fn rollback_sync_staging(world: &mut World, instance: SceneInstanceId) {
    let Some(entry) = ({
        let mut manager = world.resource_mut::<SceneManager>();
        manager.unload.remove(&instance);
        manager.pending.remove(&instance);
        if manager.switching == Some(instance) {
            manager.switching = None;
        }
        manager.instances.remove(&instance)
    }) else {
        return;
    };
    let mut unlimited = StepBudgetTracker::unlimited();
    retire_with_budget(
        world,
        instance,
        Some(RetirementJob::new(entry, true)),
        &mut unlimited,
        false,
    );
}

fn rollback_staging(world: &mut World, instance: SceneInstanceId, retain_on_failure: bool) {
    let Some(entry) = ({
        let mut manager = world.resource_mut::<SceneManager>();
        if !retain_on_failure {
            manager.unload.remove(&instance);
            manager.pending.remove(&instance);
            if manager.switching == Some(instance) {
                manager.switching = None;
            }
        }
        manager.instances.remove(&instance)
    }) else {
        return;
    };
    let retained = retain_on_failure
        .then(|| Instance::loading_region(entry.scene_id, entry.region, entry.generation));
    let mut unlimited = StepBudgetTracker::unlimited();
    retire_with_budget(
        world,
        instance,
        Some(RetirementJob::new(entry, false)),
        &mut unlimited,
        false,
    );
    if let Some(entry) = retained {
        world
            .resource_mut::<SceneManager>()
            .instances
            .insert(instance, entry);
    }
}

fn unload(world: &mut World, instance: SceneInstanceId) {
    let mut unlimited = StepBudgetTracker::unlimited();
    retire_with_budget(world, instance, None, &mut unlimited, false);
}

#[cfg(test)]
fn retire(world: &mut World, instance: SceneInstanceId, initial: Option<RetirementJob>) {
    let mut unlimited = StepBudgetTracker::unlimited();
    retire_with_budget(world, instance, initial, &mut unlimited, false);
}

fn retire_with_budget(
    world: &mut World,
    instance: SceneInstanceId,
    mut initial: Option<RetirementJob>,
    budget: &mut StepBudgetTracker,
    respect_retire_gate: bool,
) {
    let mut pending = vec![instance];
    let mut newly_retiring = Retirement::default();
    while let Some(instance) = pending.pop() {
        let mut job = if let Some(job) = initial.take() {
            job
        } else {
            let (entry, pending_req, was_staged) = {
                let mut manager = world.resource_mut::<SceneManager>();
                let Some(entry) = manager.instances.remove(&instance) else {
                    continue;
                };
                manager.unload.remove(&instance);
                let pending_req = manager.pending.remove(&instance);
                if entry.state == SceneLoadState::Ready {
                    manager.world_revision = manager.world_revision.saturating_add(1);
                }
                if manager.main == Some(instance) {
                    manager.main = None;
                }
                if manager.switching == Some(instance) {
                    manager.switching = None;
                }
                // Failed requests can retain a placeholder while rollback still owns the members.
                if manager.unfinished_retirements.contains_key(&instance) {
                    continue;
                }
                let was_staged = entry.staged_in_world
                    || entry.state == SceneLoadState::Ready
                    || !entry.entities.is_empty();
                (entry, pending_req, was_staged)
            };

            // Cancelling an unpublished request during Loading*/Preparing/PendingPublish or Failed
            // drops the off-world state with 0 entities spawned, 0 observers, and 0 Unloaded event.
            if !was_staged {
                if let Some(region) = entry.region {
                    let key = SceneActivationKey::new(region, instance, entry.generation);
                    if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                        gate.cancel_publish(key);
                    }
                    if pending_req.is_some_and(|req| req.pre_publish_emitted) {
                        emit_lifecycle(
                            world,
                            SceneChunkLifecycleEvent {
                                region,
                                instance,
                                generation: entry.generation,
                                phase: SceneChunkLifecyclePhase::Cancelled,
                            },
                        );
                    }
                }
                continue;
            }
            let notify_unloaded = entry.state == SceneLoadState::Ready;
            RetirementJob::new(entry, notify_unloaded)
        };

        // On first entry into Retiring: detach from PartitionChunkLedger immediately, emit
        // SceneChunkLifecycleEvent::Retiring, and open any gated retirement barrier BEFORE
        // despawning any entities (keeping static colliders alive while nav unmounts!).
        if !job.retire_event_emitted {
            job.retire_event_emitted = true;
            if let Some(region) = job.entry.region {
                if world.contains_resource::<PartitionChunkLedger>() {
                    world.resource_scope(|world, mut ledger: Mut<PartitionChunkLedger>| {
                        ledger.on_region_retiring(world, region, instance, job.entry.generation);
                    });
                }
                if job.notify_unloaded {
                    emit_lifecycle(
                        world,
                        SceneChunkLifecycleEvent {
                            region,
                            instance,
                            generation: job.entry.generation,
                            phase: SceneChunkLifecyclePhase::Retiring,
                        },
                    );
                    if respect_retire_gate {
                        let key = SceneActivationKey::new(region, instance, job.entry.generation);
                        let gated = world
                            .get_resource_mut::<SceneActivationGate>()
                            .is_some_and(|mut gate| gate.prepare_retire(key));
                        if gated {
                            job.awaiting_retire_ack = true;
                            job.budget_or_gate_paused = true;
                            world
                                .resource_mut::<SceneManager>()
                                .unfinished_retirements
                                .insert(instance, job);
                            continue;
                        }
                    }
                }
            }
        }

        if job.awaiting_retire_ack {
            if let Some(region) = job.entry.region {
                let key = SceneActivationKey::new(region, instance, job.entry.generation);
                let acked = world
                    .get_resource::<SceneActivationGate>()
                    .is_none_or(|gate| gate.is_retire_acked(key));
                if !acked {
                    world
                        .resource_mut::<SceneManager>()
                        .unfinished_retirements
                        .insert(instance, job);
                    continue;
                }
                if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                    gate.commit_retire(key);
                }
            }
            job.awaiting_retire_ack = false;
        }

        #[cfg(feature = "serde")]
        super::bridge::live::retire_instance(world, instance);

        let (dependents, complete) = if budget.is_unlimited() {
            despawn_members(world, instance, &job.entry, &mut newly_retiring)
        } else {
            despawn_members_bounded(world, instance, &mut job, &mut newly_retiring, budget)
        };
        pending.extend(dependents.into_iter().rev());
        let retired_candidates: Vec<_> = if complete {
            job.entry
                .entities
                .iter()
                .map(|(&uuid, &live)| (uuid, live))
                .collect()
        } else {
            job.entry
                .entities
                .iter()
                .filter(|&(&uuid, &live)| {
                    !has_live_identity(
                        world,
                        LiveEntityAddress {
                            instance,
                            entity: uuid,
                        },
                        live,
                    )
                })
                .map(|(&uuid, &live)| (uuid, live))
                .collect()
        };
        let finished_notify = {
            let mut manager = world.resource_mut::<SceneManager>();
            manager.remove_uuid_candidates(instance, retired_candidates);
            if !complete {
                manager.unfinished_retirements.insert(instance, job);
                None
            } else if job.notify_unloaded {
                Some((job.entry.region, job.entry.generation, job.entry.scene_id))
            } else {
                None
            }
        };
        if let Some((region, generation, scene_id)) = finished_notify {
            emit(world, SceneEvent::Unloaded { instance, scene_id });
            if let Some(region) = region {
                emit_lifecycle(
                    world,
                    SceneChunkLifecycleEvent {
                        region,
                        instance,
                        generation,
                        phase: SceneChunkLifecyclePhase::Unloaded,
                    },
                );
            }
        }
    }
    world
        .resource_mut::<SceneManager>()
        .clear_retirement(newly_retiring);
}

fn despawn_members_bounded(
    world: &mut World,
    instance: SceneInstanceId,
    job: &mut RetirementJob,
    newly_retiring: &mut Retirement,
    budget: &mut StepBudgetTracker,
) -> (BTreeSet<SceneInstanceId>, bool) {
    world.init_resource::<SceneMemberIndex>();
    let committed = job.entry.state == SceneLoadState::Ready;
    let transferred = |world: &World, entity| {
        committed
            && (world.get::<PersistentWorldMember>(entity).is_some()
                || world.get::<PersistentWorldOwned>(entity).is_some()
                || world
                    .get::<SceneMember>(entity)
                    .is_some_and(|&SceneMember(owner)| {
                        owner != instance
                            && world.resource::<SceneManager>().state(owner)
                                == Some(&SceneLoadState::Ready)
                    }))
    };

    const MAX_CLEANUP_PASSES: usize = 8;
    let mut dependents = BTreeSet::new();
    let mut hit_budget = false;

    for _ in 0..MAX_CLEANUP_PASSES {
        if job.queue.is_empty() {
            job.owned_set.clear();
            job.transferred_slots.clear();
            for &entity in job.entry.entities.values() {
                if transferred(world, entity) {
                    job.transferred_slots.insert(entity);
                } else if world.get_entity(entity).is_ok() {
                    job.owned_set.insert(entity);
                }
            }
            for entity in scene_members(world, instance) {
                if world.get_entity(entity).is_ok() {
                    job.owned_set.insert(entity);
                }
            }
            if job.owned_set.is_empty() {
                job.budget_or_gate_paused = false;
                job.state = SceneLoadState::Retiring {
                    remaining: 0,
                    total: job.total_entities,
                };
                return (dependents, true);
            }
            let (despawn, detach) = retirement_order(
                world,
                instance,
                &job.owned_set,
                &job.transferred_slots,
                committed,
            );
            dependents.extend(detach.iter().filter_map(|&(_, dep)| dep));
            {
                let mut manager = world.resource_mut::<SceneManager>();
                newly_retiring.instances.extend(
                    std::iter::once(instance)
                        .chain(dependents.iter().copied())
                        .filter(|&inst| manager.retiring.instances.insert(inst)),
                );
                newly_retiring.entities.extend(
                    despawn
                        .iter()
                        .copied()
                        .chain(
                            detach
                                .iter()
                                .filter_map(|(entity, dep)| dep.map(|_| *entity)),
                        )
                        .filter(|&entity| manager.retiring.entities.insert(entity)),
                );
            }
            for (entity, _) in detach {
                if let Ok(mut target) = world.get_entity_mut(entity) {
                    target.remove::<ChildOf>();
                }
            }
            job.total_entities = job.total_entities.max(despawn.len());
            // Reverse so popping from the end despawns children (leaves) first in O(1)!
            let mut stack = despawn;
            stack.reverse();
            job.queue = stack;
        }

        let limit = budget.retire_remaining();
        if limit == 0 {
            hit_budget = true;
            break;
        }
        let mut despawned_this_pass = 0usize;
        let under_retiring_owner = |world: &World, owned: &BTreeSet<Entity>, entity| {
            ancestor_chain(world, entity)
                .skip(1)
                .take_while(|parent| {
                    (owned.contains(parent) || world.get::<SceneMember>(*parent).is_none())
                        && world.get::<PersistentWorldMember>(*parent).is_none()
                        && world.get::<PersistentWorldOwned>(*parent).is_none()
                })
                .find(|parent| owned.contains(parent))
                .is_some_and(|parent| !transferred(world, parent))
        };

        while despawned_this_pass < limit {
            if despawned_this_pass > 0 && budget.time_exceeded() {
                hit_budget = true;
                break;
            }
            let Some(entity) = job.queue.pop() else {
                break;
            };
            if transferred(world, entity) {
                if under_retiring_owner(world, &job.owned_set, entity)
                    && let Ok(mut target) = world.get_entity_mut(entity)
                {
                    target.remove::<ChildOf>();
                }
                continue;
            }
            if (job.owned_set.contains(&entity)
                || under_retiring_owner(world, &job.owned_set, entity))
                && world.get_entity(entity).is_ok()
            {
                loop {
                    let mut foreign = Vec::new();
                    let mut visited = EntityHashSet::default();
                    let mut stack = vec![entity];
                    while let Some(node) = stack.pop() {
                        if !visited.insert(node) {
                            continue;
                        }
                        let Some(children) = world.get::<Children>(node) else {
                            continue;
                        };
                        for &child in children.iter() {
                            if (world.get::<PersistentWorldMember>(child).is_some()
                                || world.get::<PersistentWorldOwned>(child).is_some())
                                && (!job.owned_set.contains(&child) || transferred(world, child))
                            {
                                foreign.push((child, None));
                            } else if let Some(&SceneMember(owner)) =
                                world.get::<SceneMember>(child)
                                && owner != instance
                                && (!job.owned_set.contains(&child) || transferred(world, child))
                            {
                                let dependent = (committed
                                    && !job.transferred_slots.contains(&child)
                                    && !transferred(world, child)
                                    && world.get::<PrefabParentUnloadPolicy>(child)
                                        == Some(&PrefabParentUnloadPolicy::DespawnWithParent))
                                .then_some(owner);
                                foreign.push((child, dependent));
                            } else {
                                stack.push(child);
                            }
                        }
                    }
                    if foreign.is_empty() {
                        break;
                    }
                    for &(child, dependent) in &foreign {
                        if let Some(dependent) = dependent {
                            dependents.insert(dependent);
                        }
                        if let Ok(mut target) = world.get_entity_mut(child) {
                            target.remove::<ChildOf>();
                        }
                    }
                }
                if !transferred(world, entity)
                    && (job.owned_set.contains(&entity)
                        || under_retiring_owner(world, &job.owned_set, entity))
                    && let Ok(entity_mut) = world.get_entity_mut(entity)
                {
                    entity_mut.despawn();
                    despawned_this_pass += 1;
                    budget.consume_retire(1);
                }
            }
        }
        world.flush();
        if !job.queue.is_empty() {
            hit_budget = true;
            break;
        }
    }

    let remaining_members = scene_members(world, instance).count();
    let complete = job.queue.is_empty() && remaining_members == 0;
    let remaining = job.queue.len().max(remaining_members);
    job.budget_or_gate_paused = !complete && hit_budget;
    job.state = SceneLoadState::Retiring {
        remaining,
        total: job.total_entities.max(remaining),
    };
    (dependents, complete)
}

impl SceneManager {
    fn clear_retirement(&mut self, retirement: Retirement) {
        for entity in retirement.entities {
            self.retiring.entities.remove(&entity);
        }
        for instance in retirement.instances {
            self.retiring.instances.remove(&instance);
        }
    }
}

fn despawn_members(
    world: &mut World,
    instance: SceneInstanceId,
    entry: &Instance,
    newly_retiring: &mut Retirement,
) -> (BTreeSet<SceneInstanceId>, bool) {
    world.init_resource::<SceneMemberIndex>();
    // A staged rollback owns every allocation. A ready slot can have a new live owner.
    let transferred = |world: &World, entity| {
        entry.state == SceneLoadState::Ready
            && (world.get::<PersistentWorldMember>(entity).is_some()
                || world.get::<PersistentWorldOwned>(entity).is_some()
                || world
                    .get::<SceneMember>(entity)
                    .is_some_and(|&SceneMember(owner)| {
                        owner != instance
                            && world.resource::<SceneManager>().state(owner)
                                == Some(&SceneLoadState::Ready)
                    }))
    };
    let mut transferred_slots = EntityHashSet::default();
    let mut owned = BTreeSet::new();
    for &entity in entry.entities.values() {
        if transferred(world, entity) {
            transferred_slots.insert(entity);
        } else {
            owned.insert(entity);
        }
    }
    const MAX_CLEANUP_PASSES: usize = 8;
    let committed = entry.state == SceneLoadState::Ready;
    let mut dependents = BTreeSet::new();
    for _ in 0..MAX_CLEANUP_PASSES {
        owned.extend(scene_members(world, instance));
        if owned.is_empty() {
            return (dependents, true);
        }
        dependents.extend(despawn_pass(
            world,
            instance,
            &owned,
            &transferred_slots,
            committed,
            newly_retiring,
            transferred,
        ));
        world.flush();
        owned.clear();
    }
    (dependents, scene_members(world, instance).next().is_none())
}

fn scene_members(world: &World, instance: SceneInstanceId) -> impl Iterator<Item = Entity> + '_ {
    world
        .resource::<SceneMemberIndex>()
        .0
        .get(&instance)
        .into_iter()
        .flatten()
        .copied()
}

fn despawn_pass(
    world: &mut World,
    instance: SceneInstanceId,
    owned: &BTreeSet<Entity>,
    transferred_slots: &EntityHashSet,
    committed: bool,
    newly_retiring: &mut Retirement,
    transferred: impl Fn(&World, Entity) -> bool,
) -> BTreeSet<SceneInstanceId> {
    let (despawn, detach) = retirement_order(world, instance, owned, transferred_slots, committed);
    let mut dependents: BTreeSet<_> = detach
        .iter()
        .filter_map(|&(_, dependent)| dependent)
        .collect();
    let mut manager = world.resource_mut::<SceneManager>();
    newly_retiring.instances.extend(
        std::iter::once(instance)
            .chain(dependents.iter().copied())
            .filter(|&instance| manager.retiring.instances.insert(instance)),
    );
    newly_retiring.entities.extend(
        despawn
            .iter()
            .copied()
            .chain(
                detach
                    .iter()
                    .filter_map(|(entity, dependent)| dependent.map(|_| *entity)),
            )
            .filter(|&entity| manager.retiring.entities.insert(entity)),
    );

    for (entity, _) in detach {
        if let Ok(mut entity) = world.get_entity_mut(entity) {
            entity.remove::<ChildOf>();
        }
    }
    let under_retiring_owner = |world: &World, entity| {
        ancestor_chain(world, entity)
            .skip(1)
            .take_while(|parent| {
                (owned.contains(parent) || world.get::<SceneMember>(*parent).is_none())
                    && world.get::<PersistentWorldMember>(*parent).is_none()
                    && world.get::<PersistentWorldOwned>(*parent).is_none()
            })
            .find(|parent| owned.contains(parent))
            .is_some_and(|parent| !transferred(world, parent))
    };
    for entity in despawn {
        // Earlier hooks can transfer a slot or move an unmarked subtree out of the hierarchy.
        if transferred(world, entity) {
            if under_retiring_owner(world, entity)
                && let Ok(mut entity) = world.get_entity_mut(entity)
            {
                entity.remove::<ChildOf>();
            }
        } else if (owned.contains(&entity) || under_retiring_owner(world, entity))
            && world.get_entity(entity).is_ok()
        {
            // Earlier despawn hooks may have reparented foreign instances under this entity.
            loop {
                let mut foreign = Vec::new();
                let mut visited = EntityHashSet::default();
                let mut stack = vec![entity];
                while let Some(node) = stack.pop() {
                    if !visited.insert(node) {
                        continue;
                    }
                    let Some(children) = world.get::<Children>(node) else {
                        continue;
                    };
                    for &child in children.iter() {
                        if (world.get::<PersistentWorldMember>(child).is_some()
                            || world.get::<PersistentWorldOwned>(child).is_some())
                            && (!owned.contains(&child) || transferred(world, child))
                        {
                            foreign.push((child, None));
                        } else if let Some(&SceneMember(owner)) = world.get::<SceneMember>(child)
                            && owner != instance
                            && (!owned.contains(&child) || transferred(world, child))
                        {
                            let dependent = (committed
                                && !transferred_slots.contains(&child)
                                && !transferred(world, child)
                                && world.get::<PrefabParentUnloadPolicy>(child)
                                    == Some(&PrefabParentUnloadPolicy::DespawnWithParent))
                            .then_some(owner);
                            foreign.push((child, dependent));
                        } else {
                            stack.push(child);
                        }
                    }
                }
                if foreign.is_empty() {
                    break;
                }
                {
                    let mut manager = world.resource_mut::<SceneManager>();
                    for &(child, dependent) in &foreign {
                        if let Some(dependent) = dependent {
                            if dependents.insert(dependent)
                                && manager.retiring.instances.insert(dependent)
                            {
                                newly_retiring.instances.insert(dependent);
                            }
                            if manager.retiring.entities.insert(child) {
                                newly_retiring.entities.insert(child);
                            }
                        }
                    }
                }
                for (child, _) in foreign {
                    if let Ok(mut target) = world.get_entity_mut(child) {
                        target.remove::<ChildOf>();
                    }
                }
            }
            if !transferred(world, entity)
                && (owned.contains(&entity) || under_retiring_owner(world, entity))
                && let Ok(entity) = world.get_entity_mut(entity)
            {
                entity.despawn();
            }
        }
    }
    dependents
}

fn ancestor_chain(world: &World, entity: Entity) -> impl Iterator<Item = Entity> + '_ {
    let mut visited = EntityHashSet::default();
    std::iter::successors(Some(entity), |&entity| {
        world.get::<ChildOf>(entity).map(ChildOf::parent)
    })
    .take_while(move |&entity| visited.insert(entity))
}

type DetachedInstances = Vec<(Entity, Option<SceneInstanceId>)>;

fn retirement_order(
    world: &World,
    instance: SceneInstanceId,
    entities: &BTreeSet<Entity>,
    transferred: &EntityHashSet,
    committed: bool,
) -> (Vec<Entity>, DetachedInstances) {
    let mut visited = EntityHashSet::default();
    let mut despawn = Vec::new();
    let mut detach = Vec::new();
    let mut pending: Vec<_> = entities
        .iter()
        .rev()
        .map(|&entity| (entity, false))
        .collect();
    while let Some((entity, returning)) = pending.pop() {
        if returning {
            despawn.push(entity);
            continue;
        }
        if !visited.insert(entity) {
            continue;
        }
        if !entities.contains(&entity)
            && (world.get::<PersistentWorldMember>(entity).is_some()
                || world.get::<PersistentWorldOwned>(entity).is_some())
        {
            detach.push((entity, None));
        } else if !entities.contains(&entity)
            && let Some(&SceneMember(child)) = world.get::<SceneMember>(entity)
            && child != instance
        {
            let dependent = (committed
                && !transferred.contains(&entity)
                && world.get::<PrefabParentUnloadPolicy>(entity)
                    == Some(&PrefabParentUnloadPolicy::DespawnWithParent))
            .then_some(child);
            detach.push((entity, dependent));
        } else {
            // Remove children first so Bevy's linked despawns cannot recurse down the hierarchy.
            pending.push((entity, true));
            if let Some(children) = world.get::<Children>(entity) {
                pending.extend(children.iter().rev().map(|&child| (child, false)));
            }
        }
    }
    (despawn, detach)
}

fn emit(world: &mut World, event: SceneEvent) {
    world.resource_mut::<Messages<SceneEvent>>().write(event);
}

fn emit_lifecycle(world: &mut World, event: SceneChunkLifecycleEvent) {
    if let Some(mut messages) = world.get_resource_mut::<Messages<SceneChunkLifecycleEvent>>() {
        messages.write(event);
    }
}

#[test]
fn member_index_tracks_backfill_transfers_and_hook_spawns() {
    #[derive(Component)]
    struct SpawnOnRemoval;
    let mut world = World::new();
    let first = SceneInstanceId::from_raw(1);
    let second = SceneInstanceId::from_raw(2);
    world
        .register_component_hooks::<SpawnOnRemoval>()
        .on_remove(|mut world, _| {
            world
                .commands()
                .spawn(SceneMember(SceneInstanceId::from_raw(1)));
        });
    let entity = world.spawn((SceneMember(first), SpawnOnRemoval)).id();
    world.init_resource::<SceneMemberIndex>();
    assert_eq!(scene_members(&world, first).next(), Some(entity));
    world.entity_mut(entity).insert(SceneMember(second));
    assert!(scene_members(&world, first).next().is_none());
    assert_eq!(scene_members(&world, second).next(), Some(entity));
    world.despawn(entity);
    world.flush();
    assert!(scene_members(&world, second).next().is_none());
    let spawned = scene_members(&world, first).next().unwrap();
    world.entity_mut(spawned).remove::<SceneMember>();
    assert!(world.resource::<SceneMemberIndex>().0.is_empty());
}

#[test]
fn incomplete_retirement_retains_still_live_uuid_candidates_until_completed() {
    #[derive(Component)]
    struct PersistentSpawnHook;

    #[derive(Resource, Default)]
    struct RemainingSpawns(usize);

    let mut world = World::new();
    world.init_resource::<SceneManager>();
    world.init_resource::<Messages<SceneEvent>>();
    world.insert_resource(RemainingSpawns(10));

    let instance = SceneInstanceId::from_raw(41);
    let scene_id: AssetId = "0193f100-2222-7000-8000-000000000140".parse().unwrap();
    let kept_uuid: EntityUuid = "0193f100-2222-7000-8000-000000000141".parse().unwrap();
    let gone_uuid: EntityUuid = "0193f100-2222-7000-8000-000000000142".parse().unwrap();
    let stubborn_uuid: EntityUuid = "0193f100-2222-7000-8000-000000000143".parse().unwrap();

    world
        .register_component_hooks::<PersistentSpawnHook>()
        .on_remove(|mut world, _| {
            let remaining = &mut world.resource_mut::<RemainingSpawns>().0;
            if *remaining > 0 {
                *remaining -= 1;
                world.commands().spawn((
                    SceneMember(SceneInstanceId::from_raw(41)),
                    PersistentSpawnHook,
                ));
            }
        });

    let kept = world
        .spawn((
            SceneMember(instance),
            SceneEntityIdentity(LiveEntityAddress {
                instance,
                entity: kept_uuid,
            }),
            PersistentSpawnHook,
        ))
        .id();
    let gone = world
        .spawn((
            SceneMember(instance),
            SceneEntityIdentity(LiveEntityAddress {
                instance,
                entity: gone_uuid,
            }),
        ))
        .id();
    let mut entry = Instance::loading(scene_id);
    entry.state = SceneLoadState::Ready;
    entry.entities.insert(kept_uuid, kept);
    entry.entities.insert(gone_uuid, gone);
    let mut manager = world.resource_mut::<SceneManager>();
    manager.instances.insert(instance, entry);
    manager
        .uuid_candidates
        .entry(kept_uuid)
        .or_default()
        .insert(kept, instance);
    manager
        .uuid_candidates
        .entry(gone_uuid)
        .or_default()
        .insert(gone, instance);

    let other = SceneInstanceId::from_raw(42);
    let mut other_entry = Instance::loading(scene_id);
    other_entry.state = SceneLoadState::Ready;
    world
        .resource_mut::<SceneManager>()
        .instances
        .insert(other, other_entry);

    unload(&mut world, instance);
    assert!(
        world
            .resource::<SceneManager>()
            .unfinished_retirements
            .contains_key(&instance)
    );
    assert!(
        !world
            .resource::<SceneManager>()
            .uuid_candidates
            .contains_key(&gone_uuid)
    );

    // Transferred or still-live candidates owned by a sibling instance must never be evicted
    // when this instance completes its unfinished retirement.
    let stubborn = world
        .spawn((
            SceneMember(other),
            SceneEntityIdentity(LiveEntityAddress {
                instance: other,
                entity: stubborn_uuid,
            }),
        ))
        .id();
    world
        .resource_mut::<SceneManager>()
        .uuid_candidates
        .entry(stubborn_uuid)
        .or_default()
        .insert(stubborn, other);
    world
        .resource_mut::<SceneManager>()
        .unfinished_retirements
        .get_mut(&instance)
        .unwrap()
        .entry
        .entities
        .insert(stubborn_uuid, stubborn);

    // Add a still-live entity for `instance` and verify an incomplete retry preserves its candidate.
    world.resource_mut::<RemainingSpawns>().0 = 24;
    let live_member = world
        .spawn((
            SceneMember(instance),
            SceneEntityIdentity(LiveEntityAddress {
                instance,
                entity: kept_uuid,
            }),
            PersistentSpawnHook,
        ))
        .id();
    world
        .resource_mut::<SceneManager>()
        .uuid_candidates
        .entry(kept_uuid)
        .or_default()
        .insert(live_member, instance);
    // Keep a second live entity under `kept_uuid` that survives the first pass by holding another
    // entity reference in `unfinished_retirements` while `other` owns `stubborn`.
    let job = world
        .resource_mut::<SceneManager>()
        .unfinished_retirements
        .remove(&instance)
        .unwrap();
    retire(&mut world, instance, Some(job));
    assert!(
        world
            .resource::<SceneManager>()
            .unfinished_retirements
            .contains_key(&instance)
    );
    assert!(
        world
            .resource::<SceneManager>()
            .uuid_in_use(&world, stubborn_uuid, None)
    );

    // Now allow cleanup to finish and verify retirement completes while keeping `other`'s UUID live.
    world.resource_mut::<RemainingSpawns>().0 = 0;
    let job = world
        .resource_mut::<SceneManager>()
        .unfinished_retirements
        .remove(&instance)
        .unwrap();
    retire(&mut world, instance, Some(job));
    assert!(
        !world
            .resource::<SceneManager>()
            .unfinished_retirements
            .contains_key(&instance)
    );
    assert!(
        world
            .resource::<SceneManager>()
            .uuid_in_use(&world, stubborn_uuid, None)
    );
}

#[cfg(feature = "serde")]
#[test]
fn rollback_staging_retires_live_bridge_field_versions() {
    use super::bridge::{
        RuntimeBridgeLimits, RuntimeBridgeSession, RuntimeOp,
        live::{
            FencedWrite, LiveBridgeRequest, LiveBridgeResponse, LiveReceiptLimits, LiveSampleStamp,
            LiveWriteAtomicity, OperationKey, ReliableWriteBatch, ReliableWritePayload,
            SamplePhase, execute_live_bridge,
        },
    };
    use crate::{ScenePlugin, spatial::Transform};
    use nara_app::App;
    use nara_asset::AssetPlugin;
    use nara_reflect::{
        ComponentFieldPath, ComponentRegistryPlugin, ComponentTypeId, ComponentValue,
        RegisterRuntimeAccess, RuntimeComponentPermissions, Schema,
    };

    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    app.register_runtime_access::<Transform>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let world = app.world_mut().unwrap();

    let instance = SceneInstanceId::from_raw(77);
    let scene_id: AssetId = "0193f100-2222-7000-8000-000000000176".parse().unwrap();
    let uuid: EntityUuid = "0193f100-2222-7000-8000-000000000177".parse().unwrap();
    let entity = world
        .spawn((
            SceneMember(instance),
            SceneEntityIdentity(LiveEntityAddress {
                instance,
                entity: uuid,
            }),
            Transform::IDENTITY,
        ))
        .id();
    let mut entry = Instance::loading(scene_id);
    entry.state = SceneLoadState::Ready;
    entry.entities.insert(uuid, entity);
    let world_id = world.id();
    let mut manager = world.resource_mut::<SceneManager>();
    manager.world = Some(world_id);
    manager.instances.insert(instance, entry);

    RuntimeBridgeSession::open_live(
        world,
        1,
        RuntimeBridgeLimits::default(),
        LiveReceiptLimits::default(),
    )
    .unwrap();
    let payload = ReliableWritePayload {
        fence: Default::default(),
        expected_revision: None,
        atomicity: LiveWriteAtomicity::Batch,
        operations: vec![FencedWrite {
            operation: RuntimeOp::WriteField {
                target: LiveEntityAddress {
                    instance,
                    entity: uuid,
                },
                component: ComponentTypeId::new(Transform::COMPONENT_ID),
                path: "translation.x".parse::<ComponentFieldPath>().unwrap(),
                value: ComponentValue::f64(3.0).unwrap(),
            },
            expected_value: None,
            expected_field_version: None,
        }],
    };
    let key = OperationKey {
        session_epoch: 1,
        caller_id: 1,
        op_id: 1,
        request_digest: payload.digest().unwrap(),
    };
    let stamp = LiveSampleStamp {
        session_epoch: 1,
        control_gen: 0,
        fixed_tick: 1,
        sample_phase: SamplePhase::PostFixed,
    };
    let write_resp = execute_live_bridge(
        world,
        stamp,
        LiveBridgeRequest::ReliableWrite(ReliableWriteBatch { key, payload }),
    );
    assert!(
        matches!(
            write_resp,
            LiveBridgeResponse::Receipt(receipt) if receipt.committed_prefix == 1
        ),
        "unexpected write response: {write_resp:?}"
    );
    let before = execute_live_bridge(
        world,
        stamp,
        LiveBridgeRequest::ReadField {
            session_epoch: 1,
            target: LiveEntityAddress {
                instance,
                entity: uuid,
            },
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: "translation.x".parse().unwrap(),
        },
    );
    assert!(
        matches!(
            before,
            LiveBridgeResponse::Field {
                field_version: 1,
                ..
            }
        ),
        "unexpected pre-rollback read: {before:?}"
    );

    rollback_staging(world, instance, false);

    // Recreate an entity at the same address; its field version must have been cleared by rollback_staging.
    let revived = world
        .spawn((
            SceneMember(instance),
            SceneEntityIdentity(LiveEntityAddress {
                instance,
                entity: uuid,
            }),
            Transform::IDENTITY,
        ))
        .id();
    let mut entry = Instance::loading(scene_id);
    entry.state = SceneLoadState::Ready;
    entry.entities.insert(uuid, revived);
    world
        .resource_mut::<SceneManager>()
        .instances
        .insert(instance, entry);
    let after = execute_live_bridge(
        world,
        stamp,
        LiveBridgeRequest::ReadField {
            session_epoch: 1,
            target: LiveEntityAddress {
                instance,
                entity: uuid,
            },
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: "translation.x".parse().unwrap(),
        },
    );
    assert!(
        matches!(
            after,
            LiveBridgeResponse::Field {
                field_version: 0,
                ..
            }
        ),
        "expected cleared field version after rollback_staging, got: {after:?}"
    );
}
