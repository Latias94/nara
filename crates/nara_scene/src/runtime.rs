pub mod bridge;
mod dependency_validation;
#[cfg(all(feature = "hot-reload", any(unix, windows)))]
mod hot_reload;
mod manager;
mod prefab_asset;
pub(crate) mod tilemap;

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::{Arc, OnceLock, RwLock},
};

use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, RollbackCompatibility,
};
use nara_asset::{
    ASSET_PLUGIN_ID, AssetAppExt, AssetDependencyEdge, AssetDependencyKind, AssetError,
    AssetLoadContext, AssetLoadSet, AssetLoader, AssetProductRef, NpakEntryKind, RuntimeAssetMode,
    RuntimeAssetSource,
};
use nara_core::AssetId;
use nara_ecs::{Component, DetectChangesMut, IntoScheduleConfigs, Resource};
use nara_reflect::{COMPONENT_REGISTRY_PLUGIN_ID, RegisterSchema, Schema, SchemaPropertyOps};
use thiserror::Error;

use crate::{
    cooked::{CookedRegistry, CookedScene, CookedSceneError, PreparedScene},
    spatial::{AudioReverbZone3d, AudioVelocity3d, SpatialAudio3d},
};

use crate::cooked::{UnknownComponentPolicy, registry::ComponentRegistration};
pub(crate) use crate::lifecycle::{
    SCENE_PLUGIN_ID, SceneActivationGate, SceneActivationKey, SceneChunkLifecycleEvent,
    SceneChunkLifecyclePhase, SceneInstanceId, ScenePrePublishContext, ScenePrePublishHooks,
    SceneUpdateSet, SceneWorkBudget, StepBudgetTracker,
};
use dependency_validation::SharedDependencyKinds;
pub use dependency_validation::{
    SceneDependencyKinds, register_optional_scene_dependencies, register_scene_dependency_kinds,
    register_scene_dependency_validator,
};
#[cfg(all(feature = "hot-reload", any(unix, windows)))]
pub use hot_reload::{
    HotReloadInstanceDecision, HotReloadInstancePolicy, HotReloadRejection, HotReloadRestore,
    HotReloadStatePreserver, SceneHotReloadCoordinator, SceneHotReloadEvent,
    SceneHotReloadImpactPlan, SceneHotReloadPlugin,
};
pub(crate) use manager::SceneRetryStamp;
pub use manager::{
    LiveEntityAddress, MigrationReceipt, MigrationTarget, PrefabCommandsExt,
    PrefabInstantiateOptions, PrefabMember, PrefabOrigin, PrefabParentUnloadPolicy, PrefabReady,
    PrefabSpawnBuilder, PrefabSpawnFailed, PrefabSpawnOutcome, PrefabSpawnRequest,
    PrefabSpawnRequests, PrefabSpawnTicket, SceneEntityRef, SceneError, SceneEvent,
    SceneInstantiateOptions, SceneLoadProgress, SceneLoadState, SceneManager, SceneMember,
    ScenePreloadId, SceneSpawnOptions, SceneSpawnOutcome, SceneTransition, SceneTransitionClock,
    SceneTransitionEvent, SceneTransitionKind, SceneTransitionPhase, SceneTransitionRequest,
    instantiate_prefab_asset_sync, instantiate_prefab_sync, instantiate_scene_asset_sync,
    instantiate_scene_sync, load_scene_path, switch_scene_asset_sync,
    switch_scene_asset_sync_with_options, switch_scene_path, switch_scene_path_sync,
    switch_scene_sync,
};
pub use prefab_asset::{PrefabAsset, PrefabAssetLoader};

/// Validated NSCN bytes with the immediate and deferred product references required by their
/// component values.
#[derive(Clone, Debug)]
pub struct SceneAsset {
    // A map bundle's primary product is its tileset. Keep the loader's exact
    // scene product for leases and reloads, including after a snapshot clone.
    product: Option<AssetProductRef>,
    pub(crate) layout: Arc<crate::cooked::SceneLayout>,
}

impl SceneAsset {
    fn root(&self, id: AssetId) -> AssetProductRef {
        self.product
            .filter(|reference| reference.source_id() == id)
            .unwrap_or_else(|| AssetProductRef::primary(id))
    }

