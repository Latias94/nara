//! Pixel formats, color semantics and packed half-float conversion.
use super::ImageAssetCreateError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ImageFormat {
    Rgba8,
    Bc4,
    Bc5,
    Bc7,
    Etc2Rgb8Unorm,
    Etc2Rgb8UnormSrgb,
    Etc2Rgba8Unorm,
    Etc2Rgba8UnormSrgb,
    Astc4x4Unorm,
    Astc4x4UnormSrgb,
    Astc6x6Unorm,
    Astc6x6UnormSrgb,
    Astc8x8Unorm,
    Astc8x8UnormSrgb,
    Rgba16Float,
}

impl ImageFormat {
    /// Returns true for pixel formats stored directly without block compression.
    #[must_use]
    pub const fn is_uncompressed(self) -> bool {
        matches!(self, Self::Rgba8 | Self::Rgba16Float)
    }

    /// Returns true for linear floating-point HDR pixel formats.
    #[must_use]
    pub const fn is_hdr(self) -> bool {
        matches!(self, Self::Rgba16Float)
    }

    #[must_use]
    pub const fn block_width(self) -> u32 {
        match self {
            Self::Rgba8 | Self::Rgba16Float => 1,
            Self::Astc6x6Unorm | Self::Astc6x6UnormSrgb => 6,
            Self::Astc8x8Unorm | Self::Astc8x8UnormSrgb => 8,
            _ => 4,
        }
    }

    #[must_use]
    pub const fn bytes_per_block(self) -> u32 {
        match self {
            Self::Rgba8 => 4,
            Self::Rgba16Float | Self::Bc4 | Self::Etc2Rgb8Unorm | Self::Etc2Rgb8UnormSrgb => 8,
            _ => 16,
        }
    }

    /// Mobile formats encode the sampling transfer function in their format tag.
    pub const fn mobile_color_space(self) -> Option<ImageColorSpace> {
        match self {
            Self::Rgba8 | Self::Rgba16Float | Self::Bc4 | Self::Bc5 | Self::Bc7 => None,
            Self::Etc2Rgb8UnormSrgb
            | Self::Etc2Rgba8UnormSrgb
            | Self::Astc4x4UnormSrgb
            | Self::Astc6x6UnormSrgb
            | Self::Astc8x8UnormSrgb => Some(ImageColorSpace::Srgb),
            _ => Some(ImageColorSpace::Linear),
        }
    }

    pub(super) const fn tag(self) -> u8 {
        match self {
            Self::Rgba8 => 1,
            Self::Bc4 => 2,
            Self::Bc5 => 3,
            Self::Bc7 => 4,
            Self::Etc2Rgb8Unorm => 5,
            Self::Etc2Rgb8UnormSrgb => 6,
            Self::Etc2Rgba8Unorm => 7,
            Self::Etc2Rgba8UnormSrgb => 8,
            Self::Astc4x4Unorm => 9,
            Self::Astc4x4UnormSrgb => 10,
            Self::Astc6x6Unorm => 11,
            Self::Astc6x6UnormSrgb => 12,
            Self::Astc8x8Unorm => 13,
            Self::Astc8x8UnormSrgb => 14,
            Self::Rgba16Float => 15,
        }
    }
}

/// Converts an IEEE-754 binary16 bit pattern to `f32`.
#[must_use]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1F);
    let mant = u32::from(bits & 0x03FF);
    match exp {
        0 => {
            if mant == 0 {
                f32::from_bits(sign)
            } else {
                // Exact in binary32: mant is a 10-bit integer scaled by 2^-24.
                let value = (mant as f32) * f32::from_bits(0x3380_0000);
                f32::from_bits(sign | value.to_bits())
            }
        }
        31 => f32::from_bits(sign | 0x7F80_0000 | (mant << 13)),
        _ => f32::from_bits(sign | ((exp + 112) << 23) | (mant << 13)),
    }
}

