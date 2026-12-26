use nara_asset::{
    AssetLease, AssetProductRef, AssetServer, Assets, RuntimeAssetSource, load_asset_sync,
};
use nara_core::AssetId;
use nara_ecs::{Entity, Messages, World};

#[cfg(all(feature = "hot-reload", any(unix, windows)))]
use {super::ReloadScene, nara_asset::ProjectReloadBatch, std::sync::atomic::Ordering};

use crate::runtime::dependency_validation::{optional_products, validate_resident_dependencies};

use super::{
    Activation, ActivationKind, CookedScene, PreparedScene, SceneAsset, SceneDependencies,
    SceneError, SceneEvent, SceneInstanceId, SceneInstantiateOptions, SceneManager, SceneMember,
    SceneRegistry, SceneSpawnOptions, SceneSpawnOutcome, ancestor_chain, commit_scene,
    preload::resident_scene,
};
use crate::spatial::Transform;

/// Immediately loads and activates an entry scene during app setup. A validation or loading error
/// preserves the main scene and any pending switch.
pub fn switch_scene_sync(
    world: &mut World,
    scene_id: AssetId,
) -> Result<SceneInstanceId, SceneError> {
    require_plugin(world)?;
    let kind = world.resource::<SceneManager>().sync_replacement();
    let root_pin = world
        .resource::<AssetServer>()
        .acquire_lease(AssetProductRef::primary(scene_id));
    let handle = load_asset_sync::<SceneAsset>(world, scene_id)?;
    let asset = resident_scene(world, scene_id, handle)?;
    activate_sync(
        world,
        scene_id,
        &asset,
        SceneInstantiateOptions::default(),
        kind,
        root_pin,
    )
    .map(|outcome| outcome.instance)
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
    pub const fn with_transform(mut self, transform: crate::spatial::Transform) -> Self {
        self.transform = Some(transform);
        self
    }

    #[must_use]
    pub const fn with_unknown_components(mut self, policy: super::UnknownComponentPolicy) -> Self {
        self.unknown_components = policy;
        self
    }

    #[must_use]
    pub const fn with_skip_unregistered_dependencies(mut self, skip: bool) -> Self {
        self.skip_unregistered_dependencies = skip;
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
    let root_pin = world
        .resource::<AssetServer>()
        .acquire_lease(AssetProductRef::primary(scene_id));
    let handle = load_asset_sync::<SceneAsset>(world, scene_id)?;
    let asset = resident_scene(world, scene_id, handle)?;
    activate_sync(
        world,
        scene_id,
        &asset,
        options,
        ActivationKind::Additive,
        root_pin,
    )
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
    let root_pin = world
        .resource::<AssetServer>()
        .acquire_lease(AssetProductRef::primary(scene_id));
    activate_sync(
        world,
        scene_id,
        asset,
        options,
        ActivationKind::Additive,
        root_pin,
    )
}

pub(super) fn offset_roots(
    prepared: &mut PreparedScene<'_>,
    transform: Option<Transform>,
) -> Result<(), SceneError> {
    if let Some(offset) = transform {
        let updates = prepared
            .rows()
            .enumerate()
            .filter(|(_, row)| row.parent().is_none())
            .map(|(slot, row)| {
                let local = row.get::<Transform>().copied().unwrap_or_default();
                if !offset.rotation.is_finite() || !local.rotation.is_finite() {
                    return Err(SceneError::InvalidTransformOffset { entity: row.id() });
                }
                let transform = Transform::try_from_affine(offset.affine() * local.affine())
                    .ok_or(SceneError::InvalidTransformOffset { entity: row.id() })?;
                Ok((slot, transform))
            })
            .collect::<Result<Vec<_>, _>>()?;
        prepared.set_transform_rows(updates);
    }
    Ok(())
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
    let manager = world.resource::<SceneManager>();
    let retiring = &manager.retiring;
    if (!retiring.entities.is_empty()
        || !retiring.instances.is_empty()
        || !manager.unfinished_retirements.is_empty())
        && ancestor_chain(world, parent).any(|entity| {
            retiring.entities.contains(&entity)
                || world.get::<SceneMember>(entity).is_some_and(|member| {
                    retiring.instances.contains(&member.0)
                        || manager.unfinished_retirements.contains_key(&member.0)
                })
        })
    {
        return Err(SceneError::RetiringParent { scene_id, parent });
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
    let kind = world.resource::<SceneManager>().sync_replacement();
    let root_pin = world
        .resource::<AssetServer>()
        .acquire_lease(AssetProductRef::primary(scene_id));
    activate_sync(
        world,
        scene_id,
        asset,
        SceneInstantiateOptions {
            transform: options.transform,
            unknown_components: options.unknown_components,
            skip_unregistered_dependencies: options.skip_unregistered_dependencies,
            ..SceneInstantiateOptions::default()
        },
        kind,
        root_pin,
    )
}

#[cfg(all(feature = "hot-reload", any(unix, windows)))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::runtime) enum ReloadMode {
    ValidateProducts,
    IfChanged,
    Rebuild,
}

#[cfg(all(feature = "hot-reload", any(unix, windows)))]
pub(in crate::runtime) struct ReloadActivation {
    previous: SceneInstanceId,
    prepared: PreparedScene<'static>,
    dependencies: SceneDependencies,
    reload: ReloadScene,
    kind: ActivationKind,
}

#[cfg(all(feature = "hot-reload", any(unix, windows)))]
impl ReloadActivation {
    pub(in crate::runtime) fn commit(
        mut self,
        world: &mut World,
        batch: &mut ProjectReloadBatch,
    ) -> Result<SceneInstanceId, SceneError> {
        let scene_id = self.reload.scene_id;
        let manager = world.resource::<SceneManager>();
        if manager.reload_scene(self.previous).is_none()
            || (self.kind.replaces_main() && manager.main_instance() != Some(self.previous))
        {
            return Err(SceneError::ActivationCancelled { scene_id });
        }
        let instance = world
            .resource_mut::<SceneManager>()
            .reserve_instance(scene_id);
        commit_scene(
            world,
            Activation {
                instance,
                scene_id,
                region: None,
                generation: 0,
                parent: self.reload.options.parent,
                reload: Some(self.reload),
                reload_batch: Some(batch),
                kind: self.kind,
                preload: None,
                retain_on_failure: false,
                suppressed_despawned: 0,
                suppressed_migrated: 0,
                inbound_spawns: Vec::new(),
                inbound_leases: Vec::new(),
                apply_live_origin: false,
                authored_world_space: false,
            },
            self.prepared,
            &mut self.dependencies,
        )?;
        if self.kind == ActivationKind::Additive {
            super::unload(world, self.previous);
        }
        Ok(instance)
    }
}

#[cfg(all(feature = "hot-reload", any(unix, windows)))]
pub(in crate::runtime) fn prepare_reload_scene(
    world: &mut World,
    batch: &mut ProjectReloadBatch,
    previous: SceneInstanceId,
    reload: ReloadScene,
    mode: ReloadMode,
    validate: impl FnOnce(&World, &PreparedScene<'_>) -> Result<(), String>,
) -> Result<Option<ReloadActivation>, SceneError> {
    let scene_id = reload.scene_id;
    let scene = CookedScene::parse(reload.asset.bytes())?;
    let mut prepared = prepare_scene(world, scene_id, &scene, reload.options, None)?;
    let manager = world.resource::<SceneManager>();
    let kind = if manager.main_instance() == Some(previous) {
        ActivationKind::Reload {
            epoch: manager.switch_epoch.load(Ordering::Relaxed),
        }
    } else {
        ActivationKind::Additive
    };
    let changed = mode == ReloadMode::Rebuild
        || (mode == ReloadMode::IfChanged
            && manager
                .reload_scene(previous)
                .is_some_and(|live| live.asset.bytes() != reload.asset.bytes()));
    let replace = mode != ReloadMode::ValidateProducts && kind.replaces_main();
    let origin_kind = if replace {
        kind
    } else {
        ActivationKind::Additive
    };
    validate_activation_parent(world, scene_id, reload.options.parent, replace)?;
    origin_kind.prepare_origin(world, &mut prepared, reload.options.parent, false)?;
    let optional = optional_products(world, &prepared);
    let dependencies = SceneDependencies::stage_reload(
        world,
        batch,
        AssetProductRef::primary(scene_id),
        reload.asset.asset_dependencies(),
        reload.include_published_root,
        reload.options.skip_unregistered_dependencies,
        optional,
    )?;
    batch.inspect(world, |world| {
        validate_resident_dependencies(world, scene_id, &prepared)?;
        validate(world, &prepared)
            .map_err(|message| SceneError::ValidationFailed { scene_id, message })
    })?;
    if changed {
        let prepared = prepared.into_owned();
        Ok(Some(ReloadActivation {
            previous,
            prepared,
            dependencies,
            reload,
            kind,
        }))
    } else {
        Ok(None)
    }
}

fn activate_sync(
    world: &mut World,
    scene_id: AssetId,
    asset: &SceneAsset,
    options: SceneInstantiateOptions,
    kind: ActivationKind,
    root_pin: AssetLease,
) -> Result<SceneSpawnOutcome, SceneError> {
    let scene = CookedScene::parse(asset.bytes())?;
    let mut prepared = prepare_scene(world, scene_id, &scene, options, None)?;
    validate_activation_parent(world, scene_id, options.parent, kind.replaces_main())?;
    kind.prepare_origin(world, &mut prepared, options.parent, false)?;
    let root = AssetProductRef::primary(scene_id);
    let include_published_root =
        is_published_snapshot(world, root, asset.bytes(), SceneAsset::bytes);
    let mut dependencies = SceneDependencies::new(
        world,
        root,
        asset.asset_dependencies(),
        include_published_root,
        options.skip_unregistered_dependencies,
        root_pin,
        optional_products(world, &prepared),
    )?;
    dependencies.advance(world, None)?;
    validate_activation(
        world,
        scene_id,
        &prepared,
        options.parent,
        kind.replaces_main(),
        &dependencies,
    )?;
    let skipped_components = prepared.skipped_components().to_vec();
    let skipped_dependencies = dependencies.skipped();
    let instance = world
        .resource_mut::<SceneManager>()
        .reserve_instance(scene_id);
    commit_scene(
        world,
        Activation {
            instance,
            scene_id,
            region: None,
            generation: 0,
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            reload: Some(ReloadScene {
                scene_id,
                asset: asset.clone(),
                options,
                include_published_root,
            }),
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            reload_batch: None,
            parent: options.parent,
            kind,
            preload: None,
            retain_on_failure: false,
            suppressed_despawned: 0,
            suppressed_migrated: 0,
            inbound_spawns: Vec::new(),
            inbound_leases: Vec::new(),
            apply_live_origin: false,
            authored_world_space: false,
        },
        prepared,
        &mut dependencies,
    )?;
    Ok(SceneSpawnOutcome {
        instance,
        skipped_components,
        skipped_dependencies,
    })
}

pub(super) fn is_published_snapshot<T: nara_asset::Asset>(
    world: &World,
    reference: AssetProductRef,
    bytes: &[u8],
    asset_bytes: fn(&T) -> &[u8],
) -> bool {
    world
        .resource::<AssetServer>()
        .get_product_handle::<T>(reference)
        .and_then(|handle| world.resource::<Assets<T>>().get(handle))
        .is_some_and(|asset| std::ptr::eq(asset_bytes(asset), bytes))
}

pub(super) fn prepare_scene<'a>(
    world: &World,
    scene_id: AssetId,
    scene: &'a CookedScene<'_>,
    options: SceneInstantiateOptions,
    preload_source: Option<&RuntimeAssetSource>,
) -> Result<PreparedScene<'a>, SceneError> {
    let mut prepared = world.resource::<SceneRegistry>().prepare_with_policy(
        scene,
        scene_id,
        world.get_resource::<RuntimeAssetSource>(),
        preload_source,
        options.unknown_components,
    )?;
    offset_roots(&mut prepared, options.transform)?;
    Ok(prepared)
}

pub(super) fn validate_activation(
    world: &World,
    scene_id: AssetId,
    prepared: &PreparedScene<'_>,
    parent: Option<Entity>,
    replace: bool,
    dependencies: &SceneDependencies,
) -> Result<(), SceneError> {
    validate_activation_parent(world, scene_id, parent, replace)?;
    dependencies.validate_ready(world)?;
    validate_resident_dependencies(world, scene_id, prepared)
}

pub(super) fn validate_activation_parent(
    world: &World,
    scene_id: AssetId,
    parent: Option<Entity>,
    replace: bool,
) -> Result<(), SceneError> {
    validate_parent(world, scene_id, parent)?;
    if replace
        && let Some(parent) = parent
        && let Some(main) = world.resource::<SceneManager>().main_instance()
        && ancestor_chain(world, parent)
            .any(|entity| world.get::<SceneMember>(entity) == Some(&SceneMember(main)))
    {
        return Err(SceneError::RetiringParent { scene_id, parent });
    }
    Ok(())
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
