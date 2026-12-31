//! World-space effect snapshots and headless authoring contracts.
use crate::lightmap3d::{channel_table, pixel_rows, positive_half};
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageFlags, ImageFormat, ImageMipLoadError};
use nara_core::{Affine3A, BoundingSphere, Color, Vec3, Vec4};
use nara_ecs::{Component, Entity};
use nara_reflect::{Schema, SchemaValue};
use nara_render_data::RenderLayers;
pub use nara_scene::components::{
    DecalAffectMask3d, DecalAngleFade3d, DecalDistanceFade3d, DecalFlipbook3d, DecalMode3d,
};

/// The shape and edge softness of a decal on its local XY plane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DecalCoverage3d {
    /// A rectangular footprint that fills the projector box.
    Box {
        /// Fraction of each half extent over which opacity falls to zero, clamped to `0..=1`.
        feather: f32,
    },
    /// An ellipse inscribed in the projector box.
    Ellipse {
        /// Fraction of the ellipse radius over which opacity falls to zero, clamped to `0..=1`.
        feather: f32,
    },
}

impl Default for DecalCoverage3d {
    fn default() -> Self {
        Self::Ellipse { feather: 0.2 }
    }
}

/// Preserves the world pose until a view has culled, sorted and selected receivers.
#[derive(Clone, Debug)]
pub struct LitDecalItem3d {
    pub world: Affine3A,
    pub entity: Entity,
    pub layers: RenderLayers,
    pub bounds: BoundingSphere,
    pub half_extents: Vec3,
    pub color: Color,
    pub coverage: DecalCoverage3d,
    pub order: i32,
    pub uv_rect: Vec4,
    pub angle_fade: Option<DecalAngleFade3d>,
    pub distance_fade: Option<DecalDistanceFade3d>,
    pub albedo_texture: Option<ImageAsset>,
    pub normal_texture: Option<ImageAsset>,
    /// Reconstruct positive Z from RG. BC5 also implies this encoding.
    pub normal_rg: bool,
    pub orm_texture: Option<ImageAsset>,
    pub roughness: f32,
    pub metallic: f32,
    pub normal_strength: f32,
    pub emissive_strength: f32,
    pub affect_mask: DecalAffectMask3d,
}
#[derive(Clone, Default, Debug)]
pub struct LitDecalSnapshot3d {
    pub items: Vec<LitDecalItem3d>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DecalTextureRole3d {
    Albedo,
    Normal,
    NormalRg,
    Orm,
}

/// Linear RGBA16F upload data. Only albedo observes an sRGB transfer function.
pub struct DecalPixels {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<[u16; 4]>,
}
impl DecalPixels {
    pub fn new(image: &ImageAsset, role: DecalTextureRole3d) -> Result<Self, ImageMipLoadError> {
        let extent = image.extent();
        let width = extent.width;
        let height = extent.height;
        let srgb =
            role == DecalTextureRole3d::Albedo && image.color_space() == ImageColorSpace::Srgb;
        let premultiplied = role == DecalTextureRole3d::Albedo
            && image.flags().contains(ImageFlags::PREMULTIPLIED_ALPHA);
        let bc5 = image.format() == ImageFormat::Bc5;
        let rg =
            role == DecalTextureRole3d::NormalRg || (bc5 && role == DecalTextureRole3d::Normal);
        let linear = &channel_table(ImageColorSpace::Linear).linear;
        let rgb = if srgb {
            &channel_table(ImageColorSpace::Srgb).linear
        } else {
            linear
        };
        let convert = |[r, g, b, a]: [u8; 4]| {
            let mut rgba = [
                rgb[r as usize],
                rgb[g as usize],
                rgb[b as usize],
                linear[a as usize],
            ];
            if premultiplied {
                let alpha = rgba[3];
                for channel in &mut rgba[..3] {
                    *channel = if alpha > 0. { *channel / alpha } else { 0. };
                }
            }
            if rg {
                let x = rgba[0] * 2. - 1.;
                let y = rgba[1] * 2. - 1.;
                rgba[2] = 0.5 + 0.5 * (1. - x * x - y * y).max(0.).sqrt();
            }
            rgba.map(positive_half)
        };
        // Materialization fetches mip zero and routes all block formats through the shared decoder.
        let base = image.materialize_base_rgba8()?;
        let pixels = base
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(convert)
            .collect();
        Ok(Self {
            width,
            height,
            pixels,
        })
    }
    pub fn rows(&self, range: std::ops::Range<u32>) -> impl Iterator<Item = [u16; 4]> + '_ {
        pixel_rows(&self.pixels, self.width, self.height, range)
            .iter()
            .copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum ParticleCollider3d {
    #[schema(discriminant = 0)]
    Sphere { center: Vec3, radius: f32 },
    #[schema(discriminant = 1)]
    Plane { normal: Vec3, distance: f32 },
    #[schema(discriminant = 2)]
    Box { center: Vec3, half_extents: Vec3 },
    #[schema(discriminant = 3)]
    Capsule { start: Vec3, end: Vec3, radius: f32 },
}
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum ParticleAttractor3d {
    #[schema(discriminant = 0)]
    Point {
        position: Vec3,
        radius: f32,
        strength: f32,
    },
    #[schema(discriminant = 1)]
    Directional { direction: Vec3, strength: f32 },
    #[schema(discriminant = 2)]
    Vortex {
        center: Vec3,
        axis: Vec3,
        radius: f32,
        strength: f32,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.GpuParticleTrail3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct GpuParticleTrail3d {
    pub max_trails: u32,
    pub samples_per_trail: u32,
    pub lifetime: f32,
    pub width: f32,
    pub min_distance: f32,
}
impl Default for GpuParticleTrail3d {
    fn default() -> Self {
        Self {
            max_trails: 256,
            samples_per_trail: 16,
            lifetime: 0.25,
            width: 0.05,
            min_distance: 0.01,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, SchemaValue)]
pub enum SubEmitterTrigger3d {
    #[schema(discriminant = 0)]
    OnCollision,
    #[schema(discriminant = 1)]
    OnDeath,
}
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct SubEmitterRule3d {
    pub trigger: SubEmitterTrigger3d,
    pub emitter: u32,
    pub spawn_count: u32,
    pub cooldown: f32,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
pub enum ParticleClockPolicy3d {
    #[default]
    #[schema(discriminant = 0)]
    Presentation,
    #[schema(discriminant = 1)]
    FixedDeterministic,
}
/// Optional emitter settings. Scene references survive entity remapping.
#[derive(Clone, Debug, Default, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ParticleInteractions3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct ParticleInteractions3d {
    pub colliders: Vec<ParticleCollider3d>,
    pub attractors: Vec<ParticleAttractor3d>,
    pub sub_emitters: Vec<SubEmitterRule3d>,
    pub clock: ParticleClockPolicy3d,
    pub collision_camera: Option<nara_core::EntityUuid>,
}

#[cfg(test)]
#[path = "../tests/unit/effects3d.rs"]
mod tests;
