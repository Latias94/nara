use super::*;
use nara_app::FixedTime;
use nara_ecs::{Changed, Local};

// Only a changed ancestor frame requires revisiting every slot of an owner.
pub(super) fn publish(world: &mut World, mut frames: Local<BTreeMap<Entity, Transform>>) {
    if !world.contains_resource::<PhysicsWorld3d>()
        || world
            .get_resource::<FixedTime>()
            .is_none_or(|time| time.tick() == 0)
    {
        return;
    }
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
    // Despawning a whole map also despawns its children, leaving no slot to inspect.
    changed.extend(world.removed::<GridCollider3d>());
    let mut owners = world.query::<(Entity, &GridMapColliders3d)>();
    frames.retain(|&owner, _| owners.get(world, owner).is_ok());
    for (owner, state) in owners.iter(world) {
        let Some(frame) = rigid_frame(world, owner) else {
            continue;
        };
        if frames.insert(owner, frame) != Some(frame) {
            changed.extend(
                state
                    .slots
                    .values()
                    .filter(|slot| slot.active.is_some())
                    .map(|slot| slot.entity),
            );
        }
    }
    if let Err(error) = PhysicsWorld3d::sync_static_queries(world, &changed)
        && let Some(&entity) = changed.first()
        && let Some(mut diagnostics) = world.get_resource_mut::<GridColliderDiagnostics3d>()
    {
        diagnostics
            .rejected
            .get_or_insert((entity, GridColliderError3d::Physics(error)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_ecs::bevy_ecs::system::RunSystemOnce;

    #[test]
    fn missing_clock_or_solver_leaves_terrain_unpublished() {
        let mut world = World::new();
        let owner = world.spawn(GridMap3d::default()).id();
        world.run_system_once(publish).unwrap();
        world.insert_resource(PhysicsWorld3d::new());
        world.run_system_once(publish).unwrap();
        assert!(world.get::<GridMapColliders3d>(owner).is_none());
    }
}
