pub mod bridge;
#[cfg(all(feature = "hot-reload", any(unix, windows)))]
mod hot_reload;
mod manager;
mod prefab_asset;
mod schema_properties;
mod tilemap;

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::{Arc, OnceLock, RwLock},
};

use bevy_ecs::{
    prelude::{Component, Messages, ResMut, Resource, World},
    schedule::{IntoScheduleConfigs, SystemSet},
};
use nara_app::{
    App, CoreStage, FixedUpdateSet, FrameCleanup, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId,
};
use nara_asset::{
    ASSET_PLUGIN_ID, AssetAppExt, AssetDependencyEdge, AssetDependencyKind, AssetError,
    AssetLoadContext, AssetLoadSet, AssetLoader, AssetProductRef, NpakEntryKind, RuntimeAssetMode,
    RuntimeAssetSource,
};
use nara_core::{AssetId, EntityUuid};
use nara_reflect::{COMPONENT_REGISTRY_PLUGIN_ID, RegisterSchema, Schema};
use thiserror::Error;

use crate::{
    components::{AnimationSource, SpriteAnimatorSource},
    cooked::{CookedRegistry, CookedScene, CookedSceneError, PreparedScene},
    spatial::{AudioReverbZone3d, AudioVelocity3d, SpatialAudio3d},
};

use crate::cooked::UnknownComponentPolicy;
#[cfg(all(feature = "hot-reload", any(unix, windows)))]
pub use hot_reload::{SceneHotReloadEvent, SceneHotReloadPlugin};
pub(crate) use manager::SceneRetryStamp;
pub use manager::{
    LiveEntityAddress, PrefabCommandsExt, PrefabInstantiateOptions, PrefabMember, PrefabOrigin,
    PrefabParentUnloadPolicy, PrefabReady, PrefabSpawnOutcome, SceneError, SceneEvent,
    SceneInstanceId, SceneInstantiateOptions, SceneLoadProgress, SceneLoadState, SceneManager,
    SceneMember, ScenePreloadId, SceneSpawnOptions, SceneSpawnOutcome, SceneTransition,
    SceneTransitionClock, SceneTransitionEvent, SceneTransitionKind, SceneTransitionPhase,
    SceneTransitionRequest, instantiate_prefab_asset_sync, instantiate_prefab_sync,
    instantiate_scene_asset_sync, instantiate_scene_sync, load_scene_path, switch_scene_asset_sync,
    switch_scene_asset_sync_with_options, switch_scene_path, switch_scene_path_sync,
    switch_scene_sync,
};
pub use prefab_asset::{PrefabAsset, PrefabAssetLoader};
pub use schema_properties::{SchemaPropertyError, SchemaPropertyOps, SchemaPropertyValues};
pub use tilemap::{ResolveTilemapAssets, TilemapAsset};

/// Validated NSCN bytes with the immediate and deferred product references required by their
/// component values.
#[derive(Clone, Debug)]
pub struct SceneAsset {
    bytes: Arc<[u8]>,
    dependencies: Arc<[AssetProductRef]>,
    deferred_dependencies: Arc<[AssetProductRef]>,
}

impl SceneAsset {
    pub fn from_cooked(bytes: impl Into<Arc<[u8]>>) -> Result<Self, CookedSceneError> {
        Self::read_cooked(bytes.into(), |_| Ok(()))
    }

    fn read_cooked<E: From<CookedSceneError>>(
        bytes: Arc<[u8]>,
        inspect: impl FnOnce(&CookedScene<'_>) -> Result<(), E>,
    ) -> Result<Self, E> {
        let cooked = CookedScene::parse(&bytes)?;
        inspect(&cooked)?;
        let dependencies = Arc::from(cooked.asset_dependencies());
        let deferred_dependencies = Arc::from(cooked.deferred_asset_dependencies());
        Ok(Self {
            bytes,
            dependencies,
            deferred_dependencies,
        })
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub fn asset_dependencies(&self) -> &[AssetProductRef] {
        &self.dependencies
    }

    #[must_use]
    pub fn deferred_asset_dependencies(&self) -> &[AssetProductRef] {
        &self.deferred_dependencies
    }
}

/// Reads an NSCN or compiles an authored scene and its prefabs with the running game's Schema.
#[derive(Clone, Default)]
pub struct SceneAssetLoader {
    codecs: Arc<RwLock<SceneCodecs>>,
}

#[derive(Default)]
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
        SceneAsset::read_cooked(bytes, |scene| {
            let registry = self.native_registry()?;
            let prepared = scene.prepare_with_policy(&registry, UnknownComponentPolicy::Skip)?;
            record_scene_dependencies(
                context,
                &prepared,
                NpakEntryKind::Scene,
                &embedded_prefabs,
                scene.asset_dependencies(),
                scene.deferred_asset_dependencies(),
            )
        })
    }
}

