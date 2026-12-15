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
    /// Width and height of each directional cascade, in texels.
    pub cascade_resolution: u32,
    /// Atlas tile budget per view. Spot lights use one tile and point lights use six.
    pub local_shadow_budget: u32,
    /// Width and height of one local shadow tile, in texels.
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
        self.cascade_resolution = scale(self.cascade_resolution);
        self.local_shadow_resolution = scale(self.local_shadow_resolution);
        self.shadow_distance *= tier.shadow_distance_scale();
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
