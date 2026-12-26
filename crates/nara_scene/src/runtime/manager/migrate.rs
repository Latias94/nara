use std::collections::BTreeSet;

use nara_asset::{AssetLease, AssetProductRef, AssetServer, Assets, load_asset_sync};
use nara_core::{EntityUuid, Quat, Vec3};
use nara_ecs::{ChildOf, Children, Entity, Mut, World, bevy_ecs::entity::EntityHashSet};
use nara_scene_data::PersistentPlacementId;

use crate::{
    EntityIdentity, WorldOriginOffset3d,
    cooked::{CookedScene, UnknownComponentPolicy},
    partition::{
        ChunkCoord2d, ChunkEntityPersistedState, OwnershipTarget, PartitionApplyContext,
        PartitionChunkLedger, PartitionEntityStateAppliers, PersistentPlacement,
        PersistentWorldMember,
    },
    spatial::{OriginExempt, Transform},
};

use super::{
    LiveEntityAddress, SceneAsset, SceneEntityIdentity, SceneError, SceneInstanceId,
    SceneLoadState, SceneManager, SceneMember, SceneRegistry, spawn,
};

/// Destination owner for [`SceneManager::migrate_entity_ownership`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MigrationTarget {
    /// Transfers ownership into an already-`Ready`, non-retiring scene instance.
    Scene(SceneInstanceId),
    /// Transfers ownership into `PersistentWorld` so unloading any chunk never despawns the
    /// entity while retaining its required asset leases.
    PersistentWorld,
}

/// Receipt returned after an atomic ownership migration completes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationReceipt {
    pub root: Entity,
    pub migrated_entities: Vec<Entity>,
    pub source_instance: Option<SceneInstanceId>,
    pub target: MigrationTarget,
    pub placement: Option<PersistentPlacementId>,
}

pub(super) struct PersistentWorldEntry {
    pub(super) root: Entity,
    pub(super) entities: Vec<Entity>,
    pub(super) leases: Vec<AssetLease>,
}

impl SceneManager {
    /// Returns whether `entity` is currently owned by `PersistentWorld`.
    #[must_use]
    pub fn is_persistent_world_entity(&self, entity: Entity) -> bool {
        self.persistent_world
            .values()
            .any(|entry| entry.root == entity || entry.entities.contains(&entity))
    }

