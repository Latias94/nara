use nara_core::{UVec2, Vec2};
/// Axis-aligned rectangle in logical or physical window coordinates (`+X` right, `+Y` down).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PixelArtRect2d {
    pub min: Vec2,
    pub max: Vec2,
}

impl PixelArtRect2d {
    #[must_use]
    pub fn size(self) -> Vec2 {
        self.max - self.min
    }

    #[must_use]
    pub fn is_valid(self) -> bool {
        self.min.is_finite()
            && self.max.is_finite()
            && self.max.x > self.min.x
            && self.max.y > self.min.y
    }

    /// Tests half-open inclusion `[min, max)` so pixels inside the surrounding letterbox or
    /// pillarbox bars are strictly excluded.
    #[must_use]
    pub fn contains(self, point: Vec2) -> bool {
        point.is_finite()
            && (self.min.x..self.max.x).contains(&point.x)
            && (self.min.y..self.max.y).contains(&point.y)
    }
}

/// Resolved integer-scaled virtual-canvas placement inside a physical and logical window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PixelArtViewport2d {
    pub virtual_resolution: UVec2,
    pub dpi_scale: f32,
    /// Physical pixels per virtual pixel. Exact integer when `integer_scale >= 1`.
    pub scale_factor: f32,
    /// Whole physical-pixel zoom factor (`>= 1`) when integer scaling applies, or `0` when
    /// fractional scaling / downscaling is used.
    pub integer_scale: u32,
    pub physical_window: UVec2,
    pub physical_rect: PixelArtRect2d,
    pub logical_rect: PixelArtRect2d,
    pub nearest_sampling: bool,
    scale_f64: f64,
    physical_min_f64: [f64; 2],
    physical_max_f64: [f64; 2],
}

impl PixelArtViewport2d {
    /// Returns true when the physical window has black letterbox or pillarbox bars around the
    /// active virtual canvas.
    #[must_use]
    pub fn has_letterbox_bars(self) -> bool {
        self.physical_min_f64[0] > 0.0
            || self.physical_min_f64[1] > 0.0
            || self.physical_max_f64[0] < f64::from(self.physical_window.x)
            || self.physical_max_f64[1] < f64::from(self.physical_window.y)
    }

    /// Unprojects a logical window point to virtual canvas pixels in `[0..width, 0..height)`.
    /// Returns `None` for any point inside the black letterbox/pillarbox bars or outside the
    /// window.
    #[must_use]
    pub fn unproject_to_virtual_pixel(self, window_pos: Vec2) -> Option<Vec2> {
        if !window_pos.is_finite() {
            return None;
        }
        let dpi = f64::from(self.dpi_scale);
        let px = f64::from(window_pos.x) * dpi;
        let py = f64::from(window_pos.y) * dpi;
        if !px.is_finite()
            || !py.is_finite()
            || !(self.physical_min_f64[0]..self.physical_max_f64[0]).contains(&px)
            || !(self.physical_min_f64[1]..self.physical_max_f64[1]).contains(&py)
        {
            return None;
        }
        let vx = (px - self.physical_min_f64[0]) / self.scale_f64;
        let vy = (py - self.physical_min_f64[1]) / self.scale_f64;
        let max_x = (self.virtual_resolution.x as f32).next_down();
        let max_y = (self.virtual_resolution.y as f32).next_down();
        Some(Vec2::new(
            (vx as f32).clamp(0.0, max_x),
            (vy as f32).clamp(0.0, max_y),
        ))
    }

    /// Projects a virtual canvas pixel in `[0..width, 0..height)` into logical window coordinates.
    #[must_use]
    pub fn virtual_pixel_to_window(self, virtual_pixel: Vec2) -> Option<Vec2> {
        if !virtual_pixel.is_finite()
            || !(0.0..self.virtual_resolution.x as f32).contains(&virtual_pixel.x)
            || !(0.0..self.virtual_resolution.y as f32).contains(&virtual_pixel.y)
        {
            return None;
        }
        let dpi = f64::from(self.dpi_scale);
        let px = self.physical_min_f64[0] + f64::from(virtual_pixel.x) * self.scale_f64;
        let py = self.physical_min_f64[1] + f64::from(virtual_pixel.y) * self.scale_f64;
        // Rounding to f32 can cross either edge at fractional DPI.
        let max = self.logical_rect.max;
        Some(Vec2::new((px / dpi) as f32, (py / dpi) as f32).clamp(
            self.logical_rect.min,
            Vec2::new(max.x.next_down(), max.y.next_down()),
        ))
    }
}

