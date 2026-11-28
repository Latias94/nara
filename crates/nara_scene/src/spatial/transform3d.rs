use bevy_ecs::component::Component;
use nara_core::{Affine3A, Mat4, Quat, Vec3, Vec4};

use super::InheritedVisibility;

/// A local 3D transform relative to its parent, or to world space on a root.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    any(feature = "authoring", feature = "cooked"),
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.Transform3d",
        version = 1,
        default,
        alias = "Transform 3D",
        component_capabilities(scene, inspect, edit),
        field_capabilities(scene, inspect, edit)
    )
)]
#[component(summary_tick)]
#[require(GlobalTransform3d, InheritedVisibility)]
pub struct Transform3d {
    pub translation: Vec3,
    /// An orientation normalized when composing the transform. Zero represents identity.
    pub rotation: Quat,
    pub scale: Vec3,
}

impl Transform3d {
    pub const IDENTITY: Self = Self {
        translation: Vec3::ZERO,
        rotation: Quat::IDENTITY,
        scale: Vec3::ONE,
    };

    #[must_use]
    pub const fn from_translation(translation: Vec3) -> Self {
        Self {
            translation,
            ..Self::IDENTITY
        }
    }

    #[must_use]
    pub fn affine(&self) -> Affine3A {
        Affine3A::from_scale_rotation_translation(self.scale, self.orientation(), self.translation)
    }

    /// The unit rotation used by spatial propagation. An invalid orientation maps to identity.
    #[must_use]
    pub fn orientation(&self) -> Quat {
        if self.rotation.is_normalized() {
            return self.rotation;
        }
        let channels = Vec4::from(self.rotation);
        let maximum = channels.abs().max_element();
        if channels.is_finite() && maximum > 0.0 {
            Quat::from_array((channels / maximum).normalize().to_array())
        } else {
            Quat::IDENTITY
        }
    }

    #[must_use]
    pub fn matrix(&self) -> Mat4 {
        self.affine().into()
    }
}

impl Default for Transform3d {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// A world-space affine transform maintained by the 3D spatial propagation pass.
/// The affine matrix retains shear introduced by scaled and rotated ancestors.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct GlobalTransform3d(pub(super) Affine3A);

impl GlobalTransform3d {
    pub const IDENTITY: Self = Self(Affine3A::IDENTITY);

    #[must_use]
    pub const fn affine(&self) -> Affine3A {
        self.0
    }

    #[must_use]
    pub fn matrix(&self) -> Mat4 {
        self.0.into()
    }

    #[must_use]
    pub fn translation(&self) -> Vec3 {
        self.0.translation.into()
    }
}

impl Default for GlobalTransform3d {
    fn default() -> Self {
        Self::IDENTITY
    }
}
