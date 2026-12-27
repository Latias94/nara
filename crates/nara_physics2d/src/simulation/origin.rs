use nara_ecs::{Messages, Query, Ref, SystemParam};
use nara_scene::spatial::{SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d};

use super::*;
#[cfg(feature = "rapier")]
use crate::OneWayPassThrough2d;
use crate::{ContactEvent2d, ExternalForceAtPoint2d, ExternalImpulseAtPoint2d, ImpactEvent2d};

#[derive(SystemParam)]
pub(crate) struct RebaseInputs<'w, 's> {
    #[cfg(feature = "reelback")]
    config: Res<'w, Physics2dConfig>,
    pub(crate) transforms: Query<'w, 's, Ref<'static, Transform>>,
    #[cfg(feature = "rapier")]
    pub(crate) passes: Query<'w, 's, &'static OneWayPassThrough2d>,
    pub(crate) forces: Query<'w, 's, (Entity, &'static mut ExternalForceAtPoint2d)>,
    pub(crate) impulses: Query<'w, 's, (Entity, &'static mut ExternalImpulseAtPoint2d)>,
}

#[cfg(feature = "rapier")]
#[derive(SystemParam)]
pub(crate) struct RebaseScratch<'s> {
    events: Local<'s, RapierEvents>,
}

#[cfg(not(feature = "rapier"))]
#[derive(SystemParam)]
pub(crate) struct RebaseScratch<'s> {
    _marker: std::marker::PhantomData<&'s ()>,
}

pub(crate) fn rebase_physics(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut physics: ResMut<PhysicsWorld2d>,
    mut roots: SpatialRoots,
    mut inputs: RebaseInputs,
    #[allow(unused_mut, unused_variables)] mut scratch: RebaseScratch,
    (mut contacts, mut impacts): (
        ResMut<Messages<ContactEvent2d>>,
        ResMut<Messages<ImpactEvent2d>>,
    ),
) -> Result<(), nara_ecs::BevyError> {
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner2d::Rapier(world) => {
            world.rebase_physics(
                &event,
                &poses,
                &mut roots,
                &mut inputs,
                &mut scratch.events,
                &mut contacts,
                &mut impacts,
            );
        }
        #[cfg(feature = "baryx")]
        WorldInner2d::Baryx(world) => {
            #[cfg(feature = "reelback")]
            world.configure_before_rebase(*inputs.config);
            world.rebase_physics(
                &event,
                &poses,
                &mut roots,
                &mut inputs,
                &mut contacts,
                &mut impacts,
            );
        }
    }
    #[cfg(feature = "reelback")]
    if physics.is_networked_baryx() {
        physics
            .networked_step_result()
            .map_err(nara_ecs::BevyError::error)?;
    }
    Ok(())
}

#[cfg(all(test, feature = "rapier"))]
mod tests {
    use super::*;
    use nara_app::{App, FixedTime};
    use nara_ecs::DetectChanges;
    use nara_physics::PhysicsInterpolationSettings;
    use nara_scene::spatial::{
        FloatingOrigin3d, FloatingOriginSettings3d, SpatialPlugin, WorldOriginOffset3d,
    };
    use std::time::Duration;

