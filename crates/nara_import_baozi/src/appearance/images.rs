use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    io::Cursor,
};

use baozi::{
    Scene,
    formats::gltf::image_source_index,
    scene::{Image, ImageData, ImageId, TextureRole},
};
use image::{
    ColorType, DynamicImage, ImageDecoder, Limits, RgbaImage,
    codecs::{jpeg::JpegDecoder, png::PngDecoder},
};
use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedProduct, NpakEntryKind,
    image::{
        CookedImageError, ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent,
        ImageFormat, ImageMipFilter,
    },
    model::{Material3dDescriptor, MaterialAlphaMode},
};

use super::ConversionError;
use crate::settings::{MASK_IMAGE_PROFILE_PREFIX, is_slot_label};

// Match the Nara source PNG and cooked RGBA8 limits for both source codecs.
const MAX_ENCODED_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIMENSION: u32 = 16_384;
const MAX_PIXELS: u64 = 16_777_216;

pub(super) struct Images<'scene> {
    variants: BTreeMap<String, ImageVariants<'scene>>,
    slots: BTreeMap<String, AssetProductRef>,
    legacy_overrides: BTreeSet<String>,
    names: HashMap<&'scene str, usize>,
    uris: HashMap<&'scene str, usize>,
}

struct ImageVariants<'scene> {
    source: &'scene Image,
    products: BTreeMap<ImageProfile, AssetProductRef>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ImageProfile {
    Srgb,
    Linear,
    Normal,
    Occlusion,
    /// Smallest RGBA8 alpha code that passes the primitive's alpha test.
    AlphaCoverage {
        cutoff: u8,
    },
}

impl ImageProfile {
    pub(super) fn for_binding(
        role: TextureRole,
        color_space: ImageColorSpace,
        format: &str,
        material: &Material3dDescriptor,
        vertex_alpha: f32,
    ) -> Self {
        if format == "gltf"
            && role == TextureRole::BaseColor
            && color_space == ImageColorSpace::Srgb
            && let MaterialAlphaMode::Mask { cutoff } = material.alpha_mode
        {
            // Match the shader's inclusive test and multiplication order for constant vertex alpha.
            // A cutoff that no texel can pass requires no coverage adjustment.
            let cutoff = cutoff.clamp(0.0, 1.0);
            if let Some(cutoff) = (0..=u8::MAX).find(|&alpha| {
                f32::from(alpha) / 255.0 * material.base_color.a * vertex_alpha >= cutoff
            }) {
                return Self::AlphaCoverage { cutoff };
            }
        }
        match (role, color_space) {
            (TextureRole::Normal | TextureRole::ClearcoatNormal, _) => Self::Normal,
            (TextureRole::Occlusion, _) => Self::Occlusion,
            (_, ImageColorSpace::Srgb) => Self::Srgb,
            (_, ImageColorSpace::Linear) => Self::Linear,
        }
    }

    fn bake(self, extent: ImageExtent, pixels: Vec<u8>) -> Result<ImageAsset, ImageError> {
        let color_space = match self {
            Self::Srgb | Self::AlphaCoverage { .. } => ImageColorSpace::Srgb,
            _ => ImageColorSpace::Linear,
        };
        let image = ImageAsset::new(extent, ImageFormat::Rgba8, color_space, pixels)?;
        if let Self::AlphaCoverage { cutoff } = self {
            // Retain exact alpha codes for masked sampling. BC7 can move them across the cutoff.
            return Ok(image.generate_mips(ImageMipFilter::AlphaCoverage {
                cutoff: f32::from(cutoff) / 255.0,
            })?);
        }
        let filter = if self == Self::Normal {
            ImageMipFilter::Normal
        } else {
            ImageMipFilter::Color
        };
        let image = image.generate_mips(filter)?;
        if !extent.width.is_multiple_of(4) || !extent.height.is_multiple_of(4) {
            return Ok(image);
        }
        let format = match self {
            Self::Normal
                if image
                    .pixels()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(reconstructible) =>
            {
                ImageFormat::Bc5
            }
            Self::Occlusion => ImageFormat::Bc4,
            _ => ImageFormat::Bc7,
        };
        Ok(image.compress(format)?)
    }
}