/// Coordinated pixel-art camera preset unifying virtual canvas resolution, integer scaling,
/// nearest-neighbor sampling recommendation, pixel-grid camera snapping, and letterbox-safe
/// screen-to-world unprojection across arbitrary window sizes and DPI scales.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelArtPreset2d {
    /// Virtual canvas dimensions in pixels (e.g. `UVec2::new(320, 180)`).
    pub virtual_resolution: UVec2,
    /// Use whole physical-pixel scale factors with centered letterbox/pillarbox bars when the
    /// window can fit at least `1x` the virtual canvas.
    pub integer_scaling: bool,
    /// Snap camera world translation to integer virtual-pixel steps so slow pans never shimmer.
    pub pixel_snap: bool,
    /// Recommend nearest-neighbor sampling for crisp pixel edges.
    pub nearest_sampling: bool,
}

impl Default for PixelArtPreset2d {
    fn default() -> Self {
        Self {
            virtual_resolution: UVec2::new(320, 180),
            integer_scaling: true,
            pixel_snap: true,
            nearest_sampling: true,
        }
    }
}

impl PixelArtPreset2d {
    /// Creates a crisp pixel-art preset with integer scaling, pixel snapping, and nearest sampling.
    #[must_use]
    pub const fn new(virtual_resolution: UVec2) -> Self {
        Self {
            virtual_resolution,
            integer_scaling: true,
            pixel_snap: true,
            nearest_sampling: true,
        }
    }

    #[must_use]
    pub const fn with_integer_scaling(mut self, integer_scaling: bool) -> Self {
        self.integer_scaling = integer_scaling;
        self
    }

    #[must_use]
    pub const fn with_pixel_snap(mut self, pixel_snap: bool) -> Self {
        self.pixel_snap = pixel_snap;
        self
    }

    #[must_use]
    pub const fn with_nearest_sampling(mut self, nearest_sampling: bool) -> Self {
        self.nearest_sampling = nearest_sampling;
        self
    }

    /// Computes the exact integer (or fallback downscale) factor and centered physical/logical
    /// viewport rectangle inside `window_size` (logical points) at `dpi_scale` (physical pixels
    /// per logical point).
    #[must_use]
    pub fn layout(self, window_size: Vec2, dpi_scale: f32) -> Option<PixelArtViewport2d> {
        let m = self.display_mapping(window_size, dpi_scale)?;
        let lo = m.physical_min;
        let hi = [0, 1].map(|i| lo[i] + m.physical_size[i]);
        let rect = m.content_rect();
        Some(PixelArtViewport2d {
            virtual_resolution: self.virtual_resolution,
            dpi_scale,
            scale_factor: m.factor as f32,
            integer_scale: m.integer_scale,
            physical_window: UVec2::from_array(m.available),
            physical_rect: PixelArtRect2d {
                min: Vec2::from_array(lo.map(|n| n as f32)),
                max: Vec2::from_array(hi.map(|n| n as f32)),
            },
            logical_rect: PixelArtRect2d {
                min: rect.min.into(),
                max: rect.max.into(),
            },
            nearest_sampling: self.nearest_sampling,
            scale_f64: m.factor,
            physical_min_f64: lo,
            physical_max_f64: hi,
        })
    }
    /// Snaps a camera world center onto the virtual pixel grid (`1.0` world unit per virtual pixel)
    /// when `pixel_snap` is enabled, keeping sub-pixel camera drift stable during slow motion.
    #[must_use]
    pub fn snap_camera_center(self, camera_center: Vec2) -> Vec2 {
        self.snap_camera_center_with_ppu(camera_center, 1.0)
    }

    /// Snaps a camera world center onto the virtual pixel grid at `pixels_per_world_unit`.
    #[must_use]
    pub fn snap_camera_center_with_ppu(
        self,
        camera_center: Vec2,
        pixels_per_world_unit: f32,
    ) -> Vec2 {
        self.snap_bounded_center(camera_center, pixels_per_world_unit, Vec2::MIN, Vec2::MAX)
    }

    /// The confiner wins on axes where no whole pixel falls inside its interval.
    #[must_use]
    pub fn snap_bounded_center(self, center: Vec2, ppu: f32, min: Vec2, max: Vec2) -> Vec2 {
        if !center.is_finite() || !min.cmple(max).all() {
            return center;
        }
        let continuous = center.clamp(min, max);
        if !self.pixel_snap || !ppu.is_finite() || ppu <= 0.0 {
            return continuous;
        }
        let ppu = f64::from(ppu);
        Vec2::from_array([0, 1].map(|axis| {
            let lo = (f64::from(min[axis]) * ppu).ceil();
            let hi = (f64::from(max[axis]) * ppu).floor();
            if lo > hi {
                return continuous[axis];
            }
            ((f64::from(center[axis]) * ppu).round().clamp(lo, hi) / ppu) as f32
        }))
    }

