use nara_core::Vec2;
use nara_render_core::{Extent2d, ViewMapping2d};

use super::view_world_bounds;

pub(crate) const MAX_FIELD_AXIS: u32 = 1024;
const SHADOW_OVERSCAN: f32 = 0.2;

/// The same texel-aligned domain is used for CPU caster selection and GPU sampling.
#[derive(Clone, Copy)]
pub(crate) struct ShadowGrid {
    pub(crate) extent: Extent2d,
    pub(crate) coordinates: [f32; 4],
}

impl ShadowGrid {
    pub(crate) fn new(mapping: ViewMapping2d, pixels: Extent2d) -> Option<Self> {
        let (min, _) = view_world_bounds(mapping, SHADOW_OVERSCAN)?;
        let matrix = mapping.clip_to_world_matrix();
        // Derive scale independently of translation to keep the cache key bit-stable.
        let half = matrix.x_axis.truncate().abs() + matrix.y_axis.truncate().abs();
        let span = (half * (1.0 + 2.0 * SHADOW_OVERSCAN)).as_dvec2() * 2.0;
        let area = matrix
            .x_axis
            .truncate()
            .as_dvec2()
            .perp_dot(matrix.y_axis.truncate().as_dvec2());
        let pixels = Vec2::new(pixels.width as f32, pixels.height as f32).as_dvec2() * 0.5;
        let x = Vec2::new(matrix.y_axis.y, -matrix.x_axis.y).as_dvec2() * pixels / area;
        let y = Vec2::new(-matrix.y_axis.x, matrix.x_axis.x).as_dvec2() * pixels / area;
        let (xx, yy) = (x.length_squared(), y.length_squared());
        let pixels_per_world = ((xx + yy + (xx - yy).hypot(2.0 * x.dot(y))) * 0.5).sqrt();
        let size = (span * pixels_per_world).ceil().max(Vec2::ONE.as_dvec2());
        if !pixels_per_world.is_finite() || size.max_element() > f64::from(MAX_FIELD_AXIS) {
            return None;
        }
        let texel = (span / size).as_vec2();
        // Anchor on the camera center so odd extents do not place a snap boundary at zero.
        let center = matrix.z_axis.truncate().as_dvec2();
        let snapped = (((center / texel.as_dvec2()).round() - (size * 0.5).floor())
            * texel.as_dvec2())
        .as_vec2();
        // Very small viewports may have less than half a texel of overscan.
        let (lo, hi) = view_world_bounds(mapping, 0.0)?;
        let covered = snapped.cmple(lo) & (snapped + texel * size.as_vec2()).cmpge(hi);
        let min = Vec2::select(covered, snapped, min);
        (texel.is_finite() && texel.cmpgt(Vec2::ZERO).all()).then_some(Self {
            extent: Extent2d {
                width: size.x as u32,
                height: size.y as u32,
            },
            coordinates: [min.x, min.y, texel.x, texel.y],
        })
    }

    pub(super) fn bounds(self) -> (Vec2, Vec2) {
        let [x, y, width, height] = self.coordinates;
        let min = Vec2::new(x, y);
        let size = Vec2::new(
            width * self.extent.width as f32,
            height * self.extent.height as f32,
        );
        (min, min + size)
    }
}