    #[test]
    fn rebase_keeps_solver_and_all_planar_snapshots_aligned_at_rounding_boundary() {
        let step = Duration::from_millis(20);
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, crate::Physics2dPlugin))
            .unwrap();
        app.insert_resource(FixedTime::new(step).unwrap()).unwrap();
        app.insert_resource(PhysicsInterpolationSettings::interpolated())
            .unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let previous = Transform::from_xyz(16_777_216.0, 3.0, 7.0).with_uniform_scale(2.0);
        let accepted = previous.with_xy(16_777_215.0, 3.0);
        let entity = world
            .spawn((RigidBody2d::Dynamic, Collider2d::circle(0.5), accepted))
            .id();
        app.step_fixed(step).unwrap();

        let world = app.world_mut().unwrap();
        let stamp = world
            .entity(entity)
            .get_ref::<Transform>()
            .unwrap()
            .last_changed();
        world.entity_mut(entity).insert(previous);
        let tick = world.resource::<FixedTime>().tick();
        {
            let mut physics = world.resource_mut::<PhysicsWorld2d>();
            let rapier = physics.as_rapier_mut();
            let entry = rapier.bodies.get_mut(&entity).unwrap();
            entry.pose.previous = PhysicsPose2d::from_transform(&previous);
            entry.pose.current = PhysicsPose2d::from_transform(&accepted);
            entry.pose.visual = Some(previous);
            entry.pose.snap = false;
            entry.pose.tick = tick;
            entry.written = Some(TransformWrite {
                tick: stamp,
                snapshot: accepted,
            });
            entry.pose.character_target = Some(MotorTarget {
                before: accepted,
                written: previous,
                target: entry.pose.previous,
            });
            rapier.moving_bodies.push(entity);
        }
        let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
        settings.rebase_threshold = 0.5;
        settings.grid_snap = 1.0;
        world.spawn((FloatingOrigin3d, Transform::from_xy(-1.0, 0.0)));
        app.update_with_delta(step / 4).unwrap();
        let world = app.world();
        assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta.x, -1.0);
        assert_eq!(*world.get::<Transform>(entity).unwrap(), previous);
        let physics = world.resource::<PhysicsWorld2d>();
        let entry = &physics.as_rapier().bodies[&entity];
        assert_eq!(entry.accepted, accepted);
        assert_eq!(entry.written.unwrap().snapshot, accepted);
        assert_eq!(entry.written.unwrap().tick, stamp);
        assert_eq!(entry.pose.visual, Some(previous));
        let motor = entry.pose.character_target.unwrap();
        assert_eq!((motor.before, motor.written), (accepted, previous));
        assert_eq!(
            physics.body_pose(entity).unwrap().translation,
            accepted.xy()
        );

        app.step_fixed(step).unwrap();
        assert_eq!(*app.world().get::<Transform>(entity).unwrap(), accepted);
        assert_eq!(
            app.world()
                .resource::<PhysicsWorld2d>()
                .body_pose(entity)
                .unwrap()
                .translation,
            accepted.xy()
        );
    }

    #[test]
    fn rebase_visits_every_body_in_stable_identity_order() {
        use nara_app::FixedBytes;
        use nara_scene::EntityIdentity;

        let run = |reverse: bool| {
            let step = Duration::from_millis(16);
            let mut app = App::new();
            app.add_plugins((SpatialPlugin, crate::Physics2dPlugin))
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
                        crate::RigidBody2d::Dynamic,
                        crate::Collider2d::circle(0.5),
                        Transform::from_xyz(128. + id as f32 * 2., 0., 0.),
                    ))
                    .id();
                entities.push(entity);
            }
            if reverse {
                entities.reverse();
            }
            let descending = entities.windows(2).all(|pair| pair[0] > pair[1]);
            assert!(descending || entities.is_sorted());
            app.step_fixed(step).unwrap();
            let world = app.world_mut().unwrap();
            {
                let mut physics = world.resource_mut::<PhysicsWorld2d>();
                let rapier = physics.as_rapier_mut();
                assert_eq!(rapier.rebase_order(), entities);
                let original = std::mem::take(&mut rapier.bodies);
                rapier.bodies.reserve(128);
                rapier.bodies.extend(original);
                assert_eq!(rapier.rebase_order(), entities);
            }
            let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
            settings.rebase_threshold = 64.;
            settings.grid_snap = 1.;
            world.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 0.)));
            app.update_with_delta(step / 4).unwrap();
            let world = app.world();
            assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta.x, 128.);
            let physics = world.resource::<PhysicsWorld2d>();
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
}
