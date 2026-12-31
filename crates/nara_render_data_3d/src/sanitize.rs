//! Runtime fallbacks for untrusted or dynamically computed rendering values.
use nara_core::Vec3;

pub(crate) fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

pub(crate) fn clamp_finite(value: f32, min: f32, max: f32) -> f32 {
    finite_or(value, min).clamp(min, max)
}

pub(crate) fn nonneg_finite(value: f32) -> f32 {
    finite_or(value, 0.0).max(0.0)
}

pub(crate) fn finite_rgb(value: Vec3) -> Vec3 {
    value.map(nonneg_finite)
}
