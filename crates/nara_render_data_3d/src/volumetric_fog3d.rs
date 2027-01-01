use nara_core::{LinearRgb, Vec3};
use nara_ecs::Component;
use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, ComponentValueShape, Schema,
    SchemaValue,
};
use nara_scene::spatial::Transform;

const MAX_FROXELS: u32 = 1_048_576;
const MAX_GRID_DIMENSIONS: [u32; 3] = [256, 256, 128];

/// Mean atmospheric extinction in inverse metres. Blend toward the sky as the
/// absolute vertical component of the view direction falls from end to start.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct AerialPerspectiveSettings3d {
    pub enabled: bool,
    pub rayleigh_extinction_per_meter: LinearRgb,
    pub mie_extinction_per_meter: f32,
    pub horizon_blend_start: f32,
    pub horizon_blend_end: f32,
    pub horizon_blend_strength: f32,
}

impl Default for AerialPerspectiveSettings3d {
    fn default() -> Self {
        Self {
            enabled: false,
            rayleigh_extinction_per_meter: LinearRgb::new(5.8e-6, 13.5e-6, 33.1e-6),
            mie_extinction_per_meter: 2e-5,
            horizon_blend_start: 0.0,
            horizon_blend_end: 0.15,
            horizon_blend_strength: 1.0,
        }
    }
}

impl AerialPerspectiveSettings3d {
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let start = finite(self.horizon_blend_start, d.horizon_blend_start).clamp(0.0, 0.999);
        Self {
            enabled: self.enabled,
            rayleigh_extinction_per_meter: rgb(
                self.rayleigh_extinction_per_meter,
                d.rayleigh_extinction_per_meter,
                64.0,
            ),
            mie_extinction_per_meter: finite(
                self.mie_extinction_per_meter,
                d.mie_extinction_per_meter,
            )
            .clamp(0.0, 64.0),
            horizon_blend_start: start,
            horizon_blend_end: finite(self.horizon_blend_end, d.horizon_blend_end)
                .clamp(start + 0.001, 1.0),
            horizon_blend_strength: finite(self.horizon_blend_strength, d.horizon_blend_strength)
                .clamp(0.0, 1.0),
        }
    }
}

/// Height fog and froxel sampling settings. The first enabled scene-wide or layer-matching
/// component supplies the settings for a camera. Local volumes also work on their own.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.VolumetricFog3d",
    version = 1,
    alias = "Volumetric Fog 3D",
    group = "World",
    default,
    authoring_initial
)]
pub struct VolumetricFog3d {
    pub enabled: bool,
    /// Density at and below `base_height`, in inverse metres at unit extinction scale.
    pub base_density: f32,
    /// Exponential decay in inverse metres above `base_height`.
    pub height_falloff: f32,
    pub base_height: f32,
    /// Linear scattering tint.
    pub albedo: LinearRgb,
    pub ambient_inscatter: LinearRgb,
    /// Henyey–Greenstein asymmetry. Positive values favor forward scattering.
    pub anisotropy: f32,
    pub max_distance: f32,
    pub near_plane: f32,
    /// Exponent applied to the normalized slice coordinate before logarithmic depth mapping.
    pub depth_distribution: f32,
    pub temporal_blend: f32,
    pub grid_dimensions: FogGridDimensions,
    pub extinction_scale: f32,
    pub emissive_color: LinearRgb,
    /// Contribution of the camera's sky hemisphere to ambient in-scattering.
    pub sky_coupling: f32,
    #[schema(default)]
    pub aerial_perspective: AerialPerspectiveSettings3d,
}

impl Default for VolumetricFog3d {
    fn default() -> Self {
        Self {
            enabled: true,
            base_density: 0.025,
            height_falloff: 0.12,
            base_height: 0.0,
            albedo: LinearRgb::new(0.85, 0.9, 1.0),
            ambient_inscatter: LinearRgb::splat(0.025),
            anisotropy: 0.2,
            max_distance: 160.0,
            near_plane: 0.25,
            depth_distribution: 1.0,
            temporal_blend: 0.88,
            grid_dimensions: FogGridDimensions([128, 72, 64]),
            extinction_scale: 1.0,
            emissive_color: LinearRgb::BLACK,
            sky_coupling: 0.25,
            aerial_perspective: AerialPerspectiveSettings3d::default(),
        }
    }
}

