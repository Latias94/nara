use nara_core::Vec3;
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, ComponentValue, ComponentValueRef, Schema, SchemaValue};
use nara_scene::spatial::Transform3d;

use crate::gpu::finite;

mod extraction;
mod pass;

pub use pass::VolumetricFogFeature3d;

/// Maximum number of visible local media injected into a view, nearest first.
pub const MAX_FOG_VOLUMES: usize = 64;

const MAX_FROXELS: u32 = 1_048_576;
const MAX_GRID_DIMENSIONS: [u32; 3] = [256, 256, 128];

/// Height fog and froxel sampling settings. The first enabled scene-wide or layer-matching
/// component supplies the settings for a camera. Local volumes also work on their own.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
pub struct VolumetricFog3d {
    pub enabled: bool,
    /// Density at and below `base_height`, in inverse metres at unit extinction scale.
    pub base_density: f32,
    /// Exponential decay in inverse metres above `base_height`.
    pub height_falloff: f32,
    pub base_height: f32,
    /// Linear scattering tint.
    pub albedo: Vec3,
    pub ambient_inscatter: Vec3,
    /// Henyey–Greenstein asymmetry. Positive values favor forward scattering.
    pub anisotropy: f32,
    pub max_distance: f32,
    pub near_plane: f32,
    /// Exponent applied to the normalized slice coordinate before logarithmic depth mapping.
    pub depth_distribution: f32,
    pub temporal_blend: f32,
    pub grid_dimensions: [u32; 3],
    pub extinction_scale: f32,
    pub emissive_color: Vec3,
    /// Contribution of the camera's sky hemisphere to ambient in-scattering.
    pub sky_coupling: f32,
}

impl Default for VolumetricFog3d {
    fn default() -> Self {
        Self {
            enabled: true,
            base_density: 0.025,
            height_falloff: 0.12,
            base_height: 0.0,
            albedo: Vec3::new(0.85, 0.9, 1.0),
            ambient_inscatter: Vec3::splat(0.025),
            anisotropy: 0.2,
            max_distance: 160.0,
            near_plane: 0.25,
            depth_distribution: 1.0,
            temporal_blend: 0.88,
            grid_dimensions: [128, 72, 64],
            extinction_scale: 1.0,
            emissive_color: Vec3::ZERO,
            sky_coupling: 0.25,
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
            self.grid_dimensions[axis].clamp(1, MAX_GRID_DIMENSIONS[axis])
        });
        let slices = slices.min(MAX_FROXELS / (width * height));
        Self {
            enabled: self.enabled,
            base_density: finite(self.base_density, defaults.base_density).clamp(0.0, 64.0),
            height_falloff: finite(self.height_falloff, defaults.height_falloff).clamp(0.0, 16.0),
            base_height: finite(self.base_height, defaults.base_height),
            albedo: tint(self.albedo, defaults.albedo),
            ambient_inscatter: tint(self.ambient_inscatter, defaults.ambient_inscatter),
            anisotropy: finite(self.anisotropy, defaults.anisotropy).clamp(-0.9, 0.9),
            max_distance: finite(self.max_distance, defaults.max_distance)
                .clamp(near_plane + 0.01, 20_000.0),
            near_plane,
            depth_distribution: finite(self.depth_distribution, defaults.depth_distribution)
                .clamp(0.25, 4.0),
            temporal_blend: finite(self.temporal_blend, defaults.temporal_blend).clamp(0.0, 0.95),
            grid_dimensions: [width, height, slices],
            extinction_scale: finite(self.extinction_scale, defaults.extinction_scale)
                .clamp(0.0, 64.0),
            emissive_color: tint(self.emissive_color, defaults.emissive_color),
            sky_coupling: finite(self.sky_coupling, defaults.sky_coupling).clamp(0.0, 1.0),
        }
    }
}

/// Shape in the emitter's local axes. Equal ellipsoid half-extents make a sphere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
pub enum FogVolumeShape3d {
    #[default]
    #[schema(discriminant = 0)]
    Box,
    #[schema(discriminant = 1)]
    Ellipsoid,
}

/// How a local medium combines with the medium already present at a froxel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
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
#[require(Transform3d)]
#[schema(
    id = "nara.FogVolume3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
pub struct FogVolume3d {
    pub shape: FogVolumeShape3d,
    pub half_extents: Vec3,
    pub density: f32,
    pub albedo: Vec3,
    pub emissive: Vec3,
    /// Fraction of the normalized radius over which density falls to zero at the boundary.
    pub edge_falloff: f32,
    pub blend_mode: FogVolumeBlend3d,
    pub anisotropy_override: Option<f32>,
}

