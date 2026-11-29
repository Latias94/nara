use std::{collections::BTreeMap, io::Cursor};

use baozi::{
    ImageRef, ProvenanceKindRef, SourceObjectKind, SourceObjectLocatorRef, ValidatedScene,
};
use image::{
    ColorType, DynamicImage, ImageDecoder, Limits, RgbaImage,
    codecs::{jpeg::JpegDecoder, png::PngDecoder},
};
use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedProduct, NpakEntryKind,
    image::{
        CookedImageError, ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent,
        ImageFormat,
    },
};

use super::{ConversionError, gltf_index};

// Match the Nara source PNG and cooked RGBA8 limits for both source codecs.
const MAX_ENCODED_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIMENSION: u32 = 16_384;
const MAX_PIXELS: u64 = 16_777_216;

#[derive(Default)]
pub(super) struct Images<'scene>(BTreeMap<String, ImageVariants<'scene>>);

struct ImageVariants<'scene> {
    source: ImageRef<'scene>,
    srgb: Option<AssetProductRef>,
    linear: Option<AssetProductRef>,
}

impl<'scene> Images<'scene> {
    pub(super) fn request(
        &mut self,
        scene: &ValidatedScene,
        ctx: &ImportContext<'_>,
        source: ImageRef<'scene>,
        color_space: ImageColorSpace,
    ) -> Result<AssetProductRef, ImportError> {
        let identity = image_identity(scene, source)?;
        let variants = self.0.entry(identity.clone()).or_insert(ImageVariants {
            source,
            srgb: None,
            linear: None,
        });
        let (tag, slot) = match color_space {
            ImageColorSpace::Srgb => ("srgb", &mut variants.srgb),
            ImageColorSpace::Linear => ("linear", &mut variants.linear),
        };
        if let Some(reference) = *slot {
            return Ok(reference);
        }
        let reference = ctx.named_subproduct(&format!("image:{tag}:{identity}"))?;
        *slot = Some(reference);
        Ok(reference)
    }

    pub(super) fn encode(self, products: &mut Vec<ImportedProduct>) -> Result<(), ImportError> {
        for (identity, variants) in self.0 {
            variants.encode(products).map_err(|source| {
                ImportError::adapter(ImageConversionError { identity, source })
            })?;
        }
        Ok(())
    }
}

impl ImageVariants<'_> {
    fn encode(self, products: &mut Vec<ImportedProduct>) -> Result<(), ImageError> {
        let rgba = decode(self.source.encoded_bytes(), self.source.media_type())?;
        let extent = ImageExtent::new(rgba.width(), rgba.height());
        let mut pixels = rgba.into_raw();
        let mut variants = [
            (self.srgb, ImageColorSpace::Srgb),
            (self.linear, ImageColorSpace::Linear),
        ]
        .into_iter()
        .filter_map(|(reference, color)| reference.map(|reference| (reference, color)))
        .peekable();
        while let Some((reference, color_space)) = variants.next() {
            let pixels = if variants.peek().is_some() {
                pixels.clone()
            } else {
                std::mem::take(&mut pixels)
            };
            let asset = ImageAsset::new(extent, ImageFormat::Rgba8, color_space, pixels)?;
            products.push(ImportedProduct::new(
                reference,
                NpakEntryKind::Image,
                asset.encode_cooked()?,
                Vec::new(),
            ));
        }
        Ok(())
    }
}

fn image_identity(scene: &ValidatedScene, image: ImageRef<'_>) -> Result<String, ImportError> {
    for provenance in scene
        .owner_provenance(image.metadata_owner())
        .map_err(ImportError::adapter)?
    {
        let ProvenanceKindRef::Source(source) = provenance.kind() else {
            continue;
        };
        if let Some(index) = gltf_index(source, "image") {
            return Ok(format!("gltf:{index}"));
        }
        if source.format() == "org.baozi.obj"
            && matches!(
                source.locator(),
                SourceObjectLocatorRef::Indexed {
                    kind: SourceObjectKind::Image,
                    ..
                }
            )
        {
            return Ok(format!("obj:{}", source.resource().identity()));
        }
    }
    Err(ImportError::adapter(ConversionError(
        "image has no source identity".into(),
    )))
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
