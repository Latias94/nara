//! Signed projected double areas for finite f32 coordinates.
use glam::{DVec3, Vec3Swizzles};
use nara_core::{Vec2, Vec3};

/// The length is twice the area. Each component uses the same filtered
/// determinant as polygon triangulation, including its exact fallback.
pub(crate) fn area_normal([a, b, c]: [Vec3; 3]) -> DVec3 {
    DVec3::new(
        orient2d(a.yz(), b.yz(), c.yz()),
        orient2d(a.zx(), b.zx(), c.zx()),
        orient2d(a.xy(), b.xy(), c.xy()),
    )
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
    // Two products of two-component differences yield up to eight exact two-products.
    // Grow a nonoverlapping expansion with error-free sums. Its highest term gives the sign.
    let mut expansion = [0.0; 16];
    let mut len = 0;
    for [xs, ys] in [left, negated_right] {
        for x in xs {
            for y in ys {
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
