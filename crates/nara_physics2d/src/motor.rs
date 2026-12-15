use nara_app::FixedTime;
use nara_core::Vec2;
use nara_ecs::{
    Component, Entity, Has, Local, Query, Res, ResMut, With,
    bevy_ecs::{self, entity::EntityHashMap, query::QueryData},
};
use nara_scene::{
    EntityIdentity, EntityOrderKey,
    spatial::{ChildOf, Transform2d},
};

use crate::{
    CharacterMovement, Collider2d, CollisionGroups2d, OneWayPassThrough2d, PhysicsError2d,
    PhysicsPose2d, PhysicsQueryFilter2d, PhysicsWorld2d, PlatformerCharacter, PlatformerConfig,
    PlatformerMovement, RigidBody2d, TopDownCharacter, simulation::RejectionWarnings,
};

/// Sweep settings for a motor that uses the entity's [`Collider2d`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CharacterMotorMode2d {
    TopDown { margin: f32 },
    Platformer(PlatformerConfig),
}

impl Default for CharacterMotorMode2d {
    fn default() -> Self {
        Self::TopDown { margin: 0.01 }
    }
}

/// Drives a root kinematic body using its [`Collider2d`] and the selected `mode`. An explicit
/// [`TopDownCharacter`] or [`PlatformerCharacter`] supplies its sweep settings and can also
/// drive an entity without a collider. Set the velocity before the character motor stage.
/// Gravity, jumps, and velocity policy belong to the game.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[require(RigidBody2d = RigidBody2d::KinematicPosition, CharacterState2d)]
pub struct CharacterMotor2d {
    /// World-space scene units per second. The motor integrates it over the fixed delta.
    pub velocity: Vec2,
    /// The motor excludes its own body and inherits its collision groups when none are supplied.
    pub filter: PhysicsQueryFilter2d,
    pub mode: CharacterMotorMode2d,
}

impl CharacterMotor2d {
    #[must_use]
    pub const fn with_mode(mut self, mode: CharacterMotorMode2d) -> Self {
        self.mode = mode;
        self
    }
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
    pub movement: Option<Result<CharacterMovement2d, PhysicsError2d>>,
    velocity: Vec2,
}

impl CharacterState2d {
    #[must_use]
    pub fn is_grounded(&self) -> bool {
        matches!(self.movement, Some(Ok(CharacterMovement2d::Platformer(movement))) if movement.grounded)
    }

    #[must_use]
    pub fn on_wall(&self) -> bool {
        self.wall_normal().is_some()
    }

    #[must_use]
    pub fn wall_normal(&self) -> Option<Vec2> {
        match self.movement {
            Some(Ok(CharacterMovement2d::Platformer(movement))) => movement.wall_normal,
            _ => None,
        }
    }

    /// Effective world-space velocity of the last motor sweep, including platform carry.
    #[must_use]
    pub const fn velocity(&self) -> Vec2 {
        self.velocity
    }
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
    collider: Option<&'static Collider2d>,
    platformer: Option<&'static PlatformerCharacter>,
    top_down: Option<&'static TopDownCharacter>,
    pass: Option<&'static OneWayPassThrough2d>,
}

enum MotorController {
    Platformer(PlatformerCharacter),
    TopDown(TopDownCharacter),
}