    /// Atomically transfers `root` and its owned descendant subtree to `target` without changing
    /// any ECS `Entity` handles.
    ///
    /// Preflights destination readiness (rejecting `Retiring` or non-`Ready` targets), subtree
    /// hierarchy, UUID conflicts, world-pose / `OriginExempt` detachment via `detach_parent_in_place`,
    /// and destination asset lease acquisition BEFORE mutating ECS membership, `SceneManager`
    /// tables, or `PartitionChunkLedger`.
    pub fn migrate_entity_ownership(
        world: &mut World,
        root: Entity,
        target: MigrationTarget,
    ) -> Result<MigrationReceipt, SceneError> {
        spawn::require_plugin(world)?;
        if world.get_entity(root).is_err() {
            return Err(SceneError::MigrationSourceMissing { entity: root });
        }

        let source_instance = world.get::<SceneMember>(root).map(|member| member.0);
        let existing_placement = world.get::<PersistentPlacement>(root).map(|p| p.0);

        // 1. Preflight destination readiness & forbid migrating into a retiring/unready target.
        let (dest_region, dest_generation) = match target {
            MigrationTarget::Scene(dest) => {
                let manager = world.resource::<SceneManager>();
                let Some(entry) = manager.instances.get(&dest) else {
                    return Err(SceneError::InvalidMigrationTarget { instance: dest });
                };
                if entry.state != SceneLoadState::Ready
                    || manager.unload.contains(&dest)
                    || manager.retiring.instances.contains(&dest)
                    || manager.unfinished_retirements.contains_key(&dest)
                {
                    return Err(SceneError::InvalidMigrationTarget { instance: dest });
                }
                (entry.region, entry.generation)
            }
            MigrationTarget::PersistentWorld => (None, 0),
        };

        // 2. Collect owned descendant subtree (leaving foreign SceneMember subtrees attached
        //    under their own owners).
        let mut migrated_entities = Vec::new();
        let mut visited = EntityHashSet::default();
        let mut stack = vec![root];
        while let Some(entity) = stack.pop() {
            if !visited.insert(entity) {
                continue;
            }
            if entity != root
                && let Some(&SceneMember(owner)) = world.get::<SceneMember>(entity)
                && Some(owner) != source_instance
            {
                continue;
            }
            migrated_entities.push(entity);
            if let Some(children) = world.get::<Children>(entity) {
                for &child in children.iter().rev() {
                    stack.push(child);
                }
            }
        }

        // Check if this is already a clean no-op in the target owner.
        if let MigrationTarget::Scene(dest) = target
            && source_instance == Some(dest)
        {
            let parent_in_dest = world
                .get::<ChildOf>(root)
                .map(ChildOf::parent)
                .is_none_or(|parent| world.get::<SceneMember>(parent) == Some(&SceneMember(dest)));
            if parent_in_dest {
                return Ok(MigrationReceipt {
                    root,
                    migrated_entities,
                    source_instance,
                    target,
                    placement: existing_placement,
                });
            }
        }
        if target == MigrationTarget::PersistentWorld
            && source_instance.is_none()
            && world.get::<PersistentWorldMember>(root).is_some()
            && world.get::<ChildOf>(root).is_none()
        {
            return Ok(MigrationReceipt {
                root,
                migrated_entities,
                source_instance,
                target,
                placement: existing_placement,
            });
        }

        // Reject retiring entities and UUID conflicts in destination instance.
        {
            let manager = world.resource::<SceneManager>();
            if migrated_entities
                .iter()
                .any(|e| manager.retiring.entities.contains(e))
            {
                return Err(SceneError::MigrationSourceMissing { entity: root });
            }
            if let MigrationTarget::Scene(dest) = target {
                let dest_entry = &manager.instances[&dest];
                for &entity in &migrated_entities {
                    if let Some(EntityIdentity(uuid)) = world.get::<EntityIdentity>(entity)
                        && let Some(&existing) = dest_entry.entities.get(uuid)
                        && existing != entity
                        && world.get_entity(existing).is_ok()
                    {
                        return Err(SceneError::MigrationUuidConflict {
                            uuid: *uuid,
                            target: dest,
                        });
                    }
                }
            }
        }

        // 3. Determine immutable PersistentPlacementId and template coordinates.
        let (source_region, source_scene_id) = source_instance
            .and_then(|src| world.resource::<SceneManager>().instances.get(&src))
            .map_or((None, None), |entry| (entry.region, Some(entry.scene_id)));

        let placement = existing_placement.or_else(|| {
            let region = source_region?;
            let uuid = world.get::<EntityIdentity>(root)?.0;
            Some(PersistentPlacementId::new(region, uuid))
        });

        let (template_scene, template_entity) = if let Some(p) = placement {
            let existing_template =
                world
                    .get_resource::<PartitionChunkLedger>()
                    .and_then(|ledger| {
                        source_region
                            .and_then(|region| ledger.inbound_record(region, p))
                            .or_else(|| ledger.persistent_world_record(p))
                            .map(|rec| (rec.template_scene, rec.template_entity))
                    });
            existing_template.unwrap_or((p.home_region.scene, p.entity))
        } else {
            (
                source_scene_id.unwrap_or(nara_core::AssetId::try_from_bytes([1; 16]).unwrap()),
                world
                    .get::<EntityIdentity>(root)
                    .map_or(EntityUuid::try_from_bytes([1; 16]).unwrap(), |id| id.0),
            )
        };

        // 4. Acquire destination asset lease BEFORE any ownership mutation so refcounts never dip.
        let leased_products: BTreeSet<AssetProductRef> = {
            let manager = world.resource::<SceneManager>();
            let mut products = BTreeSet::new();
            if let Some(src) = source_instance
                && let Some(src_entry) = manager.instances.get(&src)
            {
                if let Some(lease) = &src_entry.lease {
                    products.extend(lease.lease.products().iter().copied());
                }
                for extra in &src_entry.migrated_leases {
                    products.extend(extra.products().iter().copied());
                }
            }
            if let Some(p) = placement
                && let Some(pw) = manager.persistent_world.get(&p)
            {
                for lease in &pw.leases {
                    products.extend(lease.products().iter().copied());
                }
            }
            if let Some(p) = placement {
                products.insert(AssetProductRef::primary(p.home_region.scene));
            }
            products
        };
        let transferred_lease = if leased_products.is_empty() {
            None
        } else {
            Some(
                world
                    .resource::<AssetServer>()
                    .leases()
                    .acquire_products(leased_products),
            )
        };

        // 5. Detach from parent in place when parent is outside the destination owner, preserving
        //    world pose, OriginExempt domain, and RenderOrder2d atomically before any other write.
        let needs_detach = world
            .get::<ChildOf>(root)
            .is_some_and(|parent| match target {
                MigrationTarget::PersistentWorld => true,
                MigrationTarget::Scene(dest) => {
                    world.get::<SceneMember>(parent.parent()) != Some(&SceneMember(dest))
                }
            });
        if needs_detach {
            crate::detach_parent_in_place(world, root)?;
        }

        // Capture live world pose of root AFTER any detach (so Transform is in local-origin space).
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let exempt = world.get::<OriginExempt>(root).is_some();
        let local_transform = world
            .get::<Transform>(root)
            .copied()
            .unwrap_or(Transform::IDENTITY);
        let abs_translation = if exempt {
            local_transform.translation.as_dvec3().to_array()
        } else {
            origin.local_to_world_f64(local_transform.translation)
        };
        let rotation = if local_transform.rotation.is_finite()
            && local_transform.rotation.length_squared() > 0.0
        {
            local_transform.rotation.normalize()
        } else {
            Quat::IDENTITY
        };
        let scale = if local_transform.scale.is_finite() {
            local_transform.scale
        } else {
            Vec3::ONE
        };

        // 6. Transfer ECS membership & SceneManager tables atomically.
        let entity_uuids: Vec<(Entity, Option<EntityUuid>)> = migrated_entities
            .iter()
            .map(|&entity| {
                let uuid = world
                    .get::<EntityIdentity>(entity)
                    .map(|id| id.0)
                    .or_else(|| {
                        world
                            .get::<SceneEntityIdentity>(entity)
                            .map(|id| id.0.entity)
                    });
                (entity, uuid)
            })
            .collect();

        for &(entity, uuid) in &entity_uuids {
            if let Some(src) = source_instance {
                let mut manager = world.resource_mut::<SceneManager>();
                if let Some(src_entry) = manager.instances.get_mut(&src) {
                    if let Some(uuid) = uuid
                        && src_entry.entities.get(&uuid) == Some(&entity)
                    {
                        src_entry.entities.remove(&uuid);
                    }
                    if let Some((_, targets)) = &mut src_entry.prefab_targets {
                        targets.remove(&entity);
                    }
                }
                if let Some(uuid) = uuid {
                    manager.remove_uuid_candidates(src, [(uuid, entity)]);
                }
            }

            match target {
                MigrationTarget::Scene(dest) => {
                    if let Ok(mut entity_mut) = world.get_entity_mut(entity) {
                        entity_mut.remove::<PersistentWorldMember>();
                        entity_mut.insert(SceneMember(dest));
                        if let Some(uuid) = uuid {
                            entity_mut.insert(SceneEntityIdentity(LiveEntityAddress {
                                instance: dest,
                                entity: uuid,
                            }));
                        }
                    }
                    if let Some(uuid) = uuid {
                        let mut manager = world.resource_mut::<SceneManager>();
                        if let Some(dest_entry) = manager.instances.get_mut(&dest) {
                            dest_entry.entities.insert(uuid, entity);
                        }
                        manager
                            .uuid_candidates
                            .entry(uuid)
                            .or_default()
                            .insert(entity, dest);
                    }
                }
                MigrationTarget::PersistentWorld => {
                    if let Ok(mut entity_mut) = world.get_entity_mut(entity) {
                        entity_mut.remove::<(SceneMember, SceneEntityIdentity)>();
                        if let Some(p) = placement {
                            entity_mut.insert(PersistentWorldMember { placement: p });
                        }
                    }
                }
            }
        }

        if let Some(p) = placement
            && let Ok(mut root_mut) = world.get_entity_mut(root)
        {
            root_mut.insert(PersistentPlacement(p));
        }

        // Attach acquired lease to destination owner and clean up old PersistentWorld entry.
        {
            let mut manager = world.resource_mut::<SceneManager>();
            if let Some(p) = placement {
                manager.persistent_world.remove(&p);
            }
            match target {
                MigrationTarget::Scene(dest) => {
                    if let Some(lease) = transferred_lease
                        && let Some(dest_entry) = manager.instances.get_mut(&dest)
                    {
                        dest_entry.migrated_leases.push(lease);
                    }
                }
                MigrationTarget::PersistentWorld => {
                    if let Some(p) = placement {
                        manager.persistent_world.insert(
                            p,
                            PersistentWorldEntry {
                                root,
                                entities: migrated_entities.clone(),
                                leases: transferred_lease.into_iter().collect(),
                            },
                        );
                    }
                }
            }
            manager.world_revision = manager.world_revision.saturating_add(1);
        }

        // 7. Update PartitionChunkLedger durably if present.
        if let Some(p) = placement
            && world.contains_resource::<PartitionChunkLedger>()
        {
            let owner_info = match target {
                MigrationTarget::Scene(dest) => dest_region.map(|region| {
                    (
                        OwnershipTarget::Region(region),
                        Some((dest, dest_generation)),
                    )
                }),
                MigrationTarget::PersistentWorld => Some((OwnershipTarget::PersistentWorld, None)),
            };
            if let Some((owner, dest_inst)) = owner_info {
                world.resource_scope(|world, mut ledger: Mut<PartitionChunkLedger>| {
                    ledger.record_migration(
                        p,
                        owner,
                        template_scene,
                        template_entity,
                        abs_translation,
                        rotation,
                        scale,
                        root,
                        dest_inst,
                    );
                    if let Some(mut persisted) = world.get_mut::<ChunkEntityPersistedState>(root) {
                        let new_region = match owner {
                            OwnershipTarget::Region(region) => region,
                            OwnershipTarget::PersistentWorld => p.home_region,
                        };
                        persisted.region = new_region;
                        persisted.chunk = ChunkCoord2d::from_grid_coord(new_region.coord());
                    }
                });
            }
        }

        world.flush();
        Ok(MigrationReceipt {
            root,
            migrated_entities,
            source_instance,
            target,
            placement,
        })
    }

