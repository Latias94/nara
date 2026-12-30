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
        MigratedInboundRecord, PartitionChunkLedger, PersistentWorldMember, PlacementRestore,
    },
};

use super::{
    SceneActivationGate, SceneActivationKey, SceneAsset, SceneAssetError, SceneChunkLifecycleEvent,
    SceneChunkLifecyclePhase, ScenePrePublishContext, ScenePrePublishHooks, SceneRegistry,
    SceneWorkBudget, StepBudgetTracker,
};
pub(crate) use crate::SceneInstanceId;

mod preparation;
mod publication;
mod retirement;

pub(super) use preparation::update_scenes;
use preparation::{RegionStructure, instantiate_pending};
use publication::{commit_instance, commit_scene, has_required_component};
use retirement::{
    ancestor_chain, retire_with_budget, rollback_staging, rollback_sync_staging, unload,
};
#[cfg(test)]
use retirement::{retire, scene_members};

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
    let Some(&SceneMember(owner)) = world.get::<SceneMember>(ctx.entity) else {
        return;
    };
    if let Some(mut index) = world.get_resource_mut::<SceneMemberIndex>() {
        index.0.entry(owner).or_default().insert(ctx.entity);
    }
}

// Bevy calls discard before both replacement and removal, with the old value still present.
fn unindex_member(mut world: DeferredWorld, ctx: HookContext) {
    let Some(&SceneMember(owner)) = world.get::<SceneMember>(ctx.entity) else {
        return;
    };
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
    #[error(transparent)]
    PartitionLedger(#[from] crate::partition::PartitionLedgerError),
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
        cursor: Option<Box<IncrementalScenePrepare>>,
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
    planned_revision: Option<(u64, u64)>,
    structure: RegionStructure,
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
    gated: bool,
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
            gated: false,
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

#[derive(Resource)]
pub(super) struct SceneRetirementHook(pub(super) fn(&mut World, SceneInstanceId));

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
    region_instances: BTreeMap<RegionId, SceneInstanceId>,
    // A replacement may prepare while the previous generation still owns physical members.
    retiring_regions: BTreeMap<RegionId, SceneInstanceId>,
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
        let Ok(instance) = self.reserve_instance(scene_id) else {
            return SceneInstanceId(0);
        };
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
        let Ok(instance) = self.reserve_instance(scene_id) else {
            return SceneInstanceId(0);
        };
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

    fn next_id(&mut self) -> Option<u64> {
        self.next = self.next.checked_add(1)?;
        Some(self.next)
    }

    fn reserve_instance(&mut self, scene_id: AssetId) -> Result<SceneInstanceId, SceneError> {
        self.reserve_region_instance(scene_id, None)
    }

    fn reserve_region_instance(
        &mut self,
        scene_id: AssetId,
        region: Option<RegionId>,
    ) -> Result<SceneInstanceId, SceneError> {
        let Some(id) = self.next_id() else {
            // Infallible queue APIs report terminal failure through the reserved zero ID.
            // Never enqueue it, supersede a switch, or bind it to an owner.
            let message = "scene instance IDs exhausted".to_owned();
            let mut entry = Instance::loading_region(scene_id, None, 0);
            entry.state = SceneLoadState::Failed(message.clone());
            self.instances.insert(SceneInstanceId(0), entry);
            return Err(SceneError::LoadFailed {
                reference: AssetProductRef::primary(scene_id),
                message,
            });
        };
        let instance = SceneInstanceId(id);
        // Instance IDs already form a monotonic clock. No per-region tombstones are needed.
        let generation = if let Some(region) = region {
            self.region_instances.insert(region, instance);
            id
        } else {
            0
        };
        self.instances.insert(
            instance,
            Instance::loading_region(scene_id, region, generation),
        );
        Ok(instance)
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

    fn release_region(&mut self, instance: SceneInstanceId) {
        if let Some(region) = self.instances.get(&instance).and_then(|e| e.region)
            && self.region_instances.get(&region) == Some(&instance)
        {
            if self.instances[&instance].state.is_ready() {
                self.retiring_regions.insert(region, instance);
            }
            self.region_instances.remove(&region);
        }
    }

    pub fn despawn_scene(&mut self, instance: SceneInstanceId) {
        if self.instances.contains_key(&instance) {
            self.release_region(instance);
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

    // IDs are issued monotonically. A retired ID must never become a standalone chunk.
    pub(crate) fn issued_instance_id(&self, instance: SceneInstanceId) -> bool {
        (1..=self.next).contains(&instance.raw())
    }

    pub(crate) fn ready_region_activation(
        &self,
        instance: SceneInstanceId,
    ) -> Option<SceneActivationKey> {
        let entry = self.instances.get(&instance)?;
        let region = entry.region?;
        (entry.state.is_ready() && self.region_instances.get(&region) == Some(&instance))
            .then_some(SceneActivationKey::new(region, instance, entry.generation))
    }

    /// A published visit has left the active index and teardown is still pending.
    #[must_use]
    pub fn is_region_retiring(&self, region: RegionId) -> bool {
        self.retiring_regions.contains_key(&region)
    }

    /// Both partition preloads and direct region loads register here, in region order.
    pub(crate) fn ready_region_activations(&self) -> impl Iterator<Item = SceneActivationKey> + '_ {
        self.region_instances
            .values()
            .filter_map(|&instance| self.ready_region_activation(instance))
    }

    #[must_use]
    pub fn resolve_live_entity(&self, world: &World, address: LiveEntityAddress) -> Option<Entity> {
        if self.world != Some(world.id()) {
            return None;
        }
        let &entity = self.entities(address.instance)?.get(&address.entity)?;
        has_live_identity(world, address, entity).then_some(entity)
    }

    pub(crate) fn live_entities_after<'a>(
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

#[test]
fn exhausted_ids_cannot_replace_live_regions_or_enqueue_zero() {
    let scene = AssetId::try_from_bytes([1; 16]).unwrap();
    let region = RegionId::new(scene, [0; 3]);
    let mut manager = SceneManager {
        next: u64::MAX - 1,
        ..Default::default()
    };
    let last = manager.load_region_scene(region);
    assert_eq!(manager.generation(last), Some(u64::MAX));
    let failed = manager.load_region_scene(RegionId::new(scene, [1; 3]));
    assert!(manager.state(failed).is_some_and(SceneLoadState::is_failed));
    assert_eq!(manager.load_region_scene(region), last);
    assert_eq!(manager.pending.len(), 1);
    assert_eq!(manager.region_instances.len(), 1);
    let preload = manager.preload_scene(scene);
    assert!(
        manager
            .preload_progress(preload)
            .is_some_and(SceneLoadProgress::is_failed)
    );
}
