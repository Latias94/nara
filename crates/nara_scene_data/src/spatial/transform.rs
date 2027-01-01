use nara_core::{Affine3A, Mat3, Mat4, Quat, Vec2, Vec3, Vec4, try_decompose_affine_trs};
use nara_ecs::Component;

use super::InheritedVisibility;

#[cfg(feature = "schema")]
#[path = "transform_value.rs"]
mod schema_value;

/// Archetype partitioning hint for entities whose local transform rarely moves.
///
/// Keeping static entities in separate Bevy tables prevents dynamic sibling updates from
/// invalidating their table `summary_tick`. Local edits, ancestor movement, reparenting,
/// dynamic insertion/removal, and rollback restore all still propagate normally.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "schema",
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.StaticTransform",
        version = 1,
        default,
        authoring_initial,
        component_capabilities(scene, inspect, edit)
    )
)]
pub struct StaticTransform;

/// A local transform relative to its parent, or to world space on a root.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    feature = "schema",
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.Transform",
        validate = Self::validate,
        version = 1,
        default,
        authoring_initial,
        component_capabilities(scene, inspect, edit),
        field_capabilities(scene, inspect, edit)
    )
)]
#[component(summary_tick)]
#[require(GlobalTransform, InheritedVisibility)]
pub struct Transform {
    pub translation: Vec3,
    /// An orientation normalized when composing the transform. Zero represents identity.
    pub rotation: Quat,
    pub scale: Vec3,
}

fn sanitize_quat(rotation: Quat) -> Quat {
    if rotation.is_normalized() {
        return rotation;
    }
    let channels = Vec4::from(rotation);
    let maximum = channels.abs().max_element();
    if channels.is_finite() && maximum > 0.0 {
        Quat::from_array((channels / maximum).normalize().to_array())
    } else {
        Quat::IDENTITY
    }
}

#[cfg(feature = "schema")]
impl Transform {
    fn validate(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        if !self.translation.is_finite() || !self.rotation.is_finite() || !self.scale.is_finite() {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "translation",
                "finite translation, rotation and scale",
            ));
        }
        Ok(())
    }
}

impl Transform {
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
    pub const fn from_xy(x: f32, y: f32) -> Self {
        Self::from_xyz(x, y, 0.0)
    }

    #[must_use]
    pub const fn from_xyz(x: f32, y: f32, z: f32) -> Self {
        Self::from_translation(Vec3::new(x, y, z))
    }

    #[must_use]
    pub const fn from_rotation(rotation: Quat) -> Self {
        Self {
            rotation,
            ..Self::IDENTITY
        }
    }

    #[must_use]
    pub fn from_rotation_x(radians: f32) -> Self {
        Self::from_rotation(Quat::from_rotation_x(radians))
    }

    #[must_use]
    pub fn from_rotation_y(radians: f32) -> Self {
        Self::from_rotation(Quat::from_rotation_y(radians))
    }

    #[must_use]
    pub fn from_rotation_z(radians: f32) -> Self {
        Self::from_rotation(Quat::from_rotation_z(radians))
    }

    #[must_use]
    pub const fn from_scale(scale: Vec3) -> Self {
        Self {
            scale,
            ..Self::IDENTITY
        }
    }

    #[must_use]
    pub const fn from_scale_splat(scale: f32) -> Self {
        Self::from_scale(Vec3::splat(scale))
    }

    #[must_use]
    pub const fn with_translation(mut self, translation: Vec3) -> Self {
        self.translation = translation;
        self
    }

    #[must_use]
    pub const fn xy(&self) -> Vec2 {
        Vec2::new(self.translation.x, self.translation.y)
    }

    pub const fn set_xy(&mut self, xy: Vec2) {
        self.translation.x = xy.x;
        self.translation.y = xy.y;
    }

    #[must_use]
    pub const fn with_xy(mut self, x: f32, y: f32) -> Self {
        self.set_xy(Vec2::new(x, y));
        self
    }

    /// Replaces the full orientation with a rotation about Z.
    #[must_use]
    pub fn with_rotation_z(self, radians: f32) -> Self {
        self.with_rotation(Quat::from_rotation_z(radians))
    }

