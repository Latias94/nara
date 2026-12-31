//! Mip generation, block compression and CPU expansion.
use super::*;

impl ImageAsset {
    #[cfg(any(feature = "image-import", feature = "mip-bake"))]
    pub fn generate_mips(self, filter: ImageMipFilter) -> Result<Self, ImageAssetCreateError> {
        if self.format.is_hdr() {
            return match filter {
                ImageMipFilter::Color => self.generate_hdr_mips(),
                ImageMipFilter::Normal | ImageMipFilter::AlphaCoverage { .. } => {
                    Err(ImageAssetCreateError::InvalidMipSource)
                }
            };
        }
        match filter {
            ImageMipFilter::Color => self.generate_rgba8_mips(mipmap::Rgba8Filter::Color),
            ImageMipFilter::Normal => self.generate_rgba8_mips(mipmap::Rgba8Filter::Normal),
            ImageMipFilter::AlphaCoverage { cutoff } => self.generate_alpha_coverage_mips(cutoff),
        }
    }

    #[cfg(any(feature = "image-import", feature = "mip-bake"))]
    fn generate_hdr_mips(self) -> Result<Self, ImageAssetCreateError> {
        if self.format != ImageFormat::Rgba16Float
            || self.color_space != ImageColorSpace::Linear
            || self.flags != ImageFlags::empty()
        {
            return Err(ImageAssetCreateError::InvalidMipSource);
        }
        let Some(base_pixels) = self.try_resident_base_pixels() else {
            return Err(ImageAssetCreateError::InvalidMipSource);
        };
        self.validate_bake_extent()?;
        let count = self.extent.mip_level_count();
        if count == 1 {
            return Ok(self);
        }
        let mut bytes = mipmap::pixel_buffer(payload_byte_len(
            self.extent,
            self.format,
            self.color_space,
            count,
        )?)?;
        bytes.extend_from_slice(base_pixels);
        let mut previous = 0;
        for level in 0..count - 1 {
            let extent = self.extent.mip_extent(level).expect("validated mip count");
            let mip = mipmap::downsample_rgba16f(extent, &bytes[previous..])?;
            previous = bytes.len();
            bytes.extend_from_slice(&mip);
        }
        Self::with_mips_and_flags(
            self.extent,
            self.format,
            self.color_space,
            self.flags,
            count,
            bytes,
        )
    }

    #[cfg(any(feature = "image-import", feature = "mip-bake"))]
    pub(super) fn generate_rgba8_mips(
        self,
        filter: mipmap::Rgba8Filter,
    ) -> Result<Self, ImageAssetCreateError> {
        if self.format != ImageFormat::Rgba8
            || (filter == mipmap::Rgba8Filter::Normal
                && self.color_space != ImageColorSpace::Linear)
        {
            return Err(ImageAssetCreateError::InvalidMipSource);
        }
        let Some(base_pixels) = self.try_resident_base_pixels() else {
            return Err(ImageAssetCreateError::InvalidMipSource);
        };
        self.validate_bake_extent()?;
        let count = self.extent.mip_level_count();
        if count == 1 {
            return Ok(self);
        }
        let mut bytes = mipmap::pixel_buffer(payload_byte_len(
            self.extent,
            self.format,
            self.color_space,
            count,
        )?)?;
        bytes.extend_from_slice(base_pixels);
        let mut previous = 0;
        for level in 0..count - 1 {
            let extent = self.extent.mip_extent(level).expect("validated mip count");
            let mip =
                mipmap::downsample_rgba8(extent, &bytes[previous..], self.color_space, filter)?;
            previous = bytes.len();
            bytes.extend_from_slice(&mip);
        }
        Self::with_mips_and_flags(
            self.extent,
            self.format,
            self.color_space,
            self.flags,
            count,
            bytes,
        )
    }

