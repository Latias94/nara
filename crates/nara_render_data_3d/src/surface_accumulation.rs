//! Authored controls for persistent world-space surface coverage.

use nara_core::{LinearRgb, Vec3, Vec4};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, ComponentValue, ComponentValueRef, Schema, TypeSchema};
use nara_scene::spatial::Transform;

/// The first enabled configuration controls the submission's world field. An optional
/// Transform on that entity anchors the field; otherwise it follows the first 3D camera.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
pub struct SurfaceAccumulation3d {
    /// Full XZ spans in metres, strictly increasing. Trailing zeros disable outer cascades.
    pub cascade_extents_m: [f32; 3],
    pub resolution: u32,
    /// Exponential response time constants in seconds, ordered snow, wetness, litter, frost.
    /// A zero accumulation time raises that channel to its target immediately.
    pub accumulation_seconds: Vec4,
    pub melt_dry_seconds: Vec4,
    pub slope_falloff: f32,
    pub altitude_snowline_m: f32,
    pub snow_albedo: LinearRgb,
    pub snow_roughness: f32,
    pub wet_darkening: f32,
    pub wet_roughness_scale: f32,
    pub litter_color: LinearRgb,
    pub frost_tint: LinearRgb,
    pub enabled: bool,
}

impl Default for SurfaceAccumulation3d {
    fn default() -> Self {
        Self {
            cascade_extents_m: [64.0, 256.0, 1024.0],
            resolution: 256,
            accumulation_seconds: Vec4::new(30.0, 3.0, 45.0, 15.0),
            melt_dry_seconds: Vec4::new(60.0, 20.0, 120.0, 10.0),
            slope_falloff: 2.0,
            altitude_snowline_m: 0.0,
            snow_albedo: LinearRgb::new(0.86, 0.92, 0.98),
            snow_roughness: 0.78,
            wet_darkening: 0.30,
            wet_roughness_scale: 0.36,
            litter_color: LinearRgb::new(0.42, 0.17, 0.055),
            frost_tint: LinearRgb::new(0.63, 0.80, 0.95),
            enabled: true,
        }
    }
}

impl SurfaceAccumulation3d {
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        let [a, b, c] = self.cascade_extents_m;
        if !(0.01..=1.0e7).contains(&a)
            || !(b == 0.0 && c == 0.0 || b > a && b <= 1.0e7 && (c == 0.0 || c > b && c <= 1.0e7))
        {
            return Err(ComponentCodecError::invalid_field(
                "cascade_extents_m",
                "one to three increasing positive spans followed by zeros",
            ));
        }
        if !(256..=1024).contains(&self.resolution) {
            return Err(ComponentCodecError::invalid_field(
                "resolution",
                "256 through 1024",
            ));
        }
        if self.accumulation_seconds.min_element() < 0.0 || !self.accumulation_seconds.is_finite() {
            return Err(ComponentCodecError::invalid_field(
                "accumulation_seconds",
                "nonnegative finite seconds",
            ));
        }
        if self.melt_dry_seconds.min_element() <= 0.0 || !self.melt_dry_seconds.is_finite() {
            return Err(ComponentCodecError::invalid_field(
                "melt_dry_seconds",
                "positive finite seconds",
            ));
        }
        use crate::validation::{nonnegative_field, require, unit};
        nonnegative_field("slope_falloff", self.slope_falloff)?;
        require(
            "altitude_snowline_m",
            self.altitude_snowline_m.is_finite(),
            "a finite elevation",
        )?;
        unit("snow_roughness", self.snow_roughness)?;
        unit("wet_darkening", self.wet_darkening)?;
        unit("wet_roughness_scale", self.wet_roughness_scale)?;
        for (field, rgb) in [
            ("snow_albedo", self.snow_albedo),
            ("litter_color", self.litter_color),
            ("frost_tint", self.frost_tint),
        ] {
            require(
                field,
                rgb.is_finite() && rgb.to_vec3().min_element() >= 0.0,
                "nonnegative finite RGB",
            )?;
        }
        Ok(())
    }
}

// Use the fixed-width Vec3 codec for the public array.
#[derive(Schema)]
#[schema(id = "nara.SurfaceAccumulation3d", version = 1, group = "World", default,
    authoring_initial, validate = Self::validate)]
