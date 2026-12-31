use std::collections::BTreeMap;

use nara_asset::{
    AssetLease, AssetProductRef, AssetServer, Assets, NpakEntryKind, RuntimeAssetSource,
    load_asset_sync,
};
use nara_core::{AssetId, EntityUuid};
use nara_ecs::{Commands, Component, Entity, EntityEvent, Messages, World};

use crate::{
    cooked::{CookedPrefab, SkippedComponent, UnknownComponentPolicy},
    runtime::{
        PrefabAsset,
        dependency_validation::{optional_products, validate_resident_dependencies},
    },
    spatial::Transform,
};

use super::{
    Activation, ActivationKind, SceneDependencies, SceneError, SceneEvent, SceneInstanceId,
    SceneManager, SceneRegistry, commit_instance, emit,
    spawn::{is_published_snapshot, offset_roots, require_plugin, validate_parent},
};

fn managed_component(ty: std::any::TypeId) -> bool {
    use crate::{partition::*, spatial::*};
    use std::any::TypeId;
    const MANAGED: &[TypeId] = &[
        TypeId::of::<crate::EntityIdentity>(),
        TypeId::of::<super::SceneEntityIdentity>(),
        TypeId::of::<super::SceneMember>(),
        TypeId::of::<PrefabOrigin>(),
        TypeId::of::<PrefabMember>(),
        TypeId::of::<PrefabParentUnloadPolicy>(),
        TypeId::of::<nara_ecs::ChildOf>(),
        TypeId::of::<nara_ecs::Children>(),
        TypeId::of::<GlobalTransform>(),
        TypeId::of::<GlobalRenderOrder2d>(),
        TypeId::of::<InheritedVisibility>(),
        TypeId::of::<SpatialAffineOverride>(),
        TypeId::of::<PersistentWorldMember>(),
        TypeId::of::<super::PersistentWorldOwned>(),
        TypeId::of::<PersistentPlacement>(),
        TypeId::of::<ChunkEntityPersistedState>(),
        TypeId::of::<nara_scene_data::AnimationTargetScope>(),
    ];
    MANAGED.contains(&ty)
}

mod builder;
mod requests;
pub use crate::prefab_identity::{PrefabMember, PrefabOrigin};
pub use builder::PrefabSpawnBuilder;
pub(super) use requests::advance_requests;
pub use requests::{PrefabSpawnFailed, PrefabSpawnRequest, PrefabSpawnRequests, PrefabSpawnTicket};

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
    /// Treat movable roots as absolute authored coordinates before instantiation.
    pub authored_world_space: bool,
    /// Composed onto the existing root transform, or used directly if none is authored.
    pub transform: Option<Transform>,
    /// Defaults to the next deterministic ID from [`SceneManager`]. A supplied ID skips the generator.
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
    pub const fn with_transform(mut self, transform: Transform) -> Self {
        self.transform = Some(transform);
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
    /// Present for frame-driven spawns.
    pub request: Option<PrefabSpawnTicket>,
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
    let (asset, pin) = load_prefab(world, prefab_id, options.parent)?;
    instantiate_prefab_asset(
        world,
        prefab_id,
        &asset,
        options,
        DependencyInput::Sync(pin),
        &mut None,
        Default::default(),
    )
}