    pub fn from_cooked(bytes: impl Into<Arc<[u8]>>) -> Result<Self, CookedSceneError> {
        Self::read_cooked(bytes.into(), |_| Ok(()))
    }

    fn read_cooked<E: From<CookedSceneError>>(
        bytes: Arc<[u8]>,
        inspect: impl FnOnce(&CookedScene<'_>) -> Result<(), E>,
    ) -> Result<Self, E> {
        Ok(Self {
            product: None,
            layout: Arc::new(crate::cooked::SceneLayout::parse(bytes, inspect)?),
        })
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.layout.bytes
    }

    #[must_use]
    pub fn asset_dependencies(&self) -> &[AssetProductRef] {
        &self.layout.assets
    }

    #[must_use]
    pub fn deferred_asset_dependencies(&self) -> &[AssetProductRef] {
        &self.layout.deferred_assets
    }
}

/// Reads an NSCN or compiles an authored scene and its prefabs with the running game's Schema.
#[derive(Clone, Default)]
pub struct SceneAssetLoader {
    codecs: Arc<RwLock<SceneCodecs>>,
    dependency_kinds: SharedDependencyKinds,
}

#[derive(Clone, Default)]
struct SceneCodecs {
    native: Option<Arc<CookedRegistry>>,
    #[cfg(feature = "cook")]
    authoring: Arc<nara_reflect::ComponentSchemaCatalog>,
}

impl AssetLoader for SceneAssetLoader {
    type Asset = SceneAsset;
    type Error = SceneAssetError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Scene)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<SceneAsset, SceneAssetError> {
        let (bytes, embedded_prefabs) = match context.mode() {
            RuntimeAssetMode::Cooked => (Arc::from(bytes), BTreeSet::new()),
            #[cfg(feature = "cook")]
            RuntimeAssetMode::Source => {
                let (cooked, prefabs) = self.with_source_documents(
                    bytes,
                    context,
                    nara_asset::SCENE_IMPORTER,
                    |_, scene, schemas, load| crate::cook::cook_scene(scene, schemas, load),
                )?;
                (cooked.bytes.into(), prefabs)
            }
            #[cfg(not(feature = "cook"))]
            RuntimeAssetMode::Source => return Err(SceneAssetError::SourceDisabled),
        };
        let mut asset = SceneAsset::read_cooked(bytes, |scene| {
            let registry = self.native_registry()?;
            // Loaders need only declared dependency visitors. Other payloads are
            // decoded by the budgeted cursor after row selection.
            let kinds = self.dependency_kinds.snapshot()?;
            let prepared = scene.dependency_columns(&registry, |id, _| kinds.contains(id))?;
            record_scene_dependencies(
                &kinds,
                context,
                &prepared,
                NpakEntryKind::Scene,
                &embedded_prefabs,
                scene.asset_dependencies(),
                scene.deferred_asset_dependencies(),
            )
        })?;
        asset.product = Some(context.reference());
        Ok(asset)
    }
}

impl SceneAssetLoader {
    /// Configures typed dependency kinds for loading assets outside an app.
    #[must_use]
    pub fn with_dependency_kinds(mut self, kinds: SceneDependencyKinds) -> Self {
        self.dependency_kinds = SharedDependencyKinds::new(kinds);
        self
    }

    fn native_registry(&self) -> Result<Arc<CookedRegistry>, SceneAssetError> {
        if let Some(native) = &self
            .codecs
            .read()
            .map_err(|_| SceneAssetError::SchemaUnavailable)?
            .native
        {
            return Ok(Arc::clone(native));
        }
        static BUILTINS: OnceLock<Arc<CookedRegistry>> = OnceLock::new();
        if let Some(native) = BUILTINS.get() {
            return Ok(Arc::clone(native));
        }
        let mut registry = CookedRegistry::new();
        registry.register_builtins()?;
        Ok(Arc::clone(BUILTINS.get_or_init(|| Arc::new(registry))))
    }
}