impl VolumetricFog3d {
    /// Normalizes nonfinite values and bounds the per-view sampling and storage budget.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let defaults = Self::default();
        let near_plane = finite(self.near_plane, defaults.near_plane).clamp(0.01, 1_000.0);
        let [width, height, slices] = std::array::from_fn(|axis| {
            self.grid_dimensions.0[axis].clamp(1, MAX_GRID_DIMENSIONS[axis])
        });
        let slices = slices.min(MAX_FROXELS / (width * height));
        Self {
            enabled: self.enabled,
            base_density: finite(self.base_density, defaults.base_density).clamp(0.0, 64.0),
            height_falloff: finite(self.height_falloff, defaults.height_falloff).clamp(0.0, 16.0),
            base_height: finite(self.base_height, defaults.base_height),
            albedo: rgb(self.albedo, defaults.albedo, 1.0),
            ambient_inscatter: rgb(
                self.ambient_inscatter,
                defaults.ambient_inscatter,
                nara_core::MAX_HALF_FLOAT,
            ),
            anisotropy: finite(self.anisotropy, defaults.anisotropy).clamp(-0.9, 0.9),
            max_distance: finite(self.max_distance, defaults.max_distance)
                .clamp(near_plane + 0.01, 20_000.0),
            near_plane,
            depth_distribution: finite(self.depth_distribution, defaults.depth_distribution)
                .clamp(0.25, 4.0),
            temporal_blend: finite(self.temporal_blend, defaults.temporal_blend).clamp(0.0, 0.95),
            grid_dimensions: FogGridDimensions([width, height, slices]),
            extinction_scale: finite(self.extinction_scale, defaults.extinction_scale)
                .clamp(0.0, 64.0),
            emissive_color: rgb(
                self.emissive_color,
                defaults.emissive_color,
                nara_core::MAX_HALF_FLOAT,
            ),
            aerial_perspective: self.aerial_perspective.sanitized(),
            sky_coupling: finite(self.sky_coupling, defaults.sky_coupling).clamp(0.0, 1.0),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum FogNoiseChannel3d {
    #[default]
    #[schema(discriminant = 0)]
    Red,
    #[schema(discriminant = 1)]
    Green,
    #[schema(discriminant = 2)]
    Blue,
    #[schema(discriminant = 3)]
    Alpha,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum FogNoiseSpace3d {
    #[default]
    #[schema(discriminant = 0)]
    WorldAnchored,
    #[schema(discriminant = 1)]
    LocalAnchored,
}
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct FogVolumeNoise3d {
    pub space: FogNoiseSpace3d,
    pub channel: FogNoiseChannel3d,
    pub scale: Vec3,
    pub offset: Vec3,
    pub velocity: Vec3,
    pub strength: f32,
    pub contrast: f32,
}
impl Default for FogVolumeNoise3d {
    fn default() -> Self {
        Self {
            space: Default::default(),
            channel: Default::default(),
            scale: Vec3::ONE,
            offset: Vec3::ZERO,
            velocity: Vec3::ZERO,
            strength: 1.,
            contrast: 1.,
        }
    }
}
impl FogVolumeNoise3d {
    pub fn sanitized(self) -> Self {
        Self {
            scale: map_finite(self.scale, Vec3::ONE),
            offset: map_finite(self.offset, Vec3::ZERO),
            velocity: map_finite(self.velocity, Vec3::ZERO),
            strength: finite(self.strength, 1.).clamp(0., 1.),
            contrast: finite(self.contrast, 1.).clamp(0., 64.),
            ..self
        }
    }
}

/// Shape in the emitter's local axes. Equal ellipsoid half-extents make a sphere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum FogVolumeShape3d {
    #[default]
    #[schema(discriminant = 0)]
    Box,
    #[schema(discriminant = 1)]
    Ellipsoid,
}

/// How a local medium combines with the medium already present at a froxel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum FogVolumeBlend3d {
    #[default]
    #[schema(discriminant = 0)]
    Additive,
    /// Replaces the medium, interpolating through the edge falloff.
    #[schema(discriminant = 1)]
    Override,
    /// Uses the local medium where its tapered density exceeds the accumulated density.
    #[schema(discriminant = 2)]
    Max,
}

/// Local participating medium, transformed by the entity's complete world affine.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[require(Transform)]
#[schema(
    id = "nara.FogVolume3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FogVolume3d {
    #[cfg_attr(feature = "serde", serde(default))]
    pub noise: Option<FogVolumeNoise3d>,
    pub shape: FogVolumeShape3d,
    pub half_extents: Vec3,
    pub density: f32,
    pub albedo: LinearRgb,
    pub emissive: LinearRgb,
    /// Fraction of the normalized radius over which density falls to zero at the boundary.
    pub edge_falloff: f32,
    pub blend_mode: FogVolumeBlend3d,
    pub anisotropy_override: Option<f32>,
}

