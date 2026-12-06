use std::collections::BTreeMap;

use bevy_ecs::{
    event::EntityEvent,
    prelude::{Commands, Component, Entity, Messages, World},
};
use nara_asset::{AssetProductRef, Assets, NpakEntryKind, RuntimeAssetSource, load_asset_sync};
use nara_core::{AssetId, EntityUuid};
use nara_reflect::Schema;

use crate::{
    cooked::{CookedPrefab, SkippedComponent, UnknownComponentPolicy},
    runtime::{PrefabAsset, validate_asset_references},
    spatial::{Transform2d, Transform3d},
};

use super::{
    LiveEntityAddress, SceneError, SceneEvent, SceneInstanceId, SceneManager, SceneRegistry,
    commit_instance, emit, has_live_identity, membership,
    preload::validate_resident_dependencies,
    spawn::{load_dependencies, offset_roots, require_plugin, validate_parent},
};

/// Durable lineage of a prefab root. Its world-scoped instance is stored separately in `SceneMember`.
#[derive(Component, Schema, Debug, Clone, PartialEq, Eq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.PrefabOrigin",
    version = 1,
    component_capabilities(inspect),
    field_capabilities(inspect)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct PrefabOrigin {
    pub prefab: AssetId,
    pub instance_uuid: EntityUuid,
}

/// Durable lineage of a non-root entity. Paths follow namespace mounts, not ECS parents.
#[derive(Component, Schema, Debug, Clone, PartialEq, Eq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.PrefabMember",
    version = 1,
    component_capabilities(inspect),
    field_capabilities(inspect)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct PrefabMember {
    pub root: EntityUuid,
    pub prefab: AssetId,
    pub slot: u32,
    pub child_path: Vec<EntityUuid>,
}

/// How a prefab root behaves when a scene or prefab owning one of its ancestors unloads.
#[derive(Component, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PrefabParentUnloadPolicy {
    #[default]
    DespawnWithParent,
    DetachAndSurvive,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PrefabInstantiateOptions {
    pub parent: Option<Entity>,
    /// Composed onto the existing root transform, or used directly if none is authored.
    pub transform_2d: Option<Transform2d>,
    /// Composed onto the existing root transform, or used directly if none is authored.
    pub transform_3d: Option<Transform3d>,
    /// Defaults to a fresh random UUID. A supplied UUID cannot collide with a live entity.
    pub instance_uuid: Option<EntityUuid>,
    pub parent_unload_policy: PrefabParentUnloadPolicy,
    pub unknown_components: UnknownComponentPolicy,
    pub skip_unregistered_dependencies: bool,
}

impl PrefabInstantiateOptions {
    #[must_use]
    pub const fn with_parent(mut self, parent: Entity) -> Self {
        self.parent = Some(parent);
        self
    }

    #[must_use]
    pub const fn with_transform_2d(mut self, transform: Transform2d) -> Self {
        self.transform_2d = Some(transform);
        self
    }

    #[must_use]
    pub const fn with_transform_3d(mut self, transform: Transform3d) -> Self {
        self.transform_3d = Some(transform);
        self
    }

    #[must_use]
    pub const fn with_instance_uuid(mut self, instance_uuid: EntityUuid) -> Self {
        self.instance_uuid = Some(instance_uuid);
        self
    }

    #[must_use]
    pub const fn with_parent_unload_policy(mut self, policy: PrefabParentUnloadPolicy) -> Self {
        self.parent_unload_policy = policy;
        self
    }
}

#[derive(Debug)]
pub struct PrefabSpawnOutcome {
    pub instance: SceneInstanceId,
    pub root: Entity,
    pub root_uuid: EntityUuid,
    pub entities: BTreeMap<EntityUuid, Entity>,
    pub skipped_components: Vec<SkippedComponent>,
    pub skipped_dependencies: Vec<(AssetProductRef, NpakEntryKind)>,
}

/// Triggered on the prefab root after the entire instance is live and resolvable.
#[derive(EntityEvent, Debug, Clone, Copy)]
pub struct PrefabReady {
    pub entity: Entity,
    pub prefab: AssetId,
    pub instance: SceneInstanceId,
    pub root_uuid: EntityUuid,
}

/// Loads and instantiates a prefab without replacing the main scene.
pub fn instantiate_prefab_sync(
    world: &mut World,
    prefab_id: AssetId,
    options: PrefabInstantiateOptions,
) -> Result<PrefabSpawnOutcome, SceneError> {
    let asset = load_prefab(world, prefab_id, options.parent)?;
    instantiate_prefab_asset_sync(world, prefab_id, &asset, options)
}

fn load_prefab(
    world: &mut World,
    prefab_id: AssetId,
    parent: Option<Entity>,
) -> Result<PrefabAsset, SceneError> {
    require_plugin(world)?;
    validate_parent(world, prefab_id, parent)?;
    let handle = load_asset_sync::<PrefabAsset>(world, prefab_id)?;
    world
        .resource::<Assets<PrefabAsset>>()
        .get(handle)
        .cloned()
        .ok_or_else(|| SceneError::LoadFailed {
            reference: AssetProductRef::primary(prefab_id),
            message: "the published prefab is no longer resident".into(),
        })
}