    /// Returns the sub-pixel fractional remainder removed by [`Self::snap_camera_center`].
    #[must_use]
    pub fn subpixel_remainder(self, camera_center: Vec2) -> Vec2 {
        if !camera_center.is_finite() {
            return Vec2::ZERO;
        }
        camera_center - self.snap_camera_center(camera_center)
    }

    /// Unprojects a logical window pointer position into virtual canvas pixels `[0..w, 0..h)`.
    /// Strictly returns `None` for clicks inside black letterbox/pillarbox bars.
    #[must_use]
    pub fn unproject_to_virtual_pixel(
        self,
        window_pos: Vec2,
        window_size: Vec2,
        dpi_scale: f32,
    ) -> Option<Vec2> {
        self.layout(window_size, dpi_scale)?
            .unproject_to_virtual_pixel(window_pos)
    }

    /// Unprojects a logical window pointer position to 2D world coordinates (`+X` right, `+Y` up)
    /// centered on `camera_center` (pixel-snapped when `self.pixel_snap` is true).
    /// Returns `None` strictly for points inside the black letterbox/pillarbox bars.
    #[must_use]
    pub fn unproject_viewport_point(
        self,
        window_pos: Vec2,
        window_size: Vec2,
        dpi_scale: f32,
        camera_center: Vec2,
    ) -> Option<Vec2> {
        if !camera_center.is_finite() {
            return None;
        }
        let virtual_pixel = self.unproject_to_virtual_pixel(window_pos, window_size, dpi_scale)?;
        let snapped_center = self.snap_camera_center(camera_center);
        let half_w = f64::from(self.virtual_resolution.x) * 0.5;
        let half_h = f64::from(self.virtual_resolution.y) * 0.5;
        let world_x = f64::from(snapped_center.x) + (f64::from(virtual_pixel.x) - half_w);
        let world_y = f64::from(snapped_center.y) + (half_h - f64::from(virtual_pixel.y));
        let world = Vec2::new(world_x as f32, world_y as f32);
        world.is_finite().then_some(world)
    }

    /// Projects a 2D world point visible inside the virtual canvas into logical window coordinates.
    /// Returns `None` when the world point falls outside the virtual canvas bounds.
    #[must_use]
    pub fn project_world_point(
        self,
        world_pos: Vec2,
        window_size: Vec2,
        dpi_scale: f32,
        camera_center: Vec2,
    ) -> Option<Vec2> {
        if !world_pos.is_finite() || !camera_center.is_finite() {
            return None;
        }
        let layout = self.layout(window_size, dpi_scale)?;
        let snapped_center = self.snap_camera_center(camera_center);
        let half_w = f64::from(self.virtual_resolution.x) * 0.5;
        let half_h = f64::from(self.virtual_resolution.y) * 0.5;
        let vx = f64::from(world_pos.x) - f64::from(snapped_center.x) + half_w;
        let vy = half_h - (f64::from(world_pos.y) - f64::from(snapped_center.y));
        layout.virtual_pixel_to_window(Vec2::new(vx as f32, vy as f32))
    }

    /// Returns the matching presentation scale policy for `nara_render_frame`.
    #[must_use]
    pub const fn display_scale(self) -> crate::DisplayScale {
        if self.integer_scaling {
            crate::DisplayScale::IntegerFit
        } else {
            crate::DisplayScale::Fit
        }
    }

    /// Returns the recommended presentation sampling mode (`Nearest` for crisp pixel art).
    #[must_use]
    pub const fn display_sampling(self) -> crate::DisplaySampling {
        if self.nearest_sampling {
            crate::DisplaySampling::Nearest
        } else {
            crate::DisplaySampling::Linear
        }
    }

