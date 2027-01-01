use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_asset::{AssetProductRef, AssetServer, RuntimeAssetSource, load_asset_sync};
use nara_core::EntityUuid;
use nara_ecs::{
    ChildOf, Children, Component, Entity, World,
    bevy_ecs::{
        entity::{EntityHashMap, EntityHashSet},
        lifecycle::HookContext,
        world::DeferredWorld,
    },
};
use nara_scene_data::{AnimationTargetBindings, PersistentPlacementId};

use crate::{
    EntityIdentity, WorldOriginOffset3d,
    cooked::{IncrementalPrepareStep, UnknownComponentPolicy},
    partition::{
        ChunkCoord2d, ChunkEntityPersistedState, MigratedInboundRecord, OwnershipTarget,
        PartitionChunkLedger, PersistentPlacement, PersistentWorldMember, PlacementRestore,
        extract_local_origin_pose,
    },
};

use super::{
    LiveEntityAddress, SceneAsset, SceneDependencies, SceneEntityIdentity, SceneError,
    SceneInstanceId, SceneLease, SceneManager, SceneMember, SceneRegistry, preload, spawn,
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
            if let Some(key) = entry.entities.remove(&ctx.entity) {
                entry.leases.remove(&key);
            }
            entry.prefab_targets.remove(&ctx.entity);
            !entry.retain_root()
        } else {
            false
        };
        if remove_entry {
            manager.persistent_world.remove(&key);
        }
    }
}

pub(super) type PlacementLeases = BTreeMap<MigratedLeaseKey, Arc<SceneLease>>;

pub(super) struct PersistentWorldEntry {
    pub(super) root: Entity,
    entities: EntityHashMap<MigratedLeaseKey>,
    pub(super) leases: PlacementLeases,
    pub(super) prefab_targets: EntityHashMap<(Arc<AnimationTargetBindings>, EntityUuid)>,
}

impl PersistentWorldEntry {
    fn retain_root(&mut self) -> bool {
        if !self.entities.contains_key(&self.root) {
            let Some(&next) = self.entities.keys().min() else {
                return false;
            };
            self.root = next;
        }
        true
    }
}

#[derive(PartialEq)]
struct MigrationRow {
    entity: Entity,
    parent: Option<Entity>,
    children: Vec<Entity>,
    owner: Option<SceneMember>,
    unloading: bool,
    persistent: Option<PersistentWorldOwned>,
    member: Option<PersistentWorldMember>,
    placement: Option<PersistentPlacement>,
    identity: Option<EntityUuid>,
    address: Option<LiveEntityAddress>,
    active: Option<crate::partition::ActivePlacement>,
    durable: Option<OwnershipTarget>,
}
impl MigrationRow {
    fn uuid(&self) -> Option<EntityUuid> {
        self.identity.or_else(|| self.address.map(|a| a.entity))
    }
}

#[derive(PartialEq)]
struct MigrationSnapshot {
    rows: Vec<MigrationRow>,
    destination: Option<(Option<nara_scene_data::RegionId>, u64)>,
    ledger: Option<u64>,
}

// A foreign scene or a separate persistent root keeps its entire subtree.
fn owned_subtree(world: &World, root: Entity) -> Vec<Entity> {
    let source = world.get::<SceneMember>(root);
    let persistent = world.get::<PersistentWorldOwned>(root);
    let mut entities = Vec::new();
    let mut visited = EntityHashSet::default();
    let mut stack = vec![root];
    while let Some(entity) = stack.pop() {
        if !visited.insert(entity)
            || world
                .get::<PersistentWorldOwned>(entity)
                .is_some_and(|owner| Some(owner) != persistent)
            || world
                .get::<SceneMember>(entity)
                .is_some_and(|owner| Some(owner) != source)
        {
            continue;
        }
        entities.push(entity);
        if let Some(children) = world.get::<Children>(entity) {
            stack.extend(children.iter().rev().copied());
        }
    }
    entities
}

