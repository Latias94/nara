//! Negative inside, positive outside. Centered primitives take a local point.
use crate::{Field2d, TextureGenError};
use nara_core::Vec2;
use std::f32::consts::PI;

pub fn sd_circle(p: Vec2, radius: f32) -> f32 {
    p.length() - radius
}

pub fn sd_box(p: Vec2, half_size: Vec2) -> f32 {
    let q = p.abs() - half_size;
    q.max(Vec2::ZERO).length() + q.max_element().min(0.)
}

pub fn sd_rounded_box(p: Vec2, half_size: Vec2, radius: f32) -> f32 {
    let r = radius.min(half_size.min_element()).max(0.);
    sd_box(p, half_size - Vec2::splat(r)) - r
}

/// Unsigned distance to the finite segment, including coincident endpoints.
pub fn sd_segment(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let ab = b - a;
    let l = ab.length_squared();
    if l == 0. {
        return (p - a).length();
    }
    let t = ((p - a).dot(ab) / l).clamp(0., 1.);
    (p - a - ab * t).length()
}

pub fn sd_capsule(p: Vec2, a: Vec2, b: Vec2, radius: f32) -> f32 {
    sd_segment(p, a, b) - radius
}

pub fn sd_ring(p: Vec2, radius: f32, half_width: f32) -> f32 {
    op_onion(sd_circle(p, radius), half_width)
}

/// Circumradius, with the first side facing +X. Fewer than three sides give a triangle.
pub fn sd_regular_polygon(p: Vec2, radius: f32, sides: u32) -> f32 {
    let half = PI / sides.max(3) as f32;
    let angle = (p.y.atan2(p.x) + half).rem_euclid(2. * half) - half;
    let (s, c) = angle.sin_cos();
    let (sy, cx) = half.sin_cos();
    let length = p.length();
    let x = length * c - radius * cx;
    let y = (length * s.abs() - radius * sy).max(0.);
    x.signum() * (x * x + y * y).sqrt()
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
        if n == 0. {
            x
        } else {
            (x + 0.5 * n).rem_euclid(n) - 0.5 * n
        }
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
        sdf: impl Fn(Vec2) -> f32 + Sync,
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
