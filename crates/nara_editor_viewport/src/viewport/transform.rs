use super::{Gizmo2D, GizmoDelta2D, project_affine_xy};
use crate::viewport_common::{
    GestureTarget, GizmoSession, GizmoTransformError, impl_gizmo_selection,
};
use nara_core::{Affine2, Affine3A, Vec2, Vec3};
use nara_scene::spatial::Transform;

/// The selection and authored transforms held by one active editor gesture.
#[derive(Debug)]
#[must_use = "commit or cancel the selection gesture"]
pub struct GizmoSelection2D {
    gizmo: Gizmo2D,
    gesture: GizmoSession<Transform, Affine3A>,
}

impl_gizmo_selection!(
    GizmoSelection2D,
    Gizmo2D,
    GizmoDelta2D,
    Affine3A,
    finite_transform,
    invertible_parent
);

impl GizmoSelection2D {
    fn sample(
        &mut self,
        session: &mut impl GestureTarget,
        delta: GizmoDelta2D,
    ) -> Result<bool, GizmoTransformError> {
        match delta {
            GizmoDelta2D::Translation(v) if v.is_finite() => {}
            GizmoDelta2D::Rotation(a) if a.is_finite() => {}
            GizmoDelta2D::Scale(v) if v.is_finite() && v.cmpgt(Vec2::ZERO).all() => {}
            _ => return Err(GizmoTransformError::InvalidDelta),
        }
        let axes_change = match delta {
            GizmoDelta2D::Rotation(angle) if angle % std::f32::consts::TAU != 0.0 => {
                Some(Affine2::from_angle(angle))
            }
            GizmoDelta2D::Scale(factors) if factors != Vec2::ONE => {
                let basis = Affine2::from_angle(self.gizmo.angle());
                Some(basis * Affine2::from_scale(factors) * basis.inverse())
            }
            _ => None,
        };
        self.gesture
            .apply(session, |entity, original, parent_world| {
                let parent = project_affine_xy(parent_world);
                let local = parent.inverse();
                let mut transform = original;
                if let GizmoDelta2D::Translation(movement) = delta {
                    transform.set_xy(original.xy() + local.transform_vector2(movement));
                }
                if let Some(axes_change) = axes_change {
                    // The world origin includes the parent's contribution from the child's local Z.
                    let origin = parent_world
                        .transform_point3(original.translation)
                        .truncate();
                    let offset = origin - self.gizmo.pivot().0;
                    if matches!(delta, GizmoDelta2D::Scale(_)) {
                        // Project after composition so tilted axes include the parent's Z column.
                        let world = project_affine_xy(parent_world * original.affine());
                        for (axis, scale) in [
                            (world.matrix2.x_axis, &mut transform.scale.x),
                            (world.matrix2.y_axis, &mut transform.scale.y),
                        ] {
                            let target = axes_change.transform_vector2(axis).as_dvec2();
                            let axis = axis.as_dvec2();
                            let ratio = axis.dot(target) / axis.length_squared();
                            if !ratio.is_finite() || ratio <= 0.0 {
                                return Err(GizmoTransformError::InvalidTransform(entity));
                            }
                            *scale *= ratio as f32;
                        }
                    } else {
                        let orientation = original.orientation();
                        let basis = Transform::from_rotation(orientation).affine();
                        let projected = project_affine_xy(basis);
                        let world = project_affine_xy(parent_world * basis);
                        let [original_x, original_y] = [
                            projected.matrix2.x_axis.as_dvec2(),
                            projected.matrix2.y_axis.as_dvec2(),
                        ];
                        // Map projected axis displacements back to the local plane with fixed Z.
                        let [x, y] = [
                            (original_x, world.matrix2.x_axis),
                            (original_y, world.matrix2.y_axis),
                        ]
                        .map(|(original, axis)| {
                            original
                                + local
                                    .transform_vector2(axes_change.transform_vector2(axis) - axis)
                                    .as_dvec2()
                        });
                        let x_axis = x
                            .try_normalize()
                            .ok_or(GizmoTransformError::InvalidTransform(entity))?;
                        let area = original_x.perp_dot(original_y);
                        if area == 0.0 {
                            return Err(GizmoTransformError::InvalidTransform(entity));
                        }
                        // A local Z rotation keeps the tilt. Fit XY scale using the signed area.
                        let angle = original_x.perp_dot(x_axis).atan2(original_x.dot(x_axis));
                        transform.rotate_z(angle as f32);
                        let original_x_length = original_x.length();
                        transform.scale.x =
                            (f64::from(original.scale.x) * x.length() / original_x_length) as f32;
                        transform.scale.y =
                            (f64::from(original.scale.y) * x_axis.perp_dot(y) * original_x_length
                                / area) as f32;
                    }
                    let movement = axes_change.transform_vector2(offset) - offset;
                    transform.set_xy(original.xy() + local.transform_vector2(movement));
                    if matches!(delta, GizmoDelta2D::Scale(_)) {
                        let before = project_affine_xy(parent_world * original.affine());
                        let after = project_affine_xy(parent_world * transform.affine());
                        let expected = axes_change.matrix2 * before.matrix2;
                        let matches_axis = |a: Vec2, b: Vec2| {
                            a.is_finite()
                                && b.is_finite()
                                && a.abs_diff_eq(b, 2e-5 * b.abs().max_element())
                        };
                        if !matches_axis(after.matrix2.x_axis, expected.x_axis)
                            || !matches_axis(after.matrix2.y_axis, expected.y_axis)
                            || !after.translation.abs_diff_eq(origin + movement, 1e-3)
                        {
                            return Err(GizmoTransformError::InvalidTransform(entity));
                        }
                    }
                }
                if !finite_transform(transform)
                    || (original.scale.cmpne(Vec3::ZERO) & transform.scale.cmpeq(Vec3::ZERO)).any()
                {
                    return Err(GizmoTransformError::InvalidTransform(entity));
                }
                Ok(transform)
            })
    }
}

fn finite_transform(transform: Transform) -> bool {
    transform.translation.is_finite()
        && transform.rotation.is_finite()
        && transform.scale.is_finite()
}

fn invertible_parent(parent: Affine3A) -> bool {
    let projected = project_affine_xy(parent);
    let determinant = projected.matrix2.determinant();
    parent.is_finite()
        && determinant.is_finite()
        && determinant != 0.0
        && projected.inverse().is_finite()
}