struct AccumulationSchema {
    cascade_extents_m: Vec3,
    resolution: u32,
    accumulation_seconds: Vec4,
    melt_dry_seconds: Vec4,
    slope_falloff: f32,
    altitude_snowline_m: f32,
    snow_albedo: LinearRgb,
    snow_roughness: f32,
    wet_darkening: f32,
    wet_roughness_scale: f32,
    litter_color: LinearRgb,
    frost_tint: LinearRgb,
    enabled: bool,
}

impl Default for AccumulationSchema {
    fn default() -> Self {
        SurfaceAccumulation3d::default().into()
    }
}

impl AccumulationSchema {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        SurfaceAccumulation3d::from(self).validate()
    }
}

macro_rules! convert_accumulation {
    ($source:ident, $extents:expr) => {
        Self {
            cascade_extents_m: $extents,
            resolution: $source.resolution,
            accumulation_seconds: $source.accumulation_seconds,
            melt_dry_seconds: $source.melt_dry_seconds,
            slope_falloff: $source.slope_falloff,
            altitude_snowline_m: $source.altitude_snowline_m,
            snow_albedo: $source.snow_albedo,
            snow_roughness: $source.snow_roughness,
            wet_darkening: $source.wet_darkening,
            wet_roughness_scale: $source.wet_roughness_scale,
            litter_color: $source.litter_color,
            frost_tint: $source.frost_tint,
            enabled: $source.enabled,
        }
    };
}

impl From<SurfaceAccumulation3d> for AccumulationSchema {
    fn from(source: SurfaceAccumulation3d) -> Self {
        convert_accumulation!(source, Vec3::from_array(source.cascade_extents_m))
    }
}

impl From<&AccumulationSchema> for SurfaceAccumulation3d {
    fn from(source: &AccumulationSchema) -> Self {
        convert_accumulation!(source, source.cascade_extents_m.to_array())
    }
}

impl Schema for SurfaceAccumulation3d {
    const COMPONENT_ID: &'static str = AccumulationSchema::COMPONENT_ID;

    fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
        AccumulationSchema::type_schema()
    }

    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
        Ok(Self::from(&AccumulationSchema::decode_component(value)?))
    }

    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
        AccumulationSchema::from(*self).encode_component()
    }

    nara_reflect::__schema_postcard_methods! {
        fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
            AccumulationSchema::from(*self).encode_postcard()
        }

        fn decode_postcard(bytes: &[u8]) -> Result<Self, ComponentCodecError> {
            Ok(Self::from(&AccumulationSchema::decode_postcard(bytes)?))
        }

        fn visit_postcard_references(&self, visit: &mut dyn FnMut(nara_reflect::PostcardReference)) -> Result<(), ComponentCodecError> {
            AccumulationSchema::from(*self).visit_postcard_references(visit)
        }
    }
}

/// An oriented sky occluder. Points beneath the box along world up are sheltered, including
/// ground well below a raised deck or eave. Feather and half extents are in local units.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.SurfaceAccumulationShelter3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[require(Transform)]
pub struct SurfaceAccumulationShelter3d {
    pub half_extents: Vec3,
    pub feather: f32,
    pub sky_occlusion: f32,
    pub wind_drift_bleed: f32,
}

impl Default for SurfaceAccumulationShelter3d {
    fn default() -> Self {
        Self {
            half_extents: Vec3::new(2.0, 0.15, 2.0),
            feather: 0.25,
            sky_occlusion: 1.0,
            wind_drift_bleed: 0.0,
        }
    }
}

/// A spherical world-space heat source. Melt and dry rates are in inverse seconds.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.SurfaceAccumulationWarmSource3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[require(Transform)]
pub struct SurfaceAccumulationWarmSource3d {
    pub radius: f32,
    pub melt_strength: f32,
    pub snow_melt_rate: f32,
    pub dry_rate: f32,
}

impl Default for SurfaceAccumulationWarmSource3d {
    fn default() -> Self {
        Self {
            radius: 3.0,
            melt_strength: 1.0,
            snow_melt_rate: 6.0,
            dry_rate: 6.0,
        }
    }
}

/// Multiplies the field's coverage at this receiving entity.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.SurfaceAccumulationOverrides3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
pub struct SurfaceAccumulationOverrides3d {
    pub snow_scale: f32,
    pub wetness_scale: f32,
    pub litter_scale: f32,
    pub frost_scale: f32,
}

impl Default for SurfaceAccumulationOverrides3d {
    fn default() -> Self {
        Self {
            snow_scale: 1.0,
            wetness_scale: 1.0,
            litter_scale: 1.0,
            frost_scale: 1.0,
        }
    }
}
