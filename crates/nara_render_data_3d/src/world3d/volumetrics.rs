use crate::sanitize::finite_or as finite;
use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_reflect::Schema;
use nara_render_data::RenderQualityTier;

fn sanitized_tint(color: Color) -> Color {
    Color::rgba(
        finite(color.r, 0.0).clamp(0.0, nara_core::MAX_HALF_FLOAT),
        finite(color.g, 0.0).clamp(0.0, nara_core::MAX_HALF_FLOAT),
        finite(color.b, 0.0).clamp(0.0, nara_core::MAX_HALF_FLOAT),
        finite(color.a, 1.0).clamp(0.0, 1.0),
    )
}
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.VolumetricClouds3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
pub struct VolumetricClouds3d {
    pub enabled: bool,
    /// Radius in metres of the planet beneath the view.
    pub planet_radius: f32,
    pub base_altitude: f32,
    pub layer_thickness: f32,
    pub coverage: f32,
    pub density: f32,
    pub detail_erosion: f32,
    /// Couple cloud drift and shadow gusts to the active [`WorldWind3d`].
    pub use_world_wind: bool,
    pub wind_velocity: Vec2,
    pub cloud_scale: f32,
    /// Reciprocal of the weather tile's world-space width in metres.
    pub weather_scale: f32,
    pub weather_contrast: f32,
    /// Favors broad tops on vertically developed clouds.
    pub anvil_bias: f32,
    pub temporal_blend: f32,
    pub shadow_strength: f32,
    /// Width in metres of the square ground shadow projection around each view.
    pub shadow_extent: f32,
    pub ray_steps: u32,
    pub light_steps: u32,
    pub forward_scattering: f32,
    pub silver_lining: f32,
    /// Reflectance tint for the ambient and multiply scattered light from this view.
    pub ambient_tint: Color,
    pub resolution_scale: f32,
}

impl Default for VolumetricClouds3d {
    fn default() -> Self {
        Self {
            enabled: true,
            planet_radius: 500_000.0,
            base_altitude: 140.0,
            layer_thickness: 130.0,
            coverage: 0.48,
            density: 0.045,
            detail_erosion: 0.35,
            use_world_wind: true,
            wind_velocity: Vec2::new(4.5, 1.8),
            cloud_scale: 0.0022,
            weather_scale: 1.0 / 12_000.0,
            weather_contrast: 0.92,
            anvil_bias: 0.25,
            temporal_blend: 0.88,
            shadow_strength: 0.72,
            shadow_extent: 4096.0,
            ray_steps: 32,
            light_steps: 6,
            forward_scattering: 0.68,
            silver_lining: 0.45,
            ambient_tint: Color::WHITE,
            resolution_scale: 0.5,
        }
    }
}

impl VolumetricClouds3d {
    render_setters!(
        with_enabled(enabled: bool),
        with_coverage(coverage: f32),
        with_density(density: f32),
        with_temporal_blend(temporal_blend: f32),
        with_shadow_strength(shadow_strength: f32),
        with_ray_steps(ray_steps: u32),
        with_light_steps(light_steps: u32),
        with_resolution_scale(resolution_scale: f32),
    );

    pub fn for_quality_tier(tier: RenderQualityTier) -> Self {
        Self::default().with_quality_tier(tier)
    }

    /// Scales sampling budgets by the quality tier without changing authored weather settings.
    #[must_use]
    pub fn with_quality_tier(mut self, tier: RenderQualityTier) -> Self {
        let defaults = Self::default();
        let scale = tier.cloud_step_scale();
        self.ray_steps =
            ((f64::from(self.ray_steps) * f64::from(scale)).round() as u32).clamp(8, 64);
        self.light_steps =
            ((f64::from(self.light_steps) * f64::from(scale)).round() as u32).clamp(2, 12);
        let resolution = finite(self.resolution_scale, defaults.resolution_scale);
        self.resolution_scale = (resolution * tier.cloud_resolution_scale()).clamp(0.25, 1.0);
        self
    }

