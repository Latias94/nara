use super::*;
use crate::streaming::GridMapPartitionResidencyBridge;
use nara_app::FixedTime;
use nara_ecs::{Allow, bevy_ecs::world::WorldId};
use nara_physics3d::PhysicsCheckpoint3d;

/// Solver snapshot paired with the fixed boundary that produced it.
pub struct GridPhysicsCheckpoint3d {
    world: WorldId,
    tick: u64,
    solver: PhysicsCheckpoint3d,
}
impl GridPhysicsCheckpoint3d {
    pub fn tick(&self) -> u64 {
        self.tick
    }
    pub fn solver(&self) -> &PhysicsCheckpoint3d {
        &self.solver
    }
}

struct SavedMap {
    map: GridMap3d,
    bridge: Option<GridMapPartitionResidencyBridge>,
    transform: Transform,
    disabled: bool,
    proxies: Option<GridKitCollisionProxies>,
    state: GridMapColliders3d,
}

/// Local checkpoint for a fixed set of map owners. The host restores its fixed
/// clock and actor components (including motor state) at the same boundary.
/// Recipes contain immutable shapes and local poses, never solver handles.
pub struct GridMapColliderCheckpoint3d {
    world: WorldId,
    tick: u64,
    maps: BTreeMap<Entity, SavedMap>,
    #[cfg(feature = "nav")]
    nav: crate::nav::checkpoint::NavCheckpoint,
}

fn owners(world: &World) -> BTreeSet<Entity> {
    world
        .try_query_filtered::<Entity, (With<GridMap3d>, Allow<Disabled>)>()
        .map(|mut q| q.iter(world).collect())
        .unwrap_or_default()
}

impl GridMapColliderCheckpoint3d {
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Panics if a map has missing or stale suspended payloads. Streaming hosts
    /// should use [Self::try_capture] to handle the error before saving.
    pub fn capture(world: &World) -> Self {
        Self::try_capture(world).expect("cannot checkpoint incomplete GridMap3d residency")
    }

    /// Capture every map together with the bridge that owns its unloaded chunks.
    pub fn try_capture(world: &World) -> Result<Self, GridColliderError3d> {
        let mut maps = BTreeMap::new();
        for owner in owners(world) {
            let map = world.get::<GridMap3d>(owner).unwrap();
            let mut state = world
                .get::<GridMapColliders3d>(owner)
                .cloned()
                .unwrap_or_default();
            let proxies = world.get::<GridKitCollisionProxies>(owner).cloned();
            let disabled = world.get::<Disabled>(owner).is_some();
            state.pending = state.dirty(
                (!disabled).then_some(map),
                state.proxy_tick
                    != world
                        .entity(owner)
                        .get_ref::<GridKitCollisionProxies>()
                        .map(|p| p.last_changed()),
            );
            let (map, bridge) = match world.get::<GridMapPartitionResidencyBridge>(owner) {
                Some(bridge) => {
                    let (map, detached) = bridge
                        .detached
                        .snapshot(map)
                        .map_err(GridColliderError3d::Geometry)?;
                    (map, Some(GridMapPartitionResidencyBridge { detached }))
                }
                None if map.has_unloaded_chunks() => {
                    return Err(GridColliderError3d::MissingResidencyBridge(owner));
                }
                None => (map.clone(), None),
            };
            maps.insert(
                owner,
                SavedMap {
                    map,
                    bridge,
                    transform: world.get::<Transform>(owner).copied().unwrap_or_default(),
                    disabled,
                    proxies,
                    state,
                },
            );
        }
        Ok(Self {
            world: world.id(),
            tick: world.resource::<FixedTime>().tick(),
            #[cfg(feature = "nav")]
            nav: crate::nav::checkpoint::NavCheckpoint::capture(world, maps.keys().copied()),
            maps,
        })
    }

    pub fn capture_pair(
        world: &World,
    ) -> Result<(Self, GridPhysicsCheckpoint3d), GridColliderError3d> {
        let solver = world
            .get_resource::<PhysicsWorld3d>()
            .ok_or(GridColliderError3d::MissingPhysics)?;
        Ok((
            Self::try_capture(world)?,
            GridPhysicsCheckpoint3d {
                world: world.id(),
                tick: world.resource::<FixedTime>().tick(),
                solver: solver
                    .try_capture_checkpoint()
                    .map_err(GridColliderError3d::Physics)?,
            },
        ))
    }

    pub fn restore(&self, world: &mut World) -> Result<(), GridColliderError3d> {
        self.restore_inner(world, None)
    }

