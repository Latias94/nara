use bevy_ecs::{
    prelude::{Component, Entity, Has, Local, Query, Res, ResMut},
    query::QueryData,
};
use nara_app::FixedTime;
use nara_core::Vec3;
use nara_scene::spatial::{ChildOf, Transform3d};

use crate::{
    CharacterController3d, CharacterMovement3d, CollisionGroups3d, PhysicsBodyOwner3d,
    PhysicsError, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, RigidBody3d,
};

/// Opts a controller on a root entity into automatic movement. Set the world-space velocity
/// in fixed preparation. The motor sweeps against the latest committed colliders, then submits
/// the result as this step's kinematic target. Gravity, jumping, and velocity policy are owned
/// by the game.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[require(RigidBody3d = RigidBody3d::Kinematic, CharacterState3d)]
pub struct CharacterMotor3d {
    /// World-space scene units per second. The motor integrates it over the fixed delta.
    pub velocity: Vec3,
    /// The motor excludes its body and owned proxies. It inherits its body's groups by default.
    pub filter: PhysicsQueryFilter3d,
}

/// The result of the most recent fixed-step movement attempt. `None` means the motor has
/// yet to run. Read this after [`crate::Physics3dSet::Step`].
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct CharacterState3d {
    pub movement: Option<Result<CharacterMovement3d, PhysicsError>>,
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
}

pub(super) fn drive_characters(
    time: Res<FixedTime>,
    mut physics: ResMut<PhysicsWorld3d>,
    entities: Query<Entity, bevy_ecs::query::With<CharacterMotor3d>>,
    mut characters: Query<MotorInput>,
    owners: Query<&PhysicsBodyOwner3d>,
    mut ordered: Local<Vec<Entity>>,
) {
    ordered.extend(entities.iter());
    ordered.sort_unstable();
    for entity in ordered.drain(..) {
        let Ok(mut input) = characters.get_mut(entity) else {
            continue;
        };
        let base = PhysicsPose3d::from_transform(&input.transform);
        let movement = if input.parented || input.kind != Some(&RigidBody3d::Kinematic) {
            Err(PhysicsError::InvalidCharacterBody)
        } else {
            let displacement = input.motor.velocity * time.delta().as_secs_f32();
            let filter = PhysicsQueryFilter3d {
                exclude: Some(entity),
                groups: input.motor.filter.groups.or(input.groups.copied()),
                ..input.motor.filter
            };
            input
                .controller
                .ok_or(PhysicsError::InvalidCharacterBody)
                .and_then(|controller| {
                    physics.move_character_and_push_matching(
                        controller,
                        base,
                        displacement,
                        time.delta(),
                        filter,
                        |candidate| !owners.get(candidate).is_ok_and(|owner| owner.0 == entity),
                    )
                })
        };
        if let Ok(movement) = movement {
            let target = PhysicsPose3d::new(base.translation + movement.translation, base.rotation);
            if target != base {
                target.write_transform(&mut input.transform);
                physics.record_character_target(entity, base, target);
            }
        }
        if input.result.movement != Some(movement) {
            input.result.movement = Some(movement);
        }
    }
}
