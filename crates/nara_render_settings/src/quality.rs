use std::{fmt, str::FromStr};

/// Preset for applications to scale their render settings explicitly, relative to High.
/// Parsing a preset does not change a camera or install any effects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RenderQualityTier {
    Low,
    Medium,
    #[default]
    High,
    Ultra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected low, medium, high or ultra")]
pub struct ParseRenderQualityError;
impl fmt::Display for RenderQualityTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}
impl FromStr for RenderQualityTier {
    type Err = ParseRenderQualityError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or(ParseRenderQualityError)
    }
}
impl RenderQualityTier {
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Low, Self::Medium, Self::High, Self::Ultra]
            .into_iter()
            .find(|tier| tier.label().eq_ignore_ascii_case(s.trim()))
    }
    const fn label(self) -> &'static str {
        ["low", "medium", "high", "ultra"][self as usize]
    }
    #[must_use]
    pub const fn shadow_resolution_scale(self) -> f32 {
        [0.5, 0.75, 1., 2.][self as usize]
    }
    #[must_use]
    pub const fn shadow_distance_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }
    #[must_use]
    pub const fn cloud_resolution_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }
    #[must_use]
    pub const fn cloud_step_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }
    #[must_use]
    pub const fn foliage_distance_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.25][self as usize]
    }
    #[must_use]
    pub const fn foliage_density_scale(self) -> f32 {
        [0.35, 0.65, 1., 1.25][self as usize]
    }
    #[must_use]
    pub const fn reflection_resolution_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }
    #[must_use]
    pub const fn fog_grid_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.25][self as usize]
    }
    #[must_use]
    pub const fn gtao_half_resolution(self) -> bool {
        matches!(self, Self::Low | Self::Medium)
    }
    #[must_use]
    pub const fn gi_enabled(self) -> bool {
        matches!(self, Self::High | Self::Ultra)
    }
    #[must_use]
    pub const fn sscs_enabled(self) -> bool {
        !matches!(self, Self::Low)
    }
    #[must_use]
    pub const fn min_screen_pixels(self) -> f32 {
        [2.0, 1.25, 0.75, 0.0][self as usize]
    }
    #[must_use]
    pub const fn shadow_min_texels(self) -> f32 {
        [3.0, 2.0, 1.25, 0.0][self as usize]
    }
}
#[test]
fn tier_round_trip() {
    use RenderQualityTier::*;
    assert_eq!(RenderQualityTier::default(), High);
    for tier in [Low, Medium, High, Ultra] {
        assert_eq!(tier.to_string().parse(), Ok(tier));
    }
    assert_eq!(RenderQualityTier::parse(" MEDIUM "), Some(Medium));
    assert!(Low.gtao_half_resolution() && !High.gtao_half_resolution());
}
