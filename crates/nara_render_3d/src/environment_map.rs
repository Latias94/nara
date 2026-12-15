use std::{fmt, sync::Arc};

use nara_asset::{
    AssetResolver, AssetSlot,
    image::{ImageAsset, ImageExtent},
};
use nara_ecs::{Component, World};

const MAX_ENV_MAP_DIMENSION: u32 = 8_192;
const MAX_TEXELS: u64 = 16_777_216;
const MAX_RADIANCE: f32 = 65_504.0;

pub use nara_render_data::EnvironmentSettings3d;

/// Immutable linear RGB radiance. Attach it to a 3D camera to supply its sky and image-based lighting.
/// Each channel must be finite and in `0..=65504`, the nonnegative half-float range. An environment
/// can contain at most 16,777,216 texels, with each dimension at most 8192. Clones share the texels.
#[derive(Clone, Debug, Component)]
pub struct EnvironmentMap(EnvironmentSource);

#[derive(Clone, Debug)]
enum EnvironmentSource {
    Radiance(RadianceMap),
    Image(AssetSlot<ImageAsset>),
}

#[derive(Clone)]
pub(crate) struct RadianceMap {
    extent: ImageExtent,
    layers: Arc<[Vec<[f32; 3]>]>,
    content_hash: [u8; 32],
}

impl EnvironmentMap {
    /// Uses a 2:1 equirectangular image, resolving and reusing its resident asset revision.
    pub fn from_image(image: impl Into<AssetSlot<ImageAsset>>) -> Self {
        Self(EnvironmentSource::Image(image.into()))
    }

    pub(crate) fn image_slot(&self) -> Option<&AssetSlot<ImageAsset>> {
        match &self.0 {
            EnvironmentSource::Image(slot) => Some(slot),
            EnvironmentSource::Radiance(_) => None,
        }
    }

    pub(crate) fn image<'a>(&'a self, world: &'a World) -> Option<&'a ImageAsset> {
        let image = AssetResolver::resolve(world, self.image_slot()).value?;
        let ImageExtent { width, height } = image.extent();
        (width <= MAX_ENV_MAP_DIMENSION && height.checked_mul(2) == Some(width)).then_some(image)
    }

    pub(crate) fn radiance(&self) -> Option<&RadianceMap> {
        match &self.0 {
            EnvironmentSource::Radiance(map) => Some(map),
            EnvironmentSource::Image(_) => None,
        }
    }

    /// Creates a 2:1 panorama of tightly packed, top-to-bottom rows.
    /// `+Y` is at the top, `+X` is at the center, and longitude increases toward `+Z`.
    pub fn try_equirectangular(
        width: u32,
        height: u32,
        pixels: Vec<[f32; 3]>,
    ) -> Result<Self, EnvironmentMapError> {
        if width == 0 || height.checked_mul(2) != Some(width) {
            return Err(EnvironmentMapError::InvalidPanoramaExtent { width, height });
        }
        RadianceMap::new(ImageExtent::new(width, height), [pixels])
            .map(|map| Self(EnvironmentSource::Radiance(map)))
    }

    /// Creates a cube of six square faces in the order `+X, -X, +Y, -Y, +Z, -Z`.
    /// Each face begins at its top left and is packed left to right, then top to bottom.
    /// The respective right vectors are `-Z, +Z, +X, +X, +X, -X`, and the down vectors
    /// are `-Y, -Y, +Z, -Z, -Y, -Y`.
    pub fn try_cubemap(
        face_size: u32,
        faces: [Vec<[f32; 3]>; 6],
    ) -> Result<Self, EnvironmentMapError> {
        RadianceMap::new(ImageExtent::new(face_size, face_size), faces)
            .map(|map| Self(EnvironmentSource::Radiance(map)))
    }

    /// The panorama or individual cube face extent, when its data is inline.
    #[must_use]
    pub fn extent(&self) -> Option<ImageExtent> {
        self.radiance().map(RadianceMap::extent).or_else(|| {
            self.image_slot()?
                .inline_asset()
                .map(|image| image.extent())
        })
    }

    #[must_use]
    pub fn is_cubemap(&self) -> bool {
        self.radiance().is_some_and(|map| map.layers.len() == 6)
    }
}

impl RadianceMap {
    pub(crate) const fn extent(&self) -> ImageExtent {
        self.extent
    }

    pub(crate) const fn content_hash(&self) -> [u8; 32] {
        self.content_hash
    }

    pub(crate) fn layers(&self) -> &[Vec<[f32; 3]>] {
        &self.layers
    }

    fn new<const LAYERS: usize>(
        extent: ImageExtent,
        layers: [Vec<[f32; 3]>; LAYERS],
    ) -> Result<Self, EnvironmentMapError> {
        let ImageExtent { width, height } = extent;
        if width == 0
            || height == 0
            || width.max(height) > MAX_ENV_MAP_DIMENSION
            || extent.pixel_count() * LAYERS as u64 > MAX_TEXELS
        {
            return Err(EnvironmentMapError::InvalidExtent { width, height });
        }

        let mut digest = blake3::Hasher::new();
        digest.update(b"nara.3d.environment-map.v1\0");
        digest.update(&width.to_le_bytes());
        digest.update(&height.to_le_bytes());
        digest.update(&(LAYERS as u32).to_le_bytes());
        let expected = extent.pixel_count() as usize;
        for (layer, pixels) in layers.iter().enumerate() {
            if pixels.len() != expected {
                return Err(EnvironmentMapError::TexelCount {
                    layer,
                    expected,
                    actual: pixels.len(),
                });
            }
            if let Some(texel) = pixels.iter().position(|rgb| {
                rgb.iter()
                    .any(|value| !(0.0..=MAX_RADIANCE).contains(value))
            }) {
                return Err(EnvironmentMapError::InvalidRadiance { layer, texel });
            }
            // The digest is a device-local cache key for these immutable CPU pixels.
            digest.update(bytemuck::cast_slice(pixels));
        }
        Ok(Self {
            extent,
            layers: Arc::from(layers),
            content_hash: *digest.finalize().as_bytes(),
        })
    }
}

impl fmt::Debug for RadianceMap {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnvironmentMap")
            .field("extent", &self.extent)
            .field("layer_count", &self.layers.len())
            .finish_non_exhaustive()
    }
}

/// Invalid dimensions, missing texels, or radiance that cannot be stored in the GPU maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EnvironmentMapError {
    #[error("equirectangular environment dimensions must be nonzero and 2:1, got {width}x{height}")]
    InvalidPanoramaExtent { width: u32, height: u32 },
    #[error("environment extent {width}x{height} exceeds the limits or is empty")]
    InvalidExtent { width: u32, height: u32 },
    #[error("environment layer {layer} requires {expected} texels, got {actual}")]
    TexelCount {
        layer: usize,
        expected: usize,
        actual: usize,
    },
    #[error("environment texel {texel} on layer {layer} must have finite radiance in 0..=65504")]
    InvalidRadiance { layer: usize, texel: usize },
}

#[cfg(test)]
#[path = "../tests/unit/environment_map/inline_tests.rs"]
mod tests;
