use bevy_ecs::{
    entity_disabling::Disabled,
    prelude::{Query, Res, ResMut},
    query::Allow,
};
use nara_scene::{SpatialRoots3d, WorldOriginRebaseEvent};
use rapier3d::prelude::{
    ActiveHooks, ImpulseJointSet, PairFilterContext, PhysicsHooks, PhysicsWorld, SolverFlags,
};

use crate::{ExternalForceAtPoint3d, ExternalImpulseAtPoint3d, VehicleWheelState3d, native_vector};

use super::PhysicsWorld3d;

pub(crate) fn rebase_physics(
    event: Res<WorldOriginRebaseEvent>,
    mut physics: ResMut<PhysicsWorld3d>,
    mut roots: SpatialRoots3d,
    mut wheels: Query<&mut VehicleWheelState3d, Allow<Disabled>>,
    mut forces: Query<&mut ExternalForceAtPoint3d, Allow<Disabled>>,
    mut impulses: Query<&mut ExternalImpulseAtPoint3d, Allow<Disabled>>,
) {
    let delta = -event.delta;
    let native_delta = native_vector(delta);
    let physics = &mut *physics;
    for (entity, entry) in &mut physics.bodies {
        if roots.contains(*entity) {
            entry.pose.translate(delta);
        }
    }
    for pair in physics.active_contacts.values_mut() {
        pair.point += delta;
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
    for (_, body) in physics.native.bodies.iter_mut() {
        let mut pose = *body.position();
        let mut next = *body.next_position();
        pose.translation += native_delta;
        next.translation += native_delta;
        body.set_position(pose, false);
        if body.is_kinematic() && next != pose {
            let activation = *body.activation();
            body.set_next_kinematic_position(next);
            *body.activation_mut() = activation;
        }
    }
    for (_, collider) in physics.native.colliders.iter_mut() {
        if collider.parent().is_none() {
            let mut pose = *collider.position();
            pose.translation += native_delta;
            collider.set_position(pose);
        }
    }
    refresh_rebased_contacts(&mut physics.native);
}

fn refresh_rebased_contacts(native: &mut PhysicsWorld) {
    // Consume the uniform pose edits through the collision-only pipeline. An ordinary solver
    // step interprets edits to fixed joint anchors and resting colliders as moving supports.
    // The collision-only pipeline omits joints, so supply their contact filter for this pass.
    if native.impulse_joints.is_empty() {
        native.detect_collisions(&(), &());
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
        &(),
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
