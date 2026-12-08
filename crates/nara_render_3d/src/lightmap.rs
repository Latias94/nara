use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::Component;
use nara_scene::spatial::Transform3d;

const MAX_LAYERS: usize = 256;
const MAX_HALF: f32 = 65_504.0;

/// Immutable baked diffuse irradiance pages. Clones share pixels and the GPU cache identity.
/// RGB stores linear irradiance divided by PI. The renderer samples the base level only.
#[derive(Clone)]
pub struct LightmapAtlas3d {
    extent: ImageExtent,
    pages: AtlasPages,
    generation: u64,
}

#[derive(Clone)]
enum AtlasPages {
    Rgba8(Arc<[ImageAsset]>),
    Rgba16Float(Arc<[Vec<[u16; 4]>]>),
}

impl LightmapAtlas3d {
    /// Creates an atlas from 1 to 256 uncompressed RGBA8 images of identical extent.
    /// Pages can mix linear and sRGB encodings. The renderer decodes sRGB before filtering.
    pub fn from_images(images: impl Into<Arc<[ImageAsset]>>) -> Result<Self, LightmapAtlasError> {
        let images = images.into();
        validate_layer_count(images.len())?;
        let extent = images[0].extent();
        for (layer, image) in images.iter().enumerate() {
            if image.extent() != extent {
                return Err(LightmapAtlasError::MismatchedExtent {
                    layer,
                    expected: extent,
                    actual: image.extent(),
                });
            }
            if image.format() != ImageFormat::Rgba8 {
                return Err(LightmapAtlasError::UnsupportedFormat {
                    layer,
                    format: image.format(),
                });
            }
        }
        Self::new(extent, AtlasPages::Rgba8(images))
    }

    /// Creates an `Rgba16Float` atlas from tightly packed, top-to-bottom linear RGBA pixels.
    /// Every channel must lie in the finite, nonnegative half-float range `0..=65504`.
    pub fn from_hdr_pixels(
        extent: ImageExtent,
        layers: Vec<Vec<[f32; 4]>>,
    ) -> Result<Self, LightmapAtlasError> {
        validate_layer_count(layers.len())?;
        let expected = extent
            .pixel_count()
            .try_into()
            .ok()
            .filter(|&count: &usize| count != 0)
            .ok_or(LightmapAtlasError::InvalidExtent(extent))?;
        let mut pages = Vec::with_capacity(layers.len());
        for (layer, pixels) in layers.into_iter().enumerate() {
            if pixels.len() != expected {
                return Err(LightmapAtlasError::TexelCount {
                    layer,
                    expected,
                    actual: pixels.len(),
                });
            }
            let mut packed = Vec::with_capacity(expected);
            for (texel, rgba) in pixels.into_iter().enumerate() {
                if !rgba.iter().all(|value| (0.0..=MAX_HALF).contains(value)) {
                    return Err(LightmapAtlasError::InvalidHdrTexel { layer, texel });
                }
                packed.push(rgba.map(positive_half));
            }
            pages.push(packed);
        }
        Self::new(extent, AtlasPages::Rgba16Float(pages.into()))
    }

    fn new(extent: ImageExtent, pages: AtlasPages) -> Result<Self, LightmapAtlasError> {
        static GENERATION: AtomicU64 = AtomicU64::new(0);
        let previous = GENERATION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| LightmapAtlasError::GenerationExhausted)?;
        Ok(Self {
            extent,
            pages,
            generation: previous + 1,
        })
    }

    #[must_use]
    pub const fn extent(&self) -> ImageExtent {
        self.extent
    }

    #[must_use]
    pub fn layer_count(&self) -> u32 {
        match &self.pages {
            AtlasPages::Rgba8(pages) => pages.len() as u32,
            AtlasPages::Rgba16Float(pages) => pages.len() as u32,
        }
    }

    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn half_pixels<'a>(
        &'a self,
        layer: u32,
        scratch: &'a mut Vec<[u16; 4]>,
    ) -> &'a [[u16; 4]] {
        match &self.pages {
            AtlasPages::Rgba16Float(pages) => &pages[layer as usize],
            AtlasPages::Rgba8(pages) => {
                let image = &pages[layer as usize];
                let linear: [u16; 256] =
                    std::array::from_fn(|code| positive_half(code as f32 / 255.0));
                let rgb = if image.color_space() == ImageColorSpace::Srgb {
                    std::array::from_fn(|code| positive_half(srgb_channel(code as f32 / 255.0)))
                } else {
                    linear
                };
                scratch.clear();
                scratch.extend(
                    image
                        .pixels()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|&[r, g, b, a]| {
                            [
                                rgb[r as usize],
                                rgb[g as usize],
                                rgb[b as usize],
                                linear[a as usize],
                            ]
                        }),
                );
                scratch
            }
        }
    }
}