fn load_prefab(
    world: &mut World,
    prefab_id: AssetId,
    parent: Option<Entity>,
) -> Result<(PrefabAsset, AssetLease), SceneError> {
    require_plugin(world)?;
    validate_parent(world, prefab_id, parent)?;
    let reference = AssetProductRef::primary(prefab_id);
    let pin = world.resource::<AssetServer>().acquire_lease(reference);
    let handle = load_asset_sync::<PrefabAsset>(world, prefab_id)?;
    world
        .resource::<Assets<PrefabAsset>>()
        .get(handle)
        .cloned()
        .map(|asset| (asset, pin))
        .ok_or_else(|| SceneError::LoadFailed {
            reference,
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
    require_plugin(world)?;
    let pin = world
        .resource::<AssetServer>()
        .acquire_lease(AssetProductRef::primary(prefab_id));
    instantiate_prefab_asset(
        world,
        prefab_id,
        asset,
        options,
        DependencyInput::Sync(pin),
        &mut None,
        Default::default(),
    )
}

enum DependencyInput<'a> {
    Sync(AssetLease),
    Ready {
        ticket: PrefabSpawnTicket,
        dependencies: &'a mut SceneDependencies,
        handle: nara_asset::Handle<PrefabAsset>,
        revision: nara_asset::AssetSlotRevision,
    },
}

fn instantiate_prefab_asset(
    world: &mut World,
    prefab_id: AssetId,
    asset: &PrefabAsset,
    options: PrefabInstantiateOptions,
    input: DependencyInput<'_>,
    attempted: &mut Option<SceneInstanceId>,
    mut overrides: builder::Overrides,
) -> Result<PrefabSpawnOutcome, SceneError> {
    require_plugin(world)?;
    let prefab = CookedPrefab::parse(asset.bytes())?;
    let root_uuid = match options.instance_uuid {
        Some(id) => id,
        None => world.resource_mut::<SceneManager>().next_prefab_uuid(),
    };
    let registry = world.resource::<SceneRegistry>().loader.native_registry()?;
    let (mut prepared, prefab_targets) = prefab
        .prepare_with_policy(&registry, root_uuid, options.unknown_components)?
        .into_parts();
    offset_roots(&mut prepared, options.transform)?;
    let original = if overrides.components.is_empty() {
        None
    } else {
        prepared.prepare_overrides(&registry, &overrides.components)?;
        Some(prepared.immediate_products(&registry)?)
    };
    let inserts = overrides.prepare(&mut prepared, prefab.root_slot() as usize)?;
    validate_parent(world, prefab_id, options.parent)?;
    let registered: Vec<_> = overrides
        .register
        .iter()
        .map(|register| register(world))
        .collect();
    let origin = world
        .get_resource::<crate::WorldOriginOffset3d>()
        .copied()
        .filter(|origin| options.authored_world_space && origin.accumulated_offset != [0.0; 3]);
    prepared.prepare_origin(
        world,
        options.parent,
        origin,
        Some((prefab.root_slot() as usize, &registered)),
    )?;
    let row = prepared.row(root_uuid).expect("prepared prefab root");
    if overrides.transform
        && row
            .get::<Transform>()
            .is_none_or(|t| !t.rotation.is_normalized() || !t.affine().is_finite())
    {
        return Err(SceneError::InvalidPrefabOverride("invalid transform"));
    }
    world
        .resource::<SceneRegistry>()
        .validate_asset_references(
            world.get_resource::<RuntimeAssetSource>(),
            prefab_id,
            &prepared,
        )?;
    let mut synchronous;
    let (request, dependencies, snapshot) = match input {
        DependencyInput::Ready {
            ticket,
            dependencies,
            handle,
            revision,
        } => (Some(ticket), dependencies, Some((handle, revision))),
        DependencyInput::Sync(pin) => {
            let root = AssetProductRef::primary(prefab_id);
            let include_published_root =
                is_published_snapshot(world, root, asset.bytes(), PrefabAsset::bytes);
            let optional = optional_products(world, &prepared);
            synchronous = if let Some(original) = original {
                let mut products = prepared.immediate_products(&registry)?;
                let replaced = |p: &AssetProductRef| original.contains(p) && !products.contains(p);
                // Published prefab edges describe the unedited template. Keep metadata
                // and unrelated edges, but never pull a replaced link back into the lease.
                let mut recorded = Vec::new();
                if include_published_root {
                    recorded.extend(
                        world
                            .resource::<AssetServer>()
                            .dependency_graph()
                            .dependencies_of(root)
                            .iter()
                            .copied()
                            .filter(|edge| !replaced(&edge.target)),
                    );
                }
                products.extend(
                    asset
                        .asset_dependencies()
                        .iter()
                        .copied()
                        .filter(|p| !original.contains(p)),
                );
                SceneDependencies::from_edges(
                    world,
                    root,
                    &products.into_iter().collect::<Vec<_>>(),
                    &recorded,
                    options.skip_unregistered_dependencies,
                    pin,
                    optional,
                )?
            } else {
                SceneDependencies::new(
                    world,
                    root,
                    asset.asset_dependencies(),
                    include_published_root,
                    options.skip_unregistered_dependencies,
                    pin,
                    optional,
                )?
            };
            synchronous.advance(world, None)?;
            (None, &mut synchronous, None)
        }
    };
    dependencies.validate_ready(world)?;
    let skipped_dependencies = dependencies.skipped();
    validate_resident_dependencies(world, prefab_id, &prepared)?;
    let manager = world.resource::<SceneManager>();
    for row in prepared.rows() {
        if manager.uuid_in_use(world, row.id(), None) {
            return Err(SceneError::PrefabUuidInUse(row.id()));
        }
    }

    let root_row = prepared.row(root_uuid).expect("prepared prefab root");
    let expected_transform = root_row.get::<Transform>().copied();
    let skipped_components = prepared.skipped_components().to_vec();
    let instance = {
        let mut manager = world.resource_mut::<SceneManager>();
        let instance = manager.reserve_instance(prefab_id)?;
        manager.set_prefab_targets(instance, prefab_targets);
        instance
    };
    *attempted = Some(instance);
    let root_slot = prefab.root_slot() as usize;
    let origin = PrefabOrigin {
        prefab: prefab_id,
        instance_uuid: root_uuid,
    };
    let members: Vec<_> = prepared
        .rows()
        .enumerate()
        .filter(|(slot, _)| *slot != root_slot)
        .map(|(slot, row)| {
            (
                row.id(),
                PrefabMember {
                    root: root_uuid,
                    prefab: prefab_id,
                    slot: slot as u32,
                    child_path: prefab.child_path(slot),
                },
            )
        })
        .collect();
    commit_instance(
        world,
        Activation {
            instance,
            scene_id: prefab_id,
            region: None,
            generation: 0,
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            reload: None,
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            reload_batch: None,
            parent: options.parent,
            kind: ActivationKind::Additive,
            preload: None,
            retain_on_failure: false,
            inbound_spawns: Vec::new(),
            apply_live_origin: false,
            authored_world_space: false,
        },
        prepared,
        dependencies,
        |world, spawned| {
            for insert in inserts {
                insert(world, spawned[root_slot]);
            }
            world.insert_batch([(
                spawned[root_slot],
                (origin.clone(), options.parent_unload_policy),
            )]);
            world.insert_batch(
                members
                    .iter()
                    .map(|(_, member)| (spawned[member.slot as usize], member.clone())),
            );
        },
        |world, entities| {
            if let Some((handle, revision)) = snapshot
                && world
                    .get_resource::<Assets<PrefabAsset>>()
                    .is_none_or(|assets| {
                        assets.get(handle).is_none() || assets.slot_revision(handle) != revision
                    })
            {
                return Err(SceneError::DependencyChanged {
                    scene_id: prefab_id,
                    reference: AssetProductRef::primary(prefab_id),
                });
            }
            let manager = world.resource::<SceneManager>();
            if let Some(uuid) = entities
                .keys()
                .copied()
                .find(|&uuid| manager.uuid_in_use(world, uuid, Some(instance)))
            {
                return Err(SceneError::PrefabUuidInUse(uuid));
            }
            let root = entities[&root_uuid];
            let intact = world.get::<PrefabOrigin>(root) == Some(&origin)
                && world.get::<PrefabMember>(root).is_none()
                && world.get::<PrefabParentUnloadPolicy>(root)
                    == Some(&options.parent_unload_policy)
                && overrides.components.iter().all(|&ty| {
                    world
                        .components()
                        .get_id(ty)
                        .is_some_and(|id| world.entity(root).contains_id(id))
                })
                && ((!overrides.transform && options.transform.is_none())
                    || world.get::<Transform>(root) == expected_transform.as_ref())
                && members.iter().all(|(uuid, member)| {
                    let entity = entities[uuid];
                    world.get::<PrefabMember>(entity) == Some(member)
                        && world.get::<PrefabOrigin>(entity).is_none()
                });
            if !intact {
                return Err(SceneError::ActivationCancelled {
                    scene_id: prefab_id,
                });
            }
            Ok(())
        },
    )?;
    let entities = world
        .resource::<SceneManager>()
        .entities(instance)
        .expect("committed prefab")
        .clone();
    let root = entities[&root_uuid];
    world.trigger(PrefabReady {
        request,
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

pub trait PrefabCommandsExt {
    /// Defers the same validated instantiation as [`instantiate_prefab_sync`].
    /// With `ScenePlugin` installed, a rejected request emits `SceneEvent::Failed`.
    fn instantiate_prefab(&mut self, prefab_id: AssetId, options: PrefabInstantiateOptions);
}

impl PrefabCommandsExt for Commands<'_, '_> {
    fn instantiate_prefab(&mut self, prefab_id: AssetId, options: PrefabInstantiateOptions) {
        self.queue(move |world: &mut World| {
            let mut attempted = None;
            let result = load_prefab(world, prefab_id, options.parent).and_then(|(asset, pin)| {
                instantiate_prefab_asset(
                    world,
                    prefab_id,
                    &asset,
                    options,
                    DependencyInput::Sync(pin),
                    &mut attempted,
                    Default::default(),
                )
            });
            if let Err(error) = result
                && world.contains_resource::<Messages<SceneEvent>>()
                && let Some(mut manager) = world.get_resource_mut::<SceneManager>()
            {
                let instance =
                    attempted.unwrap_or_else(|| SceneInstanceId(manager.next_id().unwrap_or(0)));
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
