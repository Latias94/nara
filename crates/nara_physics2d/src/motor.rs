use crate::{CharacterPosture, CharacterPush};
use nara_app::FixedTime;
use nara_core::Vec2;
use nara_ecs::{
    Component, Entity, Has, Local, Query, Res, ResMut, With,
    bevy_ecs::{self, entity::EntityHashMap, query::QueryData},
};
use nara_physics::PoseSource;
use nara_scene::{
    EntityIdentity, EntityOrderKey,
    components::RigidBody3d,
    spatial::{ChildOf, Transform},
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
/// Attach [`CharacterPosture`] for foot-anchored resizing and [`CharacterPush`] for bounded pushing.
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

    /// Reports a downward-facing movement collision independently of posture clearance.
    #[must_use]
    pub fn hit_ceiling(&self) -> bool {
        matches!(self.movement, Some(Ok(CharacterMovement2d::Platformer(movement))) if movement.hit_ceiling)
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
    posture: Option<&'static mut CharacterPosture>,
    push: Option<&'static CharacterPush>,
    result: &'static mut CharacterState2d,
    transform: &'static mut Transform,
    kind: Option<&'static RigidBody2d>,
    body_3d: Option<&'static RigidBody3d>,
    groups: Option<&'static CollisionGroups2d>,
    parented: Has<ChildOf>,
    teleported: Has<crate::Teleport2d>,
    collider: Option<&'static mut Collider2d>,
    platformer: Option<&'static mut PlatformerCharacter>,
    top_down: Option<&'static mut TopDownCharacter>,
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
    let seconds = time.delta().as_secs_f32();
    if !crate::positive_finite(seconds) {
        return;
    }
    warnings.0.retain(|entity| entities.contains(*entity));
    derived.retain(|&entity, _| entities.contains(entity));
    physics.retain_posture_residuals(|entity| entities.contains(entity));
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
        if PoseSource::resolve(input.teleported, true, false) != PoseSource::Motor {
            continue;
        }
        let before = *input.transform;
        let mut base = physics.motor_base(entity, &before);
        let filter = crate::query::QueryPolicy {
            owner: Some(entity),
            push: input.push.copied().filter(|p| p.push_dynamic_bodies),
            query: PhysicsQueryFilter2d {
                groups: input.motor.filter.groups.or(input.groups.copied()),
                ..input.motor.filter
            },
        };
        let displacement = input.motor.velocity * seconds;
        let movement = if crate::simulation::reserves_pose_3d(input.body_3d) {
            Err(PhysicsError2d::ConflictingPoseWriters)
        } else if !before.xy().is_finite() || !before.rotation.is_finite() {
            Err(PhysicsError2d::InvalidPose)
        } else {
            adjust_posture(&mut input, &mut physics, entity, &mut base, seconds, filter)
                .and_then(|()| controller(&input, &mut derived, entity))
                .and_then(|controller| match controller {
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
                })
        };
        match movement {
            Ok(movement) => {
                warnings.0.remove(&entity);
                let target =
                    PhysicsPose2d::new(base.translation + movement.translation(), base.rotation);
                if target != base {
                    input.transform.set_xy(target.translation);
                }
            }
            Err(error) => warnings.report(entity, "character", error),
        }
        // The posture center is the start of kinematic travel, even when movement
        // exactly cancels the resize. Keep the query world fixed throughout this pass.
        let posture = (base.translation != before.xy()).then_some(base);
        if posture.is_some() || input.transform.xy() != before.xy() {
            let committed = *input.transform;
            let target = PhysicsPose2d::new(committed.xy(), base.rotation);
            physics.record_character_target(
                entity,
                crate::simulation::MotorTarget {
                    before,
                    posture,
                    target,
                    written: committed,
                },
            );
        }
        let result = CharacterState2d {
            movement: Some(movement),
            velocity: movement.map_or(Vec2::ZERO, |movement| movement.translation() / seconds),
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
    let Some(collider) = input.collider.as_deref() else {
        derived.remove(&entity);
        return input
            .platformer
            .as_deref()
            .map(Sweep::Platformer)
            .or_else(|| input.top_down.as_deref().map(Sweep::TopDown))
            .ok_or(PhysicsError2d::MissingCharacterCollider);
    };
    let mode = motor_mode(input);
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

fn motor_mode(input: &MotorInputItem<'_, '_>) -> CharacterMotorMode2d {
    match (input.platformer.as_deref(), input.top_down.as_deref()) {
        (Some(controller), _) => CharacterMotorMode2d::Platformer(controller.config()),
        (_, Some(controller)) => CharacterMotorMode2d::TopDown {
            margin: controller.margin(),
        },
        _ => input.motor.mode,
    }
}

// Sweeping the current shape by the full height difference covers precisely the volume
// added above the feet for local-Y boxes and capsules. Check the whole request before
// starting a gradual rise, then repeat against each newly committed world.
fn adjust_posture(
    input: &mut MotorInputItem<'_, '_>,
    physics: &mut PhysicsWorld2d,
    entity: Entity,
    base: &mut PhysicsPose2d,
    seconds: f32,
    filter: crate::query::QueryPolicy,
) -> Result<(), PhysicsError2d> {
    let config = match motor_mode(input) {
        CharacterMotorMode2d::Platformer(config) => config,
        CharacterMotorMode2d::TopDown { margin } => PlatformerConfig {
            margin,
            ..Default::default()
        },
    };
    let Some(posture) = input.posture.as_deref_mut() else {
        physics.remove_posture_residual(entity);
        return Ok(());
    };
    if input.parented || input.kind != Some(&RigidBody2d::KinematicPosition) {
        return Err(PhysicsError2d::InvalidCharacterBody);
    }
    if input.platformer.is_some() && input.top_down.is_some() {
        return Err(PhysicsError2d::InvalidCharacterBody);
    }
    let collider = input
        .collider
        .as_deref()
        .or_else(|| input.platformer.as_deref().map(|c| c.definition().0))
        .or_else(|| input.top_down.as_deref().map(|c| c.definition().0))
        .ok_or(PhysicsError2d::MissingCharacterCollider)?;
    let origin = base.validate()?;
    let up = Vec2::from_angle(origin.rotation).perp();
    let expected = crate::character::normalized_direction(config.up)
        .ok_or(PhysicsError2d::InvalidCharacterUp)?;
    if (up - expected).length_squared() > 1.0e-8 {
        return Err(PhysicsError2d::InvalidCharacterPosture);
    }
    let mut resized = collider.clone();
    let (height, radius) = match &mut resized {
        Collider2d::Box { half_extents } => (&mut half_extents.y, 0.0),
        Collider2d::CapsuleY {
            half_height,
            radius,
        } => (half_height, *radius),
        _ => return Err(PhysicsError2d::InvalidCharacterPosture),
    };
    let half = *height;
    let step = posture
        .adjustment(half, radius, seconds)
        .ok_or(PhysicsError2d::InvalidCharacterPosture)?;
    let next_half = step.next_half;
    if step.clearance > 0.0 {
        let travel = up * step.clearance;
        let blocked = !physics.contains_body(entity)
            || physics
                .posture_blocked_collider(collider, origin, travel, config, filter, input.pass)?;
        if blocked {
            posture.commit_adjustment(step, true);
            return Ok(());
        }
    }
    if next_half == half {
        posture.commit_adjustment(step, false);
        return Ok(());
    }
    *height = next_half;
    // Accumulate only the sub-ULP part of each resize. Ordinary movement and
    // platform carry remain authoritative in the published transform.
    let mut residual = physics.posture_residual(entity);
    let mut center = base.translation;
    let rise = f64::from(next_half) - f64::from(half);
    for (axis, error) in residual.iter_mut().enumerate() {
        let exact = f64::from(center[axis]) + *error + f64::from(up[axis]) * rise;
        center[axis] = exact as f32;
        *error = exact - f64::from(center[axis]);
    }
    let new_base = PhysicsPose2d::new(center, base.rotation).validate()?;
    if next_half > half {
        // End the sweep at the rounded candidate, including any world-space residual.
        let travel = up * (next_half - half);
        let mut start = new_base;
        start.translation -= travel;
        let blocked = !physics.contains_body(entity)
            || physics
                .posture_blocked_collider(&resized, start, travel, config, filter, input.pass)?;
        if blocked {
            posture.commit_adjustment(step, true);
            return Ok(());
        }
    }
    if let Some(collider) = input.collider.as_deref_mut() {
        resized.validate()?;
        *collider = resized;
    } else if let Some(controller) = input.platformer.as_deref_mut() {
        *controller = PlatformerCharacter::new(resized, controller.config())?;
    } else if let Some(controller) = input.top_down.as_deref_mut() {
        *controller = TopDownCharacter::new(resized, controller.margin())?;
    }
    physics.set_posture_residual(entity, residual);
    posture.commit_adjustment(step, false);
    *base = new_base;
    input.transform.set_xy(base.translation);
    Ok(())
}