    #[cfg(feature = "mip-bake")]
    pub fn compress(self, format: ImageFormat) -> Result<Self, ImageAssetCreateError> {
        if self.try_resident_base_pixels().is_none() {
            return Err(ImageAssetCreateError::InvalidMipSource);
        }
        if self.format == format {
            return Ok(self);
        }
        if self.format != ImageFormat::Rgba8 {
            return Err(ImageAssetCreateError::InvalidMipSource);
        }
        self.validate_bake_extent()?;
        let capacity =
            payload_byte_len(self.extent, format, self.color_space, self.mip_level_count)?;
        let mut bytes = mipmap::pixel_buffer(capacity)?;
        if format.mobile_color_space().is_some() {
            for mip in self.mips() {
                bytes.extend_from_slice(&mobile::encode_rgba8_to_mobile_mip(
                    format, mip.extent, mip.bytes,
                )?);
            }
        } else {
            let variant = mipmap::bc_variant(format)?;
            for mip in self.mips() {
                bytes.extend_from_slice(&mipmap::encode_blocks(mip.extent, mip.bytes, variant));
            }
        }
        Self::with_mips_and_flags(
            self.extent,
            format,
            self.color_space,
            self.flags,
            self.mip_level_count,
            bytes,
        )
    }

    /// Expands block-compressed base texels to RGBA8 for CPU sampling, retaining their color space.
    /// Already uncompressed resident images retain their original allocation.
    ///
    /// Rejects streamable images whose mip 0 is not resident in CPU memory; use
    /// [`Self::materialize_base_rgba8`] when on-demand mip-0 decoding is desired.
    pub fn decode_base_rgba8(self) -> Result<Self, ImageAssetCreateError> {
        if self.format.is_hdr() {
            return Err(ImageAssetCreateError::UnsupportedBlockCodec {
                format: self.format,
            });
        }
        let Some(base_pixels) = self.try_resident_base_pixels() else {
            return Err(ImageAssetCreateError::InvalidMipSource);
        };
        if self.format == ImageFormat::Rgba8 {
            return Ok(self);
        }
        let data = decode_block_compressed_to_rgba8(
            self.format,
            ImageMip {
                extent: self.extent,
                bytes: base_pixels,
            },
        )?;
        Self::with_mips_and_flags(
            self.extent,
            ImageFormat::Rgba8,
            self.color_space,
            self.flags,
            1,
            data,
        )
    }

    /// Materializes a CPU-resident single-mip RGBA8 base image, decoding only mip 0 on demand
    /// when `self` is streamable and expanding block-compressed base blocks when needed.
    pub fn materialize_base_rgba8(&self) -> Result<Self, ImageMipLoadError> {
        if self.format.is_hdr() {
            return Err(ImageMipLoadError::InvalidImage(
                ImageAssetCreateError::UnsupportedBlockCodec {
                    format: self.format,
                },
            ));
        }
        if let Some(base_pixels) = self.try_resident_base_pixels() {
            if self.format == ImageFormat::Rgba8 && !self.is_streamable() {
                return Ok(self.clone());
            }
            let data = if self.format == ImageFormat::Rgba8 {
                base_pixels.to_vec()
            } else {
                decode_block_compressed_to_rgba8(
                    self.format,
                    ImageMip {
                        extent: self.extent,
                        bytes: base_pixels,
                    },
                )?
            };
            return Ok(Self::with_mips_and_flags(
                self.extent,
                ImageFormat::Rgba8,
                self.color_space,
                self.flags,
                1,
                data,
            )?);
        }
        let mip0 = self.decode_mip(0)?;
        let data = if self.format == ImageFormat::Rgba8 {
            mip0
        } else {
            decode_block_compressed_to_rgba8(
                self.format,
                ImageMip {
                    extent: self.extent,
                    bytes: &mip0,
                },
            )?
        };
        Ok(Self::with_mips_and_flags(
            self.extent,
            ImageFormat::Rgba8,
            self.color_space,
            self.flags,
            1,
            data,
        )?)
    }

    #[cfg(any(feature = "image-import", feature = "mip-bake"))]
    fn validate_bake_extent(&self) -> Result<(), ImageAssetCreateError> {
        if self.extent.width > MAX_IMPORT_DIMENSION
            || self.extent.height > MAX_IMPORT_DIMENSION
            || self.extent.pixel_count() > MAX_IMPORT_PIXELS
        {
            return Err(ImageAssetCreateError::MipExtentLimit {
                extent: self.extent,
            });
        }
        Ok(())
    }
}
