use bevy_ecs::{
    entity::EntityHashSet,
    prelude::{ChildOf, Entity, Messages, World},
};
use nara_asset::{
    AssetError, AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetSource,
    is_runtime_asset_resident, load_asset_sync, load_product_dependency_sync,
};
use nara_core::AssetId;

use super::{
    CookedScene, PreparedScene, SceneAsset, SceneError, SceneEvent, SceneInstanceId,
    SceneInstantiateOptions, SceneManager, SceneRegistry, SceneSpawnOptions, SceneSpawnOutcome,
    commit_scene,
    preload::{resident_scene, validate_resident_dependencies},
};
use crate::spatial::{Transform2d, Transform3d};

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
    let mut prepared = world.resource::<SceneRegistry>().prepare_with_policy(
        &scene,
        scene_id,
        world.get_resource::<RuntimeAssetSource>(),
        None,
        options.unknown_components,
    )?;
    offset_roots(&mut prepared, options.transform_2d, options.transform_3d);
    let skipped_dependencies = load_dependencies(
        world,
        scene_id,
        asset.asset_dependencies(),
        options.skip_unregistered_dependencies,
    )?;
    validate_resident_dependencies(world, scene_id, &prepared)?;
    validate_parent(world, scene_id, options.parent)?;
    let skipped_components = prepared.skipped_components().to_vec();
    let instance = world
        .resource_mut::<SceneManager>()
        .reserve_instance(scene_id);
    if !commit_scene(world, instance, scene_id, prepared, options.parent) {
        return Err(SceneError::ActivationCancelled { scene_id });
    }
    Ok(SceneSpawnOutcome {
        instance,
        skipped_components,
        skipped_dependencies,
    })
}

pub(super) fn offset_roots(
    prepared: &mut PreparedScene<'_>,
    transform_2d: Option<Transform2d>,
    transform_3d: Option<Transform3d>,
) {
    if let Some(offset) = transform_2d {
        prepared.map_root_components::<Transform2d>(|original| {
            original.map_or(offset, |transform| offset.mul_transform(transform))
        });
    }
    if let Some(offset) = transform_3d {
        prepared.map_root_components::<Transform3d>(|original| {
            original.map_or(offset, |transform| offset.mul_transform(transform))
        });
    }
}

pub(super) fn validate_parent(
    world: &World,
    scene_id: AssetId,
    parent: Option<Entity>,
) -> Result<(), SceneError> {
    let Some(parent) = parent else {
        return Ok(());
    };
    if world.get_entity(parent).is_err() {
        return Err(SceneError::MissingParent { scene_id, parent });
    }
    let retiring = &world.resource::<SceneManager>().retiring_entities;
    if !retiring.is_empty() {
        let mut visited = EntityHashSet::default();
        let ancestors = std::iter::successors(Some(parent), |&entity| {
            world.get::<ChildOf>(entity).map(ChildOf::parent)
        });
        if ancestors
            .take_while(|&entity| visited.insert(entity))
            .any(|entity| retiring.contains(&entity))
        {
            return Err(SceneError::RetiringParent { scene_id, parent });
        }
    }
    Ok(())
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
    let skipped_dependencies = load_dependencies(
        world,
        scene_id,
        asset.asset_dependencies(),
        options.skip_unregistered_dependencies,
    )?;
    validate_resident_dependencies(world, scene_id, &prepared)?;
    let skipped_components = prepared.skipped_components().to_vec();
    let mut manager = world.resource_mut::<SceneManager>();
    let instance = manager.reserve_instance(scene_id);
    manager.begin_switch(instance);
    if commit_scene(world, instance, scene_id, prepared, None) {
        Ok(SceneSpawnOutcome {
            instance,
            skipped_components,
            skipped_dependencies,
        })
    } else {
        Err(SceneError::ActivationCancelled { scene_id })
    }
}

pub(super) fn load_dependencies(
    world: &mut World,
    scene_id: AssetId,
    dependencies: &[AssetProductRef],
    skip_unregistered: bool,
) -> Result<Vec<(AssetProductRef, NpakEntryKind)>, SceneError> {
    let mut skipped_dependencies = Vec::new();
    let mut handles = Vec::with_capacity(dependencies.len());
    for &reference in dependencies {
        let handle = match load_product_dependency_sync(world, reference) {
            Err(AssetLoadError::Request(AssetError::MissingKindLoader(kind)))
                if skip_unregistered =>
            {
                skipped_dependencies.push((reference, kind));
                continue;
            }
            result => result?,
        };
        handles.push((reference, handle));
    }
    for (reference, handle) in handles {
        if !is_runtime_asset_resident(world, handle) {
            return Err(SceneError::DependencyNotResident {
                scene_id,
                reference,
            });
        }
    }
    Ok(skipped_dependencies)
}

pub(super) fn require_plugin(world: &World) -> Result<(), SceneError> {
    if world.contains_resource::<SceneManager>()
        && world.contains_resource::<SceneRegistry>()
        && world.contains_resource::<Messages<SceneEvent>>()
    {
        Ok(())
    } else {
        Err(SceneError::MissingPlugin)
    }
}