fn record_scene_dependencies(
    validators: &SceneDependencyKinds,
    context: &mut AssetLoadContext<'_>,
    prepared: &PreparedScene<'_>,
    owner_kind: NpakEntryKind,
    embedded_prefabs: &BTreeSet<AssetProductRef>,
    required: &[AssetProductRef],
    deferred: &[AssetProductRef],
) -> Result<(), SceneAssetError> {
    let mut kinds = BTreeMap::new();
    validators
        .validate(context.id(), prepared, |reference, expected| {
            if reference == context.reference() {
                return Ok(owner_kind);
            }
            if embedded_prefabs.contains(&reference) && expected != NpakEntryKind::Prefab {
                return Ok(NpakEntryKind::Prefab);
            }
            match kinds.entry(reference) {
                Entry::Vacant(entry) => {
                    entry.insert(expected);
                }
                Entry::Occupied(entry) if *entry.get() != expected => {
                    return Err(SceneError::ConflictingDependencyKinds {
                        reference,
                        first: *entry.get(),
                        second: expected,
                    });
                }
                Entry::Occupied(_) => {}
            }
            Ok(expected)
        })
        .map_err(Box::new)?;
    for (references, kind) in [
        (required, AssetDependencyKind::Hard),
        (deferred, AssetDependencyKind::Weak),
    ] {
        for &reference in references {
            context.record_dependency(AssetDependencyEdge::new(
                reference,
                kinds.get(&reference).copied(),
                kind,
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "cook")]
type ReadPrefabSource<'a> =
    dyn FnMut(AssetId) -> Result<crate::authoring::SceneDocument, String> + 'a;

#[cfg(feature = "cook")]
impl SceneAssetLoader {
    fn with_source_documents<T>(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
        importer: &'static str,
        compile: impl FnOnce(
            AssetId,
            &crate::authoring::SceneDocument,
            &nara_reflect::ComponentSchemaCatalog,
            &mut ReadPrefabSource<'_>,
        ) -> Result<T, crate::cook::CookSceneError>,
    ) -> Result<(T, BTreeSet<AssetProductRef>), SceneAssetError> {
        use crate::authoring::SceneDocument;

        fn parse(
            bytes: &[u8],
            schemas: &nara_reflect::ComponentSchemaCatalog,
        ) -> Result<SceneDocument, SceneAssetError> {
            if bytes.len() > crate::MAX_SOURCE_DOCUMENT_BYTES {
                return Err(SceneAssetError::SourceTooLarge);
            }
            Ok(SceneDocument::parse_with(
                std::str::from_utf8(bytes)?,
                schemas.components(),
            )?)
        }

        let schemas = self
            .codecs
            .read()
            .map_err(|_| SceneAssetError::SchemaUnavailable)?
            .authoring
            .clone();
        if context
            .meta()
            .is_some_and(|meta| meta.importer() != importer)
        {
            return Err(SceneAssetError::WrongImporter {
                id: context.id(),
                expected: importer,
            });
        }
        let scene = parse(bytes, &schemas)?;
        let mut prefab_read_error = None;
        let mut embedded_prefabs = BTreeSet::new();
        let cooked = compile(context.id(), &scene, &schemas, &mut |id| {
            if context
                .meta_for(id)
                .is_some_and(|meta| meta.importer() != nara_asset::PREFAB_IMPORTER)
            {
                return Err(SceneAssetError::WrongImporter {
                    id,
                    expected: nara_asset::PREFAB_IMPORTER,
                }
                .to_string());
            }
            let bytes = context.read_dependency(id, None).map_err(|error| {
                let message = error.to_string();
                // Prefab expansion only retains the display text of callback errors.
                prefab_read_error = Some(error);
                message
            })?;
            embedded_prefabs.insert(AssetProductRef::primary(id));
            parse(&bytes, &schemas).map_err(|error| error.to_string())
        });
        if let Some(error) = prefab_read_error {
            return Err(error.into());
        }
        Ok((cooked?, embedded_prefabs))
    }
}

#[derive(Debug, Error)]
pub enum SceneAssetError {
    #[error(transparent)]
    Cooked(#[from] CookedSceneError),
    #[error("source scene or prefab loading requires the 'cook' feature")]
    SourceDisabled,
    #[error("the scene Schema catalog is unavailable")]
    SchemaUnavailable,
    #[error(transparent)]
    Dependencies(#[from] Box<SceneError>),
    #[cfg(feature = "cook")]
    #[error("authored scene or prefab exceeds 64 MiB")]
    SourceTooLarge,
    #[cfg(feature = "cook")]
    #[error("asset '{id}' does not use the '{expected}' importer")]
    WrongImporter { id: AssetId, expected: &'static str },
    #[cfg(feature = "cook")]
    #[error("scene or prefab source is not UTF-8: {0}")]
    Utf8(#[from] std::str::Utf8Error),
    #[cfg(feature = "cook")]
    #[error(transparent)]
    Document(#[from] crate::authoring::SceneDocumentError),
    #[cfg(feature = "cook")]
    #[error("{0}")]
    Source(#[from] nara_asset::AssetLoadError),
    #[cfg(feature = "cook")]
    #[error(transparent)]
    Cook(#[from] crate::cook::CookSceneError),
}

/// Native component codecs used by `SceneManager`.
#[derive(Resource)]
pub struct SceneRegistry {
    loader: SceneAssetLoader,
}

impl SceneRegistry {
    /// Looks up native Schema field operations by the stable component ID.
    pub fn schema_properties(
        &self,
        component: &nara_reflect::ComponentTypeId,
    ) -> Option<SchemaPropertyOps> {
        self.loader
            .native_registry()
            .ok()?
            .schema_properties(component)
    }

    /// Decodes a candidate with this registry, checks its typed references against `source`,
    /// and runs application validation on the decoded rows. The caller stages dependency payloads
    /// separately and can mount `source` after this check succeeds.
    pub fn validate_asset<T>(
        &self,
        scene_id: AssetId,
        asset: &SceneAsset,
        source: &RuntimeAssetSource,
        validate: impl FnOnce(&PreparedScene<'_>) -> Result<T, String>,
    ) -> Result<T, SceneError> {
        let scene = CookedScene::parse(asset.bytes())?;
        let prepared = self.prepare(&scene, scene_id, Some(source), None)?;
        validate(&prepared).map_err(|message| SceneError::ValidationFailed { scene_id, message })
    }

    fn prepare<'a>(
        &self,
        scene: &'a CookedScene<'_>,
        scene_id: AssetId,
        source: Option<&RuntimeAssetSource>,
        preload_source: Option<&RuntimeAssetSource>,
    ) -> Result<PreparedScene<'a>, SceneError> {
        self.prepare_with_policy(
            scene,
            scene_id,
            source,
            preload_source,
            UnknownComponentPolicy::Reject,
        )
    }

    fn prepare_with_policy<'a>(
        &self,
        scene: &'a CookedScene<'_>,
        scene_id: AssetId,
        source: Option<&RuntimeAssetSource>,
        preload_source: Option<&RuntimeAssetSource>,
        unknown: UnknownComponentPolicy,
    ) -> Result<PreparedScene<'a>, SceneError> {
        let native = self.loader.native_registry()?;
        let prepared = scene.prepare_with_policy(&native, unknown)?;
        // A remount leaves previously loaded handles bound to their original types.
        if let Some(preload_source) = preload_source
            && Some(preload_source) != source
        {
            self.validate_asset_references(Some(preload_source), scene_id, &prepared)?;
        }
        self.validate_asset_references(source, scene_id, &prepared)?;
        Ok(prepared)
    }

    pub(crate) fn native_registry(&self) -> Result<Arc<CookedRegistry>, SceneError> {
        Ok(self.loader.native_registry()?)
    }

    pub(crate) fn validate_prepared_references(
        &self,
        scene_id: AssetId,
        source: Option<&RuntimeAssetSource>,
        preload_source: Option<&RuntimeAssetSource>,
        prepared: &PreparedScene<'_>,
    ) -> Result<(), SceneError> {
        if let Some(preload_source) = preload_source
            && Some(preload_source) != source
        {
            self.validate_asset_references(Some(preload_source), scene_id, prepared)?;
        }
        self.validate_asset_references(source, scene_id, prepared)
    }

    fn validate_asset_references(
        &self,
        source: Option<&RuntimeAssetSource>,
        scene_id: AssetId,
        prepared: &PreparedScene<'_>,
    ) -> Result<(), SceneError> {
        self.loader
            .dependency_kinds
            .snapshot()?
            .validate(scene_id, prepared, |reference, _| {
                let actual = source
                    .ok_or(AssetError::MissingRuntimeSource)?
                    .backend()
                    .product_kind(reference)?;
                actual.ok_or_else(|| {
                    if reference.is_primary() {
                        AssetError::UnknownRuntimeKind(reference.source_id()).into()
                    } else {
                        AssetError::UnknownRuntimeProductKind(reference).into()
                    }
                })
            })
    }
}

pub trait RegisterSceneComponent {
    /// Registers both the native scene codec and its discoverable Schema.
    /// Re-registering an installed native type has no effect.
    fn register_scene_component<T: Component + Schema>(&mut self) -> Result<&mut Self, SceneError>;
}

impl RegisterSceneComponent for App {
    fn register_scene_component<T: Component + Schema>(&mut self) -> Result<&mut Self, SceneError> {
        register_native(
            self,
            &ComponentRegistration::of::<T>(),
            App::register_schema::<T>,
        )
    }
}

type RegisterCatalog = fn(&mut App) -> Result<&mut App, nara_reflect::SchemaRegistrationError>;

#[inline(never)]
pub(crate) fn register_builtin(
    app: &mut App,
    native: &ComponentRegistration,
    register: RegisterCatalog,
    ensure: RegisterCatalog,
) -> Result<(), Box<SceneError>> {
    if app.world().contains_resource::<SceneRegistry>() {
        register_native(app, native, register).map_err(Box::new)?;
    }
    if nara_reflect::component_registry(app.world()).is_some() {
        ensure(app).map_err(SceneError::from)?;
    }
    Ok(())
}

#[inline(never)]
fn register_native<'a>(
    app: &'a mut App,
    descriptor: &ComponentRegistration,
    register: RegisterCatalog,
) -> Result<&'a mut App, SceneError> {
    let registry = app
        .world()
        .get_resource::<SceneRegistry>()
        .ok_or(SceneError::MissingPlugin)?;
    let shared = Arc::clone(&registry.loader.codecs);
    let current = registry.loader.native_registry()?;
    let registration = if current.contains_registration(descriptor) {
        None
    } else {
        Some(current.prepare_registration(descriptor)?)
    };
    drop(current);
    let matching_schema = nara_reflect::component_registry(app.world())
        .and_then(|catalog| catalog.get(descriptor.component))
        .is_some_and(|registered| {
            (descriptor.cached_schema)()
                .is_ok_and(|schema| registered.schema_hash() == schema.schema_hash())
        });
    if !matching_schema {
        register(app)?;
    }
    let world = app.world_mut()?;
    // A registration callback may itself register another component. Build from its
    // latest published snapshot and leave the write lock free of external work.
    let mut next = shared
        .read()
        .map_err(|_| SceneAssetError::SchemaUnavailable)?
        .clone();
    let native = next
        .native
        .as_mut()
        .ok_or(SceneAssetError::SchemaUnavailable)?;
    let mut changed = false;
    if let Some(registration) = registration
        && !native.contains_registration(descriptor)
    {
        Arc::make_mut(native).insert_registration(registration)?;
        changed = true;
    }
    #[cfg(feature = "cook")]
    {
        let registered = nara_reflect::component_registry(world)
            .ok_or(nara_reflect::SchemaRegistrationError::MissingRegistry)?;
        if registered.fingerprint() != next.authoring.fingerprint() {
            next.authoring = Arc::new(registered.clone());
            changed = true;
        }
    }
    if !changed {
        return Ok(app);
    }
    fn swap_snapshot<T>(current: &mut Arc<T>, next: &mut Arc<T>) {
        if let (Some(current), Some(next)) = (Arc::get_mut(current), Arc::get_mut(next)) {
            std::mem::swap(current, next);
        } else {
            std::mem::swap(current, next);
        }
    }
    {
        let mut guard = shared
            .write()
            .map_err(|_| SceneAssetError::SchemaUnavailable)?;
        if let (Some(current), Some(new)) = (&mut guard.native, &mut next.native) {
            swap_snapshot(current, new);
        }
        #[cfg(feature = "cook")]
        swap_snapshot(&mut guard.authoring, &mut next.authoring);
    }
    drop(next);
    world.resource_mut::<SceneRegistry>().set_changed();
    Ok(app)
}
#[derive(Clone, Copy, Debug, Default)]
pub struct ScenePlugin;

const DECLARATION: PluginDeclaration = PluginDeclaration::new(
    SCENE_PLUGIN_ID,
    PluginCategory::Runtime,
)
.with_rollback_compatibility(RollbackCompatibility::Incompatible {
    reason: "Scene activation depends on asynchronous asset readiness and changes world topology",
})
.requires_plugins(&[ASSET_PLUGIN_ID, COMPONENT_REGISTRY_PLUGIN_ID]);

pub(crate) fn cpu_pressure(
    ledger: Option<&nara_asset::MemoryLedgerResource>,
) -> nara_core::MemoryPressureLevel {
    ledger
        .map(|ledger| ledger.pressure(nara_core::MemoryDomainClass::CpuLinear))
        .unwrap_or_default()
}

fn maintain_pool(world: &mut nara_ecs::World) {
    if world.contains_resource::<crate::EntityPool>() {
        let pressure = cpu_pressure(world.get_resource());
        world.resource_scope(|world, mut pool: nara_ecs::Mut<crate::EntityPool>| {
            pool.trim_for_pressure(world, pressure)
        });
    }
}

impl Plugin for ScenePlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let mut native = CookedRegistry::new();
        native
            .register_builtins()
            .map_err(|error| PluginError::SetupFailed {
                plugin: SCENE_PLUGIN_ID,
                message: error.to_string(),
            })?;
        let dependency_kinds = app
            .world_mut()?
            .get_resource_or_init::<SharedDependencyKinds>()
            .clone();
        let loader = SceneAssetLoader {
            dependency_kinds,
            codecs: Arc::new(RwLock::new(SceneCodecs {
                native: Some(Arc::new(native)),
                #[cfg(feature = "cook")]
                authoring: Arc::default(),
            })),
        };
        app.ensure_schema::<crate::Tags>()
            .and_then(|app| app.ensure_schema::<crate::Spline2d>())
            .and_then(|app| app.ensure_schema::<crate::Spline3d>())
            .and_then(|app| app.ensure_schema::<AudioReverbZone3d>())
            .and_then(|app| app.ensure_schema::<AudioVelocity3d>())
            .and_then(|app| app.ensure_schema::<SpatialAudio3d>())
            .and_then(|app| app.ensure_schema::<crate::WorldWind3d>())
            .and_then(|app| app.ensure_schema::<crate::spatial::FloatingOrigin3d>())
            .and_then(|app| app.ensure_schema::<crate::spatial::StreamingSource3d>())
            .and_then(|app| app.ensure_schema::<crate::spatial::StreamingVolume3d>())
            .and_then(|app| app.ensure_schema::<crate::spatial::WorldPartitionGridSource>())
            .and_then(|app| app.register_schema::<PrefabOrigin>())
            .and_then(|app| app.register_schema::<PrefabMember>())
            .map_err(|error| PluginError::SetupFailed {
                plugin: SCENE_PLUGIN_ID,
                message: error.to_string(),
            })?;
        app.register_asset_loader(loader.clone())?
            .register_asset_loader(PrefabAssetLoader::new(loader.clone()))?
            .register_asset_loader(nara_asset::tilemap::TileSetLoader)?
            .insert_resource(SceneRegistry { loader })?
            .init_resource::<SceneWorkBudget>()?
            .init_resource::<SceneActivationGate>()?
            .init_resource::<ScenePrePublishHooks>()?
            .init_resource::<crate::partition::PartitionEntityStateAppliers>()?
            .init_resource::<manager::SceneMemberIndex>()?
            .init_resource::<PrefabSpawnRequests>()?
            .init_resource::<SceneManager>()?;
        #[cfg(feature = "serde")]
        app.insert_resource(manager::SceneRetirementHook(bridge::live::retire_instance))?;
        let transitions = app
            .world()
            .resource::<SceneManager>()
            .transition_controller();
        app.configure_sets(
            CoreStage::TaskUpdate,
            SceneUpdateSet
                .after(AssetLoadSet::Refresh)
                .before(crate::spatial::SpatialTaskSet::Partition),
        )?;
        app.insert_resource(transitions)?
            .add_message::<PrefabSpawnFailed>()?
            .add_message::<SceneEvent>()?
            .add_message::<SceneChunkLifecycleEvent>()?
            .add_message::<SceneTransitionEvent>()?
            .add_systems(
                CoreStage::TaskUpdate,
                (
                    manager::refresh_scene_leases,
                    manager::update_scenes,
                    maintain_pool,
                )
                    .chain()
                    .in_set(SceneUpdateSet)
                    .after(AssetLoadSet::Publish),
            )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use nara_asset::AssetPlugin;
    use nara_reflect::{ComponentRegistryError, ComponentRegistryPlugin, SchemaRegistrationError};

    use super::*;

    #[derive(Component, Schema)]
    #[schema(id = "test.SceneFirst", version = 1)]
    struct First;

    #[derive(Component, Schema)]
    #[schema(id = "test.SceneSecond", version = 1)]
    struct Second;

    #[derive(Component, Schema)]
    #[schema(id = "test.SceneConflict", version = 1)]
    struct AuthoringOnly;

    #[derive(Component, Schema)]
    #[schema(id = "test.SceneConflict", version = 2)]
    struct Conflicting;

    #[test]
    fn registration_callbacks_can_read_and_extend_the_registry() {
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
            .unwrap();
        register_native(&mut app, &ComponentRegistration::of::<First>(), |app| {
            let registry = app.world().resource::<SceneRegistry>();
            assert!(registry.loader.codecs.try_write().is_ok());
            app.register_scene_component::<Second>().unwrap();
            app.register_schema::<First>()
        })
        .unwrap();
        let snapshot = app
            .world()
            .resource::<SceneRegistry>()
            .native_registry()
            .unwrap();
        assert!(snapshot.contains::<First>());
        assert!(snapshot.contains::<Second>());
    }

    #[test]
    fn scene_registry_changes_only_when_a_new_codec_is_published() {
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
            .unwrap();
        app.register_schema::<AuthoringOnly>().unwrap();
        app.world_mut().unwrap().clear_trackers();
        assert!(!app.world().is_resource_changed::<SceneRegistry>());
        app.register_scene_component::<First>().unwrap();
        assert!(app.world().is_resource_changed::<SceneRegistry>());

        app.world_mut().unwrap().clear_trackers();
        app.register_scene_component::<First>().unwrap();
        assert!(!app.world().is_resource_changed::<SceneRegistry>());
        assert!(app.register_scene_component::<Conflicting>().is_err());
        assert!(!app.world().is_resource_changed::<SceneRegistry>());
        app.register_scene_component::<AuthoringOnly>().unwrap();
        assert!(app.world().is_resource_changed::<SceneRegistry>());
    }

    #[test]
    fn scene_registration_reuses_unique_registries_and_preserves_active_snapshots() {
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
            .unwrap();
        let loader = app.world().resource::<SceneRegistry>().loader.clone();
        let native_ptr = Arc::as_ptr(&loader.native_registry().unwrap());
        app.register_scene_component::<First>().unwrap();
        app.register_scene_component::<First>().unwrap();
        let snapshot = loader.native_registry().unwrap();
        assert_eq!(Arc::as_ptr(&snapshot), native_ptr);
        assert!(snapshot.contains::<First>());

        app.register_schema::<AuthoringOnly>().unwrap();
        #[cfg(feature = "cook")]
        let authoring_ptr = Arc::as_ptr(&loader.codecs.read().unwrap().authoring);
        app.register_scene_component::<Second>().unwrap();
        assert!(!snapshot.contains::<Second>());
        let native = loader.native_registry().unwrap();
        assert!(native.contains::<First>());
        assert!(native.contains::<Second>());
        #[cfg(feature = "cook")]
        {
            let codecs = loader.codecs.read().unwrap();
            assert_eq!(Arc::as_ptr(&codecs.authoring), authoring_ptr);
            assert!(codecs.authoring.get(AuthoringOnly::COMPONENT_ID).is_some());
            assert!(codecs.authoring.get(Second::COMPONENT_ID).is_some());
        }

        assert!(matches!(
            app.register_scene_component::<Conflicting>(),
            Err(SceneError::Registration(SchemaRegistrationError::Catalog(
                ComponentRegistryError::DuplicateComponentId(id),
            ))) if id.as_str() == AuthoringOnly::COMPONENT_ID
        ));
        let after = loader.native_registry().unwrap();
        assert!(Arc::ptr_eq(&native, &after));
        assert!(!after.contains::<Conflicting>());
    }
}
