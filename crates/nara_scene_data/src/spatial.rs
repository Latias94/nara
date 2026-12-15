//! Local spatial components and their derived world-space values.

mod audio3d;
mod frustum;
mod large_world;
mod morph_weights3d;
mod origin;
mod plugin;
mod propagation;
mod transform3d;
pub mod wind3d;

pub use audio3d::{
    AudioDopplerSettings, AudioListener3d, AudioReverbZone3d, AudioVelocity3d, SpatialAudio3d,
};
pub use frustum::{Frustum, ViewVisibility};
pub use large_world::{
    FloatingOrigin3d, FloatingOriginSettings3d, StreamingSource3d, StreamingVolume3d,
    StreamingVolumeShape3d, WorldOriginOffset3d, WorldPartitionBounds3d, WorldPartitionCell,
    WorldPartitionCellSource, WorldPartitionGrid, WorldPartitionGridSource,
};
pub use morph_weights3d::MorphWeights3d;
pub use nara_core::{Aabb3d, BoundingSphere};
pub use nara_ecs::{ChildOf, Children};
pub use origin::{
    SpatialRoots3d, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    WorldOriginRebaseSet,
};
pub use plugin::{
    SPATIAL_3D_PLUGIN_ID, SPATIAL_PLUGIN_ID, Spatial3dPass, Spatial3dPlugin, SpatialPlugin,
    SpatialSet,
};
pub use propagation::{
    SpatialPropagation, SpatialPropagation3d, has_valid_spatial_ancestry_3d,
    propagate_dirty_entities_2d, propagate_dirty_entities_3d, propagate_spatial,
    propagate_spatial_3d, register_spatial, register_spatial_3d,
};
pub use transform3d::{GlobalTransform3d, Transform3d};
pub use wind3d::{
    EnvironmentFrame3d, EnvironmentHistory3d, SurfaceAccumulationTargets3d, WindPhase3d,
    WorldWind3d,
};

use nara_core::{Affine2, Mat3, Vec2};
use nara_ecs::Component;

/// Editable transform relative to the parent, or to world space on a root.
///
/// The required components are derived values. An omitted local [`Visibility`] inherits from its
/// parent, or is visible on a root.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    any(feature = "authoring", feature = "cooked"),
    derive(nara_reflect::Schema)
)]
#[cfg_attr(
    any(feature = "authoring", feature = "cooked"),
    schema(
        crate = "nara_reflect",
        id = "nara.Transform2d",
        version = 1,
        default,
        alias = "Transform 2D",
        component_capabilities(scene, inspect, edit),
        field_capabilities(scene, inspect, edit)
    )
)]
#[component(summary_tick)]
#[require(GlobalTransform2d, InheritedVisibility)]
pub struct Transform2d {
    #[cfg_attr(
        any(feature = "authoring", feature = "cooked"),
        schema(alias = "Translation")
    )]
    pub translation: Vec2,
    /// Counterclockwise rotation in radians.
    #[cfg_attr(
        any(feature = "authoring", feature = "cooked"),
        schema(alias = "Rotation", unit = "rad")
    )]
    pub rotation: f32,
    #[cfg_attr(
        any(feature = "authoring", feature = "cooked"),
        schema(alias = "Scale")
    )]
    pub scale: Vec2,
    /// Draw depth relative to the parent. This has no effect on planar positions.
    #[cfg_attr(
        any(feature = "authoring", feature = "cooked"),
        schema(alias = "Depth")
    )]
    pub z: f32,
}

impl Transform2d {
    pub const IDENTITY: Self = Self {
        translation: Vec2::ZERO,
        rotation: 0.0,
        scale: Vec2::ONE,
        z: 0.0,
    };

    #[must_use]
    pub const fn from_translation(translation: Vec2) -> Self {
        Self {
            translation,
            ..Self::IDENTITY
        }
    }

    #[must_use]
    pub const fn from_xy(x: f32, y: f32) -> Self {
        Self::from_translation(Vec2::new(x, y))
    }

    #[must_use]
    pub const fn from_xyz(x: f32, y: f32, z: f32) -> Self {
        Self::from_xy(x, y).with_z(z)
    }

    #[must_use]
    pub const fn from_rotation(rotation: f32) -> Self {
        Self {
            rotation,
            ..Self::IDENTITY
        }
    }

    #[must_use]
    pub const fn from_scale(scale: Vec2) -> Self {
        Self {
            scale,
            ..Self::IDENTITY
        }
    }

    #[must_use]
    pub const fn from_z(z: f32) -> Self {
        Self {
            z,
            ..Self::IDENTITY
        }
    }

    #[must_use]
    pub const fn with_translation(mut self, translation: Vec2) -> Self {
        self.translation = translation;
        self
    }

    #[must_use]
    pub const fn with_xy(mut self, x: f32, y: f32) -> Self {
        self.translation = Vec2::new(x, y);
        self
    }

    #[must_use]
    pub const fn with_rotation(mut self, rotation: f32) -> Self {
        self.rotation = rotation;
        self
    }

    #[must_use]
    pub const fn with_scale(mut self, scale: Vec2) -> Self {
        self.scale = scale;
        self
    }