/// Converts an `f32` to IEEE-754 binary16 using round-to-nearest-even.
#[must_use]
pub fn f32_to_f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let abs = bits & 0x7FFF_FFFF;
    if abs >= 0x7F80_0000 {
        return if abs == 0x7F80_0000 {
            sign | 0x7C00
        } else {
            sign | 0x7E00 | (((abs >> 13) as u16) & 0x03FF)
        };
    }
    // Round-to-nearest-even overflow threshold for binary16 (65520.0).
    if abs >= 0x477F_F000 {
        return sign | 0x7C00;
    }
    if abs < 0x3880_0000 {
        if abs < 0x3300_0000 {
            return sign;
        }
        let exp = (abs >> 23) as i32 - 127;
        let sig = (abs & 0x007F_FFFF) | 0x0080_0000;
        let shift = (-14 - exp) as u32 + 13;
        let half = 1u32 << (shift - 1);
        let rem = sig & ((1u32 << shift) - 1);
        let mut q = sig >> shift;
        if rem > half || (rem == half && (q & 1) != 0) {
            q += 1;
        }
        return sign | (q as u16);
    }
    let exp = ((abs >> 23) - 112) as u16;
    let mant = abs & 0x007F_FFFF;
    let rem = mant & 0x1FFF;
    let mut q = mant >> 13;
    if rem > 0x1000 || (rem == 0x1000 && (q & 1) != 0) {
        q += 1;
    }
    sign | ((exp << 10) + q as u16)
}

/// Validates packed little-endian RGBA16F pixels:
/// RGB lanes must be finite and in `0.0..=65504.0`; alpha must be finite and in `0.0..=1.0`.
pub(crate) fn validate_hdr_pixels(pixels: &[u8]) -> Result<(), ImageAssetCreateError> {
    if !pixels.len().is_multiple_of(8) {
        return Err(ImageAssetCreateError::InvalidHdrPixel);
    }
    let (chunks, _) = pixels.as_chunks::<8>();
    for pixel in chunks {
        let r = u16::from_le_bytes([pixel[0], pixel[1]]);
        let g = u16::from_le_bytes([pixel[2], pixel[3]]);
        let b = u16::from_le_bytes([pixel[4], pixel[5]]);
        let a = u16::from_le_bytes([pixel[6], pixel[7]]);
        for lane in [r, g, b] {
            let finite = (lane & 0x7C00) != 0x7C00;
            let non_negative = (lane & 0x8000) == 0 || (lane & 0x7FFF) == 0;
            if !finite || !non_negative {
                return Err(ImageAssetCreateError::InvalidHdrPixel);
            }
        }
        // Binary16 1.0 is 0x3C00; positive binary16 encodings are order-preserving.
        if a != 0x8000 && a > 0x3C00 {
            return Err(ImageAssetCreateError::InvalidHdrPixel);
        }
    }
    Ok(())
}

pub(crate) fn validate_image_flags(
    format: ImageFormat,
    flags: ImageFlags,
) -> Result<(), ImageAssetCreateError> {
    if format.is_hdr() && flags != ImageFlags::empty() {
        return Err(ImageAssetCreateError::InvalidFlags { format, flags });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ImageColorSpace {
    Srgb,
    Linear,
}

impl ImageColorSpace {
    pub(super) const fn tag(self) -> u8 {
        match self {
            Self::Srgb => 1,
            Self::Linear => 2,
        }
    }
}

/// Semantic flags carried with the pixels through baking, storage, and reload.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageFlags(u16);

impl ImageFlags {
    pub const NORMAL_MAP: Self = Self(1);
    pub const PREMULTIPLIED_ALPHA: Self = Self(2);

    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[must_use]
    pub const fn from_bits(bits: u16) -> Option<Self> {
        let known = Self::NORMAL_MAP.0 | Self::PREMULTIPLIED_ALPHA.0;
        if bits & !known == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn bits(self) -> u16 {
        self.0
    }

    #[must_use]
    pub const fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }
}

impl std::ops::BitOr for ImageFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}