    /// Builds the coordinated `crate::DisplayMapping2d` for this preset and window.
    #[must_use]
    pub fn display_mapping(
        self,
        window_size: Vec2,
        dpi_scale: f32,
    ) -> Option<crate::DisplayMapping2d> {
        let target = crate::Extent2d::new(self.virtual_resolution.x, self.virtual_resolution.y)?;
        let panel = crate::DisplayRect {
            min: [0.0, 0.0],
            max: [window_size.x, window_size.y],
        };
        crate::DisplayMapping2d::fit(target, panel, dpi_scale, self.display_scale())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn constrained_snap_preserves_continuous_axis_without_grid_points() {
        let p = PixelArtPreset2d::default();
        let min = Vec2::new(-0.9, 0.1);
        let max = Vec2::new(0.9, 0.4);
        let c = Vec2::new(-1., 0.3);
        assert_eq!(p.snap_bounded_center(c, 2., min, max), Vec2::new(-0.5, 0.3));
        assert_eq!(p.snap_bounded_center(c, 0., min, max), Vec2::new(-0.9, 0.3));
    }
    #[test]
    fn fractional_physical_bounds_preserve_half_open_pixel_centers() {
        for transpose in [false, true] {
            for (width, min, max) in [(604., 130.125, 469.875), (624., 124.5, 475.5)] {
                let mut preset = PixelArtPreset2d::default().with_integer_scaling(false);
                let mut size = Vec2::new(width, 600.);
                if transpose {
                    size = Vec2::new(size.y, size.x);
                    preset.virtual_resolution = UVec2::new(180, 320);
                }
                let mapping = preset.display_mapping(size / 1.25, 1.25).unwrap();
                let axis = usize::from(!transpose);
                assert_eq!(mapping.physical_edges()[axis], min);
                assert_eq!(mapping.physical_edges()[axis + 2], max);
                let sample = |p| {
                    let mut point = [100.5; 2];
                    point[axis] = p;
                    mapping.panel_to_target_physical(point)
                };
                if width == 604. {
                    assert_eq!(sample(224.5).unwrap()[axis], 50.);
                } else {
                    assert!(sample(124.5).is_some());
                    assert!(sample(475.5).is_none());
                }
            }
        }
    }
    #[test]
    fn golden_physical_edges_and_round_trips() {
        let preset = PixelArtPreset2d::default();
        let mut seed = 71_u32;
        for (dpi, w, h, k, x, y, scale) in [
            (1., 800., 600., 2, 80., 120., 2.),
            (1.25, 800., 600., 3, 20., 105., 3.),
            (1.5, 800., 600., 3, 120., 180., 3.),
            (2., 800., 600., 5, 0., 150., 5.),
            (1., 801., 601., 2, 81., 121., 2.),
            (1., 159., 90., 0, 0., 0.28125, 159. / 320.),
        ] {
            let size = Vec2::new(w, h);
            let layout = preset.layout(size, dpi).unwrap();
            let mapping = preset.display_mapping(size, dpi).unwrap();
            assert_eq!(layout.integer_scale, k);
            assert_eq!(layout.scale_factor, scale);
            assert_eq!(layout.physical_rect.min, Vec2::new(x, y));
            assert_eq!(
                layout.physical_rect.max,
                Vec2::new(x, y) + Vec2::new(320., 180.) * scale
            );
            let center = (layout.physical_rect.min + layout.physical_rect.max) / (2. * dpi);
            assert_eq!(
                mapping.panel_to_target(center.to_array()),
                Some([160., 90.])
            );
            for axis in 0..2 {
                for (edge, inside) in [
                    (layout.logical_rect.min[axis], true),
                    (layout.logical_rect.max[axis], false),
                ] {
                    for (v, ok) in [
                        (edge.next_down(), !inside),
                        (edge, inside),
                        (edge.next_up(), inside),
                    ] {
                        let mut p = center;
                        p[axis] = v;
                        assert_eq!(mapping.panel_to_target(p.to_array()).is_some(), ok);
                        assert_eq!(layout.unproject_to_virtual_pixel(p).is_some(), ok);
                    }
                }
            }
            for _ in 0..1000 {
                let pixel = Vec2::from_array([320., 180.].map(|n| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    n * ((seed >> 8) as f32 / 16777216.)
                }));
                let pos = layout.virtual_pixel_to_window(pixel).unwrap();
                let back = Vec2::from_array(mapping.panel_to_target(pos.to_array()).unwrap());
                assert!(back.distance(pixel) <= 0.001);
            }
        }
        assert!(preset.layout(Vec2::ONE, f32::NAN).is_none());
        assert!(
            PixelArtPreset2d::new(UVec2::ZERO)
                .layout(Vec2::ONE, 1.)
                .is_none()
        );
        assert_eq!(
            preset.snap_camera_center(Vec2::new(-0.5, 0.5)),
            Vec2::new(-1., 1.)
        );
    }
}
