use std::collections::TryReserveError;

use super::{
    ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent, ImageFormat,
    MAX_IMPORT_DIMENSION, MAX_IMPORT_PIXELS, payload_byte_len,
};

const MAGIC: &[u8; 4] = b"NIMG";
const VERSION: u16 = 1;
const HEADER_BYTES: usize = 20;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CookedImageError {
    #[error("invalid cooked image header: {0}")]
    InvalidHeader(&'static str),
    #[error("unsupported cooked image version {0}")]
    UnsupportedVersion(u16),
    #[error("cooked image extent {extent:?} exceeds the texture profile limits")]
    ExtentLimit { extent: ImageExtent },
    #[error("could not allocate cooked image bytes: {0}")]
    Capacity(#[from] TryReserveError),
    #[error(transparent)]
    InvalidImage(#[from] ImageAssetCreateError),
}

impl ImageAsset {
    /// Encodes the NIMG v1 texture profile.
    ///
    /// The 20-byte header is `NIMG`, version `u16`, format `u8` (RGBA8 = 1, BC4 = 2,
    /// BC5 = 3, BC7 = 4), color space `u8` (sRGB = 1, linear = 2), width `u32`,
    /// height `u32`, and mip count `u32`. Integers are little-endian. Tightly packed
    /// mip levels follow from largest to smallest. BC base extents must be multiples of four
    /// in both dimensions. Subsequent levels include complete blocks at partial edges.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedImageError> {
        validate_extent(self.extent)?;
        let mut bytes = Vec::new();
        let payload = self.pixels.packed.as_slice();
        bytes.try_reserve_exact(HEADER_BYTES + payload.len())?;
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.push(self.format.tag());
        bytes.push(self.color_space.tag());
        bytes.extend_from_slice(&self.extent.width.to_le_bytes());
        bytes.extend_from_slice(&self.extent.height.to_le_bytes());
        bytes.extend_from_slice(&self.mip_level_count.to_le_bytes());
        bytes.extend_from_slice(payload);
        Ok(bytes)
    }

    /// Decodes a checked NIMG v1 payload without the authoring image decoder.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CookedImageError> {
        let (prefix, _) = bytes
            .split_first_chunk::<6>()
            .ok_or(CookedImageError::InvalidHeader("truncated header"))?;
        if &prefix[..4] != MAGIC {
            return Err(CookedImageError::InvalidHeader("incorrect magic"));
        }
        let version = u16::from_le_bytes([prefix[4], prefix[5]]);
        if version != VERSION {
            return Err(CookedImageError::UnsupportedVersion(version));
        }
        let (header, pixels) = bytes
            .split_first_chunk::<HEADER_BYTES>()
            .ok_or(CookedImageError::InvalidHeader("truncated header"))?;
        let format = match header[6] {
            1 => ImageFormat::Rgba8,
            2 => ImageFormat::Bc4,
            3 => ImageFormat::Bc5,
            4 => ImageFormat::Bc7,
            _ => return Err(CookedImageError::InvalidHeader("unknown pixel format")),
        };
        let color_space = match header[7] {
            1 => ImageColorSpace::Srgb,
            2 => ImageColorSpace::Linear,
            _ => return Err(CookedImageError::InvalidHeader("unknown color space")),
        };
        let extent = ImageExtent::new(
            u32::from_le_bytes(header[8..12].try_into().expect("fixed width field")),
            u32::from_le_bytes(header[12..16].try_into().expect("fixed height field")),
        );
        let mip_level_count =
            u32::from_le_bytes(header[16..20].try_into().expect("fixed mip count field"));
        validate_extent(extent)?;
        let expected = payload_byte_len(extent, format, color_space, mip_level_count)?;
        if pixels.len() != expected {
            return Err(ImageAssetCreateError::PixelLengthMismatch {
                extent,
                expected,
                actual: pixels.len(),
            }
            .into());
        }
        let mut owned = Vec::new();
        owned.try_reserve_exact(expected)?;
        owned.extend_from_slice(pixels);
        Ok(Self::with_mips(
            extent,
            format,
            color_space,
            mip_level_count,
            owned,
        )?)
    }
}

fn validate_extent(extent: ImageExtent) -> Result<(), CookedImageError> {
    if extent.width > MAX_IMPORT_DIMENSION
        || extent.height > MAX_IMPORT_DIMENSION
        || extent.pixel_count() > MAX_IMPORT_PIXELS
    {
        return Err(CookedImageError::ExtentLimit { extent });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bc_profile_rejects_unaligned_bases_and_accepts_partial_tail_blocks() {
        for format in [ImageFormat::Bc4, ImageFormat::Bc5, ImageFormat::Bc7] {
            let block = format.bytes_per_block() as usize;
            for (width, height, blocks) in [(8, 8, [4, 1, 1, 1]), (12, 8, [6, 2, 1, 1])] {
                let extent = ImageExtent::new(width, height);
                let image = ImageAsset::with_mips(
                    extent,
                    format,
                    ImageColorSpace::Linear,
                    4,
                    vec![0; blocks.iter().sum::<usize>() * block],
                )
                .unwrap();
                let mut bytes = image.encode_cooked().unwrap();
                let decoded = ImageAsset::from_cooked(&bytes).unwrap();
                assert_eq!(decoded, image);
                assert_eq!(
                    decoded
                        .mips()
                        .map(|mip| mip.bytes.len())
                        .collect::<Vec<_>>(),
                    blocks.map(|count| count * block)
                );
                bytes.pop();
                assert!(matches!(
                    ImageAsset::from_cooked(&bytes),
                    Err(CookedImageError::InvalidImage(
                        ImageAssetCreateError::PixelLengthMismatch { .. }
                    ))
                ));
                for offset in [8, 12] {
                    let mut bytes = image.encode_cooked().unwrap();
                    bytes[offset] -= 1;
                    assert!(matches!(
                        ImageAsset::from_cooked(&bytes),
                        Err(CookedImageError::InvalidImage(
                            ImageAssetCreateError::UnalignedBase { .. }
                        ))
                    ));
                }
            }
            let mut bytes = ImageAsset::new(
                ImageExtent::new(4, 4),
                format,
                ImageColorSpace::Linear,
                vec![0; block],
            )
            .unwrap()
            .encode_cooked()
            .unwrap();
            bytes[8..16].copy_from_slice(&[252, 255, 255, 255, 252, 255, 255, 255]);
            assert!(matches!(
                ImageAsset::from_cooked(&bytes),
                Err(CookedImageError::ExtentLimit { .. })
            ));
        }
    }

    #[test]
    fn rejects_overflow_in_packed_mip_chain() {
        assert!(matches!(
            ImageAsset::with_mips(
                ImageExtent::new(u32::MAX - 3, u32::MAX - 3),
                ImageFormat::Bc7,
                ImageColorSpace::Linear,
                2,
                Vec::new(),
            ),
            Err(ImageAssetCreateError::ByteLengthOverflow { .. })
        ));
    }

    #[cfg(feature = "mip-bake")]
    #[test]
    fn bc_baking_rejects_the_same_unaligned_base_as_cooked_decode() {
        let extent = ImageExtent::new(8, 6);
        let rgba = ImageAsset::new(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![0; 8 * 6 * 4],
        )
        .unwrap();
        for format in [ImageFormat::Bc4, ImageFormat::Bc5, ImageFormat::Bc7] {
            assert_eq!(
                rgba.clone().compress(format),
                Err(ImageAssetCreateError::UnalignedBase { extent, format })
            );
        }
    }
}
