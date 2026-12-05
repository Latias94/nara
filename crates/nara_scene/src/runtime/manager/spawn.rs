use bevy_ecs::{
    hierarchy::ChildOf,
    prelude::{Entity, Messages, World},
};
use nara_asset::{
    AssetError, AssetLoadError, RuntimeAssetSource, is_runtime_asset_resident, load_asset_sync,
    load_product_dependency_sync,
};
use nara_core::AssetId;

use super::{
    CookedScene, SceneAsset, SceneError, SceneEvent, SceneInstanceId, SceneInstantiateOptions,
    SceneManager, SceneRegistry, SceneSpawnOptions, SceneSpawnOutcome, commit_scene,
    preload::{resident_scene, validate_resident_dependencies},
};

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