impl MigrationSnapshot {
    fn capture(
        world: &World,
        entities: &[Entity],
        target: MigrationTarget,
    ) -> Result<Self, SceneError> {
        let missing = || SceneError::MigrationSourceMissing {
            entity: entities[0],
        };
        let manager = world.get_resource::<SceneManager>().ok_or_else(missing)?;
        let ready = |id| {
            manager.instances.get(&id).filter(|entry| {
                entry.state.is_ready()
                    && !manager.retiring.instances.contains(&id)
                    && !manager.unfinished_retirements.contains_key(&id)
            })
        };
        let dest = match target {
            MigrationTarget::Scene(id) => Some((
                id,
                ready(id)
                    .filter(|_| !manager.unload.contains(&id))
                    .ok_or(SceneError::InvalidMigrationTarget { instance: id })?,
            )),
            MigrationTarget::PersistentWorld => None,
        };
        let ledger = world.get_resource::<PartitionChunkLedger>();
        let mut rows = Vec::with_capacity(entities.len());
        let mut seen = BTreeMap::new();
        let mut placements = BTreeSet::new();
        for &entity in entities {
            let live = world.get_entity(entity).map_err(|_| missing())?;
            let placement = live.get::<PersistentPlacement>().copied();
            let row = MigrationRow {
                entity,
                parent: if entity == entities[0] {
                    None
                } else {
                    live.get::<ChildOf>().map(ChildOf::parent)
                },
                children: live
                    .get::<Children>()
                    .map(|c| c.to_vec())
                    .unwrap_or_default(),
                owner: live.get::<SceneMember>().copied(),
                unloading: live
                    .get::<SceneMember>()
                    .is_some_and(|m| manager.unload.contains(&m.0)),
                persistent: live.get::<PersistentWorldOwned>().copied(),
                member: live.get::<PersistentWorldMember>().copied(),
                placement,
                identity: live.get::<EntityIdentity>().map(|id| id.0),
                address: live.get::<SceneEntityIdentity>().map(|a| a.0),
                active: placement.and_then(|p| ledger?.active_placement(p.0)),
                durable: placement.and_then(|p| {
                    match ledger?.entity_state(p.0.home_region, p.0.entity)? {
                        crate::partition::ChunkEntityState::Migrated { destination } => {
                            Some(*destination)
                        }
                        _ => None,
                    }
                }),
            };
            if row.owner.is_some_and(|m| ready(m.0).is_none())
                || manager.retiring.entities.contains(&entity)
                || row.persistent.is_some_and(|m| {
                    manager
                        .persistent_world
                        .get(&m.0)
                        .is_none_or(|entry| !entry.entities.contains_key(&entity))
                })
                || row.active.is_some_and(|active| active.entity != entity)
                || placement.is_some_and(|p| {
                    !placements.insert(p.0)
                        || ledger.is_some_and(|l| {
                            matches!(
                                l.entity_state(p.0.home_region, p.0.entity),
                                Some(crate::partition::ChunkEntityState::Despawned)
                            )
                        })
                })
            {
                return Err(missing());
            }
            for uuid in row
                .identity
                .into_iter()
                .chain(row.address.map(|a| a.entity))
            {
                if seen.insert(uuid, entity).is_some_and(|e| e != entity)
                    || row.uuid() != Some(uuid)
                    || dest.is_some_and(|(_, entry)| {
                        entry
                            .entities
                            .get(&uuid)
                            .is_some_and(|&e| e != entity && world.get_entity(e).is_ok())
                    })
                {
                    return Err(match dest {
                        Some((target, _)) => SceneError::MigrationUuidConflict { uuid, target },
                        None => SceneError::PartitionLedger(
                            crate::partition::PartitionLedgerError::DuplicateEntry(
                                "migration UUID",
                            ),
                        ),
                    });
                }
            }
            rows.push(row);
        }
        Ok(Self {
            rows,
            destination: dest.map(|(_, entry)| (entry.region, entry.generation)),
            ledger: ledger.map(|l| l.stamp().identity()),
        })
    }
}