enum Sweep<'a> {
    Platformer(&'a PlatformerCharacter),
    TopDown(&'a TopDownCharacter),
}

pub(super) struct DerivedController {
    collider: Collider2d,
    mode: CharacterMotorMode2d,
    controller: Result<MotorController, PhysicsError2d>,
}

impl DerivedController {
    fn new(collider: &Collider2d, mode: CharacterMotorMode2d) -> Self {
        let controller = match mode {
            CharacterMotorMode2d::TopDown { margin } => {
                TopDownCharacter::new(collider.clone(), margin).map(MotorController::TopDown)
            }
            CharacterMotorMode2d::Platformer(config) => {
                PlatformerCharacter::new(collider.clone(), config).map(MotorController::Platformer)
            }
        };
        Self {
            collider: collider.clone(),
            mode,
            controller,
        }
    }
}

pub(super) fn drive_characters(
    time: Res<FixedTime>,
    mut physics: ResMut<PhysicsWorld2d>,
    entities: Query<(Entity, Option<&EntityIdentity>), With<CharacterMotor2d>>,
    mut characters: Query<MotorInput>,
    mut ordered: Local<Vec<(EntityOrderKey, Entity)>>,
    mut warnings: Local<RejectionWarnings>,
    mut derived: Local<EntityHashMap<DerivedController>>,
) {
    warnings.0.retain(|entity| entities.contains(*entity));
    derived.retain(|&entity, _| entities.contains(entity));
    ordered.extend(
        entities
            .iter()
            .map(|(entity, identity)| (EntityOrderKey::new(entity, identity), entity)),
    );
    ordered.sort_unstable();
    for (_, entity) in ordered.drain(..) {
        let Ok(mut input) = characters.get_mut(entity) else {
            warnings.report(entity, "character", PhysicsError2d::InvalidCharacterBody);
            continue;
        };
        let base = PhysicsPose2d::from_transform(&input.transform);
        let filter = crate::query::SweepFilter {
            owner: Some(entity),
            query: PhysicsQueryFilter2d {
                groups: input.motor.filter.groups.or(input.groups.copied()),
                ..input.motor.filter
            },
        };
        let displacement = input.motor.velocity * time.delta().as_secs_f32();
        let movement =
            controller(&input, &mut derived, entity).and_then(|controller| match controller {
                Sweep::Platformer(controller) => physics
                    .sweep_platformer_with_pass(
                        controller,
                        base,
                        displacement,
                        time.delta(),
                        filter,
                        input.pass,
                    )
                    .map(CharacterMovement2d::Platformer),
                Sweep::TopDown(controller) => physics
                    .sweep_top_down_with_pass(
                        controller,
                        base,
                        displacement,
                        time.delta(),
                        filter,
                        input.pass,
                    )
                    .map(CharacterMovement2d::TopDown),
            });
        match movement {
            Ok(movement) => {
                warnings.0.remove(&entity);
                let target =
                    PhysicsPose2d::new(base.translation + movement.translation(), base.rotation);
                if target != base {
                    target.write_transform(&mut input.transform);
                    physics.record_character_target(entity, base, target);
                }
            }
            Err(error) => warnings.report(entity, "character", error),
        }
        let result = CharacterState2d {
            movement: Some(movement),
            velocity: movement.map_or(Vec2::ZERO, |movement| {
                movement.translation() / time.delta().as_secs_f32()
            }),
        };
        if *input.result != result {
            *input.result = result;
        }
    }
}

fn controller<'a>(
    input: &'a MotorInputItem<'_, '_>,
    derived: &'a mut EntityHashMap<DerivedController>,
    entity: Entity,
) -> Result<Sweep<'a>, PhysicsError2d> {
    if input.parented
        || input.kind != Some(&RigidBody2d::KinematicPosition)
        || (input.platformer.is_some() && input.top_down.is_some())
    {
        return Err(PhysicsError2d::InvalidCharacterBody);
    }
    let Some(collider) = input.collider else {
        derived.remove(&entity);
        return input
            .platformer
            .map(Sweep::Platformer)
            .or_else(|| input.top_down.map(Sweep::TopDown))
            .ok_or(PhysicsError2d::MissingCharacterCollider);
    };
    let mode = match (input.platformer, input.top_down) {
        (Some(controller), _) => CharacterMotorMode2d::Platformer(controller.config),
        (_, Some(controller)) => CharacterMotorMode2d::TopDown {
            margin: controller.margin,
        },
        _ => input.motor.mode,
    };
    let cached = derived
        .entry(entity)
        .or_insert_with(|| DerivedController::new(collider, mode));
    if &cached.collider != collider || cached.mode != mode {
        *cached = DerivedController::new(collider, mode);
    }
    match cached.controller.as_ref().map_err(|&error| error)? {
        MotorController::Platformer(controller) => Ok(Sweep::Platformer(controller)),
        MotorController::TopDown(controller) => Ok(Sweep::TopDown(controller)),
    }
}
