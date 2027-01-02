//! Per-view dimensions and per-texture active regions. Empty targets skip sampling.
use crate::{Extent2d, ViewportRect};
use nara_core::Vec2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ViewResolution {
    pub display_rect: ViewportRect,
    pub render_rect: ViewportRect,
    pub render_allocation: Extent2d,
    pub display_allocation: Extent2d,
}

impl ViewResolution {
    pub fn new(display: ImageRegion, render: ImageRegion) -> Option<Self> {
        ImageRegion::new(display.active, display.allocation)?;
        ImageRegion::new(render.active, render.allocation)?;
        let d = display.active.extent();
        let r = render.active.extent();
        ((d.width.div_ceil(4)..=d.width).contains(&r.width)
            && (d.height.div_ceil(4)..=d.height).contains(&r.height))
        .then_some(Self {
            display_rect: display.active,
            render_rect: render.active,
            render_allocation: render.allocation,
            display_allocation: display.allocation,
        })
    }

    pub fn native(display_rect: ViewportRect, display_allocation: Extent2d) -> Option<Self> {
        let region = ImageRegion {
            active: display_rect,
            allocation: display_allocation,
        };
        Self::new(region, region)
    }

    pub fn render_scale_x(self) -> f32 {
        self.render_rect.physical_width as f32 / self.display_rect.physical_width as f32
    }

