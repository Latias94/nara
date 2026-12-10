pub mod bridge;
mod manager;
mod prefab_asset;
mod tilemap;

use std::sync::Arc;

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
pub use manager::{
    LiveEntityAddress, PrefabCommandsExt, PrefabInstantiateOptions, PrefabMember, PrefabOrigin,
    PrefabParentUnloadPolicy, PrefabReady, PrefabSpawnOutcome, SceneError, SceneEvent,
    SceneInstanceId, SceneInstantiateOptions, SceneLoadProgress, SceneLoadState, SceneManager,
    SceneMember, ScenePreloadId, SceneSpawnOptions, SceneSpawnOutcome, SceneTransition,
    SceneTransitionClock, SceneTransitionEvent, SceneTransitionKind, SceneTransitionPhase,
    SceneTransitionRequest, instantiate_prefab_asset_sync, instantiate_prefab_sync,
    instantiate_scene_asset_sync, instantiate_scene_sync, switch_scene_asset_sync,
    switch_scene_asset_sync_with_options, switch_scene_sync,
};
pub use prefab_asset::{PrefabAsset, PrefabAssetLoader};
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
        let bytes = bytes.into();
        let cooked = CookedScene::parse(&bytes)?;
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
    #[cfg(feature = "cook")]
    schemas: Arc<std::sync::RwLock<Arc<nara_reflect::ComponentSchemaCatalog>>>,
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
        let asset = match context.mode() {
            RuntimeAssetMode::Cooked => SceneAsset::from_cooked(bytes)?,
            #[cfg(feature = "cook")]
            RuntimeAssetMode::Source => self.cook(bytes, context)?,
            #[cfg(not(feature = "cook"))]
            RuntimeAssetMode::Source => return Err(SceneAssetError::SourceDisabled),
        };
        record_scene_dependencies(
            context,
            asset.asset_dependencies(),
            asset.deferred_asset_dependencies(),
        );
        Ok(asset)
    }
}

fn record_scene_dependencies(
    context: &mut AssetLoadContext<'_>,
    required: &[AssetProductRef],
    deferred: &[AssetProductRef],
) {
    for (references, kind) in [
        (required, AssetDependencyKind::Hard),
        (deferred, AssetDependencyKind::Weak),
    ] {
        for &reference in references {
            context.record_dependency(AssetDependencyEdge::new(reference, None, kind));
        }
    }
}

#[cfg(feature = "cook")]
type ReadPrefabSource<'a> =
    dyn FnMut(AssetId) -> Result<crate::authoring::SceneDocument, String> + 'a;

#[cfg(feature = "cook")]
impl SceneAssetLoader {
    fn cook(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<SceneAsset, SceneAssetError> {
        let cooked = self.with_source_documents(
            bytes,
            context,
            nara_asset::SCENE_IMPORTER,
            |_, scene, schemas, load| crate::cook::cook_scene(scene, schemas, load),
        )?;
        Ok(SceneAsset::from_cooked(cooked.bytes)?)
    }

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
    ) -> Result<T, SceneAssetError> {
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
            .schemas
            .read()
            .map_err(|_| SceneAssetError::SchemaUnavailable)?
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
            parse(&bytes, &schemas).map_err(|error| error.to_string())
        });
        if let Some(error) = prefab_read_error {
            return Err(error.into());
        }
        Ok(cooked?)
    }
}

#[derive(Debug, Error)]
pub enum SceneAssetError {
    #[error(transparent)]
    Cooked(#[from] CookedSceneError),
    #[cfg(not(feature = "cook"))]
    #[error("source scene or prefab loading requires the 'cook' feature")]
    SourceDisabled,
    #[cfg(feature = "cook")]
    #[error("the scene Schema catalog is unavailable")]
    SchemaUnavailable,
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
    native: CookedRegistry,
    #[cfg(feature = "cook")]
    loader: SceneAssetLoader,
}

impl SceneRegistry {
    pub(crate) fn property_applier(
        &self,
        component: &nara_reflect::ComponentTypeId,
    ) -> Option<crate::animation::PrepareSchemaProperty> {
        self.native.property_applier(component)
    }

    pub(crate) fn property_reader(
        &self,
        component: &nara_reflect::ComponentTypeId,
    ) -> Option<crate::animation::ReadSchemaProperty> {
        self.native.property_reader(component)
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
    for (entity, sprite) in prepared.sprite_sources() {
        for (field, id, expected) in [
            ("image", sprite.image, NpakEntryKind::Image),
            ("material", sprite.material, NpakEntryKind::Material),
        ] {
            let Some(id) = id else { continue };
            let actual = dependency_kind(source, id)?;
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
            let actual = source
                .ok_or(AssetError::MissingRuntimeSource)?
                .backend()
                .product_kind(reference)?
                .ok_or(AssetError::UnknownRuntimeProductKind(reference))?;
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
        let actual = dependency_kind(source, id)?;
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
        let actual = dependency_kind(source, map.tileset)?;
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
        let actual = dependency_kind(source, id)?;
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
            let actual = source
                .ok_or(AssetError::MissingRuntimeSource)?
                .backend()
                .product_kind(reference)?
                .ok_or(AssetError::UnknownRuntimeProductKind(reference))?;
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

fn dependency_kind(
    source: Option<&RuntimeAssetSource>,
    id: AssetId,
) -> Result<NpakEntryKind, SceneError> {
    source
        .ok_or(AssetError::MissingRuntimeSource)?
        .backend()
        .product_kind(AssetProductRef::primary(id))?
        .ok_or_else(|| AssetError::UnknownRuntimeKind(id).into())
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
        let mut native = registry.native.clone();
        native.register::<T>()?;
        #[cfg(feature = "cook")]
        let shared = registry.loader.schemas.clone();
        #[cfg(feature = "cook")]
        let mut schemas = shared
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
            *schemas = Arc::new(
                nara_reflect::component_registry(self.world())
                    .ok_or(nara_reflect::SchemaRegistrationError::MissingRegistry)?
                    .clone(),
            );
        }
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
        let loader = SceneAssetLoader::default();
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
                #[cfg(feature = "cook")]
                source: loader.clone(),
            })?
            .register_asset_loader(nara_asset::tilemap::TileSetLoader)?
            .insert_resource(SceneRegistry {
                native,
                #[cfg(feature = "cook")]
                loader,
            })?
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