/// Instantiates an NPRF asset. Validation failures leave scene entities and the main instance
/// unchanged. The asset cache can retain products loaded during validation.
pub fn instantiate_prefab_asset_sync(
    world: &mut World,
    prefab_id: AssetId,
    asset: &PrefabAsset,
    options: PrefabInstantiateOptions,
) -> Result<PrefabSpawnOutcome, SceneError> {
    instantiate_prefab_asset(world, prefab_id, asset, options, &mut None)
}

fn instantiate_prefab_asset(
    world: &mut World,
    prefab_id: AssetId,
    asset: &PrefabAsset,
    options: PrefabInstantiateOptions,
    attempted: &mut Option<SceneInstanceId>,
) -> Result<PrefabSpawnOutcome, SceneError> {
    require_plugin(world)?;
    let prefab = CookedPrefab::parse(asset.bytes())?;
    let root_uuid = match options.instance_uuid {
        Some(id) => id,
        None => EntityUuid::try_random()
            .map_err(|error| SceneError::PrefabUuidGeneration(std::io::Error::other(error)))?,
    };
    let mut prepared = prefab
        .prepare_with_policy(
            &world.resource::<SceneRegistry>().native,
            root_uuid,
            options.unknown_components,
        )?
        .into_scene();
    offset_roots(&mut prepared, options.transform_2d, options.transform_3d);
    validate_asset_references(
        world.get_resource::<RuntimeAssetSource>(),
        prefab_id,
        &prepared,
    )?;
    let skipped_dependencies = load_dependencies(
        world,
        prefab_id,
        asset.asset_dependencies(),
        options.skip_unregistered_dependencies,
    )?;
    validate_resident_dependencies(world, prefab_id, &prepared)?;
    validate_parent(world, prefab_id, options.parent)?;
    validate_available_uuids(world, &prepared)?;

    let skipped_components = prepared.skipped_components().to_vec();
    let instance = world
        .resource_mut::<SceneManager>()
        .reserve_instance(prefab_id);
    *attempted = Some(instance);
    let root_slot = prefab.root_slot() as usize;
    let committed = commit_instance(world, instance, prefab_id, |world| {
        prepared.spawn_with(
            world,
            options.parent,
            |uuid| membership(instance, uuid),
            |world, spawned| {
                world.insert_batch([(
                    spawned[root_slot],
                    (
                        PrefabOrigin {
                            prefab: prefab_id,
                            instance_uuid: root_uuid,
                        },
                        options.parent_unload_policy,
                    ),
                )]);
                world.insert_batch(
                    spawned
                        .iter()
                        .enumerate()
                        .filter(|(slot, _)| *slot != root_slot)
                        .map(|(slot, &entity)| {
                            (
                                entity,
                                PrefabMember {
                                    root: root_uuid,
                                    prefab: prefab_id,
                                    slot: slot as u32,
                                    child_path: prefab.child_path(slot),
                                },
                            )
                        }),
                );
            },
        )
    });
    if !committed {
        return Err(SceneError::ActivationCancelled {
            scene_id: prefab_id,
        });
    }
    let entities = world
        .resource::<SceneManager>()
        .entities(instance)
        .expect("committed prefab")
        .clone();
    let root = entities[&root_uuid];
    world.trigger(PrefabReady {
        entity: root,
        prefab: prefab_id,
        instance,
        root_uuid,
    });
    Ok(PrefabSpawnOutcome {
        instance,
        root,
        root_uuid,
        entities,
        skipped_components,
        skipped_dependencies,
    })
}

fn validate_available_uuids(
    world: &World,
    prepared: &crate::cooked::PreparedScene<'_>,
) -> Result<(), SceneError> {
    let manager = world.resource::<SceneManager>();
    for (&instance, entry) in &manager.instances {
        for (&entity, &live) in &entry.entities {
            if prepared.row(entity).is_some()
                && has_live_identity(world, LiveEntityAddress { instance, entity }, live)
            {
                return Err(SceneError::PrefabUuidInUse(entity));
            }
        }
    }
    Ok(())
}

pub trait PrefabCommandsExt {
    /// Defers the same validated instantiation as [`instantiate_prefab_sync`].
    /// With `ScenePlugin` installed, a rejected request emits `SceneEvent::Failed`.
    fn instantiate_prefab(&mut self, prefab_id: AssetId, options: PrefabInstantiateOptions);
}

impl PrefabCommandsExt for Commands<'_, '_> {
    fn instantiate_prefab(&mut self, prefab_id: AssetId, options: PrefabInstantiateOptions) {
        self.queue(move |world: &mut World| {
            let mut attempted = None;
            let result = load_prefab(world, prefab_id, options.parent).and_then(|asset| {
                instantiate_prefab_asset(world, prefab_id, &asset, options, &mut attempted)
            });
            if let Err(error) = result
                && world.contains_resource::<Messages<SceneEvent>>()
                && let Some(mut manager) = world.get_resource_mut::<SceneManager>()
            {
                let instance = attempted.unwrap_or_else(|| SceneInstanceId(manager.next_id()));
                emit(
                    world,
                    SceneEvent::Failed {
                        instance,
                        scene_id: prefab_id,
                        message: error.to_string(),
                    },
                );
            }
        });
    }
}