    /// Preflight every owner, slot and epoch, verify a disposable solver and
    /// decide the owned tile replacement before installing the restored state.
    pub fn restore_pair(
        &self,
        world: &mut World,
        physics: &GridPhysicsCheckpoint3d,
    ) -> Result<(), GridColliderError3d> {
        if self.tick != physics.tick {
            return Err(GridColliderError3d::CheckpointTickMismatch {
                grid: self.tick,
                physics: physics.tick,
            });
        }
        if physics.world != self.world {
            return Err(GridColliderError3d::WrongWorld);
        }
        self.restore_inner(world, Some(&physics.solver))
    }

    fn restore_inner(
        &self,
        world: &mut World,
        physics: Option<&PhysicsCheckpoint3d>,
    ) -> Result<(), GridColliderError3d> {
        if world.id() != self.world {
            return Err(GridColliderError3d::WrongWorld);
        }
        if let Some(&extra) = owners(world).iter().find(|e| !self.maps.contains_key(e)) {
            return Err(GridColliderError3d::UnexpectedMap(extra));
        }
        let mut staged = Vec::new();
        for (&owner, saved) in &self.maps {
            let live = world
                .get::<GridMap3d>(owner)
                .ok_or(GridColliderError3d::MissingEntity(owner))?;
            let (map, bridge) = if let Some(bridge) = &saved.bridge {
                let (map, detached) = bridge
                    .detached
                    .prepare_rollback(live, &saved.map)
                    .map_err(GridColliderError3d::Geometry)?;
                (map, Some(GridMapPartitionResidencyBridge { detached }))
            } else {
                (
                    live.prepare_rollback(&saved.map)
                        .map_err(GridColliderError3d::Geometry)?,
                    None,
                )
            };
            let mut state = saved.state.clone();
            // Slots allocated after capture stay in the pool for a later replay.
            if let Some(current) = world.get::<GridMapColliders3d>(owner) {
                for (&key, slot) in &current.slots {
                    state.slots.entry(key).or_insert(Slot {
                        entity: slot.entity,
                        active: None,
                    });
                }
            }
            for (&key, slot) in &state.slots {
                if world.get::<GridCollider3d>(slot.entity) != Some(&GridCollider3d(key))
                    || world.get::<ChildOf>(slot.entity).map(ChildOf::parent) != Some(owner)
                {
                    return Err(GridColliderError3d::MissingEntity(slot.entity));
                }
            }
            for (&chunk, token) in &mut state.committed {
                if !state.pending.contains(&chunk) {
                    *token = map
                        .publication_token(chunk)
                        .map_err(GridColliderError3d::Geometry)?;
                }
            }
            staged.push((owner, saved, map, bridge, state));
        }
        // Validate into a disposable solver. A conflict or a busy tile transaction
        // must leave the live solver, ECS and committed tile set untouched.
        let solver = if let Some(cp) = physics {
            let backend = world
                .get_resource::<PhysicsWorld3d>()
                .ok_or(GridColliderError3d::MissingPhysics)?
                .backend();
            let mut solver =
                PhysicsWorld3d::try_with_backend(backend).map_err(GridColliderError3d::Physics)?;
            solver
                .try_restore_checkpoint(cp)
                .map_err(GridColliderError3d::Physics)?;
            Some(solver)
        } else {
            None
        };
        #[cfg(feature = "nav")]
        let installed = self
            .nav
            .restore_tiles(world)
            .map_err(GridColliderError3d::Navigation)?;
        if let Some(solver) = solver {
            *world.resource_mut::<PhysicsWorld3d>() = solver;
        }
        for (owner, saved, map, bridge, mut state) in staged {
            for slot in state.slots.values() {
                write_slot(world, slot);
            }
            let mut entity = world.entity_mut(owner);
            if saved.disabled {
                entity.insert(Disabled);
            } else {
                entity.remove::<Disabled>();
            }
            if let Some(proxies) = &saved.proxies {
                entity.insert(proxies.clone());
            } else {
                entity.remove::<GridKitCollisionProxies>();
            }
            state.proxy_tick = entity
                .get_ref::<GridKitCollisionProxies>()
                .map(|p| p.last_changed());
            if let Some(bridge) = bridge {
                entity.insert((map, bridge, state, saved.transform));
            } else {
                entity.remove::<GridMapPartitionResidencyBridge>();
                entity.insert((map, state, saved.transform));
            }
            #[cfg(feature = "nav")]
            self.nav.restore_state(world, owner, &installed);
        }
        #[cfg(feature = "nav")]
        if let Some(mut owners) = world.get_resource_mut::<crate::nav::GridMapNavOwners3d>() {
            *owners = installed;
        }
        if let Some(mut gate) = world.get_resource_mut::<GridMapSimCommitGate3d>() {
            gate.rejected.clear();
        }
        if let Some(mut diagnostics) = world.get_resource_mut::<GridColliderDiagnostics3d>() {
            diagnostics.rejected = None;
        }
        Ok(())
    }
}
