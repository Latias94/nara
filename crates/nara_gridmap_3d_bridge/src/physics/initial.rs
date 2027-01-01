use super::*;
use nara_app::FixedTime;
use nara_physics3d::{CharacterMotor3d, CharacterState3d, Physics3dPlugin};

// The backend only builds its spatial index during simulation. Build the first
// query view in isolation, with static terrain alone. Never advance live actors,
// consume impulses, or advance the host's solver clock a second time.
#[derive(Resource)]
struct LiveSolver {
    solver: PhysicsWorld3d,
    aliases: BTreeMap<Entity, Entity>,
}

pub(super) fn populate(world: &mut World) {
    if world.resource::<FixedTime>().tick() != 1
        || world
            .query::<&CharacterMotor3d>()
            .iter(world)
            .next()
            .is_none()
    {
        return;
    }
    // ECS recipes can already exist before the solver's first publication.
    let committed: BTreeSet<_> = world
        .resource::<PhysicsWorld3d>()
        .committed_bodies()
        .into_iter()
        .map(|body| body.entity)
        .collect();
    let needs_queries = world
        .query::<(&GridMap3d, Option<&GridMapColliders3d>)>()
        .iter(world)
        .any(|(map, state)| {
            map.occupied_chunks()
                .any(|chunk| state.is_none_or(|state| state.committed(chunk).is_none()))
                || state.is_some_and(|state| {
                    state
                        .slots
                        .values()
                        .any(|slot| slot.active.is_some() && !committed.contains(&slot.entity))
                })
        });
    if !needs_queries {
        return;
    }
    sync_gridmap_colliders(world);
    let live = world.resource::<PhysicsWorld3d>();
    let mut terrain = App::new();
    terrain
        .add_plugin(Physics3dPlugin::with_backend(live.backend()))
        .expect("installed physics backend");
    let scene = terrain.world_mut().unwrap();
    scene
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(live.gravity())
        .unwrap();
    // Reserve the host index range before mirroring entities. Recycled ECS IDs
    // can have a different generation in this short-lived query world.
    scene
        .entity_allocator()
        .alloc_many(world.entities().len())
        .count();
    let mut aliases = BTreeMap::new();
    for (owner, state) in world.query::<(Entity, &GridMapColliders3d)>().iter(world) {
        let Some(root) = rigid_frame(world, owner) else {
            continue;
        };
        for slot in state.slots.values() {
            let Some(recipe) = &slot.active else { continue };
            let pose = root.mul_transform(Transform::from_translation(recipe.origin));
            let mut child = if scene.entities().check_can_spawn_at(slot.entity).is_ok() {
                scene
                    .spawn_at(slot.entity, (RigidBody3d::Static, pose))
                    .expect("reserved terrain slot")
            } else {
                let child = scene.spawn((RigidBody3d::Static, pose));
                aliases.insert(child.id(), slot.entity);
                child
            };
            match &recipe.shape {
                Shape::Compound(shape) => {
                    child.insert(shape.clone());
                }
                Shape::Mesh(shape) => {
                    child.insert(shape.clone());
                }
            }
        }
    }
    terrain
        .step_fixed(FixedTime::DEFAULT_TIMESTEP)
        .expect("static query initialization");
    let queries = terrain
        .world_mut()
        .unwrap()
        .remove_resource::<PhysicsWorld3d>()
        .unwrap();
    let solver = std::mem::replace(&mut *world.resource_mut::<PhysicsWorld3d>(), queries);
    world.insert_resource(LiveSolver { solver, aliases });
}

pub(super) fn resume(world: &mut World) {
    let Some(LiveSolver { solver, aliases }) = world.remove_resource::<LiveSolver>() else {
        return;
    };
    *world.resource_mut::<PhysicsWorld3d>() = solver;
    if aliases.is_empty() {
        return;
    }
    for mut state in world
        .query_filtered::<&mut CharacterState3d, With<CharacterMotor3d>>()
        .iter_mut(world)
    {
        if let Some(Ok(hit)) = &mut state.movement {
            for entity in [
                &mut hit.ground_entity,
                &mut hit.wall_entity,
                &mut hit.ceiling_entity,
            ]
            .into_iter()
            .flatten()
            {
                if let Some(real) = aliases.get(entity) {
                    *entity = *real;
                }
            }
        }
    }
}
