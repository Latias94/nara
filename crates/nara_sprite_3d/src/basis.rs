//! Numerical admission shared by sprite picking and instance packing.

/// The Gram determinant is the squared area of the two half axes. Check the
/// geometry in double precision, then require a usable single-precision solve
/// as well. A nearly parallel pair can lose its entire area on conversion.
pub(crate) fn usable(right_sq: f64, up_sq: f64, dot: f64) -> bool {
    let product = right_sq * up_sq;
    let area_sq = product - dot * dot;
    let packed_product = (right_sq as f32) * (up_sq as f32);
    let packed_dot = dot as f32;
    let determinant = packed_product - packed_dot * packed_dot;
    right_sq > 1e-12
        && up_sq > 1e-12
        && area_sq > 1e-16
        && area_sq > 1e-12 * product
        && product <= f64::from(f32::MAX)
        && packed_product.is_finite()
        && determinant > 1e-12 * packed_product
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finite_axes_must_fit_the_packed_gram_matrix() {
        let huge = f64::from(f32::MAX).powi(2);
        assert!(!usable(huge, 1., 0.));
        assert!(!usable(1., huge, 0.));
        assert!(!usable(1e30, 1e30, 0.));
        assert!(usable(1e16, 1e16, 0.));
    }

    #[test]
    fn reject_collapsed_area_but_keep_sheared_cards() {
        assert!(!usable(0., 1., 0.));
        assert!(!usable(1., 1., -1.));
        assert!(!usable(1., 1. + 1e-9, 1.));
        assert!(usable(1., 1.25, -0.5));
        assert!(usable(1., 1.25, 0.5));
    }
}