impl SceneManager {
    fn install_persistent_entry(&mut self, key: MigratedLeaseKey, incoming: PersistentWorldEntry) {
        // A returning root can share its old key with detached survivors.
        if let Some(entry) = self.persistent_world.get_mut(&key) {
            entry.root = incoming.root;
            entry.entities.extend(incoming.entities);
            entry.leases.extend(incoming.leases);
            entry.prefab_targets.extend(incoming.prefab_targets);
        } else {
            self.persistent_world.insert(key, incoming);
        }
    }

    /// Returns whether `entity` is currently owned by `PersistentWorld`.
    #[must_use]
    pub fn is_persistent_world_entity(&self, entity: Entity) -> bool {
        self.persistent_world
            .values()
            .any(|entry| entry.root == entity || entry.entities.contains_key(&entity))
    }

    pub(super) fn prune_dead_persistent_world(&mut self, world: &World) {
        self.persistent_world.retain(|_, entry| {
            entry.entities.retain(|&entity, key| {
                if world.get_entity(entity).is_ok() {
                    true
                } else {
                    entry.leases.remove(key);
                    false
                }
            });
            entry
                .prefab_targets
                .retain(|&entity, _| world.get_entity(entity).is_ok());
            entry.retain_root()
        });
    }

    pub(crate) fn release_migrated_placement_lease(
        &mut self,
        placement: PersistentPlacementId,
        owner_instance: Option<SceneInstanceId>,
    ) {
        let key = MigratedLeaseKey::Placement(placement);
        // The persistent membership hook prunes exactly the despawned rows.
        // A detached survivor can still share this entry's original key.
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

        let migrated_entities = owned_subtree(world, root);
        let snapshot = MigrationSnapshot::capture(world, &migrated_entities, target)?;
        let (dest_region, dest_generation) = snapshot.destination.unwrap_or((None, 0));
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

        // Determine immutable PersistentPlacementId, lease key, and template coordinates.
        let source_region = source_instance
            .and_then(|src| world.resource::<SceneManager>().instances.get(&src))
            .and_then(|entry| entry.region);

        let placement = existing_placement.or_else(|| {
            let region = source_region?;
            let uuid = snapshot.rows.first()?.uuid()?;
            Some(PersistentPlacementId::new(region, uuid))
        });

        let entity_uuids: Vec<_> = snapshot.rows.iter().map(|r| (r.entity, r.uuid())).collect();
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

        if let MigrationTarget::Scene(instance) = target
            && dest_region.is_none()
            && (placement.is_some() || !descendant_placements.is_empty())
        {
            return Err(SceneError::InvalidMigrationTarget { instance });
        }
        let lease_key = placement
            .map(MigratedLeaseKey::Placement)
            .unwrap_or(MigratedLeaseKey::Unplaced(root));

        // Detach from parent in place when parent is outside the destination owner, preserving
        //    world pose, OriginExempt domain, and RenderOrder2d atomically before any other write.
        let needs_detach = world
            .get::<ChildOf>(root)
            .is_some_and(|parent| match target {
                MigrationTarget::PersistentWorld => true,
                MigrationTarget::Scene(dest) => {
                    world.get::<SceneMember>(parent.parent()) != Some(&SceneMember(dest))
                }
            });
        // Resolve the entire parent chain before detach so failed admission leaves it intact.
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let (local_transform, exempt) = extract_local_origin_pose(world, root)?;
        let abs_translation = if exempt {
            local_transform.translation.as_dvec3().to_array()
        } else {
            origin.local_to_world_f64(local_transform.translation)
        };
        let rotation = local_transform.rotation;
        let scale = local_transform.scale;

        let mut transferred_leases = PlacementLeases::new();
        let mut transferred_prefab_targets = EntityHashMap::default();
        let pw_old_key = existing_pw_key.unwrap_or(lease_key);
        let mut keys: EntityHashMap<_> = migrated_entities
            .iter()
            .map(|&e| (e, MigratedLeaseKey::Unplaced(e)))
            .collect();
        keys.insert(root, lease_key);
        keys.extend(
            descendant_placements
                .iter()
                .map(|&(p, e)| (e, MigratedLeaseKey::Placement(p))),
        );
        {
            let manager = world.resource::<SceneManager>();
            let server = world.resource::<AssetServer>();
            let src = source_instance.and_then(|id| manager.instances.get(&id));
            let pw = manager.persistent_world.get(&pw_old_key);
            let mut source_pin = None;
            for &entity in &migrated_entities {
                let key = keys[&entity];
                let pin = src
                    .and_then(|s| s.migrated_leases.get(&key))
                    .or_else(|| pw?.leases.get(&key))
                    .cloned()
                    .or_else(|| {
                        let lease = src?.lease.as_ref()?;
                        Some(
                            source_pin
                                .get_or_insert_with(|| Arc::new(lease.clone_lease(server)))
                                .clone(),
                        )
                    })
                    .or_else(|| {
                        let MigratedLeaseKey::Placement(p) = key else {
                            return None;
                        };
                        Some(Arc::new(SceneLease::acquire_closure(
                            server,
                            AssetProductRef::primary(p.home_region.scene),
                            Vec::new(),
                        )))
                    });
                if let Some(lease) = pin {
                    transferred_leases.insert(key, lease);
                }
                let binding = src
                    .and_then(|s| s.migrated_prefab_targets.get(&entity))
                    .or_else(|| pw?.prefab_targets.get(&entity))
                    .cloned()
                    .or_else(|| {
                        let (bindings, targets) = src?.prefab_targets.as_ref()?;
                        Some((bindings.clone(), *targets.get(&entity)?))
                    });
                if let Some(binding) = binding {
                    transferred_prefab_targets.insert(entity, binding);
                }
            }
        }
        let transfer = if (placement.is_some() || !descendant_placements.is_empty())
            && let Some(ledger) = world.get_resource::<PartitionChunkLedger>()
        {
            let (owner, dest_inst) = match target {
                MigrationTarget::Scene(dest) => (
                    OwnershipTarget::Region(
                        dest_region.ok_or(SceneError::InvalidMigrationTarget { instance: dest })?,
                    ),
                    Some((dest, dest_generation)),
                ),
                MigrationTarget::PersistentWorld => (OwnershipTarget::PersistentWorld, None),
            };
            let plan = if let Some(p) = placement {
                let (template_scene, template_entity) = source_region
                    .and_then(|r| ledger.inbound_record(r, p))
                    .or_else(|| ledger.persistent_world_record(p))
                    .map_or((p.home_region.scene, p.entity), |record| {
                        (record.template_scene, record.template_entity)
                    });
                Some(ledger.plan_migration(
                    owner,
                    MigratedInboundRecord {
                        placement: p,
                        template_scene,
                        template_entity,
                        absolute_translation: abs_translation.into(),
                        rotation,
                        scale,
                        persisted_state: None,
                    },
                )?)
            } else {
                None
            };
            let mut independent = Vec::new();
            for &(p, entity) in &descendant_placements {
                let existing = source_region
                    .and_then(|r| ledger.inbound_record(r, p))
                    .or_else(|| ledger.persistent_world_record(p));
                if existing.is_some() || placement.is_none() {
                    let (pose, exempt) = extract_local_origin_pose(world, entity)?;
                    let position = if exempt {
                        pose.translation.as_dvec3().to_array()
                    } else {
                        origin.local_to_world_f64(pose.translation)
                    };
                    let record = match existing {
                        Some(record) => MigratedInboundRecord {
                            absolute_translation: position.into(),
                            rotation: pose.rotation,
                            scale: pose.scale,
                            ..record.clone()
                        },
                        None => MigratedInboundRecord {
                            placement: p,
                            template_scene: p.home_region.scene,
                            template_entity: p.entity,
                            absolute_translation: position.into(),
                            rotation: pose.rotation,
                            scale: pose.scale,
                            persisted_state: None,
                        },
                    };
                    ledger.plan_migration(owner, record.clone())?;
                    independent.push((entity, record));
                }
            }
            Some((plan, owner, dest_inst, independent))
        } else {
            None
        };
        let detached = if needs_detach {
            let snapshot = crate::reparent::DetachSnapshot::capture(world, root);
            crate::detach_parent_in_place(world, root)?;
            Some(snapshot)
        } else {
            None
        };
        let admission = (|| -> Result<(), SceneError> {
            if needs_detach {
                world.flush();
                let current = MigrationSnapshot::capture(world, &migrated_entities, target)?;
                if current != snapshot
                    || world.get::<ChildOf>(root).is_some()
                    || owned_subtree(world, root) != migrated_entities
                {
                    return Err(SceneError::MigrationSourceMissing { entity: root });
                }
            }
            if let Some((plan, owner, dest_inst, independent)) = transfer {
                world
                    .get_resource_mut::<PartitionChunkLedger>()
                    .ok_or(SceneError::MigrationSourceMissing { entity: root })?
                    .migrate_subtree(
                        root,
                        plan,
                        owner,
                        dest_inst,
                        &descendant_placements,
                        independent,
                    )?;
            }
            Ok(())
        })();
        if let Err(error) = admission {
            if let Some(snapshot) = detached {
                snapshot.restore(world, root)?;
            }
            return Err(error);
        }
        for &(entity, uuid) in &entity_uuids {
            if let Some(src) = source_instance {
                let mut manager = world.resource_mut::<SceneManager>();
                if let Some(src_entry) = manager.instances.get_mut(&src) {
                    if let Some(uuid) = uuid
                        && src_entry.entities.get(&uuid) == Some(&entity)
                    {
                        src_entry.entities.remove(&uuid);
                    }
                    src_entry.migrated_prefab_targets.remove(&entity);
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
                        if let Some(uuid) = uuid
                            && !entity_mut.contains::<EntityIdentity>()
                        {
                            entity_mut.insert(EntityIdentity(uuid));
                        }
                        entity_mut.remove::<(SceneMember, SceneEntityIdentity)>();
                        entity_mut.insert(PersistentWorldOwned(lease_key));
                        if let Some(p) = placement {
                            entity_mut.insert(PersistentWorldMember { placement: p });
                        }
                    }
                }
            }
        }

