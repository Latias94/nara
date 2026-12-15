use std::time::Duration;

use bevy_ecs::{
    change_detection::{DetectChanges, Ref, Tick},
    entity::EntityHashMap,
    prelude::{Component, Entity, Has, Local, Query, Res, ResMut},
    query::QueryData,
};
use nara_app::FixedTime;
use nara_core::Vec3;
use nara_scene::{
    EntityIdentity, EntityOrderKey,
    spatial::{ChildOf, Transform3d},
};

use crate::{
    CharacterConfig3d, CharacterController3d, CharacterMovement3d, Collider3d, ColliderOffset3d,
    CollisionGroups3d, PhysicsBodyOwner3d, PhysicsError3d, PhysicsPose3d, PhysicsQueryFilter3d,
    PhysicsWorld3d, RigidBody3d,
};

/// Drives a root character from a [`Collider3d`] or an explicit [`CharacterController3d`].
/// Set the world-space velocity
/// in fixed preparation. The motor sweeps against the latest committed colliders, then submits
/// the result as this step's kinematic target.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[require(RigidBody3d = RigidBody3d::KinematicPosition, CharacterState3d)]
pub struct CharacterMotor3d {
    /// World-space scene units per second. The motor integrates it over the fixed delta.
    pub velocity: Vec3,
    /// The motor excludes its body and owned proxies. It inherits its body's groups by default.
    pub filter: PhysicsQueryFilter3d,
    /// Configures the sweep derived from the entity's collider.
    pub config: CharacterConfig3d,
    /// Optionally integrates scaled world gravity in addition to `velocity`.
    pub gravity_scale: Option<f32>,
}

impl CharacterMotor3d {
    #[must_use]
    pub const fn with_config(mut self, config: CharacterConfig3d) -> Self {
        self.config = config;
        self
    }

    #[must_use]
    pub const fn with_gravity_scale(mut self, scale: f32) -> Self {
        self.gravity_scale = Some(scale);
        self
    }
}

/// The result of the most recent fixed-step movement attempt. `None` means the motor has
/// yet to run. Read this after [`crate::Physics3dSet::Step`].
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct CharacterState3d {
    pub movement: Option<Result<CharacterMovement3d, PhysicsError3d>>,
    gravity_velocity: Vec3,
}

impl CharacterState3d {
    #[must_use]
    pub fn is_grounded(&self) -> bool {
        matches!(self.movement, Some(Ok(movement)) if movement.grounded)
    }

    #[must_use]
    pub fn wall_normal(&self) -> Option<Vec3> {
        self.movement?.ok()?.wall_normal
    }

    #[must_use]
    pub fn ground_entity(&self) -> Option<Entity> {
        self.movement?.ok()?.ground_entity
    }

    #[must_use]
    pub fn hit_ceiling(&self) -> bool {
        matches!(self.movement, Some(Ok(movement)) if movement.hit_ceiling)
    }

    #[must_use]
    pub fn error(&self) -> Option<PhysicsError3d> {
        self.movement?.err()
    }
    /// World-space velocity accumulated by the motor's built-in gravity.
    #[must_use]
    pub const fn gravity_velocity(&self) -> Vec3 {
        self.gravity_velocity
    }

    /// Replaces the gravity velocity in world units per second, e.g. for a jump.
    pub fn set_gravity_velocity(&mut self, velocity: Vec3) {
        self.gravity_velocity = velocity;
    }

    /// Adds an instantaneous world-space change in velocity to built-in gravity.
    pub fn add_gravity_impulse(&mut self, impulse: Vec3) {
        self.gravity_velocity += impulse;
    }

    /// Clears accumulated gravity velocity, for example after a spawn-point reset.
    pub fn reset_gravity(&mut self) {
        self.gravity_velocity = Vec3::ZERO;
    }
}

#[derive(QueryData)]
#[query_data(mutable)]
pub(super) struct MotorInput {
    motor: &'static CharacterMotor3d,
    result: &'static mut CharacterState3d,
    transform: &'static mut Transform3d,
    kind: Option<&'static RigidBody3d>,
    groups: Option<&'static CollisionGroups3d>,
    parented: Has<ChildOf>,
    controller: Option<&'static CharacterController3d>,
    collider: Option<Ref<'static, Collider3d>>,
    offset: Option<&'static ColliderOffset3d>,
}

