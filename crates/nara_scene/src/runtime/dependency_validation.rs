use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use nara_app::{App, PluginError};
use nara_asset::{AssetProductRef, NpakEntryKind};
use nara_core::{AssetId, EntityUuid};
use nara_ecs::{Component, Resource, World};
use nara_reflect::Schema;
use nara_scene_data::components::SceneAssetLinkVisitor;

use crate::cooked::PreparedScene;

use super::{SCENE_PLUGIN_ID, SceneAssetError, SceneError};

type ResolveKind<'a> =
    dyn FnMut(AssetProductRef, NpakEntryKind) -> Result<NpakEntryKind, SceneError> + 'a;
type ValidateKinds = dyn Fn(&PreparedScene<'_>, AssetId, &mut ResolveKind<'_>) -> Result<(), SceneError>
    + Send
    + Sync;

/// Component asset kind declarations for a scene or prefab loader.
#[derive(Clone, Default)]
pub struct SceneDependencyKinds(Arc<BTreeMap<&'static str, Arc<ValidateKinds>>>);

impl SceneDependencyKinds {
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
