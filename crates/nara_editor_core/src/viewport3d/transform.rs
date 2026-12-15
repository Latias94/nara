use super::{Gizmo3d, GizmoDelta3d};
use crate::{DocumentWorkspace, viewport_common::GestureTarget};
use crate::{
    EditorSession,
    viewport_common::{GizmoSession, GizmoTransformError},
};
use nara_core::DocumentId;
use nara_core::{Affine3A, EntityUuid, Mat3, Quat, Vec3};
use nara_dev_protocol::gizmo::GizmoMode3d;
use nara_scene::spatial::Transform3d;
use std::f64::consts::TAU;

/// The selection and authored transforms held by one active editor gesture.
#[derive(Debug)]
#[must_use = "commit or cancel the selection gesture"]
pub struct GizmoSelection3d {
    gizmo: Gizmo3d,
    gesture: GizmoSession<Transform3d, Affine3A>,
}

impl GizmoSelection3d {
    /// Starts a gesture on the selected hierarchy roots. Selected descendants follow their
    /// edited ancestor once. `parent_world` looks up the captured world affine of each root's
    /// immediate parent by that parent's UUID, including transform pass-through nodes.
    /// Parent affines from a runtime scene can be read with `GlobalTransform3d::affine`.
    /// An empty selection returns `None` and leaves the session idle.
    pub fn begin(
        session: &mut EditorSession,
        gizmo: Gizmo3d,
        parent_world: impl Fn(EntityUuid) -> Option<Affine3A>,
    ) -> Result<Option<Self>, GizmoTransformError> {
        Ok(
            GizmoSession::begin(session, parent_world, finite_transform, invertible_parent)?
                .map(|gesture| Self { gizmo, gesture }),
        )
    }

    pub fn begin_in_workspace(
        documents: &mut DocumentWorkspace,
        id: DocumentId,
        gizmo: Gizmo3d,
        parent_world: impl Fn(EntityUuid) -> Option<Affine3A>,
    ) -> Result<Option<Self>, GizmoTransformError> {
        Ok(GizmoSession::begin(
            &mut (documents, id),
            parent_world,
            finite_transform,
            invertible_parent,
        )?
        .map(|gesture| Self { gizmo, gesture }))
    }

    pub fn apply_in_workspace(
        &mut self,
        documents: &mut DocumentWorkspace,
        id: DocumentId,
        delta: GizmoDelta3d,
    ) -> Result<bool, GizmoTransformError> {
        self.sample(&mut (documents, id), delta)
    }

    pub fn finish_in_workspace(
        self,
        documents: &mut DocumentWorkspace,
        id: DocumentId,
        commit: bool,
    ) -> Result<bool, GizmoTransformError> {
        Ok(self.gesture.finish_in_workspace(documents, id, commit)?)
    }

    #[must_use]
    pub const fn gizmo(&self) -> Gizmo3d {
        self.gizmo
    }

