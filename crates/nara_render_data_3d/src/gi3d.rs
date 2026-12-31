use nara_core::{Color, UVec3, Vec3};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, PackedU32, Schema, SchemaValue};
use nara_scene::spatial::Transform;

use nara_render_data::{RenderLayers, RenderQualityTier};

/// Per-camera screen-space diffuse bounce from the last committed opaque frame.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.SsilSettings",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct SsilSettings {
    pub enabled: bool,
    pub intensity: f32,
    pub radius: f32,
    pub max_radiance: f32,
    pub temporal_blend: f32,
    /// Fraction of last frame's indirect irradiance that may feed the next bounce.
    pub bounce_limit: f32,
}

impl Default for SsilSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: 0.6,
            radius: 2.0,
            max_radiance: 8.0,
            temporal_blend: 0.5,
            bounce_limit: 0.25,
        }
    }
}

impl SsilSettings {
    #[must_use]
    pub fn for_quality_tier(tier: RenderQualityTier) -> Self {
        Self::default().with_quality_tier(tier)
    }

    /// Sets only the `enabled` flag, retaining the authored effect parameters.
    #[must_use]
    pub const fn with_quality_tier(mut self, tier: RenderQualityTier) -> Self {
        self.enabled = tier.gi_enabled();
        self
    }

    pub fn sanitized(self) -> Self {
        Self {
            enabled: self.enabled,
            intensity: bounded(self.intensity, 0.0, 4.0),
            radius: bounded(self.radius, 0.0, 128.0),
            max_radiance: bounded(self.max_radiance, 0.0, 64.0),
            temporal_blend: bounded(self.temporal_blend, 0.0, 0.95),
            bounce_limit: bounded(self.bounce_limit, 0.0, 0.5),
        }
    }

    pub fn is_active(self) -> bool {
        let settings = self.sanitized();
        settings.enabled
            && settings.intensity > 0.0
            && settings.radius > 0.0
            && settings.max_radiance > 0.0
    }
}

/// Per-camera contact visibility for the selected directional cascade caster.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.SscsSettings",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct SscsSettings {
    pub enabled: bool,
    pub max_distance: f32,
    pub step_count: u32,
    pub thickness: f32,
    /// Begin fading at this fraction of the ray length.
    pub fade_start: f32,
    pub intensity: f32,
}

impl Default for SscsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_distance: 0.75,
            step_count: 24,
            thickness: 0.08,
            fade_start: 0.5,
            intensity: 1.0,
        }
    }
}

impl SscsSettings {
    #[must_use]
    pub fn for_quality_tier(tier: RenderQualityTier) -> Self {
        Self::default().with_quality_tier(tier)
    }

    /// Sets only the `enabled` flag, retaining the authored effect parameters.
    #[must_use]
    pub const fn with_quality_tier(mut self, tier: RenderQualityTier) -> Self {
        self.enabled = tier.sscs_enabled();
        self
    }

    pub fn sanitized(self) -> Self {
        Self {
            enabled: self.enabled,
            max_distance: bounded(self.max_distance, 0.0, 64.0),
            step_count: self.step_count.clamp(1, 64),
            thickness: bounded(self.thickness, 0.0, 8.0),
            fade_start: bounded(self.fade_start, 0.0, 0.99),
            intensity: bounded(self.intensity, 0.0, 1.0),
        }
    }

    pub fn is_active(self) -> bool {
        let settings = self.sanitized();
        settings.enabled
            && settings.max_distance > 0.0
            && settings.thickness > 0.0
            && settings.intensity > 0.0
    }
}

/// Six ambient irradiances per voxel, in +X, -X, +Y, -Y, +Z, -Z order. Grids span
/// their absolute world bounds with X running fastest. Each word is RGB9E5.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[schema(id = "nara.AmbientCubeGrid3d", version = 1, group = "Lighting", default, authoring_initial, validate = Self::validate_schema)]
pub struct AmbientCubeGrid3d {
    #[schema(default = true)]
    pub enabled: bool,
    pub min: Vec3,
    pub max: Vec3,
    pub resolution: UVec3,
    pub irradiance: PackedU32,
}

impl Default for AmbientCubeGrid3d {
    fn default() -> Self {
        Self {
            enabled: true,
            min: Vec3::NEG_ONE,
            max: Vec3::ONE,
            resolution: UVec3::ONE,
            irradiance: PackedU32(vec![0; 6]),
        }
    }
}

impl AmbientCubeGrid3d {
    pub const MAX_VOXELS: usize = 65_536;

    pub fn voxel_count(resolution: UVec3) -> Option<usize> {
        resolution
            .to_array()
            .into_iter()
            .try_fold(1usize, |count, axis| {
                count
                    .checked_mul(axis as usize)
                    .filter(|n| (1..=Self::MAX_VOXELS).contains(n))
            })
    }

