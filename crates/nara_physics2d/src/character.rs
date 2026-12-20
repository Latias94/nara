use std::f32::consts::PI;

use nara_core::Vec2;
use rapier2d::{
    control::{CharacterLength, KinematicCharacterController},
    math::{Pose, Vector},
    prelude::{QueryPipeline, Shape},
};

use crate::{native_vector, scene_vector};

/// The native controller's effective world displacement and number of collision callbacks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CharacterMovement {
    /// Apply this displacement once to the character's world pose.
    pub translation: Vec2,
    /// Counts native collision callbacks, which may include repeated hits on one collider.
    pub collision_count: u32,
}

pub(super) fn top_down_controller(margin: f32) -> KinematicCharacterController {
    KinematicCharacterController {
        up: Vector::Y,
        offset: CharacterLength::Absolute(margin),
        slide: true,
        autostep: None,
        snap_to_ground: None,
        max_slope_climb_angle: PI,
        min_slope_slide_angle: -PI,
        ..Default::default()
    }
}

pub(super) fn sweep_character(
    controller: &KinematicCharacterController,
    queries: &QueryPipeline,
    shape: &dyn Shape,
    pose: &Pose,
    displacement: Vec2,
    seconds: f32,
    mut on_hit: impl FnMut(Pose, PushHit),
) -> CharacterMovement {
    let mut incident = IncidentMotion::new(native_vector(displacement), seconds);
    let mut collision_count = 0;
    let movement = controller.move_shape(
        seconds,
        queries,
        shape,
        pose,
        native_vector(displacement),
        |collision| {
            collision_count += 1;
            on_hit(
                collision.character_pos,
                incident.hit(&collision, collision.hit.normal1),
            );
        },
    );
    CharacterMovement {
        translation: scene_vector(movement.translation),
        collision_count,
    }
}

#[derive(Clone, Copy)]
pub(super) struct PushHit {
    pub handle: rapier2d::prelude::ColliderHandle,
    pub normal: Vector,
    pub point: Vector,
    pub velocity: Vector,
}

// Rapier reports the untraveled part of the current cast before sliding. Recover
// its incoming velocity over the time left at the start of that cast. Cap tiny
// separating nudges by the speed of this segment, especially near the end of a tick.
struct IncidentMotion {
    seconds: f32,
    max_speed: f32,
    previous: Vector,
}

impl IncidentMotion {
    fn new(desired: Vector, seconds: f32) -> Self {
        Self {
            seconds,
            max_speed: if seconds > 0.0 {
                desired.length() / seconds
            } else {
                0.0
            },
            previous: Vector::ZERO,
        }
    }

    fn hit(
        &mut self,
        collision: &rapier2d::control::CharacterCollision,
        normal: Vector,
    ) -> PushHit {
        let remaining = collision.translation_remaining;
        let distance = collision.hit.time_of_impact + remaining.length();
        let direction = remaining
            .try_normalize()
            .or_else(|| (collision.translation_applied - self.previous).try_normalize())
            .unwrap_or_default();
        let speed = if self.seconds > 0.0 && distance > 0.0 {
            let incoming = (distance / self.seconds).min(self.max_speed);
            self.seconds *= remaining.length() / distance;
            incoming
        } else {
            0.0
        };
        self.previous = collision.translation_applied;
        PushHit {
            handle: collision.handle,
            normal,
            point: collision.hit.witness1,
            velocity: direction * speed,
        }
    }
}

#[derive(Clone)]
pub(super) struct PendingPush {
    local_point: Vector,
    handle: rapier2d::prelude::ColliderHandle,
    direction: Vector,
    velocity: Vector,
    push: crate::CharacterPush,
}

impl crate::PhysicsWorld2d {
    pub(super) fn encode_pending_pushes(&self, out: &mut nara_app::FixedBytes<'_>) {
        out.len_prefix(self.pending_pushes.len());
        for pending in &self.pending_pushes {
            out.option(
                self.native.colliders.get(pending.handle),
                |out, collider| {
                    out.entity(nara_ecs::Entity::from_bits(collider.user_data as u64));
                },
            );
            out.floats(pending.local_point.to_array());
            out.floats(pending.direction.to_array());
            out.floats(pending.velocity.to_array());
            pending.push.encode_settings(out);
        }
    }

    pub(super) fn push_hits(&mut self, push: crate::CharacterPush, hits: &[PushHit]) {
        let start = self.pending_pushes.len();
        for &PushHit {
            handle,
            normal,
            point,
            velocity,
        } in hits
        {
            let collider = &self.native.colliders[handle];
            let Some(parent) = collider.parent() else {
                continue;
            };
            let body = &self.native.bodies[parent];
            if collider.is_sensor()
                || !body.is_dynamic()
                || !velocity.length_squared().is_finite()
                || !point.is_finite()
            {
                continue;
            }
            let Some(direction) = (-normal).try_normalize() else {
                continue;
            };
            if velocity.dot(direction) <= 0.0 {
                continue;
            }
            // The first approaching hit wins across slide, step and carry segments.
            // A later character can still push the same body in its own sweep.
            if self.pending_pushes[start..]
                .iter()
                .any(|p| self.native.colliders[p.handle].parent() == Some(parent))
            {
                continue;
            }
            let local_point = body.position().inverse_transform_point(point);
            self.pending_pushes.push(PendingPush {
                handle,
                local_point,
                direction,
                velocity,
                push,
            });
        }
    }

    // ECS velocity reconciliation (including the first tick after rollback) precedes
    // every push. Generational handles reject obstacles retired during synchronization.
    pub(super) fn apply_character_pushes(&mut self) {
        for PendingPush {
            local_point,
            handle,
            direction,
            velocity,
            push,
        } in self.pending_pushes.drain(..)
        {
            let Some(collider) = self.native.colliders.get(handle) else {
                continue;
            };
            if collider.is_sensor() || !collider.is_enabled() {
                continue;
            }
            let Some(parent) = collider.parent() else {
                continue;
            };
            let body = &mut self.native.bodies[parent];
            if !body.is_dynamic() || !body.is_enabled() {
                continue;
            }
            let point = *body.position() * local_point;
            let closing = (velocity - body.velocity_at_point(point)).dot(direction);
            let impulse = push.impulse(body.mass(), closing);
            if impulse > 0.0 {
                body.apply_impulse(direction * impulse, true);
            }
        }
    }
}
