use crate::GpuDrivenConfig;
use nara_ecs::Resource;
use std::{fmt, str::FromStr};

/// Preset for applications to scale their render settings explicitly, relative to High.
/// Parsing a preset does not change a camera or install any effects.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Resource,
    nara_reflect::SchemaValue,
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RenderQualityTier {
    #[schema(discriminant = 0)]
    Low,
    #[schema(discriminant = 1)]
    Medium,
    #[default]
    #[schema(discriminant = 2)]
    High,
    #[schema(discriminant = 3)]
    Ultra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected low, medium, high or ultra")]
pub struct ParseRenderQualityError;
impl fmt::Display for RenderQualityTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
impl FromStr for RenderQualityTier {
    type Err = ParseRenderQualityError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or(ParseRenderQualityError)
    }
}
impl RenderQualityTier {
    /// Presets ordered by increasing rendering cost.
    pub const ALL: [Self; 4] = [Self::Low, Self::Medium, Self::High, Self::Ultra];

    /// Replaces the two culling thresholds, preserving the requested submission mode and shadow path.
    #[must_use]
    pub const fn apply_to_gpu_driven(self, config: GpuDrivenConfig) -> GpuDrivenConfig {
        config
            .with_min_screen_pixels(self.min_screen_pixels())
            .with_shadow_min_texels(self.shadow_min_texels())
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|tier| tier.as_str().eq_ignore_ascii_case(s.trim()))
    }
    /// Lowercase spelling accepted by `FromStr`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        ["low", "medium", "high", "ultra"][self as usize]
    }

    /// Multiplier for each side of a shadow cascade or local atlas tile.
    #[must_use]
    pub const fn shadow_resolution_scale(self) -> f32 {
        [0.5, 0.75, 1., 2.][self as usize]
    }

    /// Multiplier for the directional shadow range in world units.
    #[must_use]
    pub const fn shadow_distance_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }

    /// Multiplier for each dimension of the cloud render targets.
    #[must_use]
    pub const fn cloud_resolution_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }

    /// Multiplier for the cloud marching step counts.
    #[must_use]
    pub const fn cloud_step_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }

    #[must_use]
    pub const fn godrays_enabled(self) -> bool {
        !matches!(self, Self::Low)
    }
    #[must_use]
    pub const fn godrays_resolution_scale(self) -> f32 {
        [0.25, 0.25, 0.25, 0.5][self as usize]
    }
    #[must_use]
    pub const fn godrays_ray_steps(self) -> u32 {
        [8, 8, 12, 20][self as usize]
    }
    #[must_use]
    pub const fn terrain_ring_resolution(self) -> u32 {
        [64, 96, 128, 128][self as usize]
    }
    #[must_use]
    pub const fn forest_lod_distances(self) -> [f32; 2] {
        [[18., 42.], [28., 65.], [38., 85.], [47., 108.]][self as usize]
    }
    #[must_use]
    pub const fn planar_reflection_enabled(self) -> bool {
        !matches!(self, Self::Low)
    }

    /// Multiplier for foliage visibility and LOD distances.
    #[must_use]
    pub const fn foliage_distance_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.25][self as usize]
    }

    /// Blades per unit area relative to High. Divide spacing by the square root of this value.
    #[must_use]
    pub const fn foliage_density_scale(self) -> f32 {
        [0.35, 0.65, 1., 1.25][self as usize]
    }

    /// Multiplier for each dimension of a reflection target.
    #[must_use]
    pub const fn reflection_resolution_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.5][self as usize]
    }

    /// Multiplier for each axis of the volumetric fog grid.
    #[must_use]
    pub const fn fog_grid_scale(self) -> f32 {
        [0.5, 0.75, 1., 1.25][self as usize]
    }

    /// Reserve full-resolution ambient occlusion for Ultra.
    #[must_use]
    pub const fn gtao_half_resolution(self) -> bool {
        !matches!(self, Self::Ultra)
    }

    /// Enable indirect lighting on High and Ultra.
    #[must_use]
    pub const fn gi_enabled(self) -> bool {
        matches!(self, Self::High | Self::Ultra)
    }

    /// Enable screen-space contact shadows on Medium and above.
    #[must_use]
    pub const fn sscs_enabled(self) -> bool {
        !matches!(self, Self::Low)
    }

    /// Minimum projected diameter in physical pixels. Zero disables size culling.
    #[must_use]
    pub const fn min_screen_pixels(self) -> f32 {
        [2.0, 1.25, 0.75, 0.0][self as usize]
    }

    /// Minimum shadow diameter in texels. Zero disables size culling.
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
    assert_eq!(
        [Low, Medium, High, Ultra].map(RenderQualityTier::gtao_half_resolution),
        [true, true, true, false]
    );
}

#[test]
fn tiers_are_resources_and_preserve_submission_choices() {
    use crate::GpuDrivenMode;
    fn resource<T: Resource>() {}
    resource::<RenderQualityTier>();
    assert_eq!(
        RenderQualityTier::ALL.map(RenderQualityTier::as_str),
        ["low", "medium", "high", "ultra"]
    );
    let config = GpuDrivenConfig::new(GpuDrivenMode::CpuDirect).with_shadow_indirect(false);
    for tier in RenderQualityTier::ALL {
        let scaled = tier.apply_to_gpu_driven(config);
        assert_eq!(scaled.mode, config.mode);
        assert!(!scaled.shadow_indirect);
        assert_eq!(scaled.min_screen_pixels, tier.min_screen_pixels());
        assert_eq!(scaled.shadow_min_texels, tier.shadow_min_texels());
    }
}

#[test]
fn tiers_round_trip_as_dynamic_values() {
    use nara_reflect::SchemaValue;
    for tier in RenderQualityTier::ALL {
        let value = tier.encode().unwrap();
        assert_eq!(
            RenderQualityTier::decode((&value).into(), "tier").unwrap(),
            tier
        );
    }
}

nara_reflect::__schema_postcard_methods! {
    #[test]
    fn tiers_have_stable_postcard_tags() {
        use nara_reflect::SchemaValue;
        for (tag, tier) in RenderQualityTier::ALL.into_iter().enumerate() {
            let bytes = tier.encode_value_postcard().unwrap();
            assert_eq!(bytes, [tag as u8]);
            assert_eq!(RenderQualityTier::decode_value_postcard(&bytes).unwrap(), tier);
        }
    }
}

#[test]
fn landscape_budgets_at_900p() {
    use RenderQualityTier as Tier;
    assert_eq!(
        Tier::ALL.map(Tier::terrain_ring_resolution),
        [64, 96, 128, 128]
    );
    assert_eq!(
        Tier::ALL.map(Tier::planar_reflection_enabled),
        [false, true, true, true]
    );
    assert_eq!(
        Tier::ALL.map(Tier::forest_lod_distances),
        [[18., 42.], [28., 65.], [38., 85.], [47., 108.]]
    );
    assert_eq!(
        Tier::ALL.map(|tier| {
            let scale = tier.godrays_resolution_scale();
            u32::from(tier.godrays_enabled())
                * (1600. * scale) as u32
                * (900. * scale) as u32
                * tier.godrays_ray_steps()
        }),
        [0, 720_000, 1_080_000, 7_200_000]
    );
}
