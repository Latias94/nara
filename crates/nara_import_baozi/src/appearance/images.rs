use std::{
    collections::{BTreeMap, HashMap},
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
        ImageFlags, ImageFormat, ImageMipFilter, MAX_IMPORT_DIMENSION as MAX_DIMENSION,
        MAX_IMPORT_PIXELS as MAX_PIXELS, MAX_PNG_BYTES as MAX_ENCODED_BYTES, TextureProfile,
        selection::{ImageUsage, select_rgba8},
    },
    model::{AlphaMode, Material3dDescriptor},
};

use super::ConversionError;
use crate::settings::{MASK_IMAGE_PROFILE_PREFIX, is_slot_label};

pub(crate) struct Images<'scene> {
    target: TextureProfile,
    variants: BTreeMap<String, ImageVariants<'scene>>,
    slots: BTreeMap<String, AssetProductRef>,
    names: HashMap<&'scene str, usize>,
    uris: HashMap<&'scene str, usize>,
}

struct ImageVariants<'scene> {
    source: &'scene Image,
    products: BTreeMap<ImageProfile, AssetProductRef>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ImageProfile {
    Srgb,
    Linear,
    Normal,
    Occlusion,
    /// Smallest RGBA8 alpha code that passes the primitive's alpha test.
    AlphaCoverage {
        cutoff: u8,
    },
}

