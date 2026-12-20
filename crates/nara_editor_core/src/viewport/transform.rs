use super::{Gizmo2D, GizmoDelta2D};
use crate::viewport_common::{
    GestureTarget, GizmoSession, GizmoTransformError, impl_gizmo_selection,
};
use nara_core::{Affine2, Vec2};
use nara_scene::spatial::Transform2d;

/// The selection and authored transforms held by one active editor gesture.
#[derive(Debug)]
#[must_use = "commit or cancel the selection gesture"]
pub struct GizmoSelection2D {
    gizmo: Gizmo2D,
    gesture: GizmoSession<Transform2d, Affine2>,
}

impl_gizmo_selection!(
    GizmoSelection2D,
    Gizmo2D,
    GizmoDelta2D,
    Affine2,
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
        self.gesture.apply(session, |entity, original, parent| {
            let local = parent.inverse();
            let mut transform = original;
            if let GizmoDelta2D::Translation(movement) = delta {
                transform.translation += local.transform_vector2(movement);
            }
            if let Some(axes_change) = axes_change {
                let axis = Vec2::from_angle(original.rotation);
                let offset = parent.transform_point2(original.translation) - self.gizmo.pivot().0;
                let [x, y] = [axis, axis.perp()].map(|axis| {
                    let axis = parent.transform_vector2(axis);
                    local
                        .transform_vector2(axes_change.transform_vector2(axis))
                        .as_dvec2()
                });
                let x_length = x.length();
                let x_axis = x / x_length;
                transform.rotation = x_axis.y.atan2(x_axis.x) as f32;
                transform.scale = Vec2::new(
                    (f64::from(original.scale.x) * x_length) as f32,
                    (f64::from(original.scale.y) * x_axis.perp_dot(y)) as f32,
                );
                let movement = axes_change.transform_vector2(offset) - offset;
                transform.translation += local.transform_vector2(movement);
            }
            if !finite_transform(transform)
                || (original.scale.cmpne(Vec2::ZERO) & transform.scale.cmpeq(Vec2::ZERO)).any()
            {
                return Err(GizmoTransformError::InvalidTransform(entity));
            }
            Ok(transform)
        })
    }
}

fn finite_transform(t: Transform2d) -> bool {
    t.translation.is_finite() && t.rotation.is_finite() && t.scale.is_finite() && t.z.is_finite()
}

fn invertible_parent(a: Affine2) -> bool {
    a.is_finite()
        && a.matrix2.determinant().is_finite()
        && a.matrix2.determinant() != 0.0
        && a.inverse().is_finite()
}
