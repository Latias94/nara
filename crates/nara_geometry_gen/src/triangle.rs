//! Filtered determinants and signed projected double areas for finite f32 coordinates.
use glam::{DVec3, Vec3Swizzles};
use nara_core::{Mat4, Vec2, Vec3, Vec4};

/// The length is twice the area. Each component uses the same filtered
/// determinant as polygon triangulation, including its exact fallback.
pub(crate) fn area_normal(mut points: [Vec3; 3]) -> DVec3 {
    // A reliable sign alone does not give identical rounded area weights.
    // Use one evaluation order for all six permutations and restore winding.
    let key = |v: Vec3| v.to_array().map(f32::to_bits);
    let base = (0..3).min_by_key(|&i| key(points[i])).unwrap();
    points.rotate_left(base);
    let [a, mut b, mut c] = points;
    let reversed = key(b) > key(c);
    if reversed {
        std::mem::swap(&mut b, &mut c);
    }
    let normal = DVec3::new(
        orient2d(a.yz(), b.yz(), c.yz()),
        orient2d(a.zx(), b.zx(), c.zx()),
        orient2d(a.xy(), b.xy(), c.xy()),
    );
    if reversed { -normal } else { normal }
}

pub(crate) fn checked_area_normal(points: [Vec3; 3]) -> Option<DVec3> {
    let area = area_normal(points);
    (area.is_finite() && area != DVec3::ZERO).then_some(area)
}

pub(crate) fn orient2d(a: Vec2, b: Vec2, c: Vec2) -> f64 {
    let [a, b, c] = [a, b, c].map(Vec2::as_dvec2);
    let left = (b.x - a.x) * (c.y - a.y);
    let right = (b.y - a.y) * (c.x - a.x);
    let det = left - right;
    let detsum = left.abs() + right.abs();
    // Shewchuk's first orient2d error bound. Finite f32 inputs keep the f64
    // differences, products, and their residuals in range on both paths.
    if detsum == 0.0 || det.abs() > 3.330_669_073_875_471_6e-16 * detsum {
        return det;
    }
    exact_orientation(
        [two_diff(b.x, a.x), two_diff(c.y, a.y)],
        [two_diff(b.y, a.y), two_diff(a.x, c.x)], // Negate the second product.
    )
}

fn two_diff(a: f64, b: f64) -> [f64; 2] {
    let diff = a - b;
    let rounded_b = a - diff;
    let error = (a - (diff + rounded_b)) + (rounded_b - b);
    [error, diff]
}

#[cold]
fn exact_orientation(left: [[f64; 2]; 2], negated_right: [[f64; 2]; 2]) -> f64 {
    exact_product_sum(
        [left, negated_right]
            .into_iter()
            .flat_map(|[xs, ys]| xs.into_iter().flat_map(move |x| ys.map(|y| (x, y)))),
    )
}

pub(crate) fn checked_affine_determinant(mat: &Mat4) -> Option<f64> {
    if !mat.is_finite() || mat.row(3) != Vec4::W {
        return None;
    }
    let [a, b, c] = [mat.x_axis, mat.y_axis, mat.z_axis].map(|col| col.truncate().as_dvec3());
    // Two f32 factors multiply exactly in f64. Each triple product rounds
    // once, then passes through at most five rounded additions.
    let products = [
        (a.x * b.y, c.z),
        (a.y * b.z, c.x),
        (a.z * b.x, c.y),
        (-a.z * b.y, c.x),
        (-a.y * b.x, c.z),
        (-a.x * b.z, c.y),
    ];
    let terms = products.map(|(x, y)| x * y);
    let mut det: f64 = terms.iter().sum();
    let bound = 8. * f64::EPSILON * terms.map(f64::abs).iter().sum::<f64>();
    if det.abs() <= bound {
        det = exact_product_sum(products);
    }
    (det != 0.).then_some(det)
}

#[cold]
fn exact_product_sum(products: impl IntoIterator<Item = (f64, f64)>) -> f64 {
    // At most eight products, each split into two exact terms. Grow a
    // nonoverlapping expansion with error-free sums to retain the sign.
    let mut expansion = [0.0; 16];
    let mut len = 0;
    for (x, y) in products {
        let product = x * y;
        for term in [x.mul_add(y, -product), product] {
            if term == 0.0 {
                continue;
            }
            let mut carry = term;
            let mut used = 0;
            for i in 0..len {
                let value = expansion[i];
                let sum = carry + value;
                let rounded = sum - carry;
                let error = (carry - (sum - rounded)) + (value - rounded);
                if error != 0.0 {
                    expansion[used] = error;
                    used += 1;
                }
                carry = sum;
            }
            len = used;
            if carry != 0.0 {
                expansion[len] = carry;
                len += 1;
            }
        }
    }
    expansion[..len].iter().sum()
}

#[test]
fn cyclic_and_reversed_area_vectors_are_consistent_on_every_plane() {
    let h = (1_u64 << 60) as f32;
    for [x, y, z] in [
        [Vec3::X, Vec3::Y, Vec3::Z],
        [Vec3::Y, Vec3::Z, Vec3::X],
        [Vec3::Z, Vec3::X, Vec3::Y],
    ] {
        for scale in [1e-20, 1., 1e12] {
            let mut points = [y * scale, Vec3::ZERO, (x + y) * h];
            let expected = z.as_dvec3() * f64::from(h) * f64::from(scale);
            for _ in 0..3 {
                assert_eq!(area_normal(points), expected);
                let [a, b, c] = points;
                assert_eq!(area_normal([a, c, b]), -expected);
                points.rotate_left(1);
            }
        }
    }
}

#[test]
fn area_weight_is_identical_under_rotation_and_cancels_opposite_winding() {
    let h = (1_u64 << 54) as f32;
    let mut points = [Vec3::new(h, h, 0.), Vec3::ZERO, Vec3::new(0., 15., 15.)];
    let expected = DVec3::new(-15., 15., -15.) * f64::from(h);
    for _ in 0..3 {
        let [a, b, c] = points;
        assert_eq!(
            area_normal(points).to_array().map(f64::to_bits),
            expected.to_array().map(f64::to_bits)
        );
        assert_eq!(area_normal([a, c, b]), -expected);
        assert_eq!(area_normal(points) + area_normal([b, a, c]), DVec3::ZERO);
        points.rotate_left(1);
    }
}

#[test]
fn exact_affine_fallback_retains_small_nonzero_determinants() {
    let tiny = 2_f32.powi(-60);
    let a = Vec3::ONE.extend(0.);
    let b = Vec4::new(1., 1., 0., 0.);
    let c = Vec4::new(0., tiny, 1., 0.);
    for (x, y, sign) in [(a, b, 1.), (b, a, -1.)] {
        let mat = Mat4::from_cols(x, y, c, Vec4::W);
        assert_eq!(
            checked_affine_determinant(&mat),
            Some(sign * f64::from(tiny))
        );
    }
}