const IMAGE_ARTIFACT_LIMIT: u64 = 512 * 1024 * 1024;
#[derive(Default)]
struct ArtifactBudget(u64);
impl ArtifactBudget {
    fn charge(
        &mut self,
        identity: &str,
        profile: ImageProfile,
        (mut w, mut h): (u32, u32),
        format: ImageFormat,
    ) -> Result<(), ImportError> {
        let fail = || {
            ImportError::adapter(crate::ModelImportError::ImageVariantBudgetExceeded {
                identity: identity.into(),
                profile: profile.to_string(),
                limit: IMAGE_ARTIFACT_LIMIT,
            })
        };
        let block = format.block_width();
        let stride = u64::from(format.bytes_per_block());
        let mut bytes = 256u64;
        loop {
            let units = u64::from(w.div_ceil(block)) * u64::from(h.div_ceil(block));
            bytes = units
                .checked_mul(stride)
                .and_then(|n| n.checked_add(64))
                .and_then(|n| bytes.checked_add(n))
                .ok_or_else(fail)?;
            if w <= 1 && h <= 1 {
                break;
            }
            w = (w / 2).max(1);
            h = (h / 2).max(1);
        }
        self.0 = self
            .0
            .checked_add(bytes)
            .filter(|n| *n <= IMAGE_ARTIFACT_LIMIT)
            .ok_or_else(fail)?;
        Ok(())
    }
}
#[test]
fn sixty_four_cutoffs_exceed_artifact_limit_before_decode() {
    let mut budget = ArtifactBudget::default();
    let err = (1..=64)
        .try_for_each(|cutoff| {
            budget.charge(
                "gltf:42",
                ImageProfile::AlphaCoverage { cutoff },
                (4096, 4096),
                ImageFormat::Rgba8,
            )
        })
        .unwrap_err();
    assert!(err.to_string().contains("gltf:42"));
    assert!(budget.0 <= IMAGE_ARTIFACT_LIMIT);
}
impl ImageProfile {
    pub(crate) fn for_binding(
        role: TextureRole,
        color_space: ImageColorSpace,
        format: &str,
        material: &Material3dDescriptor,
        vertex_alpha: f32,
    ) -> Self {
        if format == "gltf"
            && role == TextureRole::BaseColor
            && color_space == ImageColorSpace::Srgb
            && let AlphaMode::Mask { cutoff } = material.alpha_mode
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

    fn color(self) -> ImageColorSpace {
        match self {
            Self::Srgb | Self::AlphaCoverage { .. } => ImageColorSpace::Srgb,
            _ => ImageColorSpace::Linear,
        }
    }
    fn flags(self) -> ImageFlags {
        if self == Self::Normal {
            ImageFlags::NORMAL_MAP
        } else {
            ImageFlags::empty()
        }
    }
    fn storage(
        self,
        target: TextureProfile,
        extent: ImageExtent,
        image: Option<&ImageAsset>,
    ) -> ImageFormat {
        let usage = match self {
            Self::AlphaCoverage { .. } => ImageUsage::AlphaCoverage,
            Self::Occlusion => ImageUsage::Occlusion,
            _ => ImageUsage::Standard,
        };
        let target = if target == TextureProfile::Default {
            TextureProfile::Bc
        } else {
            target
        };
        select_rgba8(
            target,
            extent,
            self.color(),
            self.flags(),
            usage,
            image
                .into_iter()
                .flat_map(|image| image.mips().map(|m| m.bytes)),
        )
    }
    fn bake(
        self,
        extent: ImageExtent,
        pixels: Vec<u8>,
        target: TextureProfile,
        identity: &str,
        budget: &mut ArtifactBudget,
    ) -> Result<ImageAsset, ImageError> {
        let filter = match self {
            Self::AlphaCoverage { cutoff } => ImageMipFilter::AlphaCoverage {
                cutoff: f32::from(cutoff) / 255.0,
            },
            Self::Normal => ImageMipFilter::Normal,
            _ => ImageMipFilter::Color,
        };
        let image = ImageAsset::new(extent, ImageFormat::Rgba8, self.color(), pixels)?
            .with_flags(self.flags())
            .generate_mips(filter)?;
        let format = self.storage(target, extent, Some(&image));
        budget
            .charge(identity, self, (extent.width, extent.height), format)
            .map_err(ImageError::Budget)?;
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

impl<'scene> Images<'scene> {
    pub(crate) fn new(scene: &'scene Scene, format: &str, target: TextureProfile) -> Self {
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
            target,
            variants: BTreeMap::new(),
            slots: BTreeMap::new(),
            names,
            uris,
        }
    }

    pub(crate) fn keys(
        &self,
        scene: &Scene,
        format: &str,
        id: ImageId,
        profile: ImageProfile,
    ) -> Result<(String, String, String), ImportError> {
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
        let slot = match (format, source_index, identity.split_once(':')) {
            ("gltf", Some(ordinal), Some(("name" | "uri", label))) if !is_slot_label(label) => {
                format!("image:{profile}:gltf:{ordinal}")
            }
            _ => key.clone(),
        };
        Ok((identity, key, slot))
    }

    pub(super) fn resolve(
        &self,
        scene: &Scene,
        format: &str,
        id: ImageId,
        profile: ImageProfile,
    ) -> Result<AssetProductRef, ImportError> {
        let (_, _, slot) = self.keys(scene, format, id, profile)?;
        self.slots
            .get(&slot)
            .copied()
            .ok_or_else(|| ImportError::adapter("image missing from material plan"))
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
        let (identity, key, slot) = self.keys(scene, format, id, profile)?;
        if let Some(reference) = self.slots.get(&slot) {
            return Ok(*reference);
        }
        let reference = if let Some(&target) = overrides.get(&slot) {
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
        self.slots.contains_key(slot)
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

    pub(crate) fn admit(&self, format: &str) -> Result<(), ImportError> {
        let mut budget = ArtifactBudget::default();
        for (identity, variants) in &self.variants {
            let dimensions = variants.dimensions(format).map_err(|source| {
                ImportError::adapter(ImageConversionError {
                    identity: identity.clone(),
                    source,
                })
            })?;
            for &profile in variants.products.keys() {
                let extent = ImageExtent::new(dimensions.0, dimensions.1);
                budget.charge(
                    identity,
                    profile,
                    dimensions,
                    profile.storage(self.target, extent, None),
                )?;
            }
        }
        Ok(())
    }
    pub(super) fn encode(
        self,
        format: &str,
        products: &mut Vec<ImportedProduct>,
    ) -> Result<BTreeMap<String, AssetProductRef>, ImportError> {
        self.admit(format)?;
        // ETC2 alpha requirements become known only after decoding. Charge the
        // resolved format before allocating each compressed mip chain.
        let mut budget = ArtifactBudget::default();
        for (identity, variants) in self.variants {
            variants
                .encode(format, products, self.target, &identity, &mut budget)
                .map_err(|source| {
                    ImportError::adapter(ImageConversionError { identity, source })
                })?;
        }
        Ok(self.slots)
    }
}

impl ImageVariants<'_> {
    fn dimensions(&self, format: &str) -> Result<(u32, u32), ImageError> {
        let ImageData::Encoded {
            bytes, media_type, ..
        } = &self.source.data
        else {
            return Err(ImageError::UnsupportedFormat);
        };
        if bytes.starts_with(KTX2) {
            let (w, h, _, _) = ktx2(bytes).map_err(ImageError::Ktx2)?;
            Ok((w, h))
        } else {
            Ok(raster_decoder(
                bytes,
                if format == "obj" {
                    None
                } else {
                    media_type.as_deref()
                },
            )?
            .1
            .dimensions())
        }
    }
    fn encode(
        self,
        format: &str,
        products: &mut Vec<ImportedProduct>,
        target: TextureProfile,
        identity: &str,
        budget: &mut ArtifactBudget,
    ) -> Result<(), ImageError> {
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
            let asset = profile.bake(extent, pixels, target, identity, budget)?;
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

pub(crate) const KTX2: &[u8; 12] = b"\xabKTX 20\xbb\r\n\x1a\n";
pub(crate) const TRANSCODE: &str = "compressed KTX2/BasisU (UASTC/ETC1S) requires transcoding to RGBA8 before import; select target delivery compression during Cook";

/// Only plain, single-face RGBA8 2D images. Mips are regenerated per material role.
pub(crate) fn ktx2(bytes: &[u8]) -> Result<(u32, u32, ImageColorSpace, &[u8]), &'static str> {
    if !bytes.starts_with(KTX2) || bytes.len() < 80 || bytes.len() > MAX_ENCODED_BYTES {
        return Err("invalid KTX2 header or encoded size");
    }
    let word = |offset: usize| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    if word(44) != 0 || word(12) == 0 || word(12) >= 131 {
        return Err(TRANSCODE);
    }
    let transfer = match word(12) {
        37 => ImageColorSpace::Linear,
        43 => ImageColorSpace::Srgb,
        _ => return Err("convert KTX2 to RGBA8 UNORM or SRGB"),
    };
    let (width, height) = (word(20), word(24));
    let levels = word(40).max(1);
    if word(16) != 1
        || width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
        || word(28) != 0
        || word(32) != 0
        || word(36) != 1
        || levels > width.max(height).ilog2() + 1
    {
        return Err("expected a bounded RGBA8 2D KTX2 image");
    }
    let mut end = 80 + levels as usize * 24;
    if bytes.len() < end {
        return Err("truncated KTX2 level index");
    }
    if word(52) < 92 || bytes[64..80].iter().any(|&byte| byte != 0) {
        return Err("missing RGBA8 descriptor or unexpected supercompression data");
    }
    for field in [48, 56] {
        let start = word(field) as usize;
        let len = word(field + 4) as usize;
        if len == 0 {
            continue;
        }
        if start < end || start > bytes.len() || len > bytes.len() - start {
            return Err("invalid KTX2 metadata range");
        }
        end = start + len;
        if field == 48
            && (word(start) as usize != len
                || bytes[start + 12] != 1
                || bytes[start + 14]
                    != if transfer == ImageColorSpace::Srgb {
                        2
                    } else {
                        1
                    }
                || bytes[start + 15] != 0)
        {
            return Err("KTX2 descriptor must match RGBA8 transfer and straight alpha");
        }
    }
    let mut pixels = &bytes[..0];
    for level in (0..levels).rev() {
        let index = 80 + level as usize * 24;
        let field = |offset: usize| {
            u64::from_le_bytes(
                bytes[index + offset..index + offset + 8]
                    .try_into()
                    .unwrap(),
            )
        };
        let len = u64::from((width >> level).max(1)) * u64::from((height >> level).max(1)) * 4;
        let start = usize::try_from(field(0)).map_err(|_| "KTX2 offset overflow")?;
        if start < end || !start.is_multiple_of(4) || field(8) != len || field(16) != len {
            return Err("invalid RGBA8 KTX2 level");
        }
        pixels = bytes
            .get(start..)
            .and_then(|b| b.get(..len as usize))
            .ok_or("truncated KTX2 level")?;
        end = start + pixels.len();
    }
    Ok((width, height, transfer, pixels))
}

fn decode(bytes: &[u8], media_type: Option<&str>) -> Result<RgbaImage, ImageError> {
    if bytes.len() > MAX_ENCODED_BYTES {
        return Err(ImageError::EncodedLimit(bytes.len()));
    }
    if bytes.starts_with(KTX2) {
        if let Some(declared) = media_type
            && !declared.eq_ignore_ascii_case("image/ktx2")
        {
            return Err(ImageError::MediaType {
                declared: declared.to_owned(),
                detected: "image/ktx2",
            });
        }
        let (width, height, _, pixels) = ktx2(bytes).map_err(ImageError::Ktx2)?;
        return RgbaImage::from_raw(width, height, pixels.to_vec())
            .ok_or(ImageError::Extent { width, height });
    }
    let (_, decoder) = raster_decoder(bytes, media_type)?;
    // Decoded rows remain top-to-bottom. Geometry maps the source UV origin to the texture origin.
    // Preserve straight alpha and sample values; the binding chooses the GPU transfer function.
    Ok(DynamicImage::from_decoder(decoder)?.into_rgba8())
}

pub(crate) fn raster_header(
    bytes: &[u8],
    media_type: Option<&str>,
) -> Result<&'static str, String> {
    raster_decoder(bytes, media_type)
        .map(|(mime, _)| mime)
        .map_err(|e| e.to_string())
}

type RasterDecoder<'a> = (&'static str, Box<dyn ImageDecoder + 'a>);
fn raster_decoder<'a>(
    bytes: &'a [u8],
    media_type: Option<&str>,
) -> Result<RasterDecoder<'a>, ImageError> {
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
    let decoder: Box<dyn ImageDecoder + '_> = if mime == "image/png" {
        let decoder = PngDecoder::with_limits(Cursor::new(bytes), limits)?;
        if decoder.is_apng()? {
            return Err(ImageError::AnimatedPng);
        }
        Box::new(decoder)
    } else {
        // Embedded images can carry zero alignment bytes after the JPEG stream.
        let padding = bytes.iter().rev().take_while(|&&byte| byte == 0).count();
        let encoded = &bytes[..bytes.len() - padding];
        if !encoded.ends_with(&[0xff, 0xd9]) {
            return Err(ImageError::TruncatedJpeg);
        }
        let mut decoder = JpegDecoder::new(Cursor::new(encoded))?;
        decoder.set_limits(limits)?;
        Box::new(decoder)
    };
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
    Ok((mime, decoder))
}

