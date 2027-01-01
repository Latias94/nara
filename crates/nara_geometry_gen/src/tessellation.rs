//! Ring sampling, strip topology and common tessellation limits.
use crate::{GeometryGenError, MAX_PRIMITIVE_VERTICES, Result, stock::MeshBuilder};
use nara_core::Vec2;
use std::f32::consts::TAU;

pub(crate) fn bounded_vertices(count: u64) -> Result<usize> {
    if count > MAX_PRIMITIVE_VERTICES {
        return Err(GeometryGenError::TessellationLimit);
    }
    Ok(count as usize)
}

pub(crate) fn validate_segments(count: u32, name: &'static str, minimum: u32) -> Result<()> {
    if count < minimum {
        return Err(GeometryGenError::TooFewSegments(name, minimum));
    }
    Ok(())
}

/// Sample a separate pole vertex at the center of each sector.
pub(crate) fn pole_axis(col: u32, segments: u32) -> (Vec2, f32) {
    let u = (col as f32 + 0.5) / segments as f32;
    (Vec2::from_angle(TAU * u), u)
}

pub(crate) fn append_strip(
    mesh: &mut MeshBuilder,
    rings: [u32; 2],
    segments: u32,
    poles: [bool; 2],
) {
    if poles == [true, true] {
        return;
    }
    for col in 0..segments {
        let [current, next] = rings.map(|start| start + col);
        if !poles[0] {
            mesh.indices.extend([current, current + 1, next]);
        }
        if !poles[1] {
            mesh.indices
                .extend([current + u32::from(!poles[0]), next + 1, next]);
        }
    }
}

pub(crate) fn section_axis(col: u32, segments: u32) -> (Vec2, f32) {
    if col == segments {
        return (Vec2::X, 1.0);
    }
    let fraction = col as f32 / segments as f32;
    let (sin, cos) = (TAU * fraction).sin_cos();
    (Vec2::new(cos, sin), fraction)
}

pub(crate) fn arc_length_uv(distance: f64, length: f64, previous: f32, remaining: usize) -> f32 {
    if remaining == 0 {
        return 1.0;
    }
    // Reserve one representable value for each remaining vertex, including the seam at 1.
    // A normal-sized minimum step also keeps the UV determinant representable near zero.
    let upper = f32::from_bits(1.0_f32.to_bits() - remaining as u32);
    let lower = previous.next_up().max(previous + f32::MIN_POSITIVE);
    ((distance / length) as f32).clamp(lower, upper)
}
