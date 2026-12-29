use nara_core::Vec2;
use nara_render_core::{Extent2d, ViewMapping2d};

use super::view_world_bounds;

/// Maximum JFA shadow field axis on Desktop targets (covers 1080p/1440p/4K cleanly via clamped
/// proportional scaling while keeping seed buffers within 64 MiB).
pub(crate) const DESKTOP_MAX_FIELD_AXIS: u32 = 2048;
/// Maximum JFA shadow field axis on Wasm/browser targets.
pub(crate) const WASM_MAX_FIELD_AXIS: u32 = 1024;
/// Upper bound used to size the static JFA jump-step uniform table (`2048.ilog2() == 11`).
pub(crate) const MAX_FIELD_AXIS: u32 = DESKTOP_MAX_FIELD_AXIS;
const SHADOW_OVERSCAN: f32 = 0.2;
/// Rejects near-singular extreme shear projections where the unscaled field would expand more
/// than 16× beyond the overscanned viewport extent.
const MAX_SHEAR_EXPANSION: f64 = 16.0;

/// Returns the target-appropriate shadow field axis ceiling, clamped by `device_max_tex_2d` when known.
#[must_use]
pub(crate) const fn default_max_field_axis(device_max_tex_2d: Option<u32>) -> u32 {
    let base = if cfg!(target_family = "wasm") {
        WASM_MAX_FIELD_AXIS
    } else {
        DESKTOP_MAX_FIELD_AXIS
    };
    match device_max_tex_2d {
        Some(limit) if limit < base => limit,
        _ => base,
    }
}

/// The same texel-aligned domain is used for CPU caster selection and GPU sampling.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShadowGrid {
    pub(crate) extent: Extent2d,
    pub(crate) coordinates: [f32; 4],
}

impl ShadowGrid {
    pub(crate) fn new(mapping: ViewMapping2d, pixels: Extent2d) -> Option<Self> {
        Self::new_with_max_axis(mapping, pixels, default_max_field_axis(None))
    }

    pub(crate) fn new_with_max_axis(
        mapping: ViewMapping2d,
        pixels: Extent2d,
        max_field_axis: u32,
    ) -> Option<Self> {
        let max_field_axis = max_field_axis.min(MAX_FIELD_AXIS);
        if max_field_axis == 0 {
            return None;
        }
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
        let viewport_max = f64::from(pixels.width.max(pixels.height));
        let pixels = Vec2::new(pixels.width as f32, pixels.height as f32).as_dvec2() * 0.5;
        let x = Vec2::new(matrix.y_axis.y, -matrix.x_axis.y).as_dvec2() * pixels / area;
        let y = Vec2::new(-matrix.y_axis.x, matrix.x_axis.x).as_dvec2() * pixels / area;
        let (xx, yy) = (x.length_squared(), y.length_squared());
        let pixels_per_world = ((xx + yy + (xx - yy).hypot(2.0 * x.dot(y))) * 0.5).sqrt();
        let unscaled = (span * pixels_per_world).ceil().max(Vec2::ONE.as_dvec2());
        let shear_limit =
            viewport_max * (1.0 + 2.0 * f64::from(SHADOW_OVERSCAN)) * MAX_SHEAR_EXPANSION;
        if !pixels_per_world.is_finite() || unscaled.max_element() > shear_limit {
            return None;
        }
        // High-DPI Desktop viewports (1080p/1440p/4K) proportionally downscale the JFA field
        // into `<= max_field_axis` rather than silently disabling 2D JFA shadows.
        let max_axis = f64::from(max_field_axis);
        let size = if unscaled.max_element() > max_axis {
            let scale = max_axis / unscaled.max_element();
            (unscaled * scale).round().clamp(
                Vec2::ONE.as_dvec2(),
                Vec2::splat(max_axis as f32).as_dvec2(),
            )
        } else {
            unscaled
        };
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

    /// Move the overscan window in whole coarsest-probe steps. A one-pixel
    /// pan must not shift the phase of every lower resolution cascade. Keep
    /// the existing texel scale (including subpixel CPU contour precision).
    pub(crate) fn align_gi(
        mut self,
        mapping: ViewMapping2d,
        gi: crate::Gi2dSettings,
        max_axis: u32,
    ) -> Self {
        if !gi.enabled {
            return self;
        }
        let shift = gi.cascade_count.clamp(4, 6) - 1
            + u8::from(gi.resolution_scale == crate::Gi2dResolutionScale::Half);
        let center = mapping.clip_to_world_matrix().z_axis.truncate().as_dvec2();
        let Some((lo, hi)) = view_world_bounds(mapping, 0.) else {
            return self;
        };
        for (axis, dimension) in [&mut self.extent.width, &mut self.extent.height]
            .into_iter()
            .enumerate()
        {
            let texel = f64::from(self.coordinates[axis + 2]);
            // Odd field sizes otherwise change the interpolation phase after
            // every coarse snap. Pad overscan without stretching world texels.
            let stride = 1u32 << shift;
            let extent = dimension.next_multiple_of(stride).min(max_axis);
            let step = f64::from(stride.min((extent / 8).max(1)));
            let offset = (center[axis] / texel / step).round() * step - f64::from(extent / 2);
            let min = (offset * texel) as f32;
            if min <= lo[axis] && min + extent as f32 * self.coordinates[axis + 2] >= hi[axis] {
                *dimension = extent;
                self.coordinates[axis] = min;
            }
        }
        self
    }

    pub(crate) fn bounds(self) -> (Vec2, Vec2) {
        let [x, y, width, height] = self.coordinates;
        let min = Vec2::new(x, y);
        let size = Vec2::new(
            width * self.extent.width as f32,
            height * self.extent.height as f32,
        );
        (min, min + size)
    }
}