impl std::fmt::Debug for LightmapAtlas3d {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LightmapAtlas3d")
            .field("extent", &self.extent)
            .field("layer_count", &self.layer_count())
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// Invalid baked atlas data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LightmapAtlasError {
    #[error("lightmap atlas requires 1 to {MAX_LAYERS} layers, got {0}")]
    LayerCount(usize),
    #[error("invalid lightmap extent {0:?}")]
    InvalidExtent(ImageExtent),
    #[error("lightmap layer {layer} has extent {actual:?}, expected {expected:?}")]
    MismatchedExtent {
        layer: usize,
        expected: ImageExtent,
        actual: ImageExtent,
    },
    #[error("lightmap layer {layer} uses {format:?}; expected uncompressed RGBA8")]
    UnsupportedFormat { layer: usize, format: ImageFormat },
    #[error("lightmap layer {layer} has {actual} texels, expected {expected}")]
    TexelCount {
        layer: usize,
        expected: usize,
        actual: usize,
    },
    #[error("lightmap texel {texel} on layer {layer} must have finite channels in 0..=65504")]
    InvalidHdrTexel { layer: usize, texel: usize },
    #[error("lightmap atlas generations exhausted")]
    GenerationExhausted,
}

fn validate_layer_count(layers: usize) -> Result<(), LightmapAtlasError> {
    if (1..=MAX_LAYERS).contains(&layers) {
        Ok(())
    } else {
        Err(LightmapAtlasError::LayerCount(layers))
    }
}

fn srgb_channel(value: f32) -> f32 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

// Convert a validated nonnegative f32 to IEEE 754 binary16 with round-to-nearest-even.
fn positive_half(value: f32) -> u16 {
    const F32_HALF_MIN_NORMAL: u32 = 113 << 23;
    let bits = value.to_bits() & 0x7fff_ffff;
    if bits < F32_HALF_MIN_NORMAL {
        // A binary16 subnormal is an integer multiple of 2^-24.
        return (value * 16_777_216.0).round_ties_even() as u16;
    }
    let rebased = bits - (112 << 23);
    let retained_lsb = (rebased >> 13) & 1;
    ((rebased + 0x0fff + retained_lsb) >> 13) as u16
}

/// A chart rectangle in normalized page coordinates, with a top-left origin.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LightmapUvRect {
    pub offset: Vec2,
    pub scale: Vec2,
}

impl LightmapUvRect {
    pub const FULL: Self = Self {
        offset: Vec2::ZERO,
        scale: Vec2::ONE,
    };

    #[must_use]
    pub fn new(offset: Vec2, scale: Vec2) -> Option<Self> {
        let rect = Self { offset, scale };
        rect.is_valid().then_some(rect)
    }

    #[must_use]
    pub fn is_valid(self) -> bool {
        let end = self.offset + self.scale;
        self.offset.is_finite()
            && self.scale.is_finite()
            && self.offset.cmpge(Vec2::ZERO).all()
            && self.scale.cmpgt(Vec2::ZERO).all()
            && end.cmpgt(self.offset).all()
            && end.cmple(Vec2::ONE).all()
    }
}

impl Default for LightmapUvRect {
    fn default() -> Self {
        Self::FULL
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LightmapUvSet {
    Uv0,
    #[default]
    Uv1,
}

/// Applies baked diffuse GI to a mesh or to the child meshes of a model scene or model node.
/// A mesh attachment takes precedence over its nearest model ancestor's attachment.
#[derive(Clone, Debug, Component)]
pub struct Lightmap3d {
    pub atlas: Arc<LightmapAtlas3d>,
    /// Page index, clamped to the atlas's last page at render time.
    pub layer: u32,
    pub uv_rect: LightmapUvRect,
    pub uv_set: LightmapUvSet,
    /// Finite, nonnegative multiplier of the baked diffuse lighting.
    pub intensity: f32,
    /// Replaces camera diffuse IBL while retaining direct and specular lighting.
    pub replaces_diffuse_ibl: bool,
}

impl Lightmap3d {
    #[must_use]
    pub fn new(atlas: impl Into<Arc<LightmapAtlas3d>>, layer: u32) -> Self {
        Self {
            atlas: atlas.into(),
            layer,
            uv_rect: LightmapUvRect::FULL,
            uv_set: LightmapUvSet::default(),
            intensity: 1.0,
            replaces_diffuse_ibl: true,
        }
    }
}

/// Real spherical harmonic coefficients through L2, in the PBR irradiance basis.
/// Each coefficient stores linear RGB irradiance divided by PI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IrradianceSh3d {
    coefficients: [[f32; 3]; 9],
}

impl IrradianceSh3d {
    pub const ZERO: Self = Self::from_coefficients([[0.0; 3]; 9]);

