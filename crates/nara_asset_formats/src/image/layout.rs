//! Mip extents, physical base selection and checked packed lengths.
use super::{
    ImageAssetCreateError, ImageColorSpace, ImageFormat, MAX_IMPORT_DIMENSION, MAX_IMPORT_PIXELS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ImageExtent {
    pub width: u32,
    pub height: u32,
}

impl ImageExtent {
    #[must_use]
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    #[must_use]
    pub const fn pixel_count(self) -> u64 {
        self.width as u64 * self.height as u64
    }

    pub(super) fn validate_bake_extent(self) -> Result<(), ImageAssetCreateError> {
        if self.pixel_count() == 0 {
            return Err(ImageAssetCreateError::ZeroExtent { extent: self });
        }
        if self.width > MAX_IMPORT_DIMENSION
            || self.height > MAX_IMPORT_DIMENSION
            || self.pixel_count() > MAX_IMPORT_PIXELS
        {
            return Err(ImageAssetCreateError::MipExtentLimit { extent: self });
        }
        Ok(())
    }

    #[must_use]
    pub fn mip_level_count(self) -> u32 {
        if self.width == 0 || self.height == 0 {
            return 0;
        }
        u32::BITS - self.width.max(self.height).leading_zeros()
    }

    #[must_use]
    pub fn mip_extent(self, level: u32) -> Option<Self> {
        (level < self.mip_level_count())
            .then(|| Self::new((self.width >> level).max(1), (self.height >> level).max(1)))
    }
}

/// Describes how a GPU texture's physical base mip and format should be created for a target
/// `requested_base_mip`, handling block-compressed alignment (`BC4/5/7`, `ETC2`, `ASTC 6x6`),
/// narrow `1x1`/`2x2` tails, and NPOT extents cleanly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MipBasePlan {
    /// Upload natively starting at `base_mip` with `physical_extent` (block-aligned if needed).
    NativeBase {
        base_mip: u32,
        physical_extent: ImageExtent,
    },
    /// Cannot sub-chain natively at the requested mip; keep full resolution (`base_mip = 0`) pinned.
    PinnedFullRes,
    /// Expand block-compressed data to `Rgba8` starting at `base_mip`.
    ExpandToRgba8 { base_mip: u32 },
}

/// Plans a WebGPU-valid base mip and physical texture extent for `(extent, format, mip_level_count)`.
#[must_use]
pub fn plan_mip_base(
    extent: ImageExtent,
    format: ImageFormat,
    mip_level_count: u32,
    requested_base_mip: u32,
    supports_native_format: bool,
) -> MipBasePlan {
    if mip_level_count == 0 || extent.width == 0 || extent.height == 0 {
        return MipBasePlan::PinnedFullRes;
    }
    let max_level = mip_level_count - 1;
    let clamped = requested_base_mip.min(max_level);
    if format.is_uncompressed() {
        let physical_extent = extent.mip_extent(clamped).unwrap_or(extent);
        return MipBasePlan::NativeBase {
            base_mip: clamped,
            physical_extent,
        };
    }
    if !supports_native_format {
        return MipBasePlan::ExpandToRgba8 { base_mip: clamped };
    }
    let bw = format.block_width();
    // WebGPU requires compressed 2D texture base dimensions to be multiples of `block_width`.
    // Walk finer from `clamped` toward `0` to find the coarsest block-aligned mip level.
    let mut candidate = clamped;
    loop {
        if let Some(mip_ext) = extent.mip_extent(candidate)
            && mip_ext.width.is_multiple_of(bw)
            && mip_ext.height.is_multiple_of(bw)
        {
            return MipBasePlan::NativeBase {
                base_mip: candidate,
                physical_extent: mip_ext,
            };
        }
        if candidate == 0 {
            break;
        }
        candidate -= 1;
    }
    // Even mip 0 is not a multiple of `bw` (e.g., NPOT ASTC 6x6); expand to RGBA8 so the
    // texture stays valid on WebGPU and remains freely streamable across all mip levels.
    MipBasePlan::ExpandToRgba8 { base_mip: clamped }
}

pub(super) fn validate_mip(
    extent: ImageExtent,
    format: ImageFormat,
    bytes: &[u8],
) -> Result<(), ImageAssetCreateError> {
    extent.validate_bake_extent()?;
    let expected = mip_byte_len(extent, format)?;
    if bytes.len() != expected {
        return Err(ImageAssetCreateError::PixelLengthMismatch {
            extent,
            expected,
            actual: bytes.len(),
        });
    }
    Ok(())
}

