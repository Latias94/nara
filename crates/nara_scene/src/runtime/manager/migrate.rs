use std::sync::Arc;

use nara_asset::{AssetProductRef, AssetServer, RuntimeAssetSource, load_asset_sync};
use nara_core::{EntityUuid, Quat, Vec3};
use nara_ecs::{
    ChildOf, Children, Component, Entity, Mut, World,
    bevy_ecs::{
        entity::{EntityHashMap, EntityHashSet},
        lifecycle::HookContext,
        world::DeferredWorld,
    },
};
use nara_scene_data::{AnimationTargetBindings, PersistentPlacementId};

use crate::{
    EntityIdentity, WorldOriginOffset3d,
    cooked::{CookedScene, UnknownComponentPolicy},
    partition::{
        ChunkCoord2d, ChunkEntityPersistedState, OwnershipTarget, PartitionApplyContext,
        PartitionChunkLedger, PartitionEntityStateAppliers, PersistentPlacement,
        PersistentWorldMember, extract_local_origin_pose,
    },
    spatial::{OriginExempt, Transform},
};

use super::{
    LiveEntityAddress, SceneAsset, SceneDependencies, SceneEntityIdentity, SceneError,
    SceneInstanceId, SceneLease, SceneLoadState, SceneManager, SceneMember, SceneRegistry, preload,
    spawn,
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

/// Stable ownership key for per-entity migrated asset leases and `PersistentWorld` entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum MigratedLeaseKey {
    Placement(PersistentPlacementId),
    Unplaced(Entity),
}

/// Crate-internal lifecycle marker attached to every entity owned by `PersistentWorld`
/// (both region-placed and non-region additive entities) so despawn/removal immediately prunes
/// `SceneManager::persistent_world` and drops its asset leases.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
#[component(on_remove = unindex_persistent_world_member)]
pub(super) struct PersistentWorldOwned(pub(super) MigratedLeaseKey);

fn unindex_persistent_world_member(mut world: DeferredWorld, ctx: HookContext) {
    let key = world.get::<PersistentWorldOwned>(ctx.entity).unwrap().0;
    if let Some(mut manager) = world.get_resource_mut::<SceneManager>() {
        let remove_entry = if let Some(entry) = manager.persistent_world.get_mut(&key) {
            entry.entities.retain(|&entity| entity != ctx.entity);
            entry.prefab_targets.remove(&ctx.entity);
            entry.root == ctx.entity || entry.entities.is_empty()
        } else {
            false
        };
        if remove_entry {
            manager.persistent_world.remove(&key);
        }
    }
}

pub(super) struct PersistentWorldEntry {
    pub(super) root: Entity,
    pub(super) entities: Vec<Entity>,
    pub(super) leases: Vec<SceneLease>,
    pub(super) prefab_targets: EntityHashMap<(Arc<AnimationTargetBindings>, EntityUuid)>,
}

impl SceneManager {
    /// Returns whether `entity` is currently owned by `PersistentWorld`.
    #[must_use]
    pub fn is_persistent_world_entity(&self, entity: Entity) -> bool {
        self.persistent_world
            .values()
            .any(|entry| entry.root == entity || entry.entities.contains(&entity))
    }

    pub(super) fn prune_dead_persistent_world(&mut self, world: &World) {
        self.persistent_world.retain(|_, entry| {
            entry
                .entities
                .retain(|&entity| world.get_entity(entity).is_ok());
            entry
                .prefab_targets
                .retain(|&entity, _| world.get_entity(entity).is_ok());
            world.get_entity(entry.root).is_ok() && !entry.entities.is_empty()
        });
    }

    pub(crate) fn release_migrated_placement_lease(
        &mut self,
        placement: PersistentPlacementId,
        owner_instance: Option<SceneInstanceId>,
    ) {
        let key = MigratedLeaseKey::Placement(placement);
        self.persistent_world.remove(&key);
        if let Some(inst) = owner_instance {
            if let Some(entry) = self.instances.get_mut(&inst) {
                entry.migrated_leases.remove(&key);
            }
        } else {
            for entry in self.instances.values_mut() {
                entry.migrated_leases.remove(&key);
            }
        }
    }

    /// Atomically transfers `root` and its owned descendant subtree to `target` without changing
    /// any ECS `Entity` handles.
    ///
    /// Preflights destination readiness (rejecting `Retiring` or non-`Ready` targets), source
    /// readiness (rejecting retiring or non-`Ready` sources), subtree hierarchy, UUID conflicts,
    /// world-pose / `OriginExempt` detachment via `detach_parent_in_place`, and destination asset
    /// lease acquisition BEFORE mutating ECS membership, `SceneManager` tables, or
    /// `PartitionChunkLedger`.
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
        let existing_pw_key = world.get::<PersistentWorldOwned>(root).map(|owned| owned.0);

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