impl SceneAssetLoader {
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
    context: &mut AssetLoadContext<'_>,
    prepared: &PreparedScene<'_>,
    owner_kind: NpakEntryKind,
    embedded_prefabs: &BTreeSet<AssetProductRef>,
    required: &[AssetProductRef],
    deferred: &[AssetProductRef],
) -> Result<(), SceneAssetError> {
    let mut kinds = BTreeMap::new();
    validate_reference_kinds(context.id(), prepared, |reference, expected| {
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
            if bytes.len() > 64 * 1024 * 1024 {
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
    #[cfg(not(feature = "cook"))]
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
    native: Arc<CookedRegistry>,
    loader: SceneAssetLoader,
}

impl SceneRegistry {
    /// Looks up native Schema field operations by the stable component ID.
    pub fn schema_properties(
        &self,
        component: &nara_reflect::ComponentTypeId,
    ) -> Option<SchemaPropertyOps> {
        self.native.schema_properties(component)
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
        let prepared = scene.prepare_with_policy(&self.native, unknown)?;
        // A remount leaves previously loaded handles bound to their original types.
        if let Some(preload_source) = preload_source
            && Some(preload_source) != source
        {
            validate_asset_references(Some(preload_source), scene_id, &prepared)?;
        }
        validate_asset_references(source, scene_id, &prepared)?;
        Ok(prepared)
    }
}

fn validate_asset_references(
    source: Option<&RuntimeAssetSource>,
    scene_id: AssetId,
    prepared: &PreparedScene<'_>,
) -> Result<(), SceneError> {
    validate_reference_kinds(scene_id, prepared, |reference, _| {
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

fn validate_reference_kinds(
    scene_id: AssetId,
    prepared: &PreparedScene<'_>,
    mut actual_kind: impl FnMut(AssetProductRef, NpakEntryKind) -> Result<NpakEntryKind, SceneError>,
) -> Result<(), SceneError> {
    for (entity, sprite) in prepared.sprite_sources() {
        for (field, id, expected) in [
            ("image", sprite.image, NpakEntryKind::Image),
            ("material", sprite.material, NpakEntryKind::Material),
        ] {
            let Some(id) = id else { continue };
            let actual = actual_kind(AssetProductRef::primary(id), expected)?;
            if actual != expected {
                return Err(SceneError::SpriteAssetKindMismatch {
                    scene_id,
                    entity,
                    field,
                    id,
                    expected,
                    actual,
                });
            }
        }
        if let Some(reference) = sprite.normal_map {
            let actual = actual_kind(reference, NpakEntryKind::Image)?;
            if actual != NpakEntryKind::Image {
                return Err(SceneError::SpriteAssetKindMismatch {
                    scene_id,
                    entity,
                    field: "normal_map",
                    id: reference.source_id(),
                    expected: NpakEntryKind::Image,
                    actual,
                });
            }
        }
    }
    for clip in prepared.audio_clips() {
        let (entity, id) = clip?;
        let actual = actual_kind(AssetProductRef::primary(id), NpakEntryKind::Audio)?;
        if actual != NpakEntryKind::Audio {
            return Err(SceneError::AudioClipAssetKindMismatch {
                scene_id,
                entity,
                id,
                actual,
            });
        }
    }
    for (entity, map) in prepared.tilemap_sources() {
        map.validate().map_err(|source| SceneError::Tilemap {
            scene_id,
            entity,
            source,
        })?;
        let actual = actual_kind(
            AssetProductRef::primary(map.tileset),
            NpakEntryKind::TileSet,
        )?;
        if actual != NpakEntryKind::TileSet {
            return Err(SceneError::TileSetAssetKindMismatch {
                scene_id,
                entity,
                id: map.tileset,
                actual,
            });
        }
    }
    let property = prepared
        .component_rows::<AnimationSource>()
        .map(|(entity, source)| {
            (
                entity,
                AnimationSource::COMPONENT_ID,
                source.clip,
                NpakEntryKind::PropertyAnimation,
            )
        });
    let sprite = prepared
        .component_rows::<SpriteAnimatorSource>()
        .map(|(entity, source)| {
            (
                entity,
                SpriteAnimatorSource::COMPONENT_ID,
                source.set,
                NpakEntryKind::SpriteAnimation,
            )
        });
    for (entity, component, id, expected) in property.chain(sprite) {
        let actual = actual_kind(AssetProductRef::primary(id), expected)?;
        if actual != expected {
            return Err(SceneError::AnimationAssetKindMismatch {
                scene_id,
                entity,
                component,
                id,
                actual,
                expected,
            });
        }
    }
    for row in prepared.rows() {
        for (field, reference, expected) in row.asset_links_3d() {
            let actual = actual_kind(reference, expected)?;
            if actual != expected {
                return Err(SceneError::Scene3dAssetKindMismatch {
                    scene_id,
                    entity: row.id(),
                    field,
                    reference,
                    actual,
                    expected,
                });
            }
        }
    }
    Ok(())
}

type SceneDependencyValidator =
    Box<dyn Fn(&World, &PreparedScene<'_>) -> Result<(), String> + Send + Sync>;

#[derive(Default, Resource)]
struct SceneDependencyValidators(Vec<SceneDependencyValidator>);

/// Registers a read-only check for a component's resident dependencies before scene activation.
/// Plugins can register their checks before or after installing [`ScenePlugin`].
pub fn register_scene_dependency_validator<T: Component>(
    app: &mut App,
    validate: fn(&World, EntityUuid, &T) -> Result<(), String>,
) -> Result<(), PluginError> {
    let world = app.world_mut()?;
    world.init_resource::<SceneDependencyValidators>();
    world
        .resource_mut::<SceneDependencyValidators>()
        .0
        .push(Box::new(move |world, scene| {
            scene
                .component_rows::<T>()
                .try_for_each(|(entity, component)| validate(world, entity, component))
        }));
    Ok(())
}

pub trait RegisterSceneComponent {
    /// Registers both the native scene codec and its discoverable Schema.
    /// Re-registering an installed native type has no effect.
    fn register_scene_component<T: Schema>(&mut self) -> Result<&mut Self, SceneError>;
}

impl RegisterSceneComponent for App {
    fn register_scene_component<T: Schema>(&mut self) -> Result<&mut Self, SceneError> {
        let registry = self
            .world()
            .get_resource::<SceneRegistry>()
            .ok_or(SceneError::MissingPlugin)?;
        if registry.native.contains::<T>() {
            return Ok(self);
        }
        let mut native = (*registry.native).clone();
        native.register::<T>()?;
        let native = Arc::new(native);
        let shared = Arc::clone(&registry.loader.codecs);
        let mut codecs = shared
            .write()
            .map_err(|_| SceneAssetError::SchemaUnavailable)?;
        let matching_schema =
            nara_reflect::component_registry(self.world()).is_some_and(|catalog| {
                catalog
                    .components()
                    .iter()
                    .find(|schema| schema.id().as_str() == T::COMPONENT_ID)
                    .is_some_and(|registered| {
                        T::type_schema()
                            .is_ok_and(|schema| registered.schema_hash() == schema.schema_hash())
                    })
            });
        if !matching_schema {
            self.register_schema::<T>()?;
        }
        #[cfg(feature = "cook")]
        {
            codecs.authoring = Arc::new(
                nara_reflect::component_registry(self.world())
                    .ok_or(nara_reflect::SchemaRegistrationError::MissingRegistry)?
                    .clone(),
            );
        }
        codecs.native = Some(Arc::clone(&native));
        self.world_mut()?.resource_mut::<SceneRegistry>().native = native;
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ScenePlugin;

pub const SCENE_PLUGIN_ID: PluginId = PluginId::new("nara.scene");

/// Advances scene preloads and applies scene activations and unloads during `TaskUpdate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct SceneUpdateSet;

const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(SCENE_PLUGIN_ID, PluginCategory::Runtime)
        .requires_plugins(&[ASSET_PLUGIN_ID, COMPONENT_REGISTRY_PLUGIN_ID]);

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
        let native = Arc::new(native);
        let loader = SceneAssetLoader {
            codecs: Arc::new(RwLock::new(SceneCodecs {
                native: Some(Arc::clone(&native)),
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
            .register_asset_loader(PrefabAssetLoader {
                source: loader.clone(),
            })?
            .register_asset_loader(nara_asset::tilemap::TileSetLoader)?
            .insert_resource(SceneRegistry { native, loader })?
            .init_resource::<SceneManager>()?;
        let transitions = app
            .world()
            .resource::<SceneManager>()
            .transition_controller();
        app.insert_resource(transitions)?
            .init_resource::<Messages<SceneEvent>>()?
            .init_resource::<Messages<SceneTransitionEvent>>()?
            .add_systems(
                CoreStage::TaskUpdate,
                (manager::refresh_scene_leases, manager::update_scenes)
                    .chain()
                    .in_set(SceneUpdateSet)
                    .after(AssetLoadSet::Publish),
            )?
            .add_systems(
                FrameCleanup,
                (
                    |mut messages: ResMut<Messages<SceneEvent>>| messages.update(),
                    |mut messages: ResMut<Messages<SceneTransitionEvent>>| messages.update(),
                ),
            )?
            .add_systems(
                CoreStage::TaskUpdate,
                tilemap::resolve_tilemap_assets
                    .in_set(ResolveTilemapAssets)
                    .after(SceneUpdateSet),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                tilemap::resolve_tilemap_assets.in_set(FixedUpdateSet::Prepare),
            )?;
        Ok(())
    }
}