    /// Returns the principal angle of the oriented X axis projected onto XY.
    /// This projection has no round-trip guarantee. It discards tilt and complete turns.
    #[must_use]
    pub fn z_angle(&self) -> f32 {
        let axis = self.local_x().truncate();
        if axis.length_squared() <= f32::EPSILON.powi(2) {
            0.0
        } else if axis.y == 0.0 && axis.x < 0.0 {
            // Antipodal quaternions can project to opposite signed zeros.
            // Pick one half-turn before atan2 rounds the branch cut.
            std::f32::consts::PI
        } else {
            axis.y.atan2(axis.x)
        }
    }

    #[must_use]
    pub const fn with_rotation(mut self, rotation: Quat) -> Self {
        self.rotation = rotation;
        self
    }

    #[must_use]
    pub const fn with_scale(mut self, scale: Vec3) -> Self {
        self.scale = scale;
        self
    }

    #[must_use]
    pub const fn with_uniform_scale(self, scale: f32) -> Self {
        self.with_scale(Vec3::splat(scale))
    }

    /// Rotates local `-Z` toward `target`, preserving translation and scale. Uses a perpendicular
    /// reference axis when `up` is invalid or nearly parallel. Coincident or nonfinite positions
    /// retain the current rotation.
    #[must_use]
    pub fn looking_at(self, target: Vec3, up: Vec3) -> Self {
        self.with_looking_to(target - self.translation, up)
    }

    /// Rotates local `-Z` along `direction`, preserving translation and scale. Uses a
    /// perpendicular reference axis when `up` is invalid or nearly parallel. A zero or
    /// nonfinite direction retains the current rotation.
    #[must_use]
    pub fn with_looking_to(self, direction: Vec3, up: Vec3) -> Self {
        self.try_looking_to(direction, up).unwrap_or_else(|| {
            let fallback = if direction.x.abs() <= direction.y.abs()
                && direction.x.abs() <= direction.z.abs()
            {
                Vec3::X
            } else if direction.y.abs() <= direction.z.abs() {
                Vec3::Y
            } else {
                Vec3::Z
            };
            self.try_looking_to(direction, fallback).unwrap_or(self)
        })
    }

    /// Rotates local `-Z` toward `target`, returning `None` for a degenerate direction or up axis.
    #[must_use]
    pub fn try_looking_at(self, target: Vec3, up: Vec3) -> Option<Self> {
        self.try_looking_to(target - self.translation, up)
    }

    /// Rotates local `-Z` along `direction`, returning `None` for a degenerate direction or up axis.
    #[must_use]
    pub fn try_looking_to(mut self, direction: Vec3, up: Vec3) -> Option<Self> {
        self.look_to(direction, up).then_some(self)
    }

