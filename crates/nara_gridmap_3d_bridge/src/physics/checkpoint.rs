use super::*;
use crate::streaming::GridMapPartitionResidencyBridge;
use nara_app::FixedTime;
use nara_ecs::{Allow, bevy_ecs::world::WorldId};
use nara_physics3d::PhysicsCheckpoint3d;
use nara_scene::WorldOriginOffset3d;
use std::sync::Arc;

fn origin(world: &World) -> WorldOriginOffset3d {
    world
        .get_resource::<WorldOriginOffset3d>()
        .copied()
        .unwrap_or_default()
}

/// Solver snapshot paired with the fixed boundary that produced it.
pub struct GridPhysicsCheckpoint3d {
    capture: Arc<()>,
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
    state: Option<GridMapColliders3d>,
}

/// Local checkpoint for a fixed set of map owners. The host restores its fixed
/// clock and actor components (including motor state) at the same boundary.
/// Recipes contain immutable shapes and local poses, never solver handles.
pub struct GridMapColliderCheckpoint3d {
    capture: Arc<()>,
    world: WorldId,
    tick: u64,
    origin: WorldOriginOffset3d,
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

    /// Panics if suspended payloads or owned navigation tiles are incomplete
    /// or stale. Use [Self::try_capture] to handle rejection before saving.
    pub fn capture(world: &World) -> Self {
        Self::try_capture(world).expect("cannot checkpoint incomplete GridMap3d state")
    }

    /// Capture every map together with the bridge that owns its unloaded chunks.
    pub fn try_capture(world: &World) -> Result<Self, GridColliderError3d> {
        let tick = world
            .get_resource::<FixedTime>()
            .ok_or(GridColliderError3d::MissingFixedTime)?
            .tick();
        let origin = origin(world);
        let mut maps = BTreeMap::new();
        for owner in owners(world) {
            let map = world
                .get::<GridMap3d>(owner)
                .ok_or(GridColliderError3d::MissingEntity(owner))?;
            let mut state = world.get::<GridMapColliders3d>(owner).cloned();
            let proxies = world.get::<GridKitCollisionProxies>(owner).cloned();
            let disabled = world.get::<Disabled>(owner).is_some();
            if let Some(state) = &mut state {
                state.pending = state.dirty(
                    (!disabled).then_some(map),
                    state.proxy_tick
                        != world
                            .entity(owner)
                            .get_ref::<GridKitCollisionProxies>()
                            .map(|p| p.last_changed()),
                );
            }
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
            capture: Arc::new(()),
            world: world.id(),
            tick,
            origin,
            #[cfg(feature = "nav")]
            nav: crate::nav::checkpoint::NavCheckpoint::capture(
                world,
                maps.keys().copied(),
                origin.accumulated_offset,
            )
            .map_err(GridColliderError3d::Navigation)?,
            maps,
        })
    }

    pub fn capture_pair(
        world: &World,
    ) -> Result<(Self, GridPhysicsCheckpoint3d), GridColliderError3d> {
        let solver = world
            .get_resource::<PhysicsWorld3d>()
            .ok_or(GridColliderError3d::MissingPhysics)?;
        let grid = Self::try_capture(world)?;
        let physics = GridPhysicsCheckpoint3d {
            capture: Arc::clone(&grid.capture),
            world: grid.world,
            tick: grid.tick,
            solver: solver
                .try_capture_checkpoint()
                .map_err(GridColliderError3d::Physics)?,
        };
        Ok((grid, physics))
    }

    /// Restore maps without replacing the solver. The host must restore the
    /// world origin first. See [Self::restore_pair] for navigation diagnostics.
    pub fn restore(&self, world: &mut World) -> Result<(), GridColliderError3d> {
        self.restore_inner(world, None)
    }

    /// Preflight every owner, slot and epoch, verify a disposable solver and
    /// decide the owned tile replacement before installing the restored state.
    /// Restore the host origin first. An OwnerRestoreDegraded diagnostic means
    /// geometry and solver were restored with a fallback navigation owner.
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
        if physics.world != self.world || world.id() != self.world {
            return Err(GridColliderError3d::WrongWorld);
        }
        if !Arc::ptr_eq(&self.capture, &physics.capture) {
            return Err(GridColliderError3d::CheckpointCaptureMismatch);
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
        let saved = self.origin.accumulated_offset;
        let current = origin(world).accumulated_offset;
        if saved != current {
            #[cfg(feature = "nav")]
            return Err(GridColliderError3d::Navigation(
                crate::nav::GridMapNavError::CheckpointOriginMismatch { saved, current },
            ));
            #[cfg(not(feature = "nav"))]
            return Err(GridColliderError3d::CheckpointOriginMismatch { saved, current });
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
            let mut state = saved.state.clone().unwrap_or_default();
            // Slots allocated after capture stay in the pool for a later replay.
            if let Some(current) = live_slots(world, owner) {
                for (&key, slot) in current {
                    state.slots.entry(key).or_insert(Slot {
                        entity: slot.entity,
                        active: None,
                    });
                }
            }
            for (&key, slot) in &state.slots {
                validate_slot(world, owner, key, slot)?;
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
        let restored = self
            .nav
            .restore_tiles(world, self.origin)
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
            entity.insert((map, saved.transform));
            if let Some(bridge) = bridge {
                entity.insert(bridge);
            } else {
                entity.remove::<GridMapPartitionResidencyBridge>();
            }
            if saved.state.is_some() {
                entity.remove::<DormantSlots>().insert(state);
            } else {
                entity.remove::<GridMapColliders3d>();
                if !state.slots.is_empty() {
                    entity.insert(DormantSlots(state.slots));
                }
            }
            #[cfg(feature = "nav")]
            self.nav.restore_state(world, owner, &restored.owners);
        }
        #[cfg(feature = "nav")]
        if let Some(mut owners) = world.get_resource_mut::<crate::nav::GridMapNavOwners3d>() {
            *owners = restored.owners;
        }
        if let Some(mut gate) = world.get_resource_mut::<GridMapSimCommitGate3d>() {
            gate.rejected.clear();
        }
        if let Some(mut diagnostics) = world.get_resource_mut::<GridColliderDiagnostics3d>() {
            diagnostics.rejected = None;
        }
        #[cfg(feature = "nav")]
        if let Some(error) = restored.degraded {
            return Err(GridColliderError3d::Navigation(error));
        }
        Ok(())
    }
}
