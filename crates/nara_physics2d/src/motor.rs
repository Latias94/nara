use bevy_ecs::{
    prelude::{Component, Entity, Has, Local, Query, Res, ResMut},
    query::QueryData,
};
use nara_app::FixedTime;
use nara_core::Vec2;
use nara_scene::spatial::{ChildOf, Transform2d};

use crate::{
    CharacterMovement, CollisionGroups2d, OneWayPassThrough2d, PhysicsError, PhysicsPose2d,
    PhysicsQueryFilter2d, PhysicsWorld2d, PlatformerCharacter, PlatformerMovement, RigidBody2d,
    TopDownCharacter,
};

/// Opts a controller on a root entity into automatic movement. Set the world-space velocity
/// in fixed preparation. The motor sweeps against the latest committed colliders, then submits
/// the result as this step's kinematic target. Gravity, jumping, and velocity policy are owned
/// by the game.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[require(RigidBody2d = RigidBody2d::Kinematic, CharacterState2d)]
pub struct CharacterMotor2d {
    /// World-space scene units per second. The motor integrates it over the fixed delta.
    pub velocity: Vec2,
    /// The motor excludes its own body and inherits its collision groups when none are supplied.
    pub filter: PhysicsQueryFilter2d,
}

/// The movement returned by the controller installed on a 2D ECS character.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CharacterMovement2d {
    Platformer(PlatformerMovement),
    TopDown(CharacterMovement),
}

impl CharacterMovement2d {
    #[must_use]
    pub fn translation(self) -> Vec2 {
        match self {
            Self::Platformer(movement) => movement.translation,
            Self::TopDown(movement) => movement.translation,
        }
    }
}

/// The result of the most recent fixed-step movement attempt. `None` means the motor has
/// yet to run. Read this after [`crate::Physics2dSet::Step`].
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct CharacterState2d {
    pub movement: Option<Result<CharacterMovement2d, PhysicsError>>,
}

#[derive(QueryData)]
#[query_data(mutable)]
pub(super) struct MotorInput {
    motor: &'static CharacterMotor2d,
    result: &'static mut CharacterState2d,
    transform: &'static mut Transform2d,
    kind: Option<&'static RigidBody2d>,
    groups: Option<&'static CollisionGroups2d>,
    parented: Has<ChildOf>,
    platformer: Option<&'static PlatformerCharacter>,
    top_down: Option<&'static TopDownCharacter>,
    pass: Option<&'static OneWayPassThrough2d>,
}

pub(super) fn drive_characters(
    time: Res<FixedTime>,
    mut physics: ResMut<PhysicsWorld2d>,
    entities: Query<Entity, bevy_ecs::query::With<CharacterMotor2d>>,
    mut characters: Query<MotorInput>,
    mut ordered: Local<Vec<Entity>>,
) {
    ordered.extend(entities.iter());
    ordered.sort_unstable();
    for entity in ordered.drain(..) {
        let Ok(mut input) = characters.get_mut(entity) else {
            continue;
        };
        let base = PhysicsPose2d::from_transform(&input.transform);
        let filter = PhysicsQueryFilter2d {
            exclude: Some(entity),
            groups: input.motor.filter.groups.or(input.groups.copied()),
            ..input.motor.filter
        };
        let displacement = input.motor.velocity * time.delta().as_secs_f32();
        let approach = match (input.platformer, input.top_down) {
            (Some(controller), None) => Some((
                &controller.shape,
                physics
                    .move_platformer_with_pass(
                        controller,
                        base,
                        displacement,
                        time.delta(),
                        filter,
                        input.pass,
                    )
                    .map(CharacterMovement2d::Platformer),
            )),
            (None, Some(controller)) => Some((
                &controller.shape,
                physics
                    .move_top_down_with_pass(
                        controller,
                        base,
                        displacement,
                        time.delta(),
                        filter,
                        input.pass,
                    )
                    .map(CharacterMovement2d::TopDown),
            )),
            _ => None,
        };
        let movement = if input.parented || input.kind != Some(&RigidBody2d::Kinematic) {
            Err(PhysicsError::InvalidCharacterBody)
        } else if let Some((shape, movement)) = approach {
            if let Ok(movement) = movement {
                let target =
                    PhysicsPose2d::new(base.translation + movement.translation(), base.rotation);
                if let (Ok(start), Ok(end)) = (base.native(), target.native()) {
                    physics.track_character_passages(
                        shape.as_ref(),
                        &start,
                        &end,
                        filter,
                        input.pass,
                    );
                }
                if target != base {
                    target.write_transform(&mut input.transform);
                    physics.record_character_target(entity, base, target);
                }
            }
            movement
        } else {
            Err(PhysicsError::InvalidCharacterBody)
        };
        if input.result.movement != Some(movement) {
            input.result.movement = Some(movement);
        }
    }
}