    #[must_use]
    pub const fn with_z(mut self, z: f32) -> Self {
        self.z = z;
        self
    }

    #[must_use]
    pub fn right(&self) -> Vec2 {
        let (sin, cos) = self.rotation.sin_cos();
        Vec2::new(cos, sin)
    }

    #[must_use]
    pub fn left(&self) -> Vec2 {
        -self.right()
    }

    #[must_use]
    pub fn up(&self) -> Vec2 {
        let (sin, cos) = self.rotation.sin_cos();
        Vec2::new(-sin, cos)
    }

    #[must_use]
    pub fn down(&self) -> Vec2 {
        -self.up()
    }

    pub fn rotate(&mut self, radians: f32) {
        self.rotation += radians;
    }

    #[must_use]
    pub fn transform_point(&self, point: Vec2) -> Vec2 {
        self.affine().transform_point2(point)
    }

    #[must_use]
    pub fn mul_transform(&self, rhs: Self) -> Self {
        Self {
            translation: self.transform_point(rhs.translation),
            rotation: self.rotation + rhs.rotation,
            scale: self.scale * rhs.scale,
            z: self.z + rhs.z,
        }
    }

    #[must_use]
    pub fn affine(&self) -> Affine2 {
        Affine2::from_scale_angle_translation(self.scale, self.rotation, self.translation)
    }

    #[must_use]
    pub fn matrix(&self) -> Mat3 {
        self.affine().into()
    }
}

impl Default for Transform2d {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// World-space affine transform and accumulated draw depth, maintained by [`propagate_spatial`].
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[component(summary_tick)]
pub struct GlobalTransform2d(Affine2, f32);

impl GlobalTransform2d {
    pub const IDENTITY: Self = Self(Affine2::IDENTITY, 0.0);

    #[must_use]
    pub fn from_transform(transform: Transform2d) -> Self {
        Self(transform.affine(), transform.z)
    }

    #[must_use]
    pub const fn affine(&self) -> Affine2 {
        self.0
    }

    #[must_use]
    pub fn matrix(&self) -> Mat3 {
        self.0.into()
    }

    #[must_use]
    pub const fn translation(&self) -> Vec2 {
        self.0.translation
    }

    #[must_use]
    pub const fn z(&self) -> f32 {
        self.1
    }

    #[must_use]
    pub fn rotation(&self) -> f32 {
        self.0.matrix2.x_axis.y.atan2(self.0.matrix2.x_axis.x)
    }

    #[must_use]
    pub fn scale(&self) -> Vec2 {
        let sx = self.0.matrix2.x_axis.length();
        let det = self.0.matrix2.determinant();
        let sy = if det < 0.0 {
            -self.0.matrix2.y_axis.length()
        } else {
            self.0.matrix2.y_axis.length()
        };
        Vec2::new(sx, sy)
    }

    #[must_use]
    pub fn right(&self) -> Vec2 {
        self.0.matrix2.x_axis.normalize_or(Vec2::X)
    }

    #[must_use]
    pub fn up(&self) -> Vec2 {
        self.0.matrix2.y_axis.normalize_or(Vec2::Y)
    }

    #[must_use]
    pub fn transform_point(&self, point: Vec2) -> Vec2 {
        self.0.transform_point2(point)
    }

    #[must_use]
    pub fn to_transform(&self) -> Transform2d {
        Transform2d {
            translation: self.translation(),
            rotation: self.rotation(),
            scale: self.scale(),
            z: self.z(),
        }
    }
}

impl Default for GlobalTransform2d {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl From<Transform2d> for GlobalTransform2d {
    fn from(transform: Transform2d) -> Self {
        Self::from_transform(transform)
    }
}

#[cfg(test)]
mod transform_2d_tests {
    use super::*;

    #[test]
    fn global_conversion_keeps_local_position_depth_and_rotated_axes() {
        let local = Transform2d::from_xyz(1.0, 2.0, 3.0).with_rotation(0.8);
        let global = GlobalTransform2d::from(local);
        assert_eq!(global.translation(), Vec2::new(1.0, 2.0));
        assert_eq!(global.z(), 3.0);
        assert!(local.left().abs_diff_eq(-global.right(), 1e-6));
        assert!(local.down().abs_diff_eq(-global.up(), 1e-6));
    }
}

/// An entity's local visibility policy.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[component(summary_tick)]
#[require(InheritedVisibility)]
pub enum Visibility {
    /// Use the parent's effective visibility, or visible for a root.
    #[default]
    Inherited,
    /// Make the entity visible regardless of its parent's effective visibility.
    Visible,
    /// Hide the entity regardless of its parent's effective visibility.
    Hidden,
}

/// Effective visibility through the hierarchy, maintained during spatial propagation.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct InheritedVisibility(bool);

impl InheritedVisibility {
    pub const VISIBLE: Self = Self(true);
    pub const HIDDEN: Self = Self(false);

    #[must_use]
    pub const fn get(self) -> bool {
        self.0
    }
}

impl Default for InheritedVisibility {
    fn default() -> Self {
        Self::VISIBLE
    }
}