        // Reject migrating out of any retiring, unfinished-retirement, or non-Ready scene instance.
        {
            let manager = world.resource::<SceneManager>();
            let source_invalid = |inst: SceneInstanceId| {
                manager.retiring.instances.contains(&inst)
                    || manager.unfinished_retirements.contains_key(&inst)
                    || manager
                        .instances
                        .get(&inst)
                        .is_none_or(|entry| entry.state != SceneLoadState::Ready)
            };
            if source_instance.is_some_and(source_invalid)
                || migrated_entities.iter().any(|&entity| {
                    manager.retiring.entities.contains(&entity)
                        || world
                            .get::<SceneMember>(entity)
                            .is_some_and(|&SceneMember(inst)| source_invalid(inst))
                })
            {
                return Err(SceneError::MigrationSourceMissing { entity: root });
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
            && (world.get::<PersistentWorldMember>(root).is_some()
                || world.get::<PersistentWorldOwned>(root).is_some())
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

        // Reject UUID conflicts in destination instance.
        if let MigrationTarget::Scene(dest) = target {
            let manager = world.resource::<SceneManager>();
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

        // 3. Determine immutable PersistentPlacementId, lease key, and template coordinates.
        let (source_region, source_scene_id) = source_instance
            .and_then(|src| world.resource::<SceneManager>().instances.get(&src))
            .map_or((None, None), |entry| (entry.region, Some(entry.scene_id)));

        let placement = existing_placement.or_else(|| {
            let region = source_region?;
            let uuid = world.get::<EntityIdentity>(root)?.0;
            Some(PersistentPlacementId::new(region, uuid))
        });

        let lease_key = placement
            .map(MigratedLeaseKey::Placement)
            .or(existing_pw_key)
            .unwrap_or(MigratedLeaseKey::Unplaced(root));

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

        // 4. Acquire per-placement destination asset leases BEFORE any ownership mutation so
        //    refcounts never dip, moving only this entity/subtree's leases on onward hops instead
        //    of monotonically cloning the entire source scene's leases.
        let mut candidate_keys = vec![lease_key];
        for &entity in &migrated_entities {
            if entity == root {
                continue;
            }
            if let Some(&PersistentPlacement(desc_p)) = world.get::<PersistentPlacement>(entity) {
                let k = MigratedLeaseKey::Placement(desc_p);
                if !candidate_keys.contains(&k) {
                    candidate_keys.push(k);
                }
            }
            let unplaced = MigratedLeaseKey::Unplaced(entity);
            if !candidate_keys.contains(&unplaced) {
                candidate_keys.push(unplaced);
            }
        }
        let (transferred_leases, moved_src_keys) = {
            let manager = world.resource::<SceneManager>();
            let server = world.resource::<AssetServer>();
            let mut leases = Vec::new();
            let mut moved_keys = Vec::new();
            if let Some(src) = source_instance
                && let Some(src_entry) = manager.instances.get(&src)
            {
                for &key in &candidate_keys {
                    if let Some(existing) = src_entry.migrated_leases.get(&key) {
                        for lease in existing {
                            leases.push(lease.clone_lease(server));
                        }
                        moved_keys.push(key);
                    }
                }
                if !moved_keys.contains(&lease_key)
                    && let Some(src_lease) = &src_entry.lease
                {
                    leases.push(src_lease.clone_lease(server));
                }
            }
            let pw_lookup = existing_pw_key.unwrap_or(lease_key);
            if let Some(pw) = manager.persistent_world.get(&pw_lookup) {
                for lease in &pw.leases {
                    leases.push(lease.clone_lease(server));
                }
            }
            if leases.is_empty()
                && let Some(p) = placement
            {
                leases.push(SceneLease::acquire_closure(
                    server,
                    AssetProductRef::primary(p.home_region.scene),
                    Vec::new(),
                ));
            }
            (leases, moved_keys)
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

        // Capture live local-origin world pose of root AFTER any detach (walking ancestors if
        // `root` remained attached under a destination-owned parent!).
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let (local_transform, exempt) =
            extract_local_origin_pose(world, root).unwrap_or_else(|| {
                (
                    Transform::IDENTITY,
                    world.get::<OriginExempt>(root).is_some(),
                )
            });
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

        // 6. Transfer ECS membership, SceneManager tables, and prefab target scopes atomically.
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

        let mut descendant_placements: Vec<(PersistentPlacementId, Entity)> = Vec::new();
        for &(entity, uuid) in &entity_uuids {
            if entity == root {
                continue;
            }
            let desc_placement = world
                .get::<PersistentPlacement>(entity)
                .map(|p| p.0)
                .or_else(|| {
                    let uuid = uuid?;
                    let region = source_region.or_else(|| placement.map(|p| p.home_region))?;
                    Some(PersistentPlacementId::new(region, uuid))
                });
            if let Some(desc_p) = desc_placement {
                descendant_placements.push((desc_p, entity));
            }
        }

        let mut transferred_prefab_targets: EntityHashMap<(
            Arc<AnimationTargetBindings>,
            EntityUuid,
        )> = EntityHashMap::default();
        let pw_old_key = existing_pw_key.unwrap_or(lease_key);

        for &(entity, uuid) in &entity_uuids {
            if let Some(src) = source_instance {
                let mut manager = world.resource_mut::<SceneManager>();
                if let Some(src_entry) = manager.instances.get_mut(&src) {
                    if let Some(uuid) = uuid
                        && src_entry.entities.get(&uuid) == Some(&entity)
                    {
                        src_entry.entities.remove(&uuid);
                    }
                    if let Some(migrated_binding) =
                        src_entry.migrated_prefab_targets.remove(&entity)
                    {
                        transferred_prefab_targets.insert(entity, migrated_binding);
                    } else if let Some((bindings, targets)) = &mut src_entry.prefab_targets
                        && let Some(owner_uuid) = targets.remove(&entity)
                    {
                        transferred_prefab_targets
                            .insert(entity, (Arc::clone(bindings), owner_uuid));
                    }
                }
                if let Some(uuid) = uuid {
                    manager.remove_uuid_candidates(src, [(uuid, entity)]);
                }
            } else {
                let mut manager = world.resource_mut::<SceneManager>();
                if let Some(pw) = manager.persistent_world.get_mut(&pw_old_key)
                    && let Some(binding) = pw.prefab_targets.remove(&entity)
                {
                    transferred_prefab_targets.insert(entity, binding);
                }
            }

            match target {
                MigrationTarget::Scene(dest) => {
                    if let Ok(mut entity_mut) = world.get_entity_mut(entity) {
                        entity_mut.remove::<(PersistentWorldMember, PersistentWorldOwned)>();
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
                        entity_mut.insert(PersistentWorldOwned(lease_key));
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
        for &(desc_p, desc_entity) in &descendant_placements {
            if let Ok(mut desc_mut) = world.get_entity_mut(desc_entity) {
                desc_mut.insert(PersistentPlacement(desc_p));
            }
        }

        // Attach acquired leases & prefab target scopes to destination owner and drop old keys.
        {
            let mut manager = world.resource_mut::<SceneManager>();
            if let Some(src) = source_instance
                && let Some(src_entry) = manager.instances.get_mut(&src)
            {
                for key in moved_src_keys {
                    src_entry.migrated_leases.remove(&key);
                }
            }
            manager.persistent_world.remove(&pw_old_key);
            manager.persistent_world.remove(&lease_key);
            match target {
                MigrationTarget::Scene(dest) => {
                    if let Some(dest_entry) = manager.instances.get_mut(&dest) {
                        if !transferred_leases.is_empty() {
                            dest_entry
                                .migrated_leases
                                .insert(lease_key, transferred_leases);
                        }
                        dest_entry
                            .migrated_prefab_targets
                            .extend(transferred_prefab_targets);
                    }
                }
                MigrationTarget::PersistentWorld => {
                    manager.persistent_world.insert(
                        lease_key,
                        PersistentWorldEntry {
                            root,
                            entities: migrated_entities.clone(),
                            leases: transferred_leases,
                            prefab_targets: transferred_prefab_targets,
                        },
                    );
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
                        &descendant_placements,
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
            let root_ref = AssetProductRef::primary(record.template_scene);
            let root_pin = world.resource::<AssetServer>().acquire_lease(root_ref);
            let handle = load_asset_sync::<SceneAsset>(world, record.template_scene)?;
            let asset = preload::resident_scene(world, record.template_scene, handle)?;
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

            // Suppress any descendants that were permanently despawned or independently migrated.
            if let Some(ledger) = world.get_resource::<PartitionChunkLedger>() {
                let (mut suppressed, _, _) =
                    ledger.suppressed_authored_for_region(record.placement.home_region);
                suppressed.remove(&record.template_entity);
                suppressed.remove(&record.placement.entity);
                prepared.filter_suppressed_rows(&suppressed);
            }

            world
                .resource::<SceneRegistry>()
                .validate_prepared_references(
                    record.template_scene,
                    world.get_resource::<RuntimeAssetSource>(),
                    None,
                    &prepared,
                )?;
            let include_published_root =
                spawn::is_published_snapshot(world, root_ref, asset.bytes(), SceneAsset::bytes);
            let mut dependencies = SceneDependencies::new(
                world,
                root_ref,
                asset.asset_dependencies(),
                include_published_root,
                false,
                root_pin,
                crate::runtime::dependency_validation::optional_products(world, &prepared),
            )?;
            dependencies.advance(world, None)?;
            dependencies.validate_ready(world)?;
            crate::runtime::dependency_validation::validate_resident_dependencies(
                world,
                record.template_scene,
                &prepared,
            )?;
            prepared.validate_origin_domains(world, None, None)?;

            let root_slot = prepared
                .rows()
                .position(|row| row.id() == record.template_entity)
                .ok_or_else(|| SceneError::ValidationFailed {
                    scene_id: record.template_scene,
                    message: format!(
                        "template entity {} was filtered out of PersistentWorld subtree",
                        record.template_entity
                    ),
                })?;
            let (is_spatial, exempt) = prepared.slot_origin_flags(world, root_slot);
            if is_spatial {
                let local_transform = record.local_transform(origin, exempt);
                prepared.set_transform_rows(vec![(root_slot, local_transform)]);
            }

            let lease = dependencies.take_lease(world);
            let lease_key = MigratedLeaseKey::Placement(record.placement);
            let spawned_map = prepared.spawn_with(
                world,
                None,
                |_| {
                    (
                        PersistentWorldMember {
                            placement: record.placement,
                        },
                        PersistentWorldOwned(lease_key),
                    )
                },
                |_, _| {},
            );
            let root = spawned_map[&record.template_entity];
            let mut descendant_placements = Vec::new();
            for (&uuid, &entity) in &spawned_map {
                let placement = if uuid == record.template_entity {
                    record.placement
                } else {
                    let desc_p = PersistentPlacementId::new(record.placement.home_region, uuid);
                    descendant_placements.push((desc_p, entity));
                    desc_p
                };
                if let Ok(mut entity_mut) = world.get_entity_mut(entity) {
                    entity_mut.insert(PersistentPlacement(placement));
                }
            }
            world.flush();

            let post_spawn_result: Result<(), SceneError> = (|| {
                crate::cooked::validate_live_origin_domains(world, &spawned_map, None)?;
                if let Some(persisted) = &record.persisted_state {
                    if let Ok(mut root_mut) = world.get_entity_mut(root) {
                        root_mut.insert(ChunkEntityPersistedState {
                            chunk: ChunkCoord2d::from_grid_coord(
                                record.placement.home_region.coord(),
                            ),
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
                world.flush();
                crate::cooked::validate_live_origin_domains(world, &spawned_map, None)?;
                Ok(())
            })();

            if let Err(error) = post_spawn_result {
                // Roll back all entities spawned for this failed PersistentWorld record!
                let spawned_set: EntityHashSet = spawned_map.values().copied().collect();
                for &entity in spawned_map.values() {
                    let external: Vec<_> = world
                        .get::<Children>(entity)
                        .into_iter()
                        .flatten()
                        .copied()
                        .filter(|child| !spawned_set.contains(child))
                        .collect();
                    for child in external {
                        if let Ok(mut target) = world.get_entity_mut(child) {
                            target.remove::<ChildOf>();
                        }
                    }
                }
                for &entity in spawned_map.values() {
                    if let Ok(entity_mut) = world.get_entity_mut(entity) {
                        entity_mut.despawn();
                    }
                }
                world.flush();
                return Err(error);
            }

            let entities: Vec<Entity> = spawned_map.values().copied().collect();
            world
                .resource_mut::<SceneManager>()
                .persistent_world
                .insert(
                    lease_key,
                    PersistentWorldEntry {
                        root,
                        entities,
                        leases: vec![lease],
                        prefab_targets: EntityHashMap::default(),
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
                    &descendant_placements,
                );
            });
            spawned_results.push((record.placement, root));
        }

        world.flush();
        Ok(spawned_results)
    }
}
