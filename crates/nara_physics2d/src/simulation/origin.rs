use nara_ecs::{DetectChanges, Messages, Query, Ref, SystemParam};
use nara_scene::spatial::{SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d};

use super::*;
use crate::OneWayPassThrough2d;
use crate::{ContactEvent2d, ExternalForceAtPoint2d, ExternalImpulseAtPoint2d, ImpactEvent2d};

pub(crate) struct RebaseContext<'a> {
    pub(crate) event: &'a WorldOriginRebaseEvent,
    pub(crate) poses: &'a WorldOriginRebasePoses3d,
}
impl<'a> RebaseContext<'a> {
    pub(crate) fn new(
        event: &'a WorldOriginRebaseEvent,
        poses: &'a WorldOriginRebasePoses3d,
    ) -> Self {
        Self { event, poses }
    }
    pub(crate) fn translate(&self, entity: Entity, point: Vec2) -> Vec2 {
        self.poses
            .translate_position(entity, point.extend(0.), -self.event.delta)
            .truncate()
    }
    fn translate_transform_snapshot_2d(&self, entity: Entity, snapshot: &mut Transform) {
        snapshot.translation =
            self.poses
                .translate_position(entity, snapshot.translation, -self.event.delta);
    }
    pub(crate) fn translate_body_entry(
        &self,
        entity: Entity,
        body: &mut impl InterpolatedBody,
        roots: &mut SpatialRoots,
        inputs: &RebaseInputs,
        residual: Option<&mut [f64; 2]>,
    ) {
        let entry = body.interpolation();
        if roots.contains(entity) {
            self.translate_transform_snapshot_2d(entity, entry.accepted);
            if let Some(write) = entry.written {
                self.translate_transform_snapshot_2d(entity, &mut write.snapshot);
                if let Ok(local) = inputs.transforms.get(entity)
                    && *local == write.snapshot
                {
                    write.tick = local.last_changed();
                }
            }
            entry.pose.previous.translation =
                self.translate(entity, entry.pose.previous.translation);
            entry.pose.current.translation = self.translate(entity, entry.pose.current.translation);
            entry.local_target.translation = self.translate(entity, entry.local_target.translation);
            if let Some(visual) = &mut entry.pose.visual {
                self.translate_transform_snapshot_2d(entity, visual);
            }
            if let Some(motor) = &mut entry.pose.character_target {
                self.translate_transform_snapshot_2d(entity, &mut motor.before);
                self.translate_transform_snapshot_2d(entity, &mut motor.written);
                motor.target.translation = self.translate(entity, motor.target.translation);
                if let Some(pose) = &mut motor.posture {
                    pose.translation = self.translate(entity, pose.translation);
                }
            }
            if let Some(residual) = residual {
                let rounding = self
                    .poses
                    .root_translation_rounding(entity, self.event.delta);
                for (axis, error) in residual.iter_mut().enumerate() {
                    *error -= f64::from(rounding[axis]);
                }
            }
        }
        if let Some(axes) = entry.parent_axes {
            axes.translation = self.translate(entity, axes.translation);
        }
    }
    pub(crate) fn translate_contact(&self, a: Entity, b: Entity, point: Vec2) -> Vec2 {
        let first = self.translate(a, point);
        let second = self.translate(b, point);
        if first == second {
            first
        } else {
            first * 0.5 + second * 0.5
        }
    }
    pub(crate) fn translate_outputs(
        &self,
        inputs: &mut RebaseInputs,
        contacts: &mut Messages<ContactEvent2d>,
        impacts: &mut Messages<ImpactEvent2d>,
    ) {
        for contact in nara_ecs::MessageCursor::default().read_mut(contacts) {
            contact.point = self.translate_contact(contact.a, contact.b, contact.point);
        }
        for impact in nara_ecs::MessageCursor::default().read_mut(impacts) {
            impact.point = self.translate_contact(impact.a, impact.b, impact.point);
        }
        for (entity, mut force) in &mut inputs.forces {
            let point = self.translate(entity, force.point);
            if force.point != point {
                force.point = point;
            }
        }
        for (entity, mut impulse) in &mut inputs.impulses {
            let point = self.translate(entity, impulse.point);
            if impulse.point != point {
                impulse.point = point;
            }
        }
    }
}
#[derive(SystemParam)]
pub(crate) struct RebaseInputs<'w, 's> {
    #[cfg(feature = "reelback")]
    config: Res<'w, Physics2dConfig>,
    pub(crate) transforms: Query<'w, 's, Ref<'static, Transform>>,
    pub(crate) entities: &'w bevy_ecs::entity::Entities,
    pub(crate) passes: Query<'w, 's, &'static OneWayPassThrough2d>,
    pub(crate) forces: Query<'w, 's, (Entity, &'static mut ExternalForceAtPoint2d)>,
    pub(crate) impulses: Query<'w, 's, (Entity, &'static mut ExternalImpulseAtPoint2d)>,
}

pub(crate) fn rebase_physics(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut physics: ResMut<PhysicsWorld2d>,
    mut roots: SpatialRoots,
    mut inputs: RebaseInputs,
    #[cfg(feature = "rapier")] mut events: Local<RapierEvents>,
    (mut contacts, mut impacts): (
        ResMut<Messages<ContactEvent2d>>,
        ResMut<Messages<ImpactEvent2d>>,
    ),
) -> Result<(), nara_ecs::BevyError> {
    let context = RebaseContext::new(&event, &poses);
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner2d::Rapier(world) => {
            world.rebase_physics(
                &context,
                &mut roots,
                &mut inputs,
                &mut events,
                &mut contacts,
                &mut impacts,
            );
        }
        #[cfg(feature = "baryx")]
        WorldInner2d::Baryx(world) => {
            #[cfg(feature = "reelback")]
            world.configure_before_rebase(*inputs.config);
            world
                .rebase_physics(
                    &context,
                    &mut roots,
                    &mut inputs,
                    &mut contacts,
                    &mut impacts,
                )
                .map_err(nara_ecs::BevyError::error)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_app::{App, FixedTime};
    use nara_physics::PhysicsInterpolationSettings;
    use nara_scene::spatial::{
        FloatingOrigin3d, FloatingOriginSettings3d, SpatialPlugin, WorldOriginOffset3d,
    };
    use std::time::Duration;

    #[test]
    #[cfg(feature = "baryx")]
    fn failed_native_shift_leaves_pose_mirrors_unchanged() {
        use bevy_ecs::system::RunSystemOnce;
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, crate::Physics2dPlugin::baryx()))
            .unwrap();
        app.insert_resource(Physics2dConfig::with_pixels_per_meter(0.5).unwrap())
            .unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let id = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(1.),
                Transform::IDENTITY,
                ExternalForceAtPoint2d {
                    point: Vec2::X,
                    ..Default::default()
                },
            ))
            .id();
        app.step_fixed(Duration::from_millis(16)).unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(WorldOriginRebaseEvent {
            delta: nara_core::Vec3::X * f32::MAX,
            accumulated_offset: [0.; 3],
            generation: 1,
        });
        world.init_resource::<WorldOriginRebasePoses3d>();
        let result: Result<(), _> = world.run_system_once(rebase_physics);
        assert!(result.is_err());
        assert_eq!(
            world.get::<ExternalForceAtPoint2d>(id).unwrap().point,
            Vec2::X
        );
        let mut physics = world.resource_mut::<PhysicsWorld2d>();
        assert_eq!(physics.test_body(id).1.pose.current.translation, Vec2::ZERO);
        assert_eq!(
            physics.test_body(id).1.pose.previous.translation,
            Vec2::ZERO
        );
    }

    #[test]
    fn rebase_keeps_solver_and_all_planar_snapshots_aligned_at_rounding_boundary() {
        for &backend in TEST_BACKENDS {
            let step = Duration::from_millis(20);
            let mut app = App::new();
            app.add_plugins((SpatialPlugin, crate::Physics2dPlugin::with_backend(backend)))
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
                let entry = physics.test_body(entity).1;
                entry.pose.previous = PhysicsPose2d::from_transform(&previous);
                entry.pose.current = PhysicsPose2d::from_transform(&accepted);
                entry.pose.visual = Some(previous);
                entry.pose.snap = false;
                entry.pose.tick = tick;
                *entry.written = Some(TransformWrite {
                    tick: stamp,
                    snapshot: accepted,
                });
                entry.pose.character_target = Some(MotorTarget {
                    before: accepted,
                    posture: None,
                    written: previous,
                    target: entry.pose.previous,
                });
                match &mut physics.inner {
                    #[cfg(feature = "rapier")]
                    WorldInner2d::Rapier(w) => w.moving_bodies.push(entity),
                    #[cfg(feature = "baryx")]
                    WorldInner2d::Baryx(w) => w.test_moving(entity),
                }
            }
            let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
            settings.rebase_threshold = 0.5;
            settings.grid_snap = 1.0;
            world.spawn((FloatingOrigin3d, Transform::from_xy(-1.0, 0.0)));
            app.update_with_delta(step / 4).unwrap();
            let world = app.world_mut().unwrap();
            assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta.x, -1.0);
            assert_eq!(*world.get::<Transform>(entity).unwrap(), previous);
            let mut physics = world.resource_mut::<PhysicsWorld2d>();
            let entry = physics.test_body(entity).1;
            assert_eq!(*entry.accepted, accepted);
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
    }

    #[test]
    fn rebase_visits_every_body_in_stable_identity_order() {
        use nara_app::FixedBytes;
        use nara_scene::EntityIdentity;

        for &backend in TEST_BACKENDS {
            let run = |reverse: bool| {
                let step = Duration::from_millis(16);
                let mut app = App::new();
                app.add_plugins((SpatialPlugin, crate::Physics2dPlugin::with_backend(backend)))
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
                    match &mut physics.inner {
                        #[cfg(feature = "rapier")]
                        WorldInner2d::Rapier(w) => {
                            assert_eq!(w.rebase_order(), entities);
                            let original = std::mem::take(&mut w.bodies);
                            w.bodies.reserve(128);
                            w.bodies.extend(original);
                            assert_eq!(w.rebase_order(), entities);
                        }
                        #[cfg(feature = "baryx")]
                        WorldInner2d::Baryx(w) => {
                            assert_eq!(w.body_entities(), entities);
                            w.test_rehash();
                            assert_eq!(w.body_entities(), entities);
                        }
                    }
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
}

#[cfg(test)]
#[test]
fn exempt_snapshot_preserves_all_three_axes() {
    use nara_scene::spatial::{
        FloatingOrigin3d, FloatingOriginSettings3d, OriginExempt, SpatialPlugin,
        WorldOriginOffset3d,
    };
    let dt = std::time::Duration::from_millis(20);
    for &backend in TEST_BACKENDS {
        let mut app = nara_app::App::new();
        app.add_plugins((SpatialPlugin, crate::Physics2dPlugin::with_backend(backend)))
            .unwrap();
        app.insert_resource(nara_app::FixedTime::new(dt).unwrap())
            .unwrap();
        let local = Transform::from_xyz(1., 2., 3.);
        let e = app
            .world_mut()
            .unwrap()
            .spawn((OriginExempt, local, Collider2d::circle(1.)))
            .id();
        app.step_fixed(dt).unwrap();
        let world = app.world_mut().unwrap();
        let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
        settings.rebase_threshold = 64.;
        settings.grid_snap = 1.;
        world.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 96.)));
        app.update_with_delta(dt / 4).unwrap();
        let world = app.world_mut().unwrap();
        assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta.z, 96.);
        assert_eq!(*world.get::<Transform>(e).unwrap(), local);
        let mut p = world.resource_mut::<PhysicsWorld2d>();
        assert_eq!(*p.test_body(e).1.accepted, local);
    }
}
