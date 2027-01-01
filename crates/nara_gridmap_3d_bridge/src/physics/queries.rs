use super::*;
use nara_app::FixedTime;
use nara_ecs::{BevyError, Changed, Local};

type PublishedSlots = BTreeMap<Entity, (Transform, Vec<Entity>)>;

fn ready_for_tick(world: &World) -> bool {
    world.contains_resource::<PhysicsWorld3d>()
        && world
            .get_resource::<FixedTime>()
            .is_some_and(|time| time.tick() != 0)
}

pub(super) fn publish(world: &mut World) -> Result<(), BevyError> {
    if !ready_for_tick(world) {
        return Ok(());
    }
    // The early and late publications share the first rejection of this tick.
    world.resource_mut::<GridColliderDiagnostics3d>().rejected = None;
    sync_gridmap_colliders(world);
    let mut changed = world
        .query_filtered::<Entity, (
            With<GridCollider3d>,
            nara_ecs::Allow<Disabled>,
            Or<(
                Changed<CompoundCollider3d>,
                Changed<Collider3d>,
                Changed<Transform>,
                Changed<RetiredGridCollider3d>,
            )>,
        )>()
        .iter(world)
        .collect::<Vec<_>>();
    changed.extend(world.removed::<GridCollider3d>());
    changed.extend(world.run_system_cached(collect_slot_changes)?);
    let rejection = match PhysicsWorld3d::sync_static_queries(world, &changed) {
        Err(error) => changed.first().map(|&entity| (entity, error)),
        Ok(()) => {
            let physics = world.resource::<PhysicsWorld3d>();
            changed
                .iter()
                .find_map(|&entity| physics.body_error(entity).map(|error| (entity, error)))
        }
    };
    if let Some((entity, error)) = rejection {
        world
            .resource_mut::<GridColliderDiagnostics3d>()
            .rejected
            .get_or_insert((entity, GridColliderError3d::Physics(error)));
    }
    Ok(())
}

pub(super) fn collect_late(world: &mut World) -> Result<(), BevyError> {
    if !ready_for_tick(world) {
        return Ok(());
    }
    sync_gridmap_colliders(world);
    // A slot created after the sweep can disappear before the next early pass.
    // Share the cached system's Local with publish. The body step takes these edits.
    world.run_system_cached(collect_slot_changes)?;
    Ok(())
}

// Render frames can clear removal trackers between consecutive fixed ticks.
fn collect_slot_changes(world: &mut World, mut frames: Local<PublishedSlots>) -> Vec<Entity> {
    let mut changed = Vec::new();
    let mut owners = world.query::<(Entity, Ref<GridMapColliders3d>)>();
    let mut retired = Vec::new();
    frames.retain(|&owner, (_, slots)| {
        if owners.get(world, owner).is_ok() {
            return true;
        }
        retired.extend(slots.iter().map(|&id| (owner, id)));
        false
    });
    for (owner, state) in owners.iter(world) {
        let Some(frame) = rigid_frame(world, owner) else {
            continue;
        };
        if let Some((previous, slots)) = frames.get_mut(&owner)
            && !state.is_changed()
        {
            if *previous != frame {
                changed.extend_from_slice(slots);
                *previous = frame;
            }
            continue;
        }
        let mut active: Vec<_> = state
            .slots
            .values()
            .filter(|s| s.active.is_some())
            .map(|s| s.entity)
            .collect();
        active.sort_unstable();
        if let Some((previous, slots)) = frames.get(&owner) {
            for &id in slots {
                if active.binary_search(&id).is_err() {
                    retired.push((owner, id));
                }
            }
            for &id in &active {
                if *previous != frame || slots.binary_search(&id).is_err() {
                    changed.push(id);
                }
            }
        } else {
            changed.extend_from_slice(&active);
        }
        frames.insert(owner, (frame, active));
    }
    for (owner, id) in retired {
        // Removing the owner's cache can leave a generated child alive. Keep
        // disabled and dormant slots that still belong to a checkpoint pool.
        if let Some(&GridCollider3d(key)) = world.get::<GridCollider3d>(id)
            && world.get::<ChildOf>(id).map(ChildOf::parent) == Some(owner)
            && live_slots(world, owner)
                .and_then(|slots| slots.get(&key))
                .is_none_or(|s| s.entity != id)
        {
            world.despawn(id);
        }
        changed.push(id);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_passes_preserve_the_commit_gate_until_the_first_physics_tick() {
        let mut world = World::new();
        let owner = world.spawn(GridMap3d::default()).id();
        world.init_resource::<GridColliderDiagnostics3d>();
        world.init_resource::<GridMapSimCommitGate3d>();
        world
            .resource_mut::<GridMapSimCommitGate3d>()
            .rejected
            .insert(owner);
        let check = |world: &mut World| {
            for pass in [publish, collect_late] {
                pass(world).unwrap();
                assert!(world.resource::<GridMapSimCommitGate3d>().rejected(owner));
                assert!(world.get::<GridMapColliders3d>(owner).is_none());
            }
        };
        check(&mut world);
        world.insert_resource(PhysicsWorld3d::new());
        check(&mut world);
        world.init_resource::<FixedTime>();
        check(&mut world);
    }
}