    /// Builds a unit-scale pose with local `-Z` aligned to `direction`, using `up` to set roll.
    #[must_use]
    pub fn from_looking_to(translation: Vec3, direction: Vec3, up: Vec3) -> Option<Self> {
        if !translation.is_finite() || !direction.is_finite() || !up.is_finite() {
            return None;
        }
        let direction = direction.as_dvec3().try_normalize()?;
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

    /// Rotates this transform in place so local `-Z` faces `target`. Returns `false` if inputs are
    /// degenerate or nearly parallel to `up`.
    pub fn look_at(&mut self, target: Vec3, up: Vec3) -> bool {
        self.look_to(target - self.translation, up)
    }

    /// Rotates this transform in place so local `-Z` points along `direction`.
    pub fn look_to(&mut self, direction: Vec3, up: Vec3) -> bool {
        let Some(oriented) = Self::from_looking_to(self.translation, direction, up) else {
            return false;
        };
        self.rotation = oriented.rotation;
        true
    }

    #[must_use]
    pub fn local_x(&self) -> Vec3 {
        self.orientation() * Vec3::X
    }

    #[must_use]
    pub fn local_y(&self) -> Vec3 {
        self.orientation() * Vec3::Y
    }

    #[must_use]
    pub fn local_z(&self) -> Vec3 {
        self.orientation() * Vec3::Z
    }

    #[must_use]
    pub fn right(&self) -> Vec3 {
        self.local_x()
    }

    #[must_use]
    pub fn left(&self) -> Vec3 {
        -self.local_x()
    }

    #[must_use]
    pub fn up(&self) -> Vec3 {
        self.local_y()
    }

    #[must_use]
    pub fn down(&self) -> Vec3 {
        -self.local_y()
    }

    #[must_use]
    pub fn back(&self) -> Vec3 {
        self.local_z()
    }

    #[must_use]
    pub fn forward(&self) -> Vec3 {
        -self.local_z()
    }

    /// Applies an extrinsic rotation around world axes.
    pub fn rotate(&mut self, rotation: Quat) {
        self.rotation = (sanitize_quat(rotation) * self.orientation()).normalize();
    }

    pub fn rotate_x(&mut self, angle: f32) {
        self.rotate(Quat::from_rotation_x(angle));
    }

    pub fn rotate_y(&mut self, angle: f32) {
        self.rotate(Quat::from_rotation_y(angle));
    }

    pub fn rotate_z(&mut self, angle: f32) {
        self.rotate(Quat::from_rotation_z(angle));
    }

    /// Applies an intrinsic rotation around this transform's local axes.
    pub fn rotate_local(&mut self, rotation: Quat) {
        self.rotation = (self.orientation() * sanitize_quat(rotation)).normalize();
    }

    pub fn rotate_local_x(&mut self, angle: f32) {
        self.rotate_local(Quat::from_rotation_x(angle));
    }

    pub fn rotate_local_y(&mut self, angle: f32) {
        self.rotate_local(Quat::from_rotation_y(angle));
    }

    pub fn rotate_local_z(&mut self, angle: f32) {
        self.rotate_local(Quat::from_rotation_z(angle));
    }

    /// Rotates both position and orientation around an external pivot `point`.
    pub fn rotate_around(&mut self, point: Vec3, rotation: Quat) {
        self.translation = point + sanitize_quat(rotation) * (self.translation - point);
        self.rotate(rotation);
    }

    /// Orbits position around `point` without changing orientation.
    pub fn translate_around(&mut self, point: Vec3, rotation: Quat) {
        self.translation = point + sanitize_quat(rotation) * (self.translation - point);
    }

    #[must_use]
    pub fn transform_point(&self, point: Vec3) -> Vec3 {
        self.translation + self.orientation() * (self.scale * point)
    }

    /// Combines local TRS values. Compose their affines to preserve any resulting shear.
    #[must_use]
    pub fn mul_transform(&self, rhs: Self) -> Self {
        let translation = self.transform_point(rhs.translation);
        let rotation = (self.orientation() * rhs.orientation()).normalize();
        let scale = self.scale * rhs.scale;
        Self {
            translation,
            rotation,
            scale,
        }
    }

    /// Decomposes a finite affine transform into translation, rotation, and signed scale.
    /// Returns `None` for shear or scale outside the finite `f32` range. Zero scale leaves the
    /// orientation around the corresponding collapsed axes underdetermined.
    #[must_use]
    pub fn try_from_affine(affine: Affine3A) -> Option<Self> {
        let (scale, rotation, translation) = try_decompose_affine_trs(affine)?;
        Some(Self {
            scale,
            rotation,
            translation,
        })
    }

    #[must_use]
    pub fn affine(&self) -> Affine3A {
        Affine3A::from_scale_rotation_translation(self.scale, self.orientation(), self.translation)
    }

    /// The unit rotation used by spatial propagation. An invalid orientation maps to identity.
    #[must_use]
    pub fn orientation(&self) -> Quat {
        sanitize_quat(self.rotation)
    }

    #[must_use]
    pub fn matrix(&self) -> Mat4 {
        self.affine().into()
    }
}

impl Default for Transform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// A world-space affine transform maintained by spatial propagation.
/// The affine matrix retains shear introduced by scaled and rotated ancestors.
/// Direction methods follow the affine axes, including reflections, with canonical unit axes
/// as fallbacks for collapsed or invalid directions.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[component(summary_tick)]
pub struct GlobalTransform(pub(super) Affine3A);

impl GlobalTransform {
    pub const IDENTITY: Self = Self(Affine3A::IDENTITY);

    #[must_use]
    pub fn from_transform(transform: Transform) -> Self {
        Self(transform.affine())
    }

    #[must_use]
    pub const fn from_affine(affine: Affine3A) -> Self {
        Self(affine)
    }

    /// Returns the XY origin, projected basis columns, and their signed determinant.
    #[must_use]
    pub fn affine_2d_axes(&self) -> (Vec2, Vec2, Vec2, f32) {
        let x = Vec3::from(self.0.matrix3.x_axis).truncate();
        let y = Vec3::from(self.0.matrix3.y_axis).truncate();
        (self.translation().truncate(), x, y, x.perp_dot(y))
    }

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

