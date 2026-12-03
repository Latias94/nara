use bevy_ecs::component::Component;
use nara_core::{Affine3A, Mat3, Mat4, Quat, Vec3, Vec4};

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

    /// Builds a unit-scale pose with local `-Z` facing `target`, using `up` to set the roll.
    /// Returns `None` for non-finite inputs, a degenerate direction, or an invalid or nearly
    /// parallel up vector.
    #[must_use]
    pub fn looking_at(translation: Vec3, target: Vec3, up: Vec3) -> Option<Self> {
        if !translation.is_finite() || !target.is_finite() || !up.is_finite() {
            return None;
        }
        let direction = (target.as_dvec3() - translation.as_dvec3()).try_normalize()?;
        let up = up.as_dvec3().try_normalize()?;
        let right = direction.cross(up);
        if right.length_squared() <= f64::from(f32::EPSILON) {
            return None;
        }
        let right = right.normalize();
        let true_up = right.cross(direction);
        let basis = Mat3::from_cols(right.as_vec3(), true_up.as_vec3(), (-direction).as_vec3());
        Some(Self {
            translation,
            rotation: Quat::from_mat3(&basis).normalize(),
            ..Self::IDENTITY
        })
    }

    /// Decomposes a finite affine transform into translation, rotation, and signed scale.
    /// Returns `None` for shear or scale outside the finite `f32` range. Zero scale leaves the
    /// orientation around the corresponding collapsed axes underdetermined.
    #[must_use]
    pub fn try_from_affine(affine: Affine3A) -> Option<Self> {
        const TOLERANCE: f32 = 1e-4;
        if !affine.is_finite() {
            return None;
        }
        let matrix = Mat3::from(affine.matrix3);
        let axes = [matrix.x_axis, matrix.y_axis, matrix.z_axis].map(|axis| axis.as_dvec3());
        let lengths = axes.map(|axis| axis.length());
        let mut scale = Vec3::from_array(lengths.map(|length| length as f32));
        if !scale.is_finite() {
            return None;
        }
        let mut basis = axes.map(|axis| {
            axis.try_normalize()
                .map_or(Vec3::ZERO, |axis| axis.as_vec3())
        });
        let [x, y, z] = basis;
        if [x.dot(y), x.dot(z), y.dot(z)]
            .into_iter()
            .any(|dot| dot.abs() > TOLERANCE)
        {
            return None;
        }
        let collapsed = lengths.iter().filter(|&&length| length == 0.0).count();
        match collapsed {
            1 => {
                let axis = basis.iter().position(|&axis| axis == Vec3::ZERO)?;
                basis[axis] = basis[(axis + 1) % 3]
                    .cross(basis[(axis + 2) % 3])
                    .normalize();
            }
            2 => {
                let axis = basis.iter().position(|&axis| axis != Vec3::ZERO)?;
                let (next, last) = basis[axis].any_orthonormal_pair();
                basis[(axis + 1) % 3] = next;
                basis[(axis + 2) % 3] = last;
            }
            3 => basis = [Vec3::X, Vec3::Y, Vec3::Z],
            _ => {}
        }
        let [mut x, y, z] = basis;
        if x.cross(y).dot(z) < 0.0 {
            scale.x = -scale.x;
            x = -x;
        }
        let rotation = Quat::from_mat3(&Mat3::from_cols(x, y, z)).normalize();
        Some(Self {
            scale,
            rotation,
            translation: affine.translation.into(),
        })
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
#[component(summary_tick)]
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
