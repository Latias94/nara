//! Negative inside, positive outside. Centered primitives take a local point.
use crate::{Field2d, TextureGenError};
use nara_core::Vec2;
use std::f64::consts::PI;

fn sd_circle_f64(p: Vec2, radius: f32) -> f64 {
    f64::from(p.x).hypot(f64::from(p.y)) - f64::from(radius)
}

pub fn sd_circle(p: Vec2, radius: f32) -> f32 {
    sd_circle_f64(p, radius) as f32
}

fn sd_box_f64(p: Vec2, half_size: [f64; 2]) -> f64 {
    let qx = f64::from(p.x).abs() - half_size[0];
    let qy = f64::from(p.y).abs() - half_size[1];
    qx.max(0.).hypot(qy.max(0.)) + qx.max(qy).min(0.)
}

pub fn sd_box(p: Vec2, half_size: Vec2) -> f32 {
    sd_box_f64(p, [f64::from(half_size.x), f64::from(half_size.y)]) as f32
}

pub fn sd_rounded_box(p: Vec2, half_size: Vec2, radius: f32) -> f32 {
    let r = f64::from(radius.min(half_size.min_element()).max(0.));
    (sd_box_f64(p, [f64::from(half_size.x) - r, f64::from(half_size.y) - r]) - r) as f32
}

pub(crate) struct SegmentProjection {
    pub(crate) t: f32,
    distance: f64,
}

pub(crate) fn project_segment(p: Vec2, a: Vec2, b: Vec2) -> SegmentProjection {
    // Even the smallest and largest nonzero f32 spans can be squared in f64.
    let (p, a, b) = (p.as_dvec2(), a.as_dvec2(), b.as_dvec2());
    let ab = b - a;
    // (p-u) dot (v-u), without rounding a small endpoint out of a difference.
    let projection = |[x, y]: [f64; 2], [u, v]: [f64; 2]| {
        crate::sum_products([
            p.x * u,
            -p.x * x,
            -x * u,
            x * x,
            p.y * v,
            -p.y * y,
            -y * v,
            y * y,
        ])
    };
    let along = projection(a.to_array(), b.to_array());
    if a == b || along <= 0. {
        return SegmentProjection {
            t: 0.,
            distance: p.distance(a),
        };
    }
    if projection(b.to_array(), a.to_array()) <= 0. {
        return SegmentProjection {
            t: 1.,
            distance: p.distance(b),
        };
    }
    // Evaluate the line equation at p directly. Reconstructing a + t * ab
    // would lose pixel-sized offsets between very distant endpoints.
    let area = crate::sum_products([
        p.x * b.y,
        -p.y * b.x,
        a.x * p.y,
        -a.y * p.x,
        b.x * a.y,
        -b.y * a.x,
    ]);
    let length_squared = ab.length_squared();
    SegmentProjection {
        t: (along / length_squared) as f32,
        distance: area.abs() / length_squared.sqrt(),
    }
}

/// Unsigned distance to the finite segment, including coincident endpoints.
pub fn sd_segment(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    project_segment(p, a, b).distance as f32
}

pub fn sd_capsule(p: Vec2, a: Vec2, b: Vec2, radius: f32) -> f32 {
    (project_segment(p, a, b).distance - f64::from(radius)) as f32
}

pub fn sd_ring(p: Vec2, radius: f32, half_width: f32) -> f32 {
    (sd_circle_f64(p, radius).abs() - f64::from(half_width)) as f32
}

/// Circumradius, with the first side facing +X. Fewer than three sides give a triangle.
pub fn sd_regular_polygon(p: Vec2, radius: f32, sides: u32) -> f32 {
    let p = p.as_dvec2();
    let radius = f64::from(radius);
    let half = PI / f64::from(sides.max(3));
    let angle = (p.y.atan2(p.x) + half).rem_euclid(2. * half) - half;
    let (s, c) = angle.sin_cos();
    let (sy, cx) = half.sin_cos();
    let length = p.x.hypot(p.y);
    let x = length * c - radius * cx;
    let y = (length * s.abs() - radius * sy).max(0.);
    x.hypot(y).copysign(x) as f32
}

pub fn op_union(a: f32, b: f32) -> f32 {
    a.min(b)
}

pub fn op_intersect(a: f32, b: f32) -> f32 {
    a.max(b)
}

/// A minus B.
pub fn op_subtract(a: f32, b: f32) -> f32 {
    a.max(-b)
}

pub fn op_smooth_union(a: f32, b: f32, k: f32) -> f32 {
    if k <= 0. {
        return op_union(a, b);
    }
    let h = (1. - (a - b).abs() / k).max(0.);
    a.min(b) - 0.25 * k * h * h
}

pub fn op_smooth_subtract(a: f32, b: f32, k: f32) -> f32 {
    -op_smooth_union(-a, b, k)
}

pub fn op_round(d: f32, r: f32) -> f32 {
    d - r
}

pub fn op_onion(d: f32, half_width: f32) -> f32 {
    d.abs() - half_width
}

