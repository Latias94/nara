use nara_core::{Affine2, Vec2};
use nara_reflect::SchemaValue;

use crate::PhysicsInterpolation;

/// Motion authority shared by authored and live bodies in both dimensions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
pub enum RigidBodyMode {
    /// The scene supplies the pose. A collider without a body is static.
    #[default]
    #[schema(discriminant = 0)]
    Static,
    /// The scene supplies the target pose every tick.
    #[schema(discriminant = 1)]
    KinematicPosition,
    /// The solver applies forces and writes the body pose back to the scene.
    #[schema(discriminant = 2)]
    Dynamic,
    /// The solver integrates the authored world-space velocity and writes the resulting pose.
    #[schema(discriminant = 3)]
    KinematicVelocity,
}

impl RigidBodyMode {
    /// Solver-owned poses must belong to scene roots.
    #[must_use]
    pub const fn requires_root(self) -> bool {
        matches!(self, Self::Dynamic | Self::KinematicVelocity)
    }

    /// Whether to apply an immediate pose instead of a kinematic target or the solver pose.
    /// `edited` compares translation and rotation against the last committed physics pose
    /// after presentation interpolation has been restored. A motor target is a kinematic
    /// target. Velocity kinematics and interpolated dynamics also accept external pose edits.
    /// Dynamics with interpolation disabled require an explicit teleport after insertion.
    #[must_use]
    pub const fn should_reposition(
        self,
        edited: bool,
        teleport: bool,
        interpolation: PhysicsInterpolation,
    ) -> bool {
        teleport
            || edited
                && (matches!(self, Self::KinematicVelocity)
                    || matches!(self, Self::Dynamic)
                        && !matches!(interpolation, PhysicsInterpolation::None))
    }
}

/// Resolves the rotation of a parented 2D collider from its scene axes. The collider's
/// own visual scale cannot flip its orientation. A collapsed X axis falls back to Y.
#[must_use]
pub fn parented_collider_rotation_2d(world: Affine2, local_scale: Vec2) -> Option<f32> {
    let world_axes = world.matrix2;
    let right = world_axes.x_axis * local_scale.x.signum();
    if right.is_finite() && right != Vec2::ZERO {
        return Some(right.y.atan2(right.x));
    }
    let up = world_axes.y_axis * local_scale.y.signum();
    (up.is_finite() && up != Vec2::ZERO).then(|| (-up.x).atan2(up.y))
}
