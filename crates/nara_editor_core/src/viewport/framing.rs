use nara_core::{UVec2, Vec2};

use super::WorldPoint;

/// Optional 2D game framing-box guide overlaid in the 2D editor viewport so pixel-art authors
/// can verify virtual-canvas composition without altering default Studio captures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraFramingGuide2d {
    pub enabled: bool,
    pub virtual_resolution: UVec2,
    pub center: WorldPoint,
    /// World units per virtual pixel (defaults to `1.0`).
    pub world_units_per_pixel: f32,
    /// Optional inner action-safe inset fraction in `0.0..0.5` (for example `Some(0.05)`).
    pub safe_inset: Option<f32>,
}

impl Default for CameraFramingGuide2d {
    fn default() -> Self {
        Self {
            enabled: false,
            virtual_resolution: UVec2::new(320, 180),
            center: WorldPoint(Vec2::ZERO),
            world_units_per_pixel: 1.0,
            safe_inset: None,
        }
    }
}

impl CameraFramingGuide2d {
    /// Creates an enabled pixel-art framing guide centered at the world origin.
    #[must_use]
    pub const fn pixel_art(virtual_resolution: UVec2) -> Self {
        Self {
            enabled: true,
            virtual_resolution,
            center: WorldPoint(Vec2::ZERO),
            world_units_per_pixel: 1.0,
            safe_inset: None,
        }
    }

    #[must_use]
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    #[must_use]
    pub const fn with_center(mut self, center: WorldPoint) -> Self {
        self.center = center;
        self
    }

    #[must_use]
    pub const fn with_world_units_per_pixel(mut self, world_units_per_pixel: f32) -> Self {
        self.world_units_per_pixel = world_units_per_pixel;
        self
    }

    #[must_use]
    pub const fn with_safe_inset(mut self, safe_inset: Option<f32>) -> Self {
        self.safe_inset = safe_inset;
        self
    }

    #[must_use]
    pub fn world_size(self) -> Option<Vec2> {
        if self.virtual_resolution.x == 0
            || self.virtual_resolution.y == 0
            || !self.center.0.is_finite()
            || !self.world_units_per_pixel.is_finite()
            || self.world_units_per_pixel <= 0.0
        {
            return None;
        }
        let size = Vec2::new(
            self.virtual_resolution.x as f32 * self.world_units_per_pixel,
            self.virtual_resolution.y as f32 * self.world_units_per_pixel,
        );
        (size.is_finite() && size.min_element() > 0.0).then_some(size)
    }

    /// Returns the 4 world-space corners of the virtual canvas frame in counter-clockwise order
    /// when enabled and valid.
    #[must_use]
    pub fn world_corners(self) -> Option<[Vec2; 4]> {
        if !self.enabled {
            return None;
        }
        let half = self.world_size()? * 0.5;
        rect_corners(self.center.0, half)
    }

    /// Returns the 4 world-space corners of the optional inner safe-area rectangle when enabled
    /// and `safe_inset` is in `(0.0, 0.5)`.
    #[must_use]
    pub fn safe_corners(self) -> Option<[Vec2; 4]> {
        if !self.enabled {
            return None;
        }
        let inset = self.safe_inset?;
        if !inset.is_finite() || inset == 0.0 || !(0.0..0.5).contains(&inset) {
            return None;
        }
        let half = self.world_size()? * (0.5 - inset);
        rect_corners(self.center.0, half)
    }

    #[must_use]
    pub fn aspect_ratio(self) -> Option<f32> {
        if self.virtual_resolution.x == 0 || self.virtual_resolution.y == 0 {
            return None;
        }
        Some(self.virtual_resolution.x as f32 / self.virtual_resolution.y as f32)
    }
}

fn rect_corners(center: Vec2, half: Vec2) -> Option<[Vec2; 4]> {
    let min = center - half;
    let max = center + half;
    let corners = [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)];
    corners.iter().all(|pt| pt.is_finite()).then_some(corners)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_guide_defaults_disabled_and_computes_exact_world_and_safe_corners() {
        let default_guide = CameraFramingGuide2d::default();
        assert!(!default_guide.enabled);
        assert_eq!(default_guide.virtual_resolution, UVec2::new(320, 180));
        assert!(default_guide.world_corners().is_none());
        assert!(default_guide.safe_corners().is_none());

        let guide = CameraFramingGuide2d::pixel_art(UVec2::new(320, 180))
            .with_center(WorldPoint(Vec2::new(10.0, -20.0)))
            .with_safe_inset(Some(0.05));
        let corners = guide.world_corners().unwrap();
        assert_eq!(
            corners,
            [
                Vec2::new(-150.0, -110.0),
                Vec2::new(170.0, -110.0),
                Vec2::new(170.0, 70.0),
                Vec2::new(-150.0, 70.0),
            ]
        );
        let safe = guide.safe_corners().unwrap();
        assert_eq!(
            safe,
            [
                Vec2::new(-134.0, -101.0),
                Vec2::new(154.0, -101.0),
                Vec2::new(154.0, 61.0),
                Vec2::new(-134.0, 61.0),
            ]
        );
        assert!((guide.aspect_ratio().unwrap() - (16.0 / 9.0)).abs() < 1e-6);
    }
}