    pub fn is_valid(&self) -> bool {
        self.min.is_finite()
            && self.max.is_finite()
            && self.max.cmpgt(self.min).all()
            && (self.max - self.min).is_finite()
            && Self::voxel_count(self.resolution)
                .is_some_and(|count| self.irradiance.0.len() == count * 6)
    }

    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !self.is_valid() {
            return Err(ComponentCodecError::invalid_field(
                "irradiance",
                "finite increasing bounds and six RGB9E5 words per grid voxel",
            ));
        }
        Ok(())
    }

    /// Encodes nonnegative linear irradiance divided by PI as an RGB9E5 word.
    pub fn pack_irradiance(rgb: Vec3) -> u32 {
        let rgb = crate::sanitize::finite_rgb(rgb).min(Vec3::splat(65_408.0));
        let peak = rgb.max_element();
        let mut exponent = (peak.max(2f32.powi(-16)).log2().floor() as i32 + 16).clamp(0, 31);
        let mut unit = 2f32.powi(exponent - 24);
        if (peak / unit).round_ties_even() == 512.0 && exponent < 31 {
            exponent += 1;
            unit *= 2.0;
        }
        let [r, g, b] = rgb
            .to_array()
            .map(|value| ((value / unit).round_ties_even() as u32).min(511));
        r | (g << 9) | (b << 18) | ((exponent as u32) << 27)
    }
}

/// Probe spacing and lattice dimensions of one toroidal cascade.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct DdgiCascade3d {
    pub spacing: f32,
    pub counts: UVec3,
}

/// Local-space bounds of a diffuse probe refresh region.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum GiDirtyRegionShape3d {
    #[schema(discriminant = 0)]
    Sphere { radius: f32 },
    #[schema(discriminant = 1)]
    Box { half_extents: Vec3 },
}

/// Refreshes matching diffuse probes every frame while enabled. Bounds follow the world transform.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[require(Transform)]
#[schema(id = "nara.GiDirtyRegion3d", version = 1, group = "Lighting", default, authoring_initial, validate = Self::validate)]
pub struct GiDirtyRegion3d {
    pub enabled: bool,
    pub shape: GiDirtyRegionShape3d,
    /// Interpolates between the camera hysteresis and `min_hysteresis`.
    pub urgency: f32,
    /// History weight at full urgency, capped by the camera hysteresis.
    pub min_hysteresis: f32,
    pub render_layers: RenderLayers,
}

impl Default for GiDirtyRegion3d {
    fn default() -> Self {
        Self {
            enabled: true,
            shape: GiDirtyRegionShape3d::Sphere { radius: 1.0 },
            urgency: 0.75,
            min_hysteresis: 0.45,
            render_layers: RenderLayers::ALL,
        }
    }
}

impl GiDirtyRegion3d {
    /// Checks authored parameters, including values assigned directly in code.
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        validate_shape(match self.shape {
            GiDirtyRegionShape3d::Sphere { radius } => Vec3::splat(radius),
            GiDirtyRegionShape3d::Box { half_extents } => half_extents,
        })?;
        validate_interval("urgency", self.urgency, 1.0, "a value in 0..=1")?;
        validate_interval(
            "min_hysteresis",
            self.min_hysteresis,
            0.98,
            "a value in 0..=0.98",
        )
    }
}

/// Local-space surface intersected by diffuse probe rays.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum GiEmissiveProxyShape3d {
    #[schema(discriminant = 0)]
    Sphere { radius: f32 },
    #[schema(discriminant = 1)]
    Box { half_extents: Vec3 },
}

/// Analytic emissive geometry for diffuse probes, independent of direct lights and raster meshes.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[require(Transform)]
#[schema(id = "nara.GiEmissiveProxy3d", version = 1, group = "Lighting", default, authoring_initial, validate = Self::validate)]
pub struct GiEmissiveProxy3d {
    pub enabled: bool,
    pub shape: GiEmissiveProxyShape3d,
    /// Linear RGB tint. Alpha is ignored by ray tracing.
    pub color: Color,
    pub intensity: f32,
    /// Maximum world-space distance from a probe to the proxy's hit surface.
    pub range: f32,
    pub render_layers: RenderLayers,
}

impl Default for GiEmissiveProxy3d {
    fn default() -> Self {
        Self {
            enabled: true,
            shape: GiEmissiveProxyShape3d::Sphere { radius: 0.5 },
            color: Color::WHITE,
            intensity: 1.0,
            range: 8.0,
            render_layers: RenderLayers::ALL,
        }
    }
}

impl GiEmissiveProxy3d {
    /// Checks authored parameters, including values assigned directly in code.
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        validate_shape(match self.shape {
            GiEmissiveProxyShape3d::Sphere { radius } => Vec3::splat(radius),
            GiEmissiveProxyShape3d::Box { half_extents } => half_extents,
        })?;
        validate_interval(
            "intensity",
            self.intensity,
            f32::MAX,
            "a finite nonnegative multiplier",
        )?;
        if !self.range.is_finite() || self.range <= 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "range",
                "a finite positive distance",
            ));
        }
        if !self.color.a.is_finite()
            || ![self.color.r, self.color.g, self.color.b]
                .into_iter()
                .all(|channel| channel.is_finite() && channel >= 0.0)
        {
            return Err(ComponentCodecError::invalid_field(
                "color",
                "finite nonnegative linear RGB and finite alpha",
            ));
        }
        Ok(())
    }
}