    #[must_use]
    pub fn to_scale_rotation_translation(&self) -> Option<(Vec3, Quat, Vec3)> {
        try_decompose_affine_trs(self.0)
    }

    #[must_use]
    pub fn to_transform(&self) -> Option<Transform> {
        Transform::try_from_affine(self.0)
    }

    /// World-space orientation, or [`Quat::IDENTITY`] if the affine matrix is sheared or singular.
    #[must_use]
    pub fn rotation(&self) -> Quat {
        try_decompose_affine_trs(self.0)
            .map(|(_, rotation, _)| rotation)
            .unwrap_or(Quat::IDENTITY)
    }

    /// World-space scale, falling back to axis column lengths if sheared.
    #[must_use]
    pub fn scale(&self) -> Vec3 {
        try_decompose_affine_trs(self.0)
            .map(|(scale, _, _)| scale)
            .unwrap_or_else(|| {
                Vec3::new(
                    self.0.matrix3.x_axis.length(),
                    self.0.matrix3.y_axis.length(),
                    self.0.matrix3.z_axis.length(),
                )
            })
    }

    #[must_use]
    pub fn right(&self) -> Vec3 {
        axis_direction(self.0.matrix3.x_axis.into(), Vec3::X)
    }

    #[must_use]
    pub fn left(&self) -> Vec3 {
        -self.right()
    }

    #[must_use]
    pub fn up(&self) -> Vec3 {
        axis_direction(self.0.matrix3.y_axis.into(), Vec3::Y)
    }

    #[must_use]
    pub fn down(&self) -> Vec3 {
        -self.up()
    }

    #[must_use]
    pub fn back(&self) -> Vec3 {
        axis_direction(self.0.matrix3.z_axis.into(), Vec3::Z)
    }

    #[must_use]
    pub fn forward(&self) -> Vec3 {
        -self.back()
    }

