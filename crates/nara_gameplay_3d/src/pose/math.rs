use nara_core::{Affine3A, Mat3, Quat, Vec3, try_decompose_affine_trs};
use nara_scene::spatial::Transform3d;

pub(super) fn invertible(affine: Affine3A) -> bool {
    affine.is_finite() && affine.as_daffine3().matrix3.determinant() != 0.0
}

/// Upper bound on the stretch of a unit vector from the largest absolute row sum of AᵀA.
pub(super) fn maximum_stretch(axes: Mat3) -> f64 {
    let axes = axes.as_dmat3();
    let gram = axes.transpose() * axes;
    [gram.x_axis, gram.y_axis, gram.z_axis]
        .into_iter()
        .map(|column| column.abs().element_sum())
        .fold(0.0_f64, f64::max)
        .sqrt()
}

/// A proper rotation from an affine basis, including the shear produced by scaled ancestors.
/// Orthogonalize X then Y, using the same signed-X convention as the scene TRS decomposition.
pub(super) fn rotation(affine: Affine3A) -> Option<Quat> {
    if let Some((_, rotation, _)) = try_decompose_affine_trs(affine) {
        return Some(rotation);
    }
    if !invertible(affine) {
        return None;
    }
    let basis = affine.as_daffine3().matrix3;
    let mut x = basis.x_axis.try_normalize()?;
    if basis.determinant() < 0.0 {
        x = -x;
    }
    let y = (basis.y_axis - x * x.dot(basis.y_axis)).try_normalize()?;
    let z = x.cross(y);
    Some(Quat::from_mat3(&Mat3::from_cols(x.as_vec3(), y.as_vec3(), z.as_vec3())).normalize())
}

/// Preserve translation exactly. The local transform component stores TRS, so a sheared local
/// socket matrix must be projected onto an orthonormal rotation and signed axis scales.
pub(super) fn local_transform(affine: Affine3A) -> Option<Transform3d> {
    if let Some(transform) = Transform3d::try_from_affine(affine) {
        return Some(transform);
    }
    let rotation = rotation(affine)?;
    let basis = Mat3::from_quat(rotation).as_dmat3();
    let matrix = affine.as_daffine3().matrix3;
    let scale = Vec3::new(
        basis.x_axis.dot(matrix.x_axis) as f32,
        basis.y_axis.dot(matrix.y_axis) as f32,
        basis.z_axis.dot(matrix.z_axis) as f32,
    );
    let transform = Transform3d {
        translation: affine.translation.into(),
        rotation,
        scale,
    };
    transform.affine().is_finite().then_some(transform)
}

pub(super) fn blend(from: Quat, to: Quat, weight: f32) -> Quat {
    from.as_dquat()
        .normalize()
        .slerp(to.as_dquat().normalize(), f64::from(weight))
        .normalize()
        .as_quat()
}

/// Shortest swing with a deterministic antiparallel axis. When a pair of transverse axes is
/// supplied, also twist around the destination to align the two bend frames.
pub(super) fn swing_twist(
    from: Vec3,
    to: Vec3,
    fallback_axis: Vec3,
    transverse: Option<(Vec3, Vec3)>,
) -> Option<Quat> {
    let from = from.as_dvec3().try_normalize()?;
    let to = to.as_dvec3().try_normalize()?;
    let cross = from.cross(to);
    let dot = from.dot(to).clamp(-1.0, 1.0);
    let mut swing = Quat::IDENTITY.as_dquat();
    let sine = cross.length();
    if sine > 1e-12 {
        let (sin_half, cos_half) = (sine.atan2(dot) * 0.5).sin_cos();
        let axis = cross / sine;
        swing.x = axis.x * sin_half;
        swing.y = axis.y * sin_half;
        swing.z = axis.z * sin_half;
        swing.w = cos_half;
    } else if dot < 0.0 {
        let hint = fallback_axis.as_dvec3();
        let axis = (hint - from * from.dot(hint))
            .try_normalize()
            .unwrap_or_else(|| from.any_orthonormal_vector());
        swing.x = axis.x;
        swing.y = axis.y;
        swing.z = axis.z;
        swing.w = 0.0;
    }
    if let Some((source, destination)) = transverse {
        let source = swing * source.as_dvec3();
        let source = (source - to * source.dot(to)).try_normalize()?;
        let destination = destination.as_dvec3();
        let destination = (destination - to * destination.dot(to)).try_normalize()?;
        let angle = to
            .dot(source.cross(destination))
            .atan2(source.dot(destination));
        let (sin_half, cos_half) = (angle * 0.5).sin_cos();
        let mut twist = Quat::IDENTITY.as_dquat();
        twist.x = to.x * sin_half;
        twist.y = to.y * sin_half;
        twist.z = to.z * sin_half;
        twist.w = cos_half;
        swing = twist * swing;
    }
    Some(swing.normalize().as_quat())
}

pub(super) fn smoothstep(value: f64) -> f64 {
    let t = value.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
