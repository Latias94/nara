use crate::RenderQualityTier;
use nara_ecs::{Component, Resource};

/// Per-world shadow settings. Insert the resource to override the renderer defaults.
#[derive(Debug, Clone, Copy, PartialEq, Resource)]
pub struct ShadowConfig3d {
    /// Maximum directional shadow distance from the camera's near plane, in world units.
    pub shadow_distance: f32,
    /// Prefer progressively coarser MultiMesh LODs on outer directional cascades.
    pub cascade_lod_bias: bool,
    /// Scales the camera distance used for MultiMesh shadow LOD thresholds.
    pub lod_distance_scale: f32,
    /// Side of each directional cascade in texels. Zero disables cascades.
    pub cascade_resolution: u32,
    /// Atlas tile budget per view. Spot lights use one tile and point lights use six.
    pub local_shadow_budget: u32,
    /// Requested local shadow tile side in texels. Zero disables local shadows.
    /// The renderer may reduce this side to fit all budgeted faces on the device.
    pub local_shadow_resolution: u32,
    /// Fraction of the cascade interval used to blend into the next cascade.
    pub cascade_overlap: f32,
    /// Multiplier for the receiver depth bias of each shadow projection.
    pub depth_bias: f32,
    /// Multiplier for the normal offset of each shadow projection.
    pub normal_bias: f32,
    /// Radius of the soft shadow filter, in shadow texels.
    pub softness: f32,
}

impl Default for ShadowConfig3d {
    fn default() -> Self {
        Self {
            shadow_distance: 128.0,
            cascade_lod_bias: true,
            lod_distance_scale: 1.0,
            cascade_resolution: 1024,
            local_shadow_budget: 64,
            local_shadow_resolution: 512,
            cascade_overlap: 0.10,
            depth_bias: 1.0,
            normal_bias: 1.0,
            softness: 1.4,
        }
    }
}

impl ShadowConfig3d {
    /// Minimum usable cascade side, including filtering and texel snapping margins.
    pub const MIN_CASCADE_RESOLUTION: u32 = 8;

    #[must_use]
    pub fn for_quality_tier(tier: RenderQualityTier) -> Self {
        Self::default().with_quality_tier(tier)
    }

    /// Scales the current High-quality baseline once, keeping zero resolutions disabled.
    #[must_use]
    pub fn with_quality_tier(mut self, tier: RenderQualityTier) -> Self {
        let scale = |size: u32| {
            (f64::from(size) * f64::from(tier.shadow_resolution_scale())).round() as u32
        };
        if self.cascade_resolution != 0 {
            self.cascade_resolution =
                scale(self.cascade_resolution).max(Self::MIN_CASCADE_RESOLUTION);
        }
        self.local_shadow_resolution = scale(self.local_shadow_resolution);
        let distance = nonnegative(self.shadow_distance, Self::default().shadow_distance);
        self.shadow_distance = (f64::from(distance) * f64::from(tier.shadow_distance_scale()))
            .min(f64::from(f32::MAX)) as f32;
        self
    }

    #[must_use]
    pub const fn with_cascade_resolution(mut self, cascade_resolution: u32) -> Self {
        self.cascade_resolution = cascade_resolution;
        self
    }

    #[must_use]
    pub const fn with_shadow_distance(mut self, shadow_distance: f32) -> Self {
        self.shadow_distance = shadow_distance;
        self
    }

    #[must_use]
    pub const fn with_softness(mut self, softness: f32) -> Self {
        self.softness = softness;
        self
    }

    #[must_use]
    pub const fn with_cascade_overlap(mut self, cascade_overlap: f32) -> Self {
        self.cascade_overlap = cascade_overlap;
        self
    }

    #[must_use]
    pub const fn with_local_shadow_resolution(mut self, local_shadow_resolution: u32) -> Self {
        self.local_shadow_resolution = local_shadow_resolution;
        self
    }

    /// Resolves invalid distances and filter parameters against the renderer defaults.
    #[must_use]
    pub fn resolved(mut self) -> Self {
        let defaults = Self::default();
        self.shadow_distance = nonnegative(self.shadow_distance, defaults.shadow_distance);
        self.lod_distance_scale = nonnegative(self.lod_distance_scale, defaults.lod_distance_scale);
        self.cascade_overlap = nonnegative(self.cascade_overlap, defaults.cascade_overlap).min(1.0);
        self.depth_bias = nonnegative(self.depth_bias, defaults.depth_bias);
        self.normal_bias = nonnegative(self.normal_bias, defaults.normal_bias);
        self.softness = nonnegative(self.softness, defaults.softness);
        self
    }
}

/// Per-light shadow filter overrides for directional, point, and spot lights.
/// Omitted values inherit the corresponding [`ShadowConfig3d`] setting.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component)]
pub struct ShadowBias3d {
    pub depth_bias: Option<f32>,
    pub normal_bias: Option<f32>,
    pub softness: Option<f32>,
}

impl ShadowBias3d {
    pub fn filter(self, config: ShadowConfig3d) -> [f32; 4] {
        [
            self.depth_bias.map_or(config.depth_bias, |bias| {
                nonnegative(bias, config.depth_bias)
            }),
            self.normal_bias.map_or(config.normal_bias, |bias| {
                nonnegative(bias, config.normal_bias)
            }),
            self.softness.map_or(config.softness, |radius| {
                nonnegative(radius, config.softness)
            }),
            0.0,
        ]
    }
}

fn nonnegative(value: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        fallback
    }
}

#[test]
fn tier_scaling_preserves_disabled_and_usable_cascades() {
    for (side, expected) in [
        (0, [0; 4]),
        (7, [8, 8, 8, 14]),
        (8, [8, 8, 8, 16]),
        (12, [8, 9, 12, 24]),
        (13, [8, 10, 13, 26]),
    ] {
        let config = ShadowConfig3d::default()
            .with_cascade_resolution(side)
            .with_local_shadow_resolution(0);
        assert_eq!(
            RenderQualityTier::ALL.map(|tier| {
                let scaled = config.with_quality_tier(tier);
                assert_eq!(scaled.local_shadow_resolution, 0);
                scaled.cascade_resolution
            }),
            expected
        );
    }
}

#[test]
fn shadow_distance_saturates_before_narrowing() {
    for tier in RenderQualityTier::ALL {
        for distance in [
            f32::MAX,
            3e38,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            0.,
        ] {
            let config = ShadowConfig3d::default()
                .with_shadow_distance(distance)
                .with_quality_tier(tier);
            let baseline = if distance.is_finite() { distance } else { 128. };
            assert_eq!(
                config.shadow_distance,
                (baseline * tier.shadow_distance_scale()).min(f32::MAX)
            );
            assert_eq!(config, config.resolved());
        }
    }
}