    /// Native density is independent of the local texture origin and spare capacity.
    pub fn is_native(self) -> bool {
        self.render_rect.extent() == self.display_rect.extent()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageRegion {
    pub active: ViewportRect,
    pub allocation: Extent2d,
}

impl ImageRegion {
    pub fn new(active: ViewportRect, allocation: Extent2d) -> Option<Self> {
        (!active.extent().is_empty()
            && active.physical_x.checked_add(active.physical_width)? <= allocation.width
            && active.physical_y.checked_add(active.physical_height)? <= allocation.height)
            .then_some(Self { active, allocation })
    }

    pub fn full(extent: Extent2d) -> Option<Self> {
        Some(Self {
            active: ViewportRect::from_extent(extent)?,
            allocation: extent,
        })
    }

    fn origin(self) -> Vec2 {
        Vec2::new(self.active.physical_x as f32, self.active.physical_y as f32)
    }
    pub fn active_uv_min(self) -> Vec2 {
        self.origin() / self.allocation.as_vec2()
    }
    /// Exclusive upper edge. Reject invalid reprojected samples before clamping taps.
    pub fn active_uv_max(self) -> Vec2 {
        (self.origin() + self.active.extent().as_vec2()) / self.allocation.as_vec2()
    }

    pub fn texel_center_clamp_bounds(self) -> (Vec2, Vec2) {
        let size = self.allocation.as_vec2();
        (
            (self.origin() + 0.5) / size,
            (self.origin() + self.active.extent().as_vec2() - 0.5) / size,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SamplingPoint {
    pub resolution: ViewResolution,
    pub jitter_pixels: Vec2,
    pub phase_index: u32,
    pub phase_count: u32,
    pub mip_lod_bias: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TemporalSampling {
    pub current: SamplingPoint,
    pub previous: Option<SamplingPoint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewTargetRole {
    PrimaryWindow,
    MainImage,
    Auxiliary,
    ManualCanvas,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewResolutionRequest {
    pub role: ViewTargetRole,
    pub requested_scale: f32,
    pub maximum_scale: f32,
}

/// Apply the same rounding to the active size and the admitted maximum capacity.
pub fn quantize_render_axis(display: u32, scale: f32) -> u32 {
    // Invalid requests fail at extraction. Standalone callers retain native density.
    if !(0.25..1.0).contains(&scale) {
        return display;
    }
    // Scales in [1/4,1) have exponent -2 or -1. Keep all 56 product bits.
    let bits = scale.to_bits();
    let mantissa = (bits & 0x7f_ffff) | (1 << 23);
    let shift = 150 - (bits >> 23);
    let product = u64::from(display) * u64::from(mantissa);
    let even = ((product + (1 << (shift - 1))) >> shift) as u32 & !1;
    display.min(display.div_ceil(4).max(1).max(even))
}

pub fn quantize_render_extent(display: Extent2d, scale: f32) -> Extent2d {
    Extent2d {
        width: quantize_render_axis(display.width, scale),
        height: quantize_render_axis(display.height, scale),
    }
}

/// Use actual active widths. Empty views have no sampling transaction.
pub fn temporal_phase_count(render_width: u32, display_width: u32) -> u32 {
    if render_width == 0 || display_width == 0 {
        return 1;
    }
    let numerator = 8 * u128::from(display_width).pow(2);
    let denominator = u128::from(render_width).pow(2);
    ((numerator + denominator / 2) / denominator).clamp(1, u128::from(u32::MAX)) as u32
}

pub fn temporal_mip_lod_bias(render_width: u32, display_width: u32) -> f32 {
    if render_width == 0 || display_width == 0 {
        return 0.0;
    }
    (render_width as f32 / display_width as f32).log2() - 1.0
}

/// Zero-based Halton(2, 3) sample in `[-0.5, 0.5]` pixels, with +Y pointing down.
/// Each cycle starts at Halton index one and repeats after `sample_count.max(1)` samples.
#[must_use]
pub fn halton_2_3(frame_index: u32, sample_count: u32) -> Vec2 {
    fn radical_inverse(mut index: u32, base: u32) -> f32 {
        let mut fraction = 1.0;
        let mut value = 0.0;
        while index != 0 {
            fraction /= base as f32;
            value += (index % base) as f32 * fraction;
            index /= base;
        }
        value
    }

    let index = frame_index % sample_count.max(1) + 1;
    Vec2::new(radical_inverse(index, 2), radical_inverse(index, 3)) - 0.5
}

/// Automatic reconstruction uses the accepted history ordinal, independent of update ticks.
pub fn temporal_sampling_point(resolution: ViewResolution, accepted_ordinal: u64) -> SamplingPoint {
    let r = resolution.render_rect.physical_width;
    let d = resolution.display_rect.physical_width;
    let phase_count = temporal_phase_count(r, d);
    let phase_index = (accepted_ordinal % u64::from(phase_count)) as u32;
    SamplingPoint {
        resolution,
        phase_index,
        phase_count,
        jitter_pixels: halton_2_3(phase_index, phase_count),
        mip_lod_bias: temporal_mip_lod_bias(r, d),
    }
}

impl ViewResolutionRequest {
    pub fn resolve(self, display: ImageRegion) -> Option<ViewResolution> {
        if !(0.25..=1.).contains(&self.maximum_scale)
            || !(0.25..=self.maximum_scale).contains(&self.requested_scale)
        {
            return None;
        }
        let size = display.active.extent();
        let active = ViewportRect::from_extent(quantize_render_extent(size, self.requested_scale))?;
        let allocation = quantize_render_extent(size, self.maximum_scale);
        ViewResolution::new(display, ImageRegion { active, allocation })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_half_boundaries_and_invalid_scales() {
        assert_eq!(temporal_phase_count(94_433_278, 198_927_236), 35);
        assert_eq!(
            quantize_render_axis(1_098_907_649, f32::from_bits(1.0f32.to_bits() - 1)),
            1_098_907_582
        );
        for scale in [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -0.5,
            0.,
            0.24,
            1.5,
        ] {
            assert_eq!(quantize_render_axis(13, scale), 13);
        }
    }
    #[test]
    fn axes_fit_every_admissible_capacity() {
        let scales = [0.25, 1.0 / 3.0, 0.5, 2.0 / 3.0, 0.75, 1.0];
        let mut max_phase = 0;
        for d in 1..=16_384 {
            for (i, scale) in scales.into_iter().enumerate() {
                let r = quantize_render_axis(d, scale);
                assert!((d.div_ceil(4)..=d).contains(&r));
                for &maximum in &scales[i..] {
                    assert!(r <= quantize_render_axis(d, maximum));
                }
                max_phase = max_phase.max(temporal_phase_count(r, d));
            }
        }
        assert_eq!(max_phase, 128);
        assert_eq!(quantize_render_axis(0, 0.75), 0);
        assert_eq!(quantize_render_axis(13, 0.25), 4);
        assert_eq!(quantize_render_axis(5, 0.25), 2);
        assert_eq!(quantize_render_axis(13, 1.0), 13);
        assert_eq!(quantize_render_axis(13, 0.5), 6);
    }

    #[test]
    fn accepted_ordinal_covers_all_phases_across_eight_frame_scale_changes() {
        let mut seen = [0_u32; 3];
        for ordinal in 0..672 {
            let i = (ordinal / 8 % 3) as usize;
            let width = quantize_render_axis(3840, [1.0, 0.75, 0.5][i]);
            let count = temporal_phase_count(width, 3840);
            assert_eq!(count, [8, 14, 32][i]);
            assert!((temporal_mip_lod_bias(width, 3840) - [-1., -1.415, -2.][i]).abs() < 0.001);
            seen[i] |= 1 << (ordinal % count);
        }
        assert_eq!(seen, [0xff, 0x3fff, u32::MAX]);
    }

    #[test]
    fn offset_regions_validate_and_clamp_to_texel_centers() {
        let extent = Extent2d::new(8, 4).unwrap();
        let rect = ViewportRect::new(4, 1, 4, 1).unwrap();
        let native = ViewResolution::native(rect, extent).unwrap();
        assert!(native.is_native());
        assert_eq!(native.render_scale_x(), 1.0);
        let region = ImageRegion::new(rect, extent).unwrap();
        assert_eq!(region.active_uv_min(), Vec2::new(0.5, 0.25));
        assert_eq!(region.active_uv_max(), Vec2::new(1., 0.5));
        assert_eq!(
            region.texel_center_clamp_bounds(),
            (Vec2::new(4.5 / 8., 1.5 / 4.), Vec2::new(7.5 / 8., 1.5 / 4.))
        );
        assert!(ImageRegion::full(Extent2d::default()).is_none());
        for x in [5, u32::MAX] {
            assert!(
                ViewResolution::native(
                    ViewportRect {
                        physical_x: x,
                        ..rect
                    },
                    extent
                )
                .is_none()
            );
        }
    }
}

#[test]
fn e07_odd_split_views_keep_display_origin_and_local_capacity() {
    let allocation = Extent2d::new(27, 11).unwrap();
    for (x, y, w, h) in [(1, 3, 1, 1), (3, 1, 5, 7), (1, 1, 13, 9), (14, 1, 13, 9)] {
        let active = ViewportRect::new(x, y, w, h).unwrap();
        let display = ImageRegion::new(active, allocation).unwrap();
        for requested_scale in [1., 0.75, 0.5, 0.25] {
            let resolution = ViewResolutionRequest {
                role: ViewTargetRole::PrimaryWindow,
                requested_scale,
                maximum_scale: 1.,
            }
            .resolve(display)
            .unwrap();
            assert_eq!(resolution.display_rect, active);
            assert_eq!(resolution.render_allocation, active.extent());
            assert_eq!(resolution.render_rect.physical_x, 0);
            assert_eq!(resolution.render_rect.physical_y, 0);
            assert_eq!(
                resolution.render_rect.extent(),
                quantize_render_extent(active.extent(), requested_scale)
            );
        }
    }
}
