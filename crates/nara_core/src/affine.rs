use glam::{Affine3A, Mat3, Quat, Vec3};

/// Decomposes an affine transform into signed scale, rotation, and translation.
///
/// Returns `None` for nonfinite transforms, scales outside the finite `f32` range, pairs of
/// normalized basis axes whose absolute dot product exceeds `1e-4`, or nonfinite recompositions.
/// Zero scales are valid and leave the orientation around collapsed axes underdetermined.
#[must_use]
pub fn try_decompose_affine_trs(affine: Affine3A) -> Option<(Vec3, Quat, Vec3)> {
    const TOLERANCE: f32 = 1e-4;
    if !affine.is_finite() {
        return None;
    }
    let matrix = Mat3::from(affine.matrix3);
    let axes = [matrix.x_axis, matrix.y_axis, matrix.z_axis].map(|axis| axis.as_dvec3());
    let lengths = axes.map(|axis| axis.length());
    if lengths.iter().any(|&length| length > f64::from(f32::MAX)) {
        return None;
    }
    let mut scale = Vec3::from_array(lengths.map(|length| length as f32));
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
    let translation = affine.translation.into();
    Affine3A::from_scale_rotation_translation(scale, rotation, translation)
        .is_finite()
        .then_some((scale, rotation, translation))
}

/// Canonicalizes a finite quaternion to a sign-invariant hemisphere (`[x, y, z, w]`) with signed
/// zeros normalized to `+0.0`, so equivalent rotations `q` and `-q` hash identically.
/// Returns `None` if any component is non-finite.
#[must_use]
pub fn canonical_quat_hemisphere(q: Quat) -> Option<[f32; 4]> {
    if !q.is_finite() {
        return None;
    }
    let mut comps = [q.x + 0.0, q.y + 0.0, q.z + 0.0, q.w + 0.0];
    let flip = [comps[3], comps[2], comps[1], comps[0]]
        .into_iter()
        .find(|&c| c != 0.0)
        .is_some_and(|c| c < 0.0);
    if flip {
        for c in &mut comps {
            *c = -*c + 0.0;
        }
    }
    Some(comps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maximum_rotated_scales_never_recompose_to_infinity() {
        let affine = Affine3A::from_mat3(Mat3::from_cols(
            f32::MAX * Vec3::Y,
            f32::MAX * Vec3::X,
            -f32::MAX * Vec3::Z,
        ));
        assert!(affine.is_finite());
        if let Some((scale, rotation, translation)) = try_decompose_affine_trs(affine) {
            assert!(
                Affine3A::from_scale_rotation_translation(scale, rotation, translation).is_finite()
            );
        }
    }

    #[test]
    fn rejects_axis_length_just_above_f32_max_before_rounding() {
        let axis = Vec3::new(f32::MAX, f32::MAX * 1e-4, 0.0);
        let length = axis.as_dvec3().length();
        assert!(length > f64::from(f32::MAX));
        assert_eq!(length as f32, f32::MAX);
        let affine = Affine3A::from_mat3(Mat3::from_cols(axis, Vec3::ZERO, Vec3::ZERO));
        assert!(affine.is_finite());
        assert!(try_decompose_affine_trs(affine).is_none());
    }
}
