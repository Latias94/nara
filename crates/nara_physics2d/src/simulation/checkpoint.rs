use super::*;
use nara_physics::PhysicsBodySample;

/// In-memory solver and synchronization state captured at a completed fixed tick.
/// Entity handles belong to the originating world. Restore the matching ECS components
/// (including character motor inputs and outputs) before stepping simulation again.
pub struct PhysicsCheckpoint2d(Box<PhysicsWorld2d>);

impl PhysicsWorld2d {
    pub fn capture_checkpoint(&self) -> PhysicsCheckpoint2d {
        PhysicsCheckpoint2d(Box::new(self.checkpoint_copy()))
    }

    pub fn restore_checkpoint(&mut self, checkpoint: &PhysicsCheckpoint2d) {
        *self = checkpoint.0.checkpoint_copy();
    }

    /// Committed body state ordered by durable identity whenever one is present.
    pub fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose2d, Velocity2d>> {
        let mut samples: Vec<_> = self
            .bodies
            .iter()
            .map(|(&entity, entry)| {
                let body = &self.native.bodies[entry.handle];
                PhysicsBodySample {
                    entity,
                    pose: PhysicsPose2d::from_native(body.position()),
                    velocity: Velocity2d::from_native(body),
                    sleeping: body.is_sleeping(),
                }
            })
            .collect();
        samples.sort_unstable_by_key(|sample| self.body_order_key(sample.entity));
        samples
    }

    /// Committed contact edges still active at this fixed boundary, in identity order.
    pub fn committed_contacts(&self) -> Vec<nara_physics::ContactPair<Vec2>> {
        let mut contacts: Vec<_> = self.active_contacts.values().copied().collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
        contacts
    }

    fn checkpoint_copy(&self) -> Self {
        let Self {
            native,
            identity,
            configured,
            custom_gravity,
            areas,
            one_way,
            bodies,
            retired_order,
            collider_entities,
            active_contacts,
            removed_colliders,
            visual_bodies,
            moving_bodies,
            errors,
            joints,
            joint_errors,
        } = self;
        Self {
            native: clone_native(native),
            identity: identity.clone(),
            configured: *configured,
            custom_gravity: *custom_gravity,
            areas: areas.clone(),
            one_way: one_way.clone(),
            bodies: bodies.clone(),
            retired_order: retired_order.clone(),
            collider_entities: collider_entities.clone(),
            active_contacts: active_contacts.clone(),
            removed_colliders: removed_colliders.clone(),
            visual_bodies: visual_bodies.clone(),
            moving_bodies: moving_bodies.clone(),
            errors: errors.clone(),
            joints: joints.clone(),
            joint_errors: joint_errors.clone(),
        }
    }
}

// Rapier 0.36.1 exposes all persistent solver fields, but PhysicsWorld itself has no Clone.
// The two pipelines contain scratch memory rebuilt by Rapier on use. Keep the CCD solver,
// islands, acceleration structure, narrow-phase manifolds, and all arenas verbatim.
fn clone_native(world: &PhysicsWorld) -> PhysicsWorld {
    let PhysicsWorld {
        gravity,
        integration_parameters,
        physics_pipeline: _,
        collision_pipeline: _,
        islands,
        broad_phase,
        narrow_phase,
        bodies,
        colliders,
        impulse_joints,
        multibody_joints,
        soft_bodies,
        ccd_solver,
    } = world;
    PhysicsWorld {
        gravity: *gravity,
        integration_parameters: *integration_parameters,
        physics_pipeline: Default::default(),
        collision_pipeline: Default::default(),
        islands: islands.clone(),
        broad_phase: broad_phase.clone(),
        narrow_phase: narrow_phase.clone(),
        bodies: bodies.clone(),
        colliders: colliders.clone(),
        impulse_joints: impulse_joints.clone(),
        multibody_joints: multibody_joints.clone(),
        soft_bodies: soft_bodies.clone(),
        ccd_solver: ccd_solver.clone(),
    }
}