    #[must_use]
    pub fn transform_point(&self, point: Vec3) -> Vec3 {
        self.0.transform_point3(point)
    }
}

fn axis_direction(axis: Vec3, fallback: Vec3) -> Vec3 {
    let len_sq = axis.length_squared();
    if len_sq.is_normal() {
        axis * len_sq.sqrt().recip()
    } else {
        axis.as_dvec3()
            .try_normalize()
            .map_or(fallback, |direction| direction.as_vec3())
    }
}

impl Default for GlobalTransform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl From<Transform> for GlobalTransform {
    fn from(transform: Transform) -> Self {
        Self::from_transform(transform)
    }
}

impl From<GlobalTransform> for Affine3A {
    fn from(transform: GlobalTransform) -> Self {
        transform.0
    }
}

impl From<&GlobalTransform> for Affine3A {
    fn from(transform: &GlobalTransform) -> Self {
        transform.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antipodal_half_turns_have_one_planar_angle() {
        let rotation = Quat::from_xyzw(0.0, -0.0, -1.0, 0.0);
        for q in [rotation, -rotation] {
            assert_eq!(Transform::from_rotation(q).z_angle(), std::f32::consts::PI);
        }
    }

    #[test]
    fn global_directions_follow_rotated_and_reflected_axes() {
        let local = Transform::from_rotation_y(0.7).with_translation(Vec3::ONE);
        for scale in [
            Vec3::ONE,
            Vec3::new(2.0, 0.5, 3.0),
            Vec3::new(-2.0, 0.5, 3.0),
            Vec3::new(2.0, -0.5, -3.0),
            Vec3::new(1e30, 1e-30, 1.0),
        ] {
            let global = GlobalTransform::from(local.with_scale(scale));
            assert!(
                global
                    .right()
                    .abs_diff_eq(local.right() * scale.x.signum(), 1e-6)
            );
            assert!(global.up().abs_diff_eq(local.up() * scale.y.signum(), 1e-6));
            assert!(
                global
                    .forward()
                    .abs_diff_eq(local.forward() * scale.z.signum(), 1e-6)
            );
            assert_eq!(global.left(), -global.right());
            assert_eq!(global.down(), -global.up());
            assert_eq!(global.back(), -global.forward());
        }
    }

    #[test]
    fn global_axis_with_subnormal_squared_length_is_normalized() {
        let global = GlobalTransform::from(Transform::from_scale(Vec3::new(3e-23, 1.0, 1.0)));
        assert!((global.right().length() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn global_directions_fall_back_for_collapsed_axes() {
        let local = Transform::from_rotation_y(0.7);
        let global = GlobalTransform::from(local.with_uniform_scale(0.0));
        assert_eq!(global.right(), Vec3::X);
        assert_eq!(global.left(), Vec3::NEG_X);
        assert_eq!(global.up(), Vec3::Y);
        assert_eq!(global.down(), Vec3::NEG_Y);
        assert_eq!(global.back(), Vec3::Z);
        assert_eq!(global.forward(), Vec3::NEG_Z);

        let global = GlobalTransform::from(local.with_scale(Vec3::new(0.0, 2.0, 3.0)));
        assert_eq!(global.right(), Vec3::X);
        assert!(global.forward().abs_diff_eq(local.forward(), 1e-6));
    }

    #[test]
    fn from_looking_to_matches_fluent_rotation_and_preserves_position() {
        let position = Vec3::new(1.0, 2.0, 3.0);
        let local = Transform::from_looking_to(position, Vec3::X, Vec3::Y).unwrap();
        assert_eq!(
            Transform::from_translation(position).try_looking_to(Vec3::X, Vec3::Y),
            Some(local)
        );
        assert!(local.forward().abs_diff_eq(Vec3::X, 1e-6));
        assert_eq!(
            Transform::from_scale_splat(2.0),
            Transform::IDENTITY.with_uniform_scale(2.0)
        );
    }

    #[test]
    fn fluent_look_preserves_translation_and_scale() {
        let original = Transform::from_xyz(2.0, 1.0, 3.0).with_scale(Vec3::new(2.0, 0.5, -3.0));
        let target = original.translation + Vec3::X;
        let oriented = original.try_looking_at(target, Vec3::Y).unwrap();
        assert_eq!(oriented.translation, original.translation);
        assert_eq!(oriented.scale, original.scale);
        assert!(oriented.forward().abs_diff_eq(Vec3::X, 1e-6));
        assert_eq!(original.looking_at(target, Vec3::Y), oriented);
        assert_eq!(original.try_looking_to(Vec3::X, Vec3::Y), Some(oriented));
        assert_eq!(original.with_looking_to(Vec3::X, Vec3::Y), oriented);
    }

    #[test]
    fn fluent_look_preserves_the_previous_pose_for_invalid_inputs() {
        let original =
            Transform::from_rotation(Quat::from_rotation_z(0.5)).with_translation(Vec3::X);
        for target in [original.translation, Vec3::NAN] {
            assert_eq!(original.try_looking_at(target, Vec3::Y), None);
            assert_eq!(original.looking_at(target, Vec3::Y), original);
        }
        let vertical = original.translation + Vec3::Y;
        assert_eq!(original.try_looking_at(vertical, Vec3::Y), None);
        let fallback = original.looking_at(vertical, Vec3::Y);
        assert!(fallback.forward().abs_diff_eq(Vec3::Y, 1e-6));
        assert_eq!(fallback.translation, original.translation);
        assert_eq!(fallback.scale, original.scale);
        assert_eq!(original.try_looking_to(Vec3::Y, Vec3::Y), None);
        assert_eq!(original.with_looking_to(Vec3::Y, Vec3::Y), fallback);
        for direction in [Vec3::ZERO, Vec3::NAN] {
            assert_eq!(original.try_looking_to(direction, Vec3::Y), None);
            assert_eq!(original.with_looking_to(direction, Vec3::Y), original);
        }
    }
}

#[test]
fn rotation_inputs_are_normalized_before_use() {
    for (input, expected) in [
        (Quat::from_array([0.; 4]), Quat::IDENTITY),
        (
            Quat::from_array([0., 0., 8., 8.]),
            Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
        ),
        (Quat::from_array([f32::NAN; 4]), Quat::IDENTITY),
    ] {
        let mut t = Transform::from_xyz(1., 0., 0.);
        t.rotate_around(Vec3::ZERO, input);
        assert!(t.translation.abs_diff_eq(expected * Vec3::X, 1e-6));
        t.rotate_local(input);
        assert!(t.rotation.abs_diff_eq(expected * expected, 1e-6));
    }
}