impl fmt::Display for ImageProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Srgb => formatter.write_str("srgb"),
            Self::Linear => formatter.write_str("linear"),
            Self::Normal => formatter.write_str("normal"),
            Self::Occlusion => formatter.write_str("occlusion"),
            Self::AlphaCoverage { cutoff } => {
                write!(formatter, "{MASK_IMAGE_PROFILE_PREFIX}{cutoff}")
            }
        }
    }
}

fn reconstructible([red, green, blue, _]: &[u8; 4]) -> bool {
    let signed = |code: u8| f32::from(code) * (2.0 / 255.0) - 1.0;
    let xx = signed(*red);
    let yy = signed(*green);
    let zz = signed(*blue);
    zz >= 0.0 && ((1.0 - xx * xx - yy * yy).max(0.0).sqrt() - zz).abs() <= 8.0 / 255.0
}

impl<'scene> Images<'scene> {
    pub(super) fn new(scene: &'scene Scene, format: &str) -> Self {
        let (names, uris) = if format == "gltf" {
            (
                crate::name_counts(scene.images_iter().filter_map(|(id, image)| {
                    image_source_index(scene, id).and(image.name.as_deref())
                })),
                crate::name_counts(scene.images_iter().filter_map(|(id, image)| {
                    image_source_index(scene, id).and(external_uri(image))
                })),
            )
        } else {
            (HashMap::new(), HashMap::new())
        };
        Self {
            variants: BTreeMap::new(),
            slots: BTreeMap::new(),
            legacy_overrides: BTreeSet::new(),
            names,
            uris,
        }
    }

    pub(super) fn request(
        &mut self,
        scene: &'scene Scene,
        format: &str,
        ctx: &ImportContext<'_>,
        id: ImageId,
        profile: ImageProfile,
        overrides: &BTreeMap<String, AssetProductRef>,
    ) -> Result<AssetProductRef, ImportError> {
        let source = &scene[id];
        let source_index = image_source_index(scene, id);
        let identity = match format {
            "gltf" => self.gltf_identity(source, source_index),
            // Baozi keeps the resolved path as the OBJ image name, including the MTL directory.
            "obj" => source.name.as_deref().map(|path| format!("obj:{path}")),
            _ => None,
        }
        .ok_or_else(|| {
            ImportError::adapter(ConversionError("image has no source identity".into()))
        })?;
        let key = format!("image:{profile}:{identity}");
        let ordinal = match (format, source_index, identity.split_once(':')) {
            ("gltf", Some(ordinal), Some(("name" | "uri", label))) if !is_slot_label(label) => {
                Some(format!("gltf:{ordinal}"))
            }
            _ => None,
        };
        let slot = ordinal.as_ref().map_or_else(
            || key.clone(),
            |ordinal| format!("image:{profile}:{ordinal}"),
        );
        if let Some(reference) = self.slots.get(&slot) {
            return Ok(*reference);
        }
        let target = overrides.get(&slot).copied().or_else(|| {
            if !matches!(profile, ImageProfile::AlphaCoverage { .. }) {
                return None;
            }
            let legacy = format!("image:srgb:{}", ordinal.as_deref().unwrap_or(&identity));
            let target = overrides.get(&legacy).copied()?;
            self.legacy_overrides.insert(legacy);
            Some(target)
        });
        let reference = if let Some(target) = target {
            target
        } else {
            let embedded = ctx.named_subproduct(&key)?;
            self.variants
                .entry(identity)
                .or_insert(ImageVariants {
                    source,
                    products: BTreeMap::new(),
                })
                .products
                .insert(profile, embedded);
            embedded
        };
        self.slots.insert(slot, reference);
        Ok(reference)
    }

