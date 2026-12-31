#[cfg(feature = "rapier")]
use std::f32::consts::PI;

use nara_core::Vec2;
#[cfg(feature = "rapier")]
use rapier2d::{
    control::{CharacterLength, KinematicCharacterController},
    math::{Pose, Vector},
    prelude::{QueryPipeline, Shape},
};

#[cfg(feature = "rapier")]
use crate::{backend::rapier::RapierWorld2d, native_vector, scene_vector};

/// Normalize authored directions without overflowing or underflowing their squared length.
pub(crate) fn normalized_direction(direction: Vec2) -> Option<Vec2> {
    let scale = direction.abs().max_element();
    if !direction.is_finite() || scale == 0.0 {
        return None;
    }
    (direction / scale).try_normalize()
}

/// The native controller's effective world displacement and number of collision callbacks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CharacterMovement {
    /// Apply this displacement once to the character's world pose.
    pub translation: Vec2,
    /// Counts native collision callbacks, which may include repeated hits on one collider.
    pub collision_count: u32,
}

#[cfg(feature = "rapier")]
pub(crate) fn top_down_controller(margin: f32) -> KinematicCharacterController {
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

#[cfg(feature = "rapier")]
pub(crate) fn sweep_character(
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

#[cfg(feature = "rapier")]
#[derive(Clone, Copy)]
pub(crate) struct PushHit {
    pub handle: rapier2d::prelude::ColliderHandle,
    pub normal: Vector,
    pub point: Vector,
    pub velocity: Vector,
}

#[cfg(feature = "rapier")]
struct IncidentMotion {
    seconds: f32,
    max_speed: f32,
    previous: Vector,
}

#[cfg(feature = "rapier")]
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

#[cfg(feature = "rapier")]
#[derive(Clone)]
pub(crate) struct PendingPush {
    local_point: Vector,
    handle: rapier2d::prelude::ColliderHandle,
    direction: Vector,
    velocity: Vector,
    push: crate::CharacterPush,
}

#[cfg(feature = "rapier")]
impl RapierWorld2d {
    pub(crate) fn encode_pending_pushes(&self, out: &mut nara_app::FixedBytes<'_>) {
        let pushes: Vec<_> = self
            .pending_pushes
            .iter()
            .filter_map(|pending| {
                Some(nara_physics::PendingCharacterPush {
                    target_entity: self.collider_entity(pending.handle)?,
                    local_point: pending.local_point,
                    direction: pending.direction,
                    velocity: pending.velocity,
                    push: pending.push,
                })
            })
            .collect();
        nara_physics::encode_pending_pushes(&pushes, out, |v| v.to_array());
    }

    pub(crate) fn push_hits(&mut self, push: crate::CharacterPush, hits: &[PushHit]) {
        let mut pushed = std::collections::HashSet::new();
        for &PushHit {
            handle,
            normal,
            point,
            velocity,
        } in hits
        {
            let Some(collider) = self.native.colliders.get(handle) else {
                continue;
            };
            let Some(parent) = collider.parent() else {
                continue;
            };
            let Some(body) = self.native.bodies.get(parent) else {
                continue;
            };
            if collider.is_sensor()
                || !collider.is_enabled()
                || !body.is_enabled()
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
            let local_point = body.position().inverse_transform_point(point);
            if !local_point.is_finite() || !pushed.insert(parent) {
                continue;
            }
            self.pending_pushes.push(PendingPush {
                handle,
                local_point,
                direction,
                velocity,
                push,
            });
        }
    }

    pub(crate) fn apply_character_pushes(&mut self) {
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
            let Some(body) = self.native.bodies.get_mut(parent) else {
                continue;
            };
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
