use crate::{
    ContactEvent3d, ExternalForceAtPoint3d, ExternalImpulseAtPoint3d, ImpactEvent3d,
    VehicleWheelState3d, backend::WorldInner3d,
};
use nara_ecs::{Entity, EntityHashSet, Local, Messages, Query, Res, ResMut, SystemParam};
use nara_scene::{SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d};

#[cfg(feature = "rapier")]
use super::events::RapierEvents;
use super::{PhysicsWorld3d, hierarchy::SpatialAncestors};

#[derive(SystemParam)]
pub(crate) struct RebaseInputs<'w, 's> {
    pub(crate) wheels: Query<'w, 's, (Entity, &'static mut VehicleWheelState3d)>,
    pub(crate) forces: Query<'w, 's, (Entity, &'static mut ExternalForceAtPoint3d)>,
    pub(crate) impulses: Query<'w, 's, (Entity, &'static mut ExternalImpulseAtPoint3d)>,
    pub(crate) ancestors: SpatialAncestors<'w, 's>,
    pub(crate) visited: Local<'s, EntityHashSet>,
}

#[derive(Default)]
pub(crate) struct RebaseLocals {
    #[cfg(feature = "rapier")]
    events: RapierEvents,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rebase_physics(
    event: Res<WorldOriginRebaseEvent>,
    rebased: Res<WorldOriginRebasePoses3d>,
    mut physics: ResMut<PhysicsWorld3d>,
    mut roots: SpatialRoots,
    mut inputs: RebaseInputs,
    #[allow(unused_variables, unused_mut)] mut locals: Local<RebaseLocals>,
    (mut contacts, mut impacts): (
        ResMut<Messages<ContactEvent3d>>,
        ResMut<Messages<ImpactEvent3d>>,
    ),
) -> Result<(), nara_ecs::BevyError> {
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner3d::Rapier(world) => world.rebase_physics(
            &event,
            &rebased,
            &mut roots,
            &mut inputs,
            &mut locals.events,
            &mut contacts,
            &mut impacts,
        ),
        #[cfg(feature = "baryx")]
        WorldInner3d::Baryx(world) => world.rebase_physics(
            &event,
            &rebased,
            &mut roots,
            &mut inputs,
            &mut contacts,
            &mut impacts,
        ),
    }
    #[cfg(feature = "reelback")]
    if physics.is_networked_baryx() {
        physics
            .networked_step_result()
            .map_err(nara_ecs::BevyError::error)?;
    }
    Ok(())
}

#[test]
fn rebase_visits_every_body_in_stable_identity_order() {
    use nara_app::FixedBytes;
    use nara_app::{App, FixedTime};
    use nara_scene::EntityIdentity;
    use nara_scene::spatial::{
        FloatingOrigin3d, FloatingOriginSettings3d, SpatialPlugin, Transform, WorldOriginOffset3d,
    };
    use std::time::Duration;

    let run = |reverse: bool| {
        let step = Duration::from_millis(16);
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, crate::Physics3dPlugin))
            .unwrap();
        app.insert_resource(FixedTime::new(step).unwrap()).unwrap();
        let world = app.world_mut().unwrap();
        let mut entities = Vec::new();
        for index in 0..24 {
            let id = if reverse { 24 - index } else { index + 1 };
            let uuid = format!("00000000-0000-0000-0000-{id:012}").parse().unwrap();
            let entity = world
                .spawn((
                    EntityIdentity(uuid),
                    crate::RigidBody3d::Dynamic,
                    crate::Collider3d::sphere(0.5),
                    Transform::from_xyz(128. + id as f32 * 2., 0., 0.),
                ))
                .id();
            entities.push(entity);
        }
        // The authored UUID suffix is the ordinal, independent of the allocator.
        if reverse {
            entities.reverse();
        }
        let descending = entities.windows(2).all(|pair| pair[0] > pair[1]);
        assert!(descending || entities.is_sorted());
        app.step_fixed(step).unwrap();
        let world = app.world_mut().unwrap();
        {
            let mut physics = world.resource_mut::<PhysicsWorld3d>();
            assert_eq!(physics.rebase_order(), entities);
            physics.rehash_bodies_for_test();
            assert_eq!(physics.rebase_order(), entities);
        }
        let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
        settings.rebase_threshold = 64.;
        settings.grid_snap = 1.;
        world.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 0.)));
        app.update_with_delta(step / 4).unwrap();
        let world = app.world();
        assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta.x, 128.);
        let physics = world.resource::<PhysicsWorld3d>();
        assert_eq!(physics.body_pose(entities[0]).unwrap().translation.x, 2.);
        let ordinal = |entity| entities.iter().position(|&e| e == entity).map(|i| i as u64);
        let mut bytes = FixedBytes::new(&ordinal);
        physics.encode_solver_state(&entities, &mut bytes);
        (descending, bytes.try_finish().unwrap())
    };
    let (order, forward) = run(false);
    let (opposite, backward) = run(true);
    assert_ne!(order, opposite);
    assert_eq!(forward, backward);
}
