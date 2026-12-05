//! Settings for directional cascades and the local shadow atlas.

use nara_ecs::{Component, Resource};

/// Per-world shadow settings. Insert the resource to override the renderer defaults.
#[derive(Debug, Clone, Copy, PartialEq, Resource)]
pub struct ShadowConfig3d {
    /// Maximum directional shadow distance from the camera's near plane, in world units.
    pub shadow_distance: f32,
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
    pub(crate) fn resolved(mut self) -> Self {
        let defaults = Self::default();
        self.shadow_distance = nonnegative(self.shadow_distance, defaults.shadow_distance);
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
    pub(crate) fn filter(self, config: ShadowConfig3d) -> [f32; 4] {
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

/// Excludes a mesh from directional and local shadow maps.
#[derive(Debug, Default, Clone, Copy, Component)]
pub struct NotShadowCaster;

/// Shades a mesh with full direct visibility to each light.
#[derive(Debug, Default, Clone, Copy, Component)]
pub struct NotShadowReceiver;