    /// Instantiates any saved `PersistentWorld` records from [`PartitionChunkLedger`] that are not
    /// yet live in `world` (for example, immediately after loading a `NSAV v1` checkpoint).
    pub fn spawn_persistent_world_from_ledger(
        world: &mut World,
    ) -> Result<Vec<(PersistentPlacementId, Entity)>, SceneError> {
        spawn::require_plugin(world)?;
        let Some(records) = world.get_resource::<PartitionChunkLedger>().map(|ledger| {
            ledger
                .persistent_world_records()
                .filter(|rec| ledger.active_placement(rec.placement).is_none())
                .cloned()
                .collect::<Vec<_>>()
        }) else {
            return Ok(Vec::new());
        };
        if records.is_empty() {
            return Ok(Vec::new());
        }

        let native = world.resource::<SceneRegistry>().native_registry()?;
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let mut spawned_results = Vec::with_capacity(records.len());

        for record in records {
            let pin = world
                .resource::<AssetServer>()
                .acquire_lease(AssetProductRef::primary(record.template_scene));
            let handle = load_asset_sync::<SceneAsset>(world, record.template_scene)?;
            let asset = world
                .resource::<Assets<SceneAsset>>()
                .get(handle)
                .cloned()
                .ok_or_else(|| SceneError::LoadFailed {
                    reference: AssetProductRef::primary(record.template_scene),
                    message: "template scene for PersistentWorld record is not resident".into(),
                })?;
            let cooked = CookedScene::parse(asset.bytes())?;
            let Some(mut prepared) = cooked.prepare_subtree(
                &native,
                record.template_entity,
                UnknownComponentPolicy::Reject,
            )?
            else {
                return Err(SceneError::ValidationFailed {
                    scene_id: record.template_scene,
                    message: format!(
                        "missing template entity {} for PersistentWorld record",
                        record.template_entity
                    ),
                });
            };
            let root_slot = prepared
                .rows()
                .position(|row| row.id() == record.template_entity)
                .expect("prepared subtree root");
            let exempt = prepared
                .row(record.template_entity)
                .and_then(|row| row.get::<OriginExempt>())
                .is_some();
            let local_transform = record.local_transform(origin, exempt);
            prepared.set_transform_rows(vec![(root_slot, local_transform)]);
            let spawned_map = prepared.spawn_with(
                world,
                None,
                |_| PersistentWorldMember {
                    placement: record.placement,
                },
                |_, _| {},
            );
            let root = spawned_map[&record.template_entity];
            if let Ok(mut root_mut) = world.get_entity_mut(root) {
                root_mut.insert(PersistentPlacement(record.placement));
            }
            if let Some(persisted) = &record.persisted_state {
                if let Ok(mut root_mut) = world.get_entity_mut(root) {
                    root_mut.insert(ChunkEntityPersistedState {
                        chunk: ChunkCoord2d::from_grid_coord(record.placement.home_region.coord()),
                        region: record.placement.home_region,
                        entity: record.placement.entity,
                        revision: persisted.revision,
                        state: persisted.state.clone(),
                    });
                }
                let ctx = PartitionApplyContext {
                    region: record.placement.home_region,
                    placement: record.placement,
                    instance: SceneInstanceId::from_raw(0),
                    revision: persisted.revision,
                    state: &persisted.state,
                };
                PartitionEntityStateAppliers::apply_for_entity(world, root, &ctx).map_err(
                    |message| SceneError::ValidationFailed {
                        scene_id: record.template_scene,
                        message,
                    },
                )?;
            }
            let entities: Vec<Entity> = spawned_map.values().copied().collect();
            world
                .resource_mut::<SceneManager>()
                .persistent_world
                .insert(
                    record.placement,
                    PersistentWorldEntry {
                        root,
                        entities,
                        leases: vec![pin],
                    },
                );
            world.resource_scope(|_, mut ledger: Mut<PartitionChunkLedger>| {
                ledger.record_migration(
                    record.placement,
                    OwnershipTarget::PersistentWorld,
                    record.template_scene,
                    record.template_entity,
                    record.absolute_translation.to_array(),
                    record.rotation,
                    record.scale,
                    root,
                    None,
                );
            });
            spawned_results.push((record.placement, root));
        }

        world.flush();
        Ok(spawned_results)
    }
}
