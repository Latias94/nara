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
impl PendingPush {
    fn resolve(
        &self,
        target_entity: nara_ecs::Entity,
    ) -> nara_physics::PendingCharacterPush<Vector> {
        nara_physics::PendingCharacterPush {
            target_entity,
            local_point: self.local_point,
            direction: self.direction,
            velocity: self.velocity,
            push: self.push,
        }
    }
}

#[cfg(feature = "rapier")]
impl RapierWorld2d {
    pub(crate) fn encode_pending_pushes(&self, out: &mut nara_app::FixedBytes<'_>) {
        let pushes: Vec<_> = self
            .pending_pushes
            .iter()
            .filter_map(|p| Some(p.resolve(self.collider_entity(p.handle)?)))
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
        self.pending_pushes.sort_unstable_by_key(|p| {
            let &entity = self.collider_entities.get(&p.handle)?;
            Some(
                p.resolve(entity)
                    .sort_key(self.bodies.get(&entity)?.order, |v| v.to_array()),
            )
        });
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

#[cfg(test)]
mod push_tests {
    use crate::{
        Collider2d, Physics2dPlugin, PhysicsWorld2d, RigidBody2d, Velocity2d, backend::WorldInner2d,
    };
    use nara_app::{App, FixedBytes, FixedTime};
    use nara_core::Vec2;
    use nara_physics::{CharacterPush, PendingCharacterPush, PhysicsBackend};
    use nara_scene::spatial::{SpatialPlugin, Transform};

    fn enqueue(world: &mut PhysicsWorld2d, p: PendingCharacterPush<Vec2>) {
        match &mut world.inner {
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(w) => w.enqueue_test_push(p),
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(w) => {
                let entry = &w.bodies[&p.target_entity];
                let hit = super::PushHit {
                    handle: entry.collider.as_ref().unwrap().handle,
                    normal: crate::native_vector(-p.direction),
                    point: *w.native.bodies[entry.handle].position()
                        * crate::native_vector(p.local_point),
                    velocity: crate::native_vector(p.velocity),
                };
                w.push_hits(p.push, &[hit]);
            }
        }
    }

    fn check_permutations(backend: PhysicsBackend) {
        let run = |indices: [usize; 5]| {
            let mut app = App::new();
            app.add_plugins((SpatialPlugin, Physics2dPlugin::with_backend(backend)))
                .unwrap();
            let ecs = app.world_mut().unwrap();
            ecs.resource_mut::<PhysicsWorld2d>()
                .set_gravity(Vec2::ZERO)
                .unwrap();
            let [a, b, other] = [0., 10., 20.].map(|x| {
                ecs.spawn((
                    RigidBody2d::Dynamic,
                    Collider2d::Box {
                        half_extents: Vec2::splat(0.5),
                    },
                    Transform::from_xyz(x, 0., 0.),
                    Velocity2d::default(),
                ))
                .id()
            });
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let world = app
                .world_mut()
                .unwrap()
                .resource_mut::<PhysicsWorld2d>()
                .into_inner();
            let push = |target_entity, speed: f32, y, character_mass| PendingCharacterPush {
                target_entity,
                local_point: Vec2::Y * y,
                direction: Vec2::X * speed.signum(),
                velocity: Vec2::X * speed,
                push: CharacterPush {
                    character_mass,
                    ..Default::default()
                },
            };
            let pushes = [
                push(a, 2., 0., 1.),
                push(a, 4., 0., 1.),
                push(a, -1., 0.25, 0.25),
                push(b, -3., -0.5, 4.),
                push(b, 1., 0.5, 0.125),
            ];
            let digest = |physics: &PhysicsWorld2d, ids: &[_]| {
                let ordinal = |e| [b, a].iter().position(|&id| e == id).map(|i| i as u64);
                let mut bytes = FixedBytes::new(&ordinal);
                physics.encode_solver_state(ids, &mut bytes);
                bytes.try_finish().unwrap()
            };
            let empty = digest(world, &[b, a]);
            for i in indices {
                enqueue(world, pushes[i]);
            }
            let checkpoint = digest(world, &[b, a]);
            assert_ne!(checkpoint, empty);
            if backend == PhysicsBackend::Rapier {
                enqueue(world, push(other, 8., 0., 1.));
                assert_eq!(checkpoint, digest(world, &[b, other, a]));
            }
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let velocities = [a, b].map(|e| {
                let v = app.world().get::<Velocity2d>(e).unwrap();
                assert!(v.linear.is_finite() && v.linear.x != 0.);
                (v.linear.to_array().map(f32::to_bits), v.angular.to_bits())
            });
            (checkpoint, velocities)
        };
        let expected = run([0, 1, 2, 3, 4]);
        for order in [
            [4, 3, 2, 1, 0],
            [1, 0, 2, 3, 4],
            [3, 1, 4, 2, 0],
            [2, 4, 0, 3, 1],
        ] {
            assert_eq!(run(order), expected);
        }
    }
    #[cfg(feature = "rapier")]
    #[test]
    fn rapier_push_permutations_match_checkpoint_and_next_tick() {
        check_permutations(PhysicsBackend::Rapier);
    }
    #[cfg(feature = "baryx")]
    #[test]
    fn baryx_push_permutations_match_checkpoint_and_next_tick() {
        check_permutations(PhysicsBackend::Baryx);
    }
}