    /// Applies a cumulative delta against the press snapshot. The captured inverse parent
    /// affine maps world motion to each local translation. Rotation and scale work about the
    /// shared pivot. Local scaling about a single origin preserves the exact authored pose.
    /// Axis scales that require a sheared local pose are rejected. For rotations the fit keeps the
    /// first transformed axis and the perpendicular components of the others in X, Y, Z order.
    /// Axes with zero authored scale are considered last. The fit preserves the translation
    /// and the starting scale signs, and stores the representable rotation and diagonal scale.
    pub fn apply(
        &mut self,
        session: &mut EditorSession,
        delta: GizmoDelta3d,
    ) -> Result<bool, GizmoTransformError> {
        self.sample(session, delta)
    }
    fn sample(
        &mut self,
        session: &mut impl GestureTarget,
        delta: GizmoDelta3d,
    ) -> Result<bool, GizmoTransformError> {
        let identity = Mat3::IDENTITY.as_dmat3();
        let mut linear = identity;
        let mut movement = Vec3::ZERO.as_dvec3();
        let mut uniform_scale = Some(1.0_f64);
        match (self.gizmo.mode(), delta) {
            (GizmoMode3d::Translate, GizmoDelta3d::Translation(offset)) if offset.is_finite() => {
                movement = offset.as_dvec3();
            }
            (GizmoMode3d::Rotate, GizmoDelta3d::Rotation { axis, radians })
                if radians.is_finite() =>
            {
                let axis = axis
                    .as_dvec3()
                    .try_normalize()
                    .ok_or(GizmoTransformError::InvalidDelta)?;
                let radians = radians % TAU;
                if radians != 0.0 {
                    let (sin, cos) = radians.sin_cos();
                    for vector in [&mut linear.x_axis, &mut linear.y_axis, &mut linear.z_axis] {
                        *vector = *vector * cos
                            + axis.cross(*vector) * sin
                            + axis * (axis.dot(*vector) * (1.0 - cos));
                    }
                    uniform_scale = None;
                }
            }
            (GizmoMode3d::Scale, GizmoDelta3d::Scale(factors))
                if factors.is_finite() && factors.cmpgt(Vec3::ZERO).all() =>
            {
                let factors = factors.as_dvec3();
                if factors.x == factors.y && factors.y == factors.z {
                    linear *= factors.x;
                    uniform_scale = Some(factors.x);
                } else {
                    let basis = self.gizmo.rotation().as_dquat().normalize();
                    let inverse = basis.conjugate();
                    for vector in [&mut linear.x_axis, &mut linear.y_axis, &mut linear.z_axis] {
                        *vector = basis * ((inverse * *vector) * factors);
                    }
                    uniform_scale = None;
                }
            }
            _ => return Err(GizmoTransformError::InvalidDelta),
        }
        let local_scale = match delta {
            GizmoDelta3d::Scale(factors)
                if self.gizmo.space() == super::GizmoSpace::Local
                    && self.gesture.single_target() =>
            {
                Some(factors)
            }
            _ => None,
        };
        let linear_delta = linear - identity;
        let pivot = self.gizmo.pivot().as_dvec3();
        self.gesture
            .apply(session, |entity, original, parent_world| {
                if let Some(factors) = local_scale {
                    let origin = Vec3::from((parent_world * original.affine()).translation);
                    if origin == self.gizmo.pivot() {
                        let scale = original.scale * factors;
                        if !scale.is_finite()
                            || (original.scale.cmpne(Vec3::ZERO) & scale.cmpeq(Vec3::ZERO)).any()
                        {
                            return Err(GizmoTransformError::InvalidTransform(entity));
                        }
                        return Ok(Transform3d { scale, ..original });
                    }
                    if uniform_scale.is_none()
                        && Transform3d::try_from_affine(parent_world * original.affine()).is_none()
                    {
                        return Err(GizmoTransformError::InvalidTransform(entity));
                    }
                }
                let parent = parent_world.as_daffine3();
                let inverse_parent = parent.matrix3.inverse();
                let local_origin = original.translation.as_dvec3();
                let offset = parent.matrix3 * local_origin + (parent.translation - pivot);
                let local_movement = inverse_parent * (movement + linear_delta * offset);
                let mut transform = Transform3d {
                    translation: (local_origin + local_movement).as_vec3(),
                    ..original
                };
                let invalid = || GizmoTransformError::InvalidTransform(entity);
                if let Some(factor) = uniform_scale {
                    transform.scale = (original.scale.as_dvec3() * factor).as_vec3();
                } else {
                    let axes = inverse_parent * linear * parent.matrix3;
                    let original_orientation = original.orientation();
                    let orientation = original_orientation.as_dquat().normalize();
                    let basis = [identity.x_axis, identity.y_axis, identity.z_axis]
                        .map(|axis| axes * (orientation * axis));
                    if self.gizmo.mode() == GizmoMode3d::Scale {
                        for (a, b) in [(0, 1), (1, 2), (2, 0)] {
                            if original.scale[a] != 0.
                                && original.scale[b] != 0.
                                && basis[a].dot(basis[b]).abs()
                                    > 1e-6 * basis[a].length() * basis[b].length()
                            {
                                return Err(invalid());
                            }
                        }
                    }
                    let mut order = [0, 1, 2];
                    order.sort_by_key(|&axis| original.scale[axis] == 0.0);
                    let [first, second, third] = order;
                    let first_axis = basis[first].try_normalize().ok_or_else(invalid)?;
                    let cross = first_axis
                        .cross(basis[second])
                        .try_normalize()
                        .ok_or_else(invalid)?;
                    let handedness = if (first + 1) % 3 == second { 1.0 } else { -1.0 };
                    let mut rotation = basis;
                    rotation[first] = first_axis;
                    rotation[third] = cross * handedness;
                    rotation[second] = cross.cross(first_axis);
                    let mut scale = original.scale.as_dvec3();
                    for (index, (axis, transformed)) in rotation.into_iter().zip(basis).enumerate()
                    {
                        let factor = axis.dot(transformed);
                        if !factor.is_finite() || factor <= 0.0 {
                            return Err(invalid());
                        }
                        scale[index] *= factor;
                    }
                    let [x, y, z] = rotation.map(|axis| axis.as_vec3());
                    transform.rotation = Quat::from_mat3(&Mat3::from_cols(x, y, z)).normalize();
                    if transform.rotation.dot(original_orientation) < 0.0 {
                        transform.rotation = -transform.rotation;
                    }
                    transform.scale = scale.as_vec3();
                }
                if !finite_transform(transform)
                    || (original.scale.cmpne(Vec3::ZERO) & transform.scale.cmpeq(Vec3::ZERO)).any()
                {
                    return Err(invalid());
                }
                Ok(transform)
            })
    }

    /// Publish at most one undo entry, restoring original records on a net-zero drag.
    pub fn commit(self, session: &mut EditorSession) -> bool {
        self.gesture.commit(session)
    }

    pub fn cancel(self, session: &mut EditorSession) -> bool {
        self.gesture.cancel(session)
    }
}

fn finite_transform(transform: Transform3d) -> bool {
    transform.translation.is_finite()
        && transform.rotation.is_finite()
        && transform.scale.is_finite()
}

fn invertible_parent(parent: Affine3A) -> bool {
    if !parent.is_finite() {
        return false;
    }
    let basis = parent.as_daffine3().matrix3;
    let scale = basis.x_axis.length() * basis.y_axis.length() * basis.z_axis.length();
    basis.determinant().abs() > scale * 1e-12
}
