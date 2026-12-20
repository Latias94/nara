use crate::{ContactEvent3d, ImpactEvent3d};
use nara_ecs::{Local, MessageCursor, Messages, Query, Res, ResMut};
use nara_scene::{SpatialRoots3d, WorldOriginRebaseEvent, WorldOriginRebasePoses3d};
use rapier3d::prelude::{
    ActiveHooks, EventHandler, ImpulseJointSet, PairFilterContext, PhysicsHooks, PhysicsWorld,
    SolverFlags,
};

use crate::{
    ExternalForceAtPoint3d, ExternalImpulseAtPoint3d, VehicleWheelState3d, native_vector,
    scene_vector,
};

use super::{PhysicsWorld3d, events::RapierEvents};

pub(crate) fn rebase_physics(
    event: Res<WorldOriginRebaseEvent>,
    rebased: Res<WorldOriginRebasePoses3d>,
    mut physics: ResMut<PhysicsWorld3d>,
    mut roots: SpatialRoots3d,
    (mut wheels, mut forces, mut impulses): (
        Query<&mut VehicleWheelState3d>,
        Query<&mut ExternalForceAtPoint3d>,
        Query<&mut ExternalImpulseAtPoint3d>,
    ),
    mut events: Local<RapierEvents>,
    (mut contacts, mut impacts): (
        ResMut<Messages<ContactEvent3d>>,
        ResMut<Messages<ImpactEvent3d>>,
    ),
) {
    let delta = -event.delta;
    let native_delta = native_vector(delta);
    let exact_delta = delta.to_array().map(f64::from);
    let physics = &mut *physics;
    for (&entity, entry) in &mut physics.bodies {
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
            let rounding = rebased.root_translation_rounding(position.root, event.delta);
            for ((axis, shift), rounding) in position
                .translation
                .iter_mut()
                .zip(exact_delta)
                .zip(rounding.to_array())
            {
                *axis += shift + f64::from(rounding);
            }
            let current = position.rounded();
            (previous.as_dvec3(), current.as_dvec3())
        });
        let translate = |position| {
            authored.map_or(position + native_delta, |(previous, current)| {
                native_vector((scene_vector(position).as_dvec3() - previous + current).as_vec3())
            })
        };
        let mut pose = *body.position();
        let mut next = *body.next_position();
        pose.translation = translate(pose.translation);
        next.translation = translate(next.translation);
        body.set_position(pose, false);
        if body.is_kinematic() && next != pose {
            let activation = *body.activation();
            body.set_next_kinematic_position(next);
            *body.activation_mut() = activation;
        }
    }
    for pair in physics.active_contacts.values_mut() {
        pair.point += delta;
    }
    for (pair, _) in &mut physics.pending_rebase_contacts {
        pair.point += delta;
    }
    for contact in MessageCursor::default().read_mut(&mut contacts) {
        contact.point += delta;
    }
    for impact in MessageCursor::default().read_mut(&mut impacts) {
        impact.point += delta;
    }
    for mut wheel in &mut wheels {
        if let Some(contact) = &mut wheel.contact {
            contact.point += delta;
        }
    }
    for mut force in &mut forces {
        force.point += delta;
    }
    for mut impulse in &mut impulses {
        impulse.point += delta;
    }
    for (_, collider) in physics.native.colliders.iter_mut() {
        if collider.parent().is_none() {
            let mut pose = *collider.position();
            pose.translation += native_delta;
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
