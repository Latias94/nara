use super::*;
use nara_physics::PhysicsBodySample;

/// In-memory solver and synchronization state captured at a completed fixed tick.
/// Entity handles belong to the originating world. Restore the matching ECS components
/// (including character motor inputs and outputs) before stepping simulation again.
pub struct PhysicsCheckpoint3d(Box<PhysicsWorld3d>);

impl PhysicsWorld3d {
    pub fn capture_checkpoint(&self) -> PhysicsCheckpoint3d {
        PhysicsCheckpoint3d(Box::new(self.checkpoint_copy()))
    }

    pub fn restore_checkpoint(&mut self, checkpoint: &PhysicsCheckpoint3d) {
        *self = checkpoint.0.checkpoint_copy();
        // Bevy's change ticks continue monotonically. Revisit ECS inputs once so pending
        // edits from the restored boundary are seen even if their old change ticks expired.
        self.reconcile_ecs = true;
    }

    /// Committed body state ordered by durable identity whenever one is present.
    pub fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose3d, Velocity3d>> {
        let mut samples: Vec<_> = self
            .bodies
            .iter()
            .map(|(&entity, entry)| {
                let body = &self.native.bodies[entry.handle];
                PhysicsBodySample {
                    entity,
                    pose: PhysicsPose3d::from_native(body.position()),
                    velocity: Velocity3d::from_native(body),
                    sleeping: body.is_sleeping(),
                }
            })
            .collect();
        samples.sort_unstable_by_key(|sample| self.entity_order(sample.entity));
        samples
    }

    /// Committed contact edges still active at this fixed boundary, in identity order.
    pub fn committed_contacts(&self) -> Vec<nara_physics::ContactPair<Vec3>> {
        let mut contacts: Vec<_> = self.active_contacts.values().copied().collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        contacts
    }

    fn checkpoint_copy(&self) -> Self {
        let Self {
            native,
            areas,
            bodies,
            retired_order,
            collider_entities,
            active_contacts,
            pending_rebase_contacts,
            vehicle_supports,
            removed_colliders,
            visual_bodies,
            moving_bodies,
            errors,
            joints,
            initialized,
            reconcile_ecs,
            awake,
            velocity_kinematics,
            writeback,
            written,
            #[cfg(test)]
            bodies_synced_last_tick,
            #[cfg(test)]
            bodies_written_back_last_tick,
            #[cfg(test)]
            body_rows_scanned_last_tick,
        } = self;
        Self {
            native: clone_native(native),
            areas: areas.clone(),
            bodies: bodies.clone(),
            retired_order: retired_order.clone(),
            collider_entities: collider_entities.clone(),
            active_contacts: active_contacts.clone(),
            pending_rebase_contacts: pending_rebase_contacts.clone(),
            vehicle_supports: vehicle_supports.clone(),
            removed_colliders: removed_colliders.clone(),
            visual_bodies: visual_bodies.clone(),
            moving_bodies: moving_bodies.clone(),
            errors: errors.clone(),
            joints: joints.clone(),
            initialized: *initialized,
            reconcile_ecs: *reconcile_ecs,
            awake: awake.clone(),
            velocity_kinematics: velocity_kinematics.clone(),
            writeback: writeback.clone(),
            written: written.clone(),
            #[cfg(test)]
            bodies_synced_last_tick: *bodies_synced_last_tick,
            #[cfg(test)]
            bodies_written_back_last_tick: *bodies_written_back_last_tick,
            #[cfg(test)]
            body_rows_scanned_last_tick: *body_rows_scanned_last_tick,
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