pub(super) struct DerivedController {
    collider_tick: Tick,
    config: CharacterConfig3d,
    controller: Result<CharacterController3d, PhysicsError3d>,
}

pub(super) fn drive_characters(
    time: Res<FixedTime>,
    mut physics: ResMut<PhysicsWorld3d>,
    entities: Query<(Entity, Option<&EntityIdentity>), bevy_ecs::query::With<CharacterMotor3d>>,
    mut characters: Query<MotorInput>,
    owners: Query<&PhysicsBodyOwner3d>,
    mut ordered: Local<Vec<(EntityOrderKey, Entity)>>,
    mut derived: Local<EntityHashMap<DerivedController>>,
) {
    derived.retain(|&entity, _| entities.contains(entity));
    ordered.extend(
        entities
            .iter()
            .map(|(entity, identity)| (EntityOrderKey::new(entity, identity), entity)),
    );
    ordered.sort_unstable();
    for (_, entity) in ordered.drain(..) {
        let Ok(mut input) = characters.get_mut(entity) else {
            continue;
        };
        let base = PhysicsPose3d::from_transform(&input.transform);
        let attempt = sweep_motor(
            &input,
            base,
            &mut derived,
            &mut physics,
            entity,
            time.delta(),
            |candidate| {
                candidate != entity && !owners.get(candidate).is_ok_and(|owner| owner.0 == entity)
            },
        );
        if let Ok((movement, gravity_velocity)) = attempt {
            let target = PhysicsPose3d::new(base.translation + movement.translation, base.rotation);
            if target != base {
                target.write_transform(&mut input.transform);
                physics.record_character_target(entity, base, target);
            }
            if input.result.gravity_velocity != gravity_velocity {
                input.result.gravity_velocity = gravity_velocity;
            }
        }
        let movement = attempt.map(|(movement, _)| movement);
        if input.result.movement != Some(movement) {
            input.result.movement = Some(movement);
        }
    }
}

fn sweep_motor(
    input: &MotorInputItem<'_, '_>,
    base: PhysicsPose3d,
    derived: &mut EntityHashMap<DerivedController>,
    physics: &mut PhysicsWorld3d,
    entity: Entity,
    delta: Duration,
    include: impl Fn(Entity) -> bool,
) -> Result<(CharacterMovement3d, Vec3), PhysicsError3d> {
    if input.parented || input.kind != Some(&RigidBody3d::KinematicPosition) {
        return Err(PhysicsError3d::InvalidCharacterBody);
    }
    let motor = input.motor;
    let (controller, origin) = if let Some(controller) = input.controller {
        (controller, base)
    } else {
        let collider = input
            .collider
            .as_ref()
            .ok_or(PhysicsError3d::MissingCharacterCollider)?;
        let cached = derived.entry(entity).or_insert_with(|| DerivedController {
            collider_tick: collider.last_changed(),
            config: motor.config,
            controller: CharacterController3d::new(collider, motor.config),
        });
        if cached.collider_tick != collider.last_changed() || cached.config != motor.config {
            *cached = DerivedController {
                collider_tick: collider.last_changed(),
                config: motor.config,
                controller: CharacterController3d::new(collider, motor.config),
            };
        }
        let origin = match input.offset {
            Some(offset) => PhysicsPose3d::from_native(&(base.native()? * offset.0.native()?)),
            None => base,
        };
        (cached.controller.as_ref().map_err(|&error| error)?, origin)
    };
    let seconds = delta.as_secs_f32();
    let gravity_velocity = match motor.gravity_scale {
        Some(scale) if !scale.is_finite() => return Err(PhysicsError3d::InvalidGravityScale),
        Some(scale) if scale != 0.0 => {
            input.result.gravity_velocity + physics.gravity() * scale * seconds
        }
        _ => Vec3::ZERO,
    };
    let movement = physics.move_character_and_push_matching(
        controller,
        origin,
        (motor.velocity + gravity_velocity) * seconds,
        delta,
        PhysicsQueryFilter3d {
            groups: motor.filter.groups.or(input.groups.copied()),
            ..motor.filter
        },
        include,
    )?;
    let gravity_velocity = [movement.ground_normal, movement.ceiling_normal]
        .into_iter()
        .flatten()
        .fold(gravity_velocity, |velocity, normal| {
            velocity - normal * velocity.dot(normal).min(0.0)
        });
    Ok((movement, gravity_velocity))
}
