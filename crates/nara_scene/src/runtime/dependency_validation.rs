use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, RwLock},
};

use nara_app::{App, PluginError};
use nara_asset::{Asset, AssetLoaderRegistry, AssetProductRef, AssetServer, NpakEntryKind};
use nara_core::{AssetId, EntityUuid};
use nara_ecs::{Component, Resource, World};
use nara_reflect::Schema;
use nara_scene_data::components::SceneAssetLinkVisitor;

use crate::cooked::{CookedScene, PreparedScene};

use super::{SCENE_PLUGIN_ID, SceneAsset, SceneAssetError, SceneError, SceneRegistry};

type ResolveKind<'a> =
    dyn FnMut(AssetProductRef, NpakEntryKind) -> Result<NpakEntryKind, SceneError> + 'a;
type ValidateKinds = dyn Fn(&PreparedScene<'_>, AssetId, &mut ResolveKind<'_>) -> Result<(), SceneError>
    + Send
    + Sync;

/// Component asset kind declarations for a scene or prefab loader.
#[derive(Clone, Default)]
pub struct SceneDependencyKinds(Arc<BTreeMap<&'static str, Arc<ValidateKinds>>>);

impl SceneDependencyKinds {
    pub(super) fn contains(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    /// Declares expected product kinds for a native component, replacing its previous declaration.
    pub fn register<T: Component + Schema>(
        &mut self,
        visit: fn(&T, &mut SceneAssetLinkVisitor<'_>),
    ) -> &mut Self {
        let validate: Arc<ValidateKinds> = Arc::new(move |scene, scene_id, kind| {
            scene
                .component_rows::<T>()
                .try_for_each(|(entity, component)| {
                    let mut result = Ok(());
                    visit(component, &mut |field, reference, expected| {
                        if result.is_err() {
                            return;
                        }
                        result = kind(reference, expected).and_then(|actual| {
                            if actual == expected {
                                Ok(())
                            } else {
                                Err(SceneError::AssetKindMismatch {
                                    scene_id,
                                    entity,
                                    component: T::COMPONENT_ID,
                                    field,
                                    reference: Box::new(reference),
                                    expected,
                                    actual,
                                })
                            }
                        });
                    });
                    result
                })
        });
        Arc::make_mut(&mut self.0).insert(T::COMPONENT_ID, validate);
        self
    }

    pub(super) fn validate(
        &self,
        scene_id: AssetId,
        prepared: &PreparedScene<'_>,
        mut kind: impl FnMut(AssetProductRef, NpakEntryKind) -> Result<NpakEntryKind, SceneError>,
    ) -> Result<(), SceneError> {
        self.0
            .values()
            .try_for_each(|validate| validate(prepared, scene_id, &mut kind))
    }
}

#[derive(Clone, Default, Resource)]
pub(super) struct SharedDependencyKinds(Arc<RwLock<SceneDependencyKinds>>);

impl SharedDependencyKinds {
    pub(super) fn new(kinds: SceneDependencyKinds) -> Self {
        Self(Arc::new(RwLock::new(kinds)))
    }

    pub(super) fn snapshot(&self) -> Result<SceneDependencyKinds, SceneAssetError> {
        self.0
            .read()
            .map(|kinds| kinds.clone())
            .map_err(|_| SceneAssetError::SchemaUnavailable)
    }
}

/// Registers asset kind declarations for scene and prefab loading, including preview and reload.
/// Plugins can register before or after installing [`super::ScenePlugin`].
pub fn register_scene_dependency_kinds<T: Component + Schema>(
    app: &mut App,
    visit: fn(&T, &mut SceneAssetLinkVisitor<'_>),
) -> Result<(), PluginError> {
    app.world_mut()?
        .get_resource_or_init::<SharedDependencyKinds>()
        .0
        .write()
        .map_err(|_| PluginError::SetupFailed {
            plugin: SCENE_PLUGIN_ID,
            message: SceneAssetError::SchemaUnavailable.to_string(),
        })?
        .register(visit);
    Ok(())
}

type ValidateResident = Box<dyn Fn(&World, &PreparedScene<'_>) -> Result<(), String> + Send + Sync>;

#[derive(Default, Resource)]
struct SceneDependencyValidators(Vec<ValidateResident>);

/// Registers a read-only check for a component's resident dependencies before scene activation.
/// Plugins can register before or after installing [`super::ScenePlugin`].
pub fn register_scene_dependency_validator<T: Component>(
    app: &mut App,
    validate: fn(&World, EntityUuid, &T) -> Result<(), String>,
) -> Result<(), PluginError> {
    app.world_mut()?
        .get_resource_or_init::<SceneDependencyValidators>()
        .0
        .push(Box::new(move |world, scene| {
            scene
                .component_rows::<T>()
                .try_for_each(|(entity, component)| validate(world, entity, component))
        }));
    Ok(())
}

pub(super) type OptionalProducts = HashSet<(AssetProductRef, NpakEntryKind)>;
type VisitOptional = Box<dyn Fn(&PreparedScene<'_>, &mut OptionalProducts) + Send + Sync>;
type VisitProducts<T> = fn(&T, &mut dyn FnMut(AssetProductRef));

struct OptionalDependency {
    ty: std::any::TypeId,
    missing_loader: fn(&AssetLoaderRegistry) -> bool,
    visit: VisitOptional,
}

#[derive(Default, Resource)]
struct OptionalSceneDependencies(Vec<OptionalDependency>);

/// Allows specific component links to skip activation when their product kind has no loader.
/// An installed loader retains ordinary kind, residency, and validation checks.
pub fn register_optional_scene_dependencies<T: Component, A: Asset>(
    app: &mut App,
    kind: NpakEntryKind,
    visit: VisitProducts<T>,
) -> Result<(), PluginError> {
    app.world_mut()?
        .get_resource_or_init::<OptionalSceneDependencies>()
        .0
        .push(OptionalDependency {
            ty: std::any::TypeId::of::<T>(),
            missing_loader: |loaders| !loaders.contains::<A>(),
            visit: Box::new(move |prepared, products| {
                for (_, component) in prepared.component_rows::<T>() {
                    visit(component, &mut |reference| {
                        products.insert((reference, kind));
                    });
                }
            }),
        });
    Ok(())
}

fn optional_visitors(world: &World) -> impl Iterator<Item = &OptionalDependency> {
    world
        .get_resource::<OptionalSceneDependencies>()
        .into_iter()
        .flat_map(|dependencies| &dependencies.0)
        .filter(|dependency| {
            (dependency.missing_loader)(world.resource::<AssetServer>().loader_registry())
        })
}

pub(super) fn optional_products(world: &World, prepared: &PreparedScene<'_>) -> OptionalProducts {
    let mut products = OptionalProducts::new();
    for dependency in optional_visitors(world) {
        (dependency.visit)(prepared, &mut products);
    }
    products
}

pub(super) fn optional_scene_products(
    world: &World,
    asset: &SceneAsset,
) -> Result<OptionalProducts, SceneError> {
    if optional_visitors(world).next().is_none() || asset.asset_dependencies().is_empty() {
        return Ok(OptionalProducts::new());
    }
    let scene = CookedScene::parse(asset.bytes())?;
    let registry = world.resource::<SceneRegistry>().loader.native_registry()?;
    let prepared = scene.dependency_columns(&registry, |_, ty| {
        optional_visitors(world).any(|visitor| visitor.ty == ty)
    })?;
    Ok(optional_products(world, &prepared))
}

pub(super) fn validate_resident_dependencies(
    world: &World,
    scene_id: AssetId,
    prepared: &PreparedScene<'_>,
) -> Result<(), SceneError> {
    if let Some(validators) = world.get_resource::<SceneDependencyValidators>() {
        for validate in &validators.0 {
            validate(world, prepared)
                .map_err(|message| SceneError::DependencyValidationFailed { scene_id, message })?;
        }
    }
    Ok(())
}
