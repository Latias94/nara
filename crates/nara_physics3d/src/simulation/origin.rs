use crate::{ContactEvent3d, ImpactEvent3d};
use nara_ecs::{
    Entity, EntityHashSet, Local, MessageCursor, Messages, Query, Res, ResMut, SystemParam,
};
use nara_scene::{SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d};
use rapier3d::prelude::{
    ActiveHooks, EventHandler, ImpulseJointSet, PairFilterContext, PhysicsHooks, PhysicsWorld,
    SolverFlags,
};

use crate::{
    ExternalForceAtPoint3d, ExternalImpulseAtPoint3d, VehicleWheelState3d, native_vector,
    scene_vector,
};

use super::{
    PhysicsWorld3d,
    events::RapierEvents,
    hierarchy::{SpatialAncestors, composed_pose},
};

#[derive(SystemParam)]
pub(crate) struct RebaseInputs<'w, 's> {
    wheels: Query<'w, 's, (Entity, &'static mut VehicleWheelState3d)>,
    forces: Query<'w, 's, (Entity, &'static mut ExternalForceAtPoint3d)>,
    impulses: Query<'w, 's, (Entity, &'static mut ExternalImpulseAtPoint3d)>,
    ancestors: SpatialAncestors<'w, 's>,
    visited: Local<'s, EntityHashSet>,
}

fn rebase_order(physics: &PhysicsWorld3d) -> Vec<Entity> {
    let mut entities: Vec<_> = physics.bodies.keys().copied().collect();
    entities.sort_unstable_by_key(|&entity| (physics.entity_order(entity), entity));
    entities
}

pub(crate) fn rebase_physics(
    event: Res<WorldOriginRebaseEvent>,
    rebased: Res<WorldOriginRebasePoses3d>,
    mut physics: ResMut<PhysicsWorld3d>,
    mut roots: SpatialRoots,
    mut inputs: RebaseInputs,
    mut events: Local<RapierEvents>,
    (mut contacts, mut impacts): (
        ResMut<Messages<ContactEvent3d>>,
        ResMut<Messages<ImpactEvent3d>>,
    ),
) {
    let delta = -event.delta;
    let translate_point = |entity, point| rebased.translate_position(entity, point, delta);
    let translate_contact = |first, second, point| {
        let first = translate_point(first, point);
        let second = translate_point(second, point);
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
            entry.pose.translate(delta);
            // The residual is relative to the rounded root, so compensate only
            // the rounding introduced by the shift, never the entire origin delta.
            if let Some(residual) = physics.posture_residuals.get_mut(&entity) {
                let rounding = rebased.root_translation_rounding(entity, event.delta);
                for (axis, error) in residual.iter_mut().zip(rounding.to_array()) {
                    *axis -= f64::from(error);
                }
            }
        }
        let body = &mut physics.native.bodies[entry.handle];
        let authored = entry.parented_position.as_mut().map(|position| {
            let previous = position.rounded();
            let shift = if let Some(root) = position.translation_root
                && let Ok((Some(local), Some(parent), _)) = inputs.ancestors.get(entity)
                && let Ok((_, committed)) = composed_pose(
                    entity,
                    local,
                    Some(parent),
                    &inputs.ancestors,
                    &mut inputs.visited,
                )
                && committed.translation_root == Some(root)
            {
                // A plain TRS chain inherits the root's exact shift. Keep the cached child
                // offset and leave pending authored edits for the next physics step.
                delta.as_dvec3()
                    + rebased
                        .root_translation_rounding(root, event.delta)
                        .as_dvec3()
            } else {
                // Attachment refresh can move an affine branch independently of its root.
                translate_point(entity, previous).as_dvec3() - previous.as_dvec3()
            };
            for (axis, delta) in position.translation.iter_mut().zip(shift.to_array()) {
                *axis += delta;
            }
            (previous.as_dvec3(), position.rounded().as_dvec3())
        });
        let translate = |position| {
            authored.map_or_else(
                || native_vector(translate_point(entity, scene_vector(position))),
                |(previous, current)| {
                    native_vector(
                        (scene_vector(position).as_dvec3() - previous + current).as_vec3(),
                    )
                },
            )
        };
        let mut pose = *body.position();
        let mut next = *body.next_position();
        pose.translation = translate(pose.translation);
        next.translation = translate(next.translation);
        if pose != *body.position() || next != *body.next_position() {
            body.set_position(pose, false);
            if body.is_kinematic() && next != pose {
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
    for (entity, mut wheel) in &mut inputs.wheels {
        if let Some(mut contact) = wheel.contact {
            let point = translate_point(contact.entity, contact.point);
            if point != translate_point(entity, contact.point)
                || translate_point(contact.entity, nara_core::Vec3::ZERO)
                    != translate_point(entity, nara_core::Vec3::ZERO)
            {
                wheel.contact = None;
                wheel.normal_load = 0.0;
            } else if point != contact.point {
                contact.point = point;
                wheel.contact = Some(contact);
            }
        }
    }
    for (entity, mut force) in &mut inputs.forces {
        let point = translate_point(entity, force.point);
        if point != force.point {
            force.point = point;
        }
    }
    for (entity, mut impulse) in &mut inputs.impulses {
        let point = translate_point(entity, impulse.point);
        if point != impulse.point {
            impulse.point = point;
        }
    }
    for (handle, collider) in physics.native.colliders.iter_mut() {
        if collider.parent().is_none() {
            let mut pose = *collider.position();
            let Some(&entity) = physics.collider_entities.get(&handle) else {
                continue;
            };
            pose.translation =
                native_vector(translate_point(entity, scene_vector(pose.translation)));
            collider.set_position(pose);
        }
    }
    refresh_rebased_contacts(&mut physics.native, events.handler());
    // A collision-only refresh can run between fixed ticks. Preserve its edges in order for
    // the next simulation step, when the shared message readers and rotation owner run.
    events.queue_rebase_contacts(physics);
}

fn refresh_rebased_contacts(native: &mut PhysicsWorld, events: &dyn EventHandler) {
    // Consume the rebased pose edits through the collision-only pipeline. An ordinary solver
    // step interprets edits to fixed joint anchors and resting colliders as moving supports.
    // The collision-only pipeline omits joints, so supply their contact filter for this pass.
    if native.impulse_joints.is_empty() {
        native.detect_collisions(&(), events);
        return;
    }
    let flags: Vec<_> = native
        .colliders
        .iter_mut()
        .map(|(id, collider)| {
            let flags = collider.active_hooks();
            collider.set_active_hooks(flags | ActiveHooks::FILTER_CONTACT_PAIRS);
            (id, flags)
        })
        .collect();
    native.collision_pipeline.step(
        native.integration_parameters.prediction_distance(),
        &mut native.islands,
        &mut native.broad_phase,
        &mut native.narrow_phase,
        &mut native.bodies,
        &mut native.colliders,
        &JointContactFilter(&native.impulse_joints),
        events,
    );
    for (id, flags) in flags {
        native.colliders[id].set_active_hooks(flags);
    }
    // Invalidate cached solver geometry while retaining local joint frames and warm-start data.
    let joint = native.impulse_joints.iter().next().map(|(id, _)| id);
    if let Some(joint) = joint {
        native.impulse_joints.get_mut(joint, false);
    }
}

struct JointContactFilter<'a>(&'a ImpulseJointSet);

impl PhysicsHooks for JointContactFilter<'_> {
    fn filter_contact_pair(&self, pair: &PairFilterContext<'_>) -> Option<SolverFlags> {
        let blocked = pair
            .rigid_body1
            .zip(pair.rigid_body2)
            .is_some_and(|(a, b)| {
                self.0
                    .joints_between(a, b)
                    .any(|(_, joint)| !joint.data.contacts_enabled)
            });
        (!blocked).then(SolverFlags::default)
    }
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
