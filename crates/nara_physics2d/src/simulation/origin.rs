use nara_ecs::{DetectChanges, Local, MessageCursor, Messages, Query, Ref, SystemParam};
use nara_scene::spatial::{SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d};
use rapier2d::prelude::{
    ActiveHooks, ContactModificationContext, ImpulseJointSet, PairFilterContext, PhysicsHooks,
    SolverFlags,
};

use super::*;
use crate::{ContactEvent2d, ExternalForceAtPoint2d, ImpactEvent2d};

#[derive(SystemParam)]
pub(crate) struct RebaseInputs<'w, 's> {
    transforms: Query<'w, 's, Ref<'static, Transform>>,
    passes: Query<'w, 's, &'static OneWayPassThrough2d>,
    forces: Query<'w, 's, (Entity, &'static mut ExternalForceAtPoint2d)>,
    impulses: Query<'w, 's, (Entity, &'static mut ExternalImpulseAtPoint2d)>,
}

fn rebase_order(physics: &PhysicsWorld2d) -> Vec<Entity> {
    let mut entities: Vec<_> = physics.bodies.keys().copied().collect();
    entities.sort_unstable_by_key(|&entity| (physics.body_order_key(entity), entity));
    entities
}

pub(crate) fn rebase_physics(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut physics: ResMut<PhysicsWorld2d>,
    mut roots: SpatialRoots,
    mut inputs: RebaseInputs,
    mut events: Local<RapierEvents>,
    (mut contacts, mut impacts): (
        ResMut<Messages<ContactEvent2d>>,
        ResMut<Messages<ImpactEvent2d>>,
    ),
) {
    let delta = -event.delta;
    let translate = |entity, point: Vec2| {
        poses
            .translate_position(entity, point.extend(0.0), delta)
            .truncate()
    };
    let translate_snapshot = |entity, snapshot: &mut Transform| {
        snapshot.set_xy(translate(entity, snapshot.xy()));
        snapshot.translation.z += delta.z;
    };
    let translate_contact = |first_entity, second_entity, point: Vec2| {
        let first = translate(first_entity, point);
        let second = translate(second_entity, point);
        if first == second {
            first
        } else {
            first * 0.5 + second * 0.5
        }
    };
    let physics = &mut *physics;
    for entity in rebase_order(physics) {
        let Some(entry) = physics.bodies.get_mut(&entity) else {
            continue;
        };
        if roots.contains(entity) {
            translate_snapshot(entity, &mut entry.accepted);
            if let Some(write) = &mut entry.written {
                translate_snapshot(entity, &mut write.snapshot);
                if let Ok(local) = inputs.transforms.get(entity)
                    && *local == write.snapshot
                {
                    write.tick = local.last_changed();
                }
            }
            entry.pose.previous.translation = translate(entity, entry.pose.previous.translation);
            entry.pose.current.translation = translate(entity, entry.pose.current.translation);
            entry.local_target.translation = translate(entity, entry.local_target.translation);
            if let Some(visual) = &mut entry.pose.visual {
                translate_snapshot(entity, visual);
            }
            if let Some(motor) = &mut entry.pose.character_target {
                translate_snapshot(entity, &mut motor.before);
                translate_snapshot(entity, &mut motor.written);
                motor.target.translation = translate(entity, motor.target.translation);
            }
            if let Some(residual) = physics.posture_residuals.get_mut(&entity) {
                let rounding = poses.root_translation_rounding(entity, event.delta);
                for (axis, error) in residual.iter_mut().enumerate() {
                    *error -= f64::from(rounding[axis]);
                }
            }
        }
        if let Some(axes) = &mut entry.parent_axes {
            axes.translation = translate(entity, axes.translation);
        }
        let body = &mut physics.native.bodies[entry.handle];
        let mut current = *body.position();
        let mut next = *body.next_position();
        current.translation = native_vector(translate(entity, scene_vector(current.translation)));
        next.translation = native_vector(translate(entity, scene_vector(next.translation)));
        if current != *body.position() || next != *body.next_position() {
            body.set_position(current, false);
            if body.is_kinematic() && next != current {
                let activation = *body.activation();
                body.set_next_kinematic_position(next);
                *body.activation_mut() = activation;
            }
        }
    }
    for pair in physics.active_contacts.values_mut() {
        pair.point = translate_contact(pair.a, pair.b, pair.point);
    }
    for (pair, _) in &mut physics.pending_rebase_contacts {
        pair.point = translate_contact(pair.a, pair.b, pair.point);
    }
    for contact in MessageCursor::default().read_mut(&mut contacts) {
        contact.point = translate_contact(contact.a, contact.b, contact.point);
    }
    for impact in MessageCursor::default().read_mut(&mut impacts) {
        impact.point = translate_contact(impact.a, impact.b, impact.point);
    }
    for (entity, mut force) in &mut inputs.forces {
        let point = translate(entity, force.point);
        if force.point != point {
            force.point = point;
        }
    }
    for (entity, mut impulse) in &mut inputs.impulses {
        let point = translate(entity, impulse.point);
        if impulse.point != point {
            impulse.point = point;
        }
    }
    physics
        .one_way
        .translate_origin(&physics.native.colliders, &poses, delta);
    refresh_collisions(
        &mut physics.native,
        &physics.one_way,
        &inputs.passes,
        &events,
    );
    events.queue_rebase_contacts(physics);
}

fn refresh_collisions(
    native: &mut PhysicsWorld,
    one_way: &OneWayState,
    passes: &Query<&OneWayPassThrough2d>,
    events: &RapierEvents,
) {
    let scratch = one_way.clone();
    let hooks = OneWayPhysicsHooks {
        state: &scratch,
        passes: &|entity| passes.get(entity).ok(),
        dt: native.integration_parameters.dt,
    };
    if native.impulse_joints.is_empty() {
        native.detect_collisions(&hooks, events.handler());
        return;
    }
    let flags: Vec<_> = native
        .colliders
        .iter_mut()
        .map(|(handle, collider)| {
            let flags = collider.active_hooks();
            collider.set_active_hooks(flags | ActiveHooks::FILTER_CONTACT_PAIRS);
            (handle, flags)
        })
        .collect();
    native.collision_pipeline.step(
        native.integration_parameters.prediction_distance(),
        &mut native.islands,
        &mut native.broad_phase,
        &mut native.narrow_phase,
        &mut native.bodies,
        &mut native.colliders,
        &RebaseContactFilter {
            joints: &native.impulse_joints,
            hooks,
        },
        events.handler(),
    );
    for (handle, flags) in flags {
        native.colliders[handle].set_active_hooks(flags);
    }
    let joint = native.impulse_joints.iter().next().map(|(id, _)| id);
    if let Some(joint) = joint {
        native.impulse_joints.get_mut(joint, false);
    }
}

struct RebaseContactFilter<'a> {
    joints: &'a ImpulseJointSet,
    hooks: OneWayPhysicsHooks<'a>,
}

impl PhysicsHooks for RebaseContactFilter<'_> {
    fn filter_contact_pair(&self, pair: &PairFilterContext<'_>) -> Option<SolverFlags> {
        let blocked = pair
            .rigid_body1
            .zip(pair.rigid_body2)
            .is_some_and(|(a, b)| {
                self.joints
                    .joints_between(a, b)
                    .any(|(_, joint)| !joint.data.contacts_enabled())
            });
        if blocked {
            None
        } else {
            self.hooks.filter_contact_pair(pair)
        }
    }

    fn modify_solver_contacts(&self, context: &mut ContactModificationContext<'_>) {
        self.hooks.modify_solver_contacts(context);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_app::{App, FixedTime};
    use nara_ecs::DetectChanges;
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
            let entry = physics.bodies.get_mut(&entity).unwrap();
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
            physics.moving_bodies.push(entity);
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
        let entry = &physics.bodies[&entity];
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
            // The authored UUID suffix is the ordinal, independent of the allocator.
            if reverse {
                entities.reverse();
            }
            let descending = entities.windows(2).all(|pair| pair[0] > pair[1]);
            assert!(descending || entities.is_sorted());
            app.step_fixed(step).unwrap();
            let world = app.world_mut().unwrap();
            {
                let mut physics = world.resource_mut::<PhysicsWorld2d>();
                assert_eq!(rebase_order(&physics), entities);
                let original = std::mem::take(&mut physics.bodies);
                physics.bodies.reserve(128);
                physics.bodies.extend(original);
                assert_eq!(rebase_order(&physics), entities);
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