    pub(super) fn uses_slot(&self, slot: &str) -> bool {
        self.slots.contains_key(slot) || self.legacy_overrides.contains(slot)
    }

    fn gltf_identity(&self, image: &Image, source_index: Option<u32>) -> Option<String> {
        let source_index = source_index?;
        if let Some(name) = image.name.as_deref()
            && self.names.get(name) == Some(&1)
        {
            return Some(format!("name:{name}"));
        }
        if let Some(uri) = external_uri(image)
            && self.uris.get(uri) == Some(&1)
        {
            return Some(format!("uri:{uri}"));
        }
        Some(format!("gltf:{source_index}"))
    }

    pub(super) fn encode(
        self,
        format: &str,
        products: &mut Vec<ImportedProduct>,
    ) -> Result<BTreeMap<String, AssetProductRef>, ImportError> {
        for (identity, variants) in self.variants {
            variants.encode(format, products).map_err(|source| {
                ImportError::adapter(ImageConversionError { identity, source })
            })?;
        }
        Ok(self.slots)
    }
}

impl ImageVariants<'_> {
    fn encode(self, format: &str, products: &mut Vec<ImportedProduct>) -> Result<(), ImageError> {
        let ImageData::Encoded {
            bytes, media_type, ..
        } = &self.source.data
        else {
            return Err(ImageError::UnsupportedFormat);
        };
        // OBJ supplies only a filename. Baozi's media type there is an extension hint.
        let declared_type = if format == "obj" {
            None
        } else {
            media_type.as_deref()
        };
        let rgba = decode(bytes, declared_type)?;
        let extent = ImageExtent::new(rgba.width(), rgba.height());
        let mut pixels = rgba.into_raw();
        let mut variants = self.products.into_iter().peekable();
        while let Some((profile, reference)) = variants.next() {
            let pixels = if variants.peek().is_some() {
                pixels.clone()
            } else {
                std::mem::take(&mut pixels)
            };
            let asset = profile.bake(extent, pixels)?;
            let cooked = asset.encode_cooked()?;
            let compression =
                ImageAsset::inspect_cooked(&cooked)?.recommended_product_compression();
            products.push(
                ImportedProduct::new(reference, NpakEntryKind::Image, cooked, Vec::new())
                    .with_compression(compression),
            );
        }
        Ok(())
    }
}

fn external_uri(image: &Image) -> Option<&str> {
    match &image.data {
        ImageData::Encoded { uri, .. } => uri.as_deref(),
        ImageData::External { uri, .. } => Some(uri.as_str()),
        _ => None,
    }
}

fn decode(bytes: &[u8], media_type: Option<&str>) -> Result<RgbaImage, ImageError> {
    if bytes.len() > MAX_ENCODED_BYTES {
        return Err(ImageError::EncodedLimit(bytes.len()));
    }
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else {
        return Err(ImageError::UnsupportedFormat);
    };
    if let Some(declared) = media_type
        && !declared.eq_ignore_ascii_case(mime)
    {
        return Err(ImageError::MediaType {
            declared: declared.to_owned(),
            detected: mime,
        });
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_PIXELS * 8);
    if mime == "image/png" {
        let decoder = PngDecoder::with_limits(Cursor::new(bytes), limits)?;
        if decoder.is_apng()? {
            return Err(ImageError::AnimatedPng);
        }
        decode_rgba8(decoder)
    } else {
        // Embedded images can carry zero alignment bytes after the JPEG stream.
        let padding = bytes.iter().rev().take_while(|&&byte| byte == 0).count();
        let encoded = &bytes[..bytes.len() - padding];
        if !encoded.ends_with(&[0xff, 0xd9]) {
            return Err(ImageError::TruncatedJpeg);
        }
        let mut decoder = JpegDecoder::new(Cursor::new(encoded))?;
        decoder.set_limits(limits)?;
        decode_rgba8(decoder)
    }
}