    #[must_use]
    pub const fn from_coefficients(coefficients: [[f32; 3]; 9]) -> Self {
        Self { coefficients }
    }

    #[must_use]
    pub const fn coefficients(&self) -> &[[f32; 3]; 9] {
        &self.coefficients
    }

    /// Creates direction-independent irradiance equal to the color's linear RGB.
    #[must_use]
    pub fn from_constant(color: Color) -> Self {
        let mut sh = Self::ZERO;
        sh.coefficients[0] = (rgb(color) / SH_DC).to_array();
        sh
    }

    /// Projects and cosine-convolves a uniform sky (+Y) and uniform ground (-Y).
    #[must_use]
    pub fn from_hemisphere(sky: Color, ground: Color) -> Self {
        let sky = rgb(sky);
        let ground = rgb(ground);
        let mut sh = Self::ZERO;
        sh.coefficients[0] = ((sky * 0.5 + ground * 0.5) / SH_DC).to_array();
        sh.coefficients[1] = ((sky * 0.5 - ground * 0.5) / SH_L1).to_array();
        sh
    }

    /// Projects incoming directional radiance and convolves it with the Lambertian cosine lobe.
    /// `direction` points toward the light. A zero or non-finite direction yields zero irradiance.
    #[must_use]
    pub fn from_directional(direction: Vec3, radiance: Vec3) -> Self {
        let largest = direction.abs().max_element();
        if !direction.is_finite() || largest == 0.0 {
            return Self::ZERO;
        }
        let direction = Vec3::new(
            direction.x / largest,
            direction.y / largest,
            direction.z / largest,
        )
        .normalize();
        let band_weights = [
            1.0,
            2.0 / 3.0,
            2.0 / 3.0,
            2.0 / 3.0,
            0.25,
            0.25,
            0.25,
            0.25,
            0.25,
        ];
        let basis = irradiance_basis(direction);
        Self::from_coefficients(std::array::from_fn(|index| {
            (radiance * (basis[index] * band_weights[index] / std::f32::consts::PI)).to_array()
        }))
    }

    #[must_use]
    pub fn lerp(self, other: Self, t: f32) -> Self {
        Self::from_coefficients(std::array::from_fn(|index| {
            Vec3::from_array(self.coefficients[index])
                .lerp(Vec3::from_array(other.coefficients[index]), t)
                .to_array()
        }))
    }

    #[must_use]
    pub fn scale(self, scale: f32) -> Self {
        Self::from_coefficients(self.coefficients.map(|rgb| rgb.map(|value| value * scale)))
    }

    /// Reconstructs irradiance for a unit normal. The signed result preserves the SH expansion.
    #[must_use]
    pub fn evaluate(self, normal: Vec3) -> Vec3 {
        self.coefficients
            .iter()
            .zip(irradiance_basis(normal))
            .fold(Vec3::ZERO, |result, (&rgb, basis)| {
                result + Vec3::from_array(rgb) * basis
            })
    }
}

const SH_DC: f32 = 0.282_094_8;
const SH_L1: f32 = 0.488_602_52;

fn rgb(color: Color) -> Vec3 {
    Vec3::new(color.r, color.g, color.b)
}

// First nine terms of pbr/irradiance.wesl, in the same order and normalization.
fn irradiance_basis(d: Vec3) -> [f32; 9] {
    let Vec3 { x, y, z } = d;
    [
        SH_DC,
        SH_L1 * y,
        SH_L1 * z,
        SH_L1 * x,
        1.092_548_5 * x * y,
        1.092_548_5 * y * z,
        0.315_391_57 * (3.0 * z * z - 1.0),
        1.092_548_5 * x * z,
        0.546_274_24 * (x * x - y * y),
    ]
}

/// Provides world-space diffuse irradiance within the entity's oriented box volume.
/// Probe coefficients are evaluated with the world-space surface normal.
#[derive(Clone, Debug, Component)]
#[require(Transform3d)]
pub struct IrradianceProbe3d {
    /// Distances from the center to the faces in the entity's local coordinates.
    pub half_extents: Vec3,
    /// World-space distance from the box faces over which influence fades. Zero is a hard edge.
    pub blend_distance: f32,
    /// Higher priorities composite first, with entity order breaking ties.
    pub priority: i32,
    /// Finite, nonnegative multiplier of the SH irradiance.
    pub intensity: f32,
    pub sh: IrradianceSh3d,
    pub enabled: bool,
}

impl IrradianceProbe3d {
    #[must_use]
    pub fn new(half_extents: Vec3, sh: IrradianceSh3d) -> Self {
        Self {
            half_extents,
            blend_distance: 0.25,
            priority: 0,
            intensity: 1.0,
            sh,
            enabled: true,
        }
    }
}
