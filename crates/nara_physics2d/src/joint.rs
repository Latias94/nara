#[cfg(feature = "rapier")]
use std::f32::consts::{PI, TAU};

use nara_core::Vec2;
use nara_ecs::{Component, Entity};
#[cfg(feature = "rapier")]
use rapier2d::prelude::{GenericJoint, JointAxesMask, JointAxis, SpringJoint};

use crate::PhysicsPose2d;
#[cfg(feature = "rapier")]
use crate::{PhysicsError2d, nonnegative_finite, positive_finite};

/// Connects two simulated bodies with one constraint. Each entity can own one joint.
///
/// The owner can be either endpoint or a separate entity. Physics activates the joint once
/// both endpoints are admitted and retires it when the component or either body leaves. An
/// entity with only a collider can serve as a static endpoint.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct Joint2d {
    pub first: Entity,
    pub second: Entity,
    /// Joint anchor and coordinate frame in the first body's local space.
    pub first_frame: PhysicsPose2d,
    /// Joint anchor and coordinate frame in the second body's local space.
    pub second_frame: PhysicsPose2d,
    pub kind: JointKind2d,
    /// Whether the connected bodies can generate solid contacts with each other.
    pub contacts_enabled: bool,
}

impl Joint2d {
    /// Creates a joint with identity local frames and solid contacts between endpoints disabled.
    #[must_use]
    pub const fn new(first: Entity, second: Entity, kind: JointKind2d) -> Self {
        Self {
            first,
            second,
            first_frame: PhysicsPose2d::IDENTITY,
            second_frame: PhysicsPose2d::IDENTITY,
            kind,
            contacts_enabled: false,
        }
    }

    #[must_use]
    pub const fn fixed(first: Entity, second: Entity) -> Self {
        Self::new(first, second, JointKind2d::Fixed)
    }

    #[must_use]
    pub const fn revolute(first: Entity, second: Entity) -> Self {
        Self::new(first, second, JointKind2d::Revolute { limits: None })
    }

    #[must_use]
    pub const fn with_frames(mut self, first: PhysicsPose2d, second: PhysicsPose2d) -> Self {
        self.first_frame = first;
        self.second_frame = second;
        self
    }

    #[must_use]
    pub const fn with_anchors(mut self, first: Vec2, second: Vec2) -> Self {
        self.first_frame.translation = first;
        self.second_frame.translation = second;
        self
    }

    #[must_use]
    pub const fn with_contacts_enabled(mut self, enabled: bool) -> Self {
        self.contacts_enabled = enabled;
        self
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn native(
        self,
        motor: Option<JointMotor2d>,
    ) -> Result<GenericJoint, PhysicsError2d> {
        let frame1 = self
            .first_frame
            .native()
            .map_err(|_| PhysicsError2d::InvalidJoint)?;
        let frame2 = self
            .second_frame
            .native()
            .map_err(|_| PhysicsError2d::InvalidJoint)?;
        let mut joint = match self.kind {
            JointKind2d::Fixed if motor.is_none() => {
                GenericJoint::new(JointAxesMask::LOCKED_FIXED_AXES)
            }
            JointKind2d::Revolute { limits } => limited_joint(
                JointAxesMask::LOCKED_REVOLUTE_AXES,
                JointAxis::AngX,
                limits,
                motor,
            )?,
            JointKind2d::Prismatic { limits } => limited_joint(
                JointAxesMask::LOCKED_PRISMATIC_AXES,
                JointAxis::LinX,
                limits,
                motor,
            )?,
            JointKind2d::Spring {
                rest_length,
                stiffness,
                damping,
            } if motor.is_none()
                && positive_finite(rest_length)
                && positive_finite(stiffness)
                && nonnegative_finite(damping) =>
            {
                SpringJoint::new(rest_length, stiffness, damping).data
            }
            JointKind2d::Fixed | JointKind2d::Spring { .. } => {
                return Err(PhysicsError2d::InvalidJoint);
            }
        };
        joint
            .set_local_frame1(frame1)
            .set_local_frame2(frame2)
            .set_contacts_enabled(self.contacts_enabled);
        Ok(joint)
    }
}

/// Degrees of freedom allowed by a [`Joint2d`]. Limits are inclusive `[min, max]` pairs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum JointKind2d {
    /// Locks translation and rotation between the joint frames.
    #[default]
    Fixed,
    /// Allows rotation around the common anchor, optionally limited in radians.
    Revolute { limits: Option<[f32; 2]> },
    /// Allows translation along the frames' local X axes, optionally limited in scene units.
    Prismatic { limits: Option<[f32; 2]> },
    /// Pulls or pushes the anchors toward a positive rest distance in scene units.
    Spring {
        rest_length: f32,
        /// Positive spring stiffness.
        stiffness: f32,
        /// Nonnegative spring damping.
        damping: f32,
    },
}

/// Optional drive on a revolute or prismatic [`Joint2d`] owner. Targets use radians
/// or scene units and their rates per second. `max_force` caps torque or linear force.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct JointMotor2d {
    /// Revolute targets are reduced to the equivalent angle in [-π, π].
    pub target_pos: f32,
    pub target_vel: f32,
    pub stiffness: f32,
    pub damping: f32,
    pub max_force: f32,
}

#[cfg(feature = "rapier")]
fn limited_joint(
    locked: JointAxesMask,
    axis: JointAxis,
    limits: Option<[f32; 2]>,
    motor: Option<JointMotor2d>,
) -> Result<GenericJoint, PhysicsError2d> {
    let mut joint = GenericJoint::new(locked);
    if let Some([min, max]) = limits {
        if !min.is_finite() || !max.is_finite() || min > max {
            return Err(PhysicsError2d::InvalidJoint);
        }
        joint.set_limits(axis, [min, max]);
    }
    if let Some(motor) = motor {
        if !motor.target_pos.is_finite()
            || !motor.target_vel.is_finite()
            || ![motor.stiffness, motor.damping, motor.max_force]
                .into_iter()
                .all(nonnegative_finite)
        {
            return Err(PhysicsError2d::InvalidJoint);
        }
        let mut target_pos = motor.target_pos;
        if axis == JointAxis::AngX && target_pos.abs() > PI {
            target_pos = target_pos.rem_euclid(TAU);
            if target_pos > PI {
                target_pos -= TAU;
            }
        }
        joint
            .set_motor(
                axis,
                target_pos,
                motor.target_vel,
                motor.stiffness,
                motor.damping,
            )
            .set_motor_max_force(axis, motor.max_force);
    }
    Ok(joint)
}