fn decode_rgba8(decoder: impl ImageDecoder) -> Result<RgbaImage, ImageError> {
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(ImageError::Extent { width, height });
    }
    let color_type = decoder.color_type();
    if !matches!(
        color_type,
        ColorType::L8 | ColorType::La8 | ColorType::Rgb8 | ColorType::Rgba8
    ) {
        return Err(ImageError::UnsupportedColorType(color_type));
    }
    // Decoded rows remain top-to-bottom. Geometry maps the source UV origin to the texture origin.
    // Preserve straight alpha and sample values; the binding chooses the GPU transfer function.
    Ok(DynamicImage::from_decoder(decoder)?.into_rgba8())
}

#[derive(Debug, thiserror::Error)]
#[error("image {identity:?}: {source}")]
struct ImageConversionError {
    identity: String,
    source: ImageError,
}

#[derive(Debug, thiserror::Error)]
enum ImageError {
    #[error("encoded payload has {0} bytes and exceeds the {MAX_ENCODED_BYTES}-byte limit")]
    EncodedLimit(usize),
    #[error("unsupported image signature; expected PNG or JPEG")]
    UnsupportedFormat,
    #[error("declared media type {declared:?} differs from detected {detected}")]
    MediaType {
        declared: String,
        detected: &'static str,
    },
    #[error("animated PNG is unsupported")]
    AnimatedPng,
    #[error("JPEG is missing its terminal end-of-image marker")]
    TruncatedJpeg,
    #[error("image dimensions {width}×{height} exceed the RGBA8 profile or are zero")]
    Extent { width: u32, height: u32 },
    #[error("decoded color type {0:?} cannot be preserved in RGBA8")]
    UnsupportedColorType(ColorType),
    #[error("image decoding failed: {0}")]
    Decode(#[from] image::ImageError),
    #[error(transparent)]
    InvalidImage(#[from] ImageAssetCreateError),
    #[error(transparent)]
    Cooked(#[from] CookedImageError),
}

#[cfg(test)]
mod tests {
    use image::{
        ExtendedColorType, ImageEncoder,
        codecs::{jpeg::JpegEncoder, png::PngEncoder},
    };

    use super::*;

    #[test]
    fn a_normal_with_negative_z_retains_three_channels() {
        let image = ImageProfile::Normal
            .bake(ImageExtent::new(4, 4), [128, 128, 0, 255].repeat(16))
            .unwrap();
        assert_eq!(image.format(), ImageFormat::Bc7);
        assert_eq!(image.mip_level_count(), 3);
    }

    #[test]
    fn jpeg_decodes_to_opaque_rgba_and_checks_the_declared_format() {
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes)
            .encode(&[64, 128, 192], 1, 1, ExtendedColorType::Rgb8)
            .unwrap();
        assert!(matches!(
            decode(&bytes, Some("image/png")),
            Err(ImageError::MediaType { .. })
        ));
        let image = decode(&bytes, Some("image/jpeg")).unwrap();
        assert_eq!(image.dimensions(), (1, 1));
        assert_eq!(image.get_pixel(0, 0)[3], 255);

        let encoded_len = bytes.len();
        bytes.extend_from_slice(&[0, 0, 0]);
        assert_eq!(decode(&bytes, None).unwrap(), image);
        bytes.truncate(encoded_len - 2);
        assert!(matches!(
            decode(&bytes, None),
            Err(ImageError::TruncatedJpeg)
        ));
    }

    #[test]
    fn png_samples_that_exceed_rgba8_precision_are_rejected() {
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&0x1234_u16.to_ne_bytes(), 1, 1, ExtendedColorType::L16)
            .unwrap();
        assert!(matches!(
            decode(&bytes, Some("image/png")),
            Err(ImageError::UnsupportedColorType(ColorType::L16))
        ));
    }
}