impl Default for FogVolume3d {
    fn default() -> Self {
        Self {
            shape: FogVolumeShape3d::Box,
            half_extents: Vec3::splat(4.0),
            density: 0.12,
            albedo: Vec3::ONE,
            emissive: Vec3::ZERO,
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
            half_extents: map_finite(self.half_extents.abs(), defaults.half_extents)
                .clamp(Vec3::ZERO, Vec3::splat(20_000.0)),
            density: finite(self.density, defaults.density).clamp(0.0, 64.0),
            albedo: tint(self.albedo, defaults.albedo),
            emissive: tint(self.emissive, defaults.emissive),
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

pub(super) fn tint(value: Vec3, fallback: Vec3) -> Vec3 {
    map_finite(value, fallback).clamp(Vec3::ZERO, Vec3::splat(65_504.0))
}

// The scene codec represents the fixed-size runtime grid as an unsigned list.
#[derive(Component, Schema)]
#[schema(
    id = "nara.VolumetricFog3d",
    version = 1,
    alias = "Volumetric Fog 3D",
    group = "World",
    default,
    authoring_initial,
    validate = Self::validate
)]
struct FogSchema {
    enabled: bool,
    base_density: f32,
    height_falloff: f32,
    base_height: f32,
    albedo: Vec3,
    ambient_inscatter: Vec3,
    anisotropy: f32,
    max_distance: f32,
    near_plane: f32,
    depth_distribution: f32,
    temporal_blend: f32,
    grid_dimensions: Vec<u32>,
    extinction_scale: f32,
    emissive_color: Vec3,
    sky_coupling: f32,
}

impl Default for FogSchema {
    fn default() -> Self {
        VolumetricFog3d::default().into()
    }
}

impl FogSchema {
    fn grid(&self) -> Result<[u32; 3], ComponentCodecError> {
        self.grid_dimensions.as_slice().try_into().map_err(|_| {
            ComponentCodecError::invalid_field("grid_dimensions", "three grid dimensions")
        })
    }

    fn validate(&self) -> Result<(), ComponentCodecError> {
        self.grid().map(|_| ())
    }
}

impl From<VolumetricFog3d> for FogSchema {
    fn from(fog: VolumetricFog3d) -> Self {
        Self {
            enabled: fog.enabled,
            base_density: fog.base_density,
            height_falloff: fog.height_falloff,
            base_height: fog.base_height,
            albedo: fog.albedo,
            ambient_inscatter: fog.ambient_inscatter,
            anisotropy: fog.anisotropy,
            max_distance: fog.max_distance,
            near_plane: fog.near_plane,
            depth_distribution: fog.depth_distribution,
            temporal_blend: fog.temporal_blend,
            grid_dimensions: fog.grid_dimensions.to_vec(),
            extinction_scale: fog.extinction_scale,
            emissive_color: fog.emissive_color,
            sky_coupling: fog.sky_coupling,
        }
    }
}

impl TryFrom<FogSchema> for VolumetricFog3d {
    type Error = ComponentCodecError;

    fn try_from(fog: FogSchema) -> Result<Self, Self::Error> {
        Ok(Self {
            enabled: fog.enabled,
            base_density: fog.base_density,
            height_falloff: fog.height_falloff,
            base_height: fog.base_height,
            albedo: fog.albedo,
            ambient_inscatter: fog.ambient_inscatter,
            anisotropy: fog.anisotropy,
            max_distance: fog.max_distance,
            near_plane: fog.near_plane,
            depth_distribution: fog.depth_distribution,
            temporal_blend: fog.temporal_blend,
            grid_dimensions: fog.grid()?,
            extinction_scale: fog.extinction_scale,
            emissive_color: fog.emissive_color,
            sky_coupling: fog.sky_coupling,
        })
    }
}

impl Schema for VolumetricFog3d {
    const COMPONENT_ID: &'static str = FogSchema::COMPONENT_ID;

    fn type_schema() -> Result<nara_reflect::TypeSchema, ComponentCodecError> {
        FogSchema::type_schema()
    }

    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
        FogSchema::from(*self).encode_component()
    }

    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
        FogSchema::decode_component(value)?.try_into()
    }

    fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
        FogSchema::from(*self).encode_postcard()
    }

    fn decode_postcard(bytes: &[u8]) -> Result<Self, ComponentCodecError> {
        FogSchema::decode_postcard(bytes)?.try_into()
    }

    fn visit_postcard_references(
        &self,
        _visit: &mut dyn FnMut(nara_reflect::PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        Ok(())
    }
}