fn validate_shape(extents: Vec3) -> Result<(), ComponentCodecError> {
    if !extents.is_finite() || extents.min_element() <= 0.0 {
        return Err(ComponentCodecError::invalid_field(
            "shape",
            "finite positive dimensions",
        ));
    }
    Ok(())
}

fn validate_interval(
    field: &str,
    value: f32,
    max: f32,
    expected: &str,
) -> Result<(), ComponentCodecError> {
    if !(0.0..=max).contains(&value) {
        return Err(ComponentCodecError::invalid_field(field, expected));
    }
    Ok(())
}

/// Optional camera-centered diffuse probes. Each cascade tracks an absolute world lattice.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.DdgiVolume3d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct DdgiVolume3d {
    pub enabled: bool,
    pub near: DdgiCascade3d,
    pub far: DdgiCascade3d,
    pub irradiance_oct_size: u32,
    pub distance_oct_size: u32,
    pub hysteresis: f32,
    pub normal_bias: f32,
    pub view_bias: f32,
    pub intensity: f32,
    /// Reduces history weight when new irradiance differs substantially in luminance or chroma.
    #[schema(default = 0.55)]
    pub adaptive_hysteresis_strength: f32,
}

impl Default for DdgiVolume3d {
    fn default() -> Self {
        Self {
            enabled: true,
            near: DdgiCascade3d {
                spacing: 1.5,
                counts: UVec3::new(8, 4, 8),
            },
            far: DdgiCascade3d {
                spacing: 4.0,
                counts: UVec3::new(12, 6, 12),
            },
            irradiance_oct_size: 8,
            distance_oct_size: 16,
            hysteresis: 0.93,
            normal_bias: 0.15,
            view_bias: 0.08,
            intensity: 0.75,
            adaptive_hysteresis_strength: 0.55,
        }
    }
}

impl DdgiVolume3d {
    #[must_use]
    pub fn for_quality_tier(tier: RenderQualityTier) -> Self {
        Self::default().with_quality_tier(tier)
    }

    /// Sets only the `enabled` flag, retaining the authored effect parameters.
    #[must_use]
    pub const fn with_quality_tier(mut self, tier: RenderQualityTier) -> Self {
        self.enabled = tier.gi_enabled();
        self
    }

    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        use crate::validation::{nonnegative_field, positive, require, unit};
        positive("near.spacing", self.near.spacing)?;
        positive("far.spacing", self.far.spacing)?;
        require(
            "far.spacing",
            self.near.spacing <= self.far.spacing,
            "spacing at least as large as the near cascade",
        )?;
        require(
            "near.counts",
            self.near.counts.min_element() > 0,
            "nonempty probe axes",
        )?;
        require(
            "far.counts",
            self.far.counts.min_element() > 0,
            "nonempty probe axes",
        )?;
        require(
            "irradiance_oct_size",
            self.irradiance_oct_size > 0,
            "a nonempty irradiance map",
        )?;
        require(
            "distance_oct_size",
            self.distance_oct_size > 0,
            "a nonempty distance map",
        )?;
        unit("hysteresis", self.hysteresis)?;
        nonnegative_field("normal_bias", self.normal_bias)?;
        nonnegative_field("view_bias", self.view_bias)?;
        nonnegative_field("intensity", self.intensity)?;
        validate_interval(
            "adaptive_hysteresis_strength",
            self.adaptive_hysteresis_strength,
            1.0,
            "a value in 0..=1",
        )
    }

    pub fn sanitized(self) -> Self {
        let cascade = |value: DdgiCascade3d, minimum: f32| DdgiCascade3d {
            spacing: bounded(value.spacing, minimum, 2048.0),
            // Leave a full cell on either side of the nearest lattice point.
            counts: value.counts.map(|axis| axis.clamp(3, 16)),
        };
        let near = cascade(self.near, 0.0625);
        Self {
            enabled: self.enabled,
            near,
            far: cascade(self.far, near.spacing),
            irradiance_oct_size: self.irradiance_oct_size.clamp(2, 16),
            distance_oct_size: self.distance_oct_size.clamp(2, 16),
            hysteresis: bounded(self.hysteresis, 0.0, 0.99),
            normal_bias: bounded(self.normal_bias, 0.0, near.spacing * 0.5),
            view_bias: bounded(self.view_bias, 0.0, near.spacing * 0.5),
            intensity: bounded(self.intensity, 0.0, 4.0),
            adaptive_hysteresis_strength: bounded(self.adaptive_hysteresis_strength, 0.0, 1.0),
        }
    }
}

use crate::sanitize::clamp_finite as bounded;