pub(super) fn mip_byte_len(
    extent: ImageExtent,
    format: ImageFormat,
) -> Result<usize, ImageAssetCreateError> {
    let block = format.block_width();
    u64::from(extent.width.div_ceil(block))
        .checked_mul(u64::from(extent.height.div_ceil(block)))
        .and_then(|blocks| blocks.checked_mul(u64::from(format.bytes_per_block())))
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or(ImageAssetCreateError::ByteLengthOverflow { extent })
}

pub(super) fn payload_byte_len(
    extent: ImageExtent,
    format: ImageFormat,
    color: ImageColorSpace,
    mip_level_count: u32,
) -> Result<usize, ImageAssetCreateError> {
    packed_layout(
        extent,
        format,
        color,
        mip_level_count,
        0,
        isize::MAX as usize,
    )
}

/// Validate the complete layout in u64, but bound only individual mip buffers
/// and the contiguous resident suffix. A fully resident image starts at mip 0.
pub(super) fn packed_layout(
    extent: ImageExtent,
    format: ImageFormat,
    color: ImageColorSpace,
    mip_level_count: u32,
    tail_base_mip: u32,
    capacity: usize,
) -> Result<usize, ImageAssetCreateError> {
    if extent.width == 0 || extent.height == 0 {
        return Err(ImageAssetCreateError::ZeroExtent { extent });
    }
    let block = format.block_width();
    if format.mobile_color_space().is_none()
        && (!extent.width.is_multiple_of(block) || !extent.height.is_multiple_of(block))
    {
        return Err(ImageAssetCreateError::UnalignedBase { extent, format });
    }
    if format
        .mobile_color_space()
        .is_some_and(|expected| color != expected)
        || (color == ImageColorSpace::Srgb
            && matches!(
                format,
                ImageFormat::Bc4 | ImageFormat::Bc5 | ImageFormat::Rgba16Float
            ))
    {
        return Err(ImageAssetCreateError::InvalidColor { format, color });
    }
    if !(1..=extent.mip_level_count()).contains(&mip_level_count) {
        return Err(ImageAssetCreateError::InvalidMipCount {
            extent,
            count: mip_level_count,
        });
    }
    if tail_base_mip >= mip_level_count {
        return Err(ImageAssetCreateError::InvalidMipCount {
            extent,
            count: tail_base_mip.saturating_add(1),
        });
    }
    let overflow = || ImageAssetCreateError::ByteLengthOverflow { extent };
    let mut total = 0u64;
    let mut tail_start = 0;
    for level in 0..mip_level_count {
        if level == tail_base_mip {
            tail_start = total;
        }
        let mip = extent.mip_extent(level).expect("validated mip count");
        let bytes = mip_byte_len(mip, format)?;
        if bytes > capacity {
            return Err(overflow());
        }
        total = total.checked_add(bytes as u64).ok_or_else(overflow)?;
    }
    usize::try_from(total - tail_start)
        .ok()
        .filter(|&len| len <= capacity)
        .ok_or_else(overflow)
}

#[test]
fn payload_must_fit_a_contiguous_byte_buffer() {
    let side = 1 << (usize::BITS / 2 - 1);
    let extent = ImageExtent::new(side, side / 2);
    assert!(matches!(
        payload_byte_len(extent, ImageFormat::Rgba8, ImageColorSpace::Linear, 1),
        Err(ImageAssetCreateError::ByteLengthOverflow { .. })
    ));
}

#[test]
fn streaming_does_not_require_a_contiguous_full_image_on_32_bit_targets() {
    use super::{
        ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider,
        StreamableImageDescriptor,
    };
    struct Unread;
    impl ImageMipProvider for Unread {
        fn load_mip(&self, _: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            panic!("layout validation must not load a mip")
        }
    }
    let extent = ImageExtent::new(16384, 14336);
    let format = ImageFormat::Rgba16Float;
    let color = ImageColorSpace::Linear;
    let layout = |base| packed_layout(extent, format, color, 15, base, i32::MAX as usize);
    assert_eq!(layout(14).unwrap(), 8);
    assert!(matches!(
        layout(0),
        Err(ImageAssetCreateError::ByteLengthOverflow { .. })
    ));
    let descriptor = StreamableImageDescriptor::new(
        extent,
        format,
        color,
        ImageFlags::empty(),
        15,
        14,
        ImageContentHash([0; 32]),
        vec![0; 8],
        std::sync::Arc::new(Unread),
    )
    .unwrap();
    assert_eq!(descriptor.tail_packed_bytes().len(), 8);
}
