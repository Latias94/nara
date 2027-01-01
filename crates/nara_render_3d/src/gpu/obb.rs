use nara_core::Mat3;

/// Inverse half-axes for affine probe and influence volumes. Columns map a
/// center-relative displacement into the unit box or sphere.
#[derive(Clone, Copy, Debug)]
pub struct ObbInverseAxes(pub Mat3);

impl ObbInverseAxes {
    pub fn new(axes: Mat3) -> Option<Self> {
        let axes = axes.as_dmat3();
        let det = axes.determinant();
        // Scale the tolerance with volume so small, well-conditioned boxes remain valid.
        let eps = f64::EPSILON * axes.x_axis.length() * axes.y_axis.length() * axes.z_axis.length();
        if !(det.is_finite() && det.abs() > eps) {
            return None;
        }
        let inverse = axes.inverse().as_mat3();
        let representable = inverse.is_finite()
            && [inverse.x_axis, inverse.y_axis, inverse.z_axis]
                .into_iter()
                .all(|col| col.abs().max_element() >= f32::MIN_POSITIVE);
        representable.then_some(Self(inverse))
    }
}

#[test]
fn inverse_survives_fp32_volume_overflow_and_rejects_unrepresentable_axes() {
    use nara_core::Vec3;
    let extent = Vec3::new(1e15, 1e15, 1e10);
    let inverse = ObbInverseAxes::new(Mat3::from_diagonal(extent)).unwrap().0;
    assert!((inverse * extent).abs_diff_eq(Vec3::ONE, 1e-6));
    for span in [0., f32::from_bits(1), f32::MAX, f32::INFINITY] {
        assert!(ObbInverseAxes::new(Mat3::from_diagonal(Vec3::new(span, 1., 1.))).is_none());
    }
}