        for (id, entity) in placement
            .into_iter()
            .map(|id| (id, root))
            .chain(descendant_placements)
        {
            if let Ok(mut live) = world.get_entity_mut(entity) {
                if let Some(mut persisted) = live.get_mut::<ChunkEntityPersistedState>() {
                    let region = dest_region.unwrap_or(id.home_region);
                    persisted.region = region;
                    persisted.chunk = ChunkCoord2d::from_grid_coord(region.coord());
                }
                live.insert(PersistentPlacement(id));
            }
        }

        // Attach acquired leases & prefab target scopes to destination owner and drop old keys.
        {
            let mut manager = world.resource_mut::<SceneManager>();
            if let Some(src) = source_instance
                && let Some(src_entry) = manager.instances.get_mut(&src)
            {
                for key in transferred_leases.keys() {
                    src_entry.migrated_leases.remove(key);
                }
            }
            if let Some(previous) = manager.persistent_world.get_mut(&pw_old_key) {
                for entity in keys.keys() {
                    previous.entities.remove(entity);
                    previous.prefab_targets.remove(entity);
                }
                previous
                    .leases
                    .retain(|key, _| !transferred_leases.contains_key(key));
                if !previous.retain_root() {
                    manager.persistent_world.remove(&pw_old_key);
                }
            }
            match target {
                MigrationTarget::Scene(dest) => {
                    if let Some(dest_entry) = manager.instances.get_mut(&dest) {
                        dest_entry.migrated_leases.extend(transferred_leases);
                        dest_entry
                            .migrated_prefab_targets
                            .extend(transferred_prefab_targets);
                    }
                }
                MigrationTarget::PersistentWorld => {
                    manager.install_persistent_entry(
                        lease_key,
                        PersistentWorldEntry {
                            root,
                            entities: keys,
                            leases: transferred_leases,
                            prefab_targets: transferred_prefab_targets,
                        },
                    );
                }
            }
            manager.world_revision = manager.world_revision.saturating_add(1);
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

        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let revision = world.resource::<PartitionChunkLedger>().stamp();
        let mut placements = PlacementRestore::default();
        let mut entries = Vec::with_capacity(records.len());
        let mut parents = Vec::new();
        let mut required = Vec::new();
        let result = (|| -> Result<(), SceneError> {
            for record in records {
                let root_ref = AssetProductRef::primary(record.template_scene);
                let root_pin = world.resource::<AssetServer>().acquire_lease(root_ref);
                let handle = load_asset_sync::<SceneAsset>(world, record.template_scene)?;
                let asset = preload::resident_scene(world, record.template_scene, handle)?;
                let mut cursor = super::preparation::template_cursor(
                    world,
                    &asset,
                    &record,
                    UnknownComponentPolicy::Reject,
                )?;
                let IncrementalPrepareStep::Complete { mut prepared, .. } =
                    cursor.step(usize::MAX, usize::MAX, &mut || false)?
                else {
                    unreachable!("unbounded synchronous prepare")
                };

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
                    let local_transform = record.checked_local_transform(origin, exempt)?;
                    prepared.set_transform_rows(vec![(root_slot, local_transform)]);
                }

                let lease = dependencies.take_lease(world);
                let lease_key = MigratedLeaseKey::Placement(record.placement);
                let hierarchy: Vec<_> = prepared.rows().map(|r| (r.id(), r.parent())).collect();
                let components = prepared.expected_components();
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
                parents.extend(hierarchy.into_iter().map(|(uuid, parent)| {
                    (
                        spawned_map[&uuid],
                        uuid,
                        parent.map(|p| spawned_map[&p]),
                        lease_key,
                    )
                }));
                required.extend(
                    components
                        .into_iter()
                        .map(|(uuid, ty)| (spawned_map[&uuid], ty)),
                );
                let start = placements.rows.len();
                placements.add_subtree(&record, &spawned_map);
                let lease = Arc::new(lease);
                entries.push((
                    record.placement,
                    PersistentWorldEntry {
                        root,
                        entities: placements.rows[start..]
                            .iter()
                            .map(|&(p, entity)| (entity, MigratedLeaseKey::Placement(p)))
                            .collect(),
                        leases: placements.rows[start..]
                            .iter()
                            .map(|&(p, _)| (MigratedLeaseKey::Placement(p), lease.clone()))
                            .collect(),
                        prefab_targets: EntityHashMap::default(),
                    },
                    spawned_map,
                ));
            }
            world.flush();
            let scene_id = entries[0].0.home_region.scene;
            placements
                .apply(world, None, SceneInstanceId::from_raw(0))
                .map_err(|message| SceneError::ValidationFailed { scene_id, message })?;
            world.flush();
            if !placements.valid(world)
                || world
                    .get_resource::<PartitionChunkLedger>()
                    .is_none_or(|l| l.stamp() != revision)
                || !parents.iter().all(|&(e, uuid, parent, key)| {
                    world.get::<EntityIdentity>(e) == Some(&EntityIdentity(uuid))
                        && world.get::<ChildOf>(e).map(ChildOf::parent) == parent
                        && world.get::<PersistentWorldOwned>(e) == Some(&PersistentWorldOwned(key))
                        && world.get::<PersistentWorldMember>(e).is_some()
                })
                || !required
                    .iter()
                    .all(|&(e, ty)| super::has_required_component(world, e, ty))
            {
                return Err(SceneError::ActivationCancelled { scene_id });
            }
            for (_, _, map) in &entries {
                crate::cooked::validate_live_origin_domains(world, map, None)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            world.flush();
            crate::cooked::rollback_spawned(world, placements.rows.iter().map(|&(_, e)| e));
            return Err(error);
        }
        world
            .resource_mut::<PartitionChunkLedger>()
            .activate_persistent(&placements);
        let mut manager = world.resource_mut::<SceneManager>();
        Ok(entries
            .into_iter()
            .map(|(p, entry, _)| {
                let root = entry.root;
                manager.install_persistent_entry(MigratedLeaseKey::Placement(p), entry);
                (p, root)
            })
            .collect())
    }
}