    /// Replaces nonfinite settings and clamps the layer, scattering, and sampling budget.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let defaults = Self::default();
        let wind = |value, fallback| finite(value, fallback).clamp(-1000.0, 1000.0);
        let planet_radius =
            finite(self.planet_radius, defaults.planet_radius).clamp(10_000.0, 100_000_000.0);
        Self {
            enabled: self.enabled,
            planet_radius,
            base_altitude: finite(self.base_altitude, defaults.base_altitude)
                .clamp((-planet_radius + 1.0).max(-16_000.0), 16_000.0),
            layer_thickness: finite(self.layer_thickness, defaults.layer_thickness)
                .clamp(0.01, 8192.0),
            coverage: finite(self.coverage, defaults.coverage).clamp(0.0, 1.0),
            density: finite(self.density, defaults.density).clamp(0.0, 2.0),
            detail_erosion: finite(self.detail_erosion, defaults.detail_erosion).clamp(0.0, 1.0),
            use_world_wind: self.use_world_wind,
            wind_velocity: Vec2::new(
                wind(self.wind_velocity.x, defaults.wind_velocity.x),
                wind(self.wind_velocity.y, defaults.wind_velocity.y),
            ),
            cloud_scale: finite(self.cloud_scale, defaults.cloud_scale).clamp(1e-5, 1.0),
            weather_scale: finite(self.weather_scale, defaults.weather_scale).clamp(1e-7, 0.02),
            weather_contrast: finite(self.weather_contrast, defaults.weather_contrast)
                .clamp(0.0, 2.0),
            anvil_bias: finite(self.anvil_bias, defaults.anvil_bias).clamp(0.0, 1.0),
            temporal_blend: finite(self.temporal_blend, defaults.temporal_blend).clamp(0.0, 0.97),
            shadow_strength: finite(self.shadow_strength, defaults.shadow_strength).clamp(0.0, 1.0),
            shadow_extent: finite(self.shadow_extent, defaults.shadow_extent)
                .clamp(64.0, 100_000.0),
            ray_steps: self.ray_steps.clamp(8, 64),
            light_steps: self.light_steps.clamp(2, 12),
            forward_scattering: finite(self.forward_scattering, defaults.forward_scattering)
                .clamp(0.0, 0.95),
            silver_lining: finite(self.silver_lining, defaults.silver_lining).clamp(0.0, 1.0),
            ambient_tint: sanitized_tint(self.ambient_tint),
            resolution_scale: finite(self.resolution_scale, defaults.resolution_scale)
                .clamp(0.25, 1.0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.VolumetricGodrays3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
pub struct VolumetricGodrays3d {
    pub enabled: bool,
    pub intensity: f32,
    pub density: f32,
    pub anisotropy: f32,
    pub temporal_blend: f32,
    pub dust_strength: f32,
    /// Base dust noise frequency in inverse metres.
    pub dust_scale: f32,
    pub max_distance: f32,
    pub ray_steps: u32,
    /// Multiplies the directional light scattered by this view's shafts.
    pub tint: Color,
    pub resolution_scale: f32,
}

impl Default for VolumetricGodrays3d {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: 0.42,
            density: 0.022,
            anisotropy: 0.78,
            temporal_blend: 0.78,
            dust_strength: 0.52,
            dust_scale: 0.11,
            max_distance: 110.0,
            ray_steps: 24,
            tint: Color::WHITE,
            resolution_scale: 0.5,
        }
    }
}

impl VolumetricGodrays3d {
    render_setters!(
        with_enabled(enabled: bool),
        with_intensity(intensity: f32),
        with_density(density: f32),
        with_temporal_blend(temporal_blend: f32),
        with_max_distance(max_distance: f32),
        with_ray_steps(ray_steps: u32),
        with_tint(tint: Color),
        with_resolution_scale(resolution_scale: f32),
    );

    /// Applies the tier's Godray preset. Apply explicit overrides after this call.
    #[must_use]
    pub fn with_quality_tier(mut self, tier: RenderQualityTier) -> Self {
        self.enabled = tier.godrays_enabled();
        self.ray_steps = tier.godrays_ray_steps();
        self.resolution_scale = tier.godrays_resolution_scale();
        self
    }

    /// Replaces nonfinite settings and clamps scattering, range, and the sampling budget.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            enabled: self.enabled,
            intensity: finite(self.intensity, defaults.intensity).clamp(0.0, 64.0),
            density: finite(self.density, defaults.density).clamp(0.0, 2.0),
            anisotropy: finite(self.anisotropy, defaults.anisotropy).clamp(-0.95, 0.95),
            temporal_blend: finite(self.temporal_blend, defaults.temporal_blend).clamp(0.0, 0.97),
            dust_strength: finite(self.dust_strength, defaults.dust_strength).clamp(0.0, 1.0),
            dust_scale: finite(self.dust_scale, defaults.dust_scale).clamp(1e-4, 4.0),
            max_distance: finite(self.max_distance, defaults.max_distance).clamp(0.0, 20_000.0),
            ray_steps: self.ray_steps.clamp(8, 48),
            tint: sanitized_tint(self.tint),
            resolution_scale: finite(self.resolution_scale, defaults.resolution_scale)
                .clamp(0.25, 1.0),
        }
    }
}