impl Default for FogVolume3d {
    fn default() -> Self {
        Self {
            noise: None,
            shape: FogVolumeShape3d::Box,
            half_extents: Vec3::splat(4.0),
            density: 0.12,
            albedo: LinearRgb::WHITE,
            emissive: LinearRgb::BLACK,
            edge_falloff: 0.2,
            blend_mode: FogVolumeBlend3d::Additive,
            anisotropy_override: None,
        }
    }
}

impl FogVolume3d {
    /// Normalizes the authored shape and bounds the medium coefficients.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            noise: self.noise.map(FogVolumeNoise3d::sanitized),
            half_extents: map_finite(self.half_extents.abs(), defaults.half_extents)
                .clamp(Vec3::ZERO, Vec3::splat(20_000.0)),
            density: finite(self.density, defaults.density).clamp(0.0, 64.0),
            albedo: rgb(self.albedo, defaults.albedo, 1.0),
            emissive: rgb(self.emissive, defaults.emissive, nara_core::MAX_HALF_FLOAT),
            edge_falloff: finite(self.edge_falloff, defaults.edge_falloff).clamp(0.0, 1.0),
            anisotropy_override: self
                .anisotropy_override
                .filter(|g| g.is_finite())
                .map(|g| g.clamp(-0.9, 0.9)),
            ..self
        }
    }
}

fn map_finite(value: Vec3, fallback: Vec3) -> Vec3 {
    let value = value.to_array();
    let fallback = fallback.to_array();
    Vec3::from_array(std::array::from_fn(|axis| {
        finite(value[axis], fallback[axis])
    }))
}

fn rgb(value: LinearRgb, fallback: LinearRgb, max: f32) -> LinearRgb {
    map_finite(value.to_vec3(), fallback.to_vec3())
        .clamp(Vec3::ZERO, Vec3::splat(max))
        .into()
}

/// Width, height, and depth slices of a froxel grid, serialized as a list of three integers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FogGridDimensions(pub [u32; 3]);

impl SchemaValue for FogGridDimensions {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Vec::<u32>::value_shape()
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.0.to_vec().encode()
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        let values = Vec::<u32>::decode(value, field)?;
        values
            .try_into()
            .map(Self)
            .map_err(|_| ComponentCodecError::invalid_field(field, "three grid dimensions"))
    }
}

nara_reflect::__schema_postcard_methods! {
    impl nara_reflect::PostcardField for FogGridDimensions {
        fn write<S: nara_reflect::__macro_support::postcard_serde::Serializer>(
            &self, serializer: S, depth: usize, budget: &mut nara_reflect::PostcardElementBudget,
        ) -> Result<S::Ok, S::Error> {
            self.0.to_vec().write(serializer, depth, budget)
        }

        fn read<'de, D: nara_reflect::__macro_support::postcard_serde::Deserializer<'de>>(
            deserializer: D, depth: usize, budget: &mut nara_reflect::PostcardElementBudget,
        ) -> Result<Self, D::Error> {
            Vec::<u32>::read(deserializer, depth, budget)?.try_into().map(Self).map_err(|_| {
                nara_reflect::__macro_support::postcard_serde::de::Error::custom("expected three grid dimensions")
            })
        }
    }
}

use crate::sanitize::finite_or as finite;