/// Fold into a centered tile. A zero period disables repetition on that axis.
pub fn op_repeat_tile(p: Vec2, period: Vec2) -> Vec2 {
    let fold = |x: f32, n: f32| {
        let (x, n) = (f64::from(x), f64::from(n));
        let half = 0.5 * n;
        // A tiny negative x plus a huge period can round to the period itself.
        if n == 0. || (-half..half).contains(&x) {
            return x as f32;
        }
        let r = x.rem_euclid(n);
        (if r >= half { r - n } else { r }) as f32
    };
    Vec2::new(fold(p.x, period.x.abs()), fold(p.y, period.y.abs()))
}

/// Linear coverage over one filter footprint, in the same units as distance.
pub fn coverage(distance: f32, footprint: f32) -> f32 {
    if footprint <= 0. {
        return if distance <= 0. { 1. } else { 0. };
    }
    (0.5 - distance / footprint).clamp(0., 1.)
}

impl Field2d {
    /// Evaluate in pixel space, with the first sample at (0.5, 0.5).
    pub fn from_sdf(
        width: u32,
        height: u32,
        sdf: impl Fn(Vec2) -> f32,
    ) -> Result<Self, TextureGenError> {
        let mut field = Self::new(width, height, 0.)?;
        for (i, value) in field.values_mut().iter_mut().enumerate() {
            let (x, y) = (i as u32 % width, i as u32 / width);
            *value = sdf(Vec2::new(x as f32 + 0.5, y as f32 + 0.5));
        }
        Ok(field)
    }

    pub fn coverage_mask(&self, footprint: f32) -> Result<Self, TextureGenError> {
        self.map(|d| coverage(d, footprint))
    }
}

#[test]
fn box_and_polygon_distances_stay_finite_at_large_scales() {
    let size = 1e20;
    let p = Vec2::new(0.6, -0.8) * size;
    for distance in [
        sd_box(p, Vec2::ONE),
        sd_rounded_box(p, Vec2::ONE, 0.5),
        sd_regular_polygon(p, 1., 6),
    ] {
        assert!((distance / size - 1.).abs() <= f32::EPSILON, "{distance}");
    }
    // Even a short input can have a large distance to a polygon edge.
    assert_eq!(sd_regular_polygon(Vec2::ZERO, size, 3), -0.5 * size);
}

#[test]
fn segment_distances_cover_extreme_scales_and_coincident_caps() {
    for size in [1e20, 1e-20, f32::MAX] {
        for (axis, normal) in [(Vec2::X, Vec2::Y), (Vec2::Y, Vec2::X)] {
            let b = axis * size;
            assert_eq!(project_segment(Vec2::ZERO, -b, b).t, 0.5);
            assert_eq!(project_segment(b * 0.5, -b, b).t, 0.75);
            assert_eq!(sd_segment(Vec2::ZERO, -b, b), 0.);
            assert_eq!(sd_segment(normal * size, -b, b), size);
            assert_eq!(sd_segment(Vec2::ZERO, b, b), size);
            assert_eq!(sd_segment(-b, Vec2::ZERO, b), size);
        }
    }
    let b = Vec2::splat(1e20);
    assert_eq!(sd_segment(Vec2::Y, -b, b), std::f32::consts::FRAC_1_SQRT_2);
}

#[test]
fn repeat_reduces_before_centering_and_folds_half_periods_left() {
    assert_eq!(
        op_repeat_tile(Vec2::splat(16_777_216.), Vec2::ONE),
        Vec2::ZERO
    );
    let m = f32::MAX;
    assert_eq!(
        op_repeat_tile(Vec2::new(m, -m), Vec2::splat(-m)),
        Vec2::ZERO
    );
    assert_eq!(
        op_repeat_tile(Vec2::new(0.5, -0.5), -Vec2::ONE),
        Vec2::splat(-0.5)
    );
    let point = Vec2::new(-1., m);
    assert_eq!(op_repeat_tile(point, Vec2::new(m, 0.)), point);
}

#[test]
fn segment_distance_preserves_asymmetric_extreme_endpoint_offset() {
    let m = 2_f32.powi(80);
    for (scale, shift) in [(m, Vec2::ZERO), (1024., Vec2::new(8., -16.))] {
        let a = Vec2::splat(scale);
        let b = Vec2::Y;
        let p = a * 0.5;
        let expected = (0.5 / 1_f64.hypot(1. - 1. / f64::from(scale))) as f32;
        // A moderate span also admits an exactly representable translation.
        for (u, v) in [(a, b), (b, a)] {
            assert_eq!(sd_segment(p + shift, u + shift, v + shift), expected);
        }
        assert_eq!(sd_segment(p, -a, a), 0.);
        assert_eq!(sd_segment(Vec2::ZERO, b, b), 1.);
    }
    let a = Vec2::splat(m);
    assert_eq!(project_segment(a * 0.5, a, Vec2::Y).t, 0.5);
}

#[test]
fn serial_sdf_can_use_local_state() {
    let calls = std::cell::Cell::new(0);
    Field2d::from_sdf(2, 3, |p| {
        calls.set(calls.get() + 1);
        p.x
    })
    .unwrap();
    assert_eq!(calls.get(), 6);
}