#[derive(Debug, thiserror::Error)]
#[error("image {identity:?}: {source}")]
struct ImageConversionError {
    identity: String,
    source: ImageError,
}

#[derive(Debug, thiserror::Error)]
enum ImageError {
    #[error(transparent)]
    Budget(ImportError),
    #[error("encoded payload has {0} bytes and exceeds the {MAX_ENCODED_BYTES}-byte limit")]
    EncodedLimit(usize),
    #[error("KTX2: {0}")]
    Ktx2(&'static str),
    #[error("unsupported image signature; expected PNG or JPEG or uncompressed RGBA8 KTX2")]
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
            .bake(
                ImageExtent::new(4, 4),
                [128, 128, 0, 255].repeat(16),
                TextureProfile::Bc,
                "normal",
                &mut ArtifactBudget::default(),
            )
            .unwrap();
        assert_eq!(image.format(), ImageFormat::Bc7);
        assert_eq!(image.mip_level_count(), 3);
    }

    #[test]
    fn normal_and_occlusion_variants_charge_the_resolved_mip_sizes() {
        use ImageFormat::*;
        use ImageProfile::{Normal, Occlusion};
        for (role, profile, expected, bytes) in [
            (Normal, TextureProfile::Bc, Bc5, 48),
            (Normal, TextureProfile::Bc7, Bc7, 48),
            (Normal, TextureProfile::Astc, Astc4x4Unorm, 48),
            (Normal, TextureProfile::Etc2, Etc2Rgb8Unorm, 24),
            (Normal, TextureProfile::Rgba8, Rgba8, 84),
            (Occlusion, TextureProfile::Bc, Bc4, 24),
            (Occlusion, TextureProfile::Etc2, Etc2Rgb8Unorm, 24),
            (Occlusion, TextureProfile::Astc, Astc4x4Unorm, 48),
        ] {
            let mut budget = ArtifactBudget::default();
            let asset = role
                .bake(
                    ImageExtent::new(4, 4),
                    [128, 128, 255, 255].repeat(16),
                    profile,
                    "shared",
                    &mut budget,
                )
                .unwrap();
            assert_eq!(asset.format(), expected);
            assert_eq!(asset.color_space(), ImageColorSpace::Linear);
            assert_eq!(
                asset.flags().contains(ImageFlags::NORMAL_MAP),
                role == Normal
            );
            assert_eq!(budget.0, 256 + 3 * 64 + bytes);
        }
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
