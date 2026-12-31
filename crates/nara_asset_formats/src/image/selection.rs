//! Select storage from uncompressed texels before the first lossy encode.
use super::{ImageAsset, ImageColorSpace, ImageFlags, ImageFormat, TextureFamily, TextureProfile};

impl ImageFormat {
    pub const fn texture_family(self) -> Option<TextureFamily> {
        use ImageFormat::*;
        match self {
            Rgba8 | Rgba16Float => None,
            Bc4 | Bc5 | Bc7 => Some(TextureFamily::Bc),
            Etc2Rgb8Unorm | Etc2Rgb8UnormSrgb | Etc2Rgba8Unorm | Etc2Rgba8UnormSrgb => {
                Some(TextureFamily::Etc2)
            }
            Astc4x4Unorm | Astc4x4UnormSrgb | Astc6x6Unorm | Astc6x6UnormSrgb | Astc8x8Unorm
            | Astc8x8UnormSrgb => Some(TextureFamily::Astc),
        }
    }
}

/// Material semantics that cannot be inferred from an NIMG header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageUsage {
    #[default]
    Standard,
    Occlusion,
    AlphaCoverage,
}

/// Select a single format across all mip levels. Existing block payloads are
/// accepted only when the target can consume them directly.
pub fn select_format(
    profile: TextureProfile,
    image: &ImageAsset,
    usage: ImageUsage,
) -> ImageFormat {
    use ImageFormat::*;
    let current = image.format();
    if profile == TextureProfile::Default || current.is_hdr() {
        return current;
    }
    if usage == ImageUsage::AlphaCoverage || profile == TextureProfile::Rgba8 {
        return Rgba8;
    }
    if matches!(
        (profile, current.texture_family()),
        (TextureProfile::Bc, Some(TextureFamily::Bc))
            | (TextureProfile::Astc, Some(TextureFamily::Astc))
            | (TextureProfile::Etc2, Some(TextureFamily::Etc2))
    ) {
        return current;
    }
    if current != Rgba8 {
        // Only RGBA8 sources can be encoded. Signal a format mismatch to the caller.
        return if profile == TextureProfile::Bc7 {
            Bc7
        } else {
            Rgba8
        };
    }
    // Tail mips cannot prove that absent levels are opaque or reconstructible.
    let (profile, usage) =
        if image.tail_base_mip() > 0 || image.mips().len() != image.mip_level_count() as usize {
            (
                if profile == TextureProfile::Bc {
                    TextureProfile::Bc7
                } else {
                    profile
                },
                ImageUsage::Standard,
            )
        } else {
            (profile, usage)
        };
    select_rgba8(
        profile,
        image.extent(),
        image.color_space(),
        image.flags(),
        usage,
        image.mips().map(|mip| mip.bytes),
    )
}

/// All layers share a format. Supply every RGBA8 mip of every layer.
/// An empty iterator gives a lower bound for header-only budget checks.
pub fn select_rgba8<'a>(
    profile: TextureProfile,
    extent: super::ImageExtent,
    color_space: ImageColorSpace,
    flags: ImageFlags,
    usage: ImageUsage,
    levels: impl Iterator<Item = &'a [u8]>,
) -> ImageFormat {
    use ImageFormat::*;
    if usage == ImageUsage::AlphaCoverage
        || !extent.width.is_multiple_of(4)
        || !extent.height.is_multiple_of(4)
    {
        return Rgba8;
    }
    let srgb = color_space == ImageColorSpace::Srgb;
    let normal = !srgb && flags.contains(ImageFlags::NORMAL_MAP);
    let premultiplied = flags.contains(ImageFlags::PREMULTIPLIED_ALPHA);
    let mut pixels = levels.flat_map(|bytes| bytes.as_chunks::<4>().0.iter());
    match profile {
        TextureProfile::Bc if !srgb && usage == ImageUsage::Occlusion => Bc4,
        TextureProfile::Bc if normal && !premultiplied && pixels.all(reconstructible) => Bc5,
        TextureProfile::Bc | TextureProfile::Bc7 => Bc7,
        TextureProfile::Astc if srgb => Astc4x4UnormSrgb,
        TextureProfile::Astc => Astc4x4Unorm,
        TextureProfile::Etc2 => {
            // Array layers must agree even when their alpha contents differ.
            let rgb =
                usage == ImageUsage::Occlusion && !premultiplied && pixels.all(|p| p[3] == 255);
            match (srgb, rgb) {
                (true, true) => Etc2Rgb8UnormSrgb,
                (false, true) => Etc2Rgb8Unorm,
                (true, false) => Etc2Rgba8UnormSrgb,
                (false, false) => Etc2Rgba8Unorm,
            }
        }
        TextureProfile::Default | TextureProfile::Rgba8 => Rgba8,
    }
}

fn reconstructible([red, green, blue, alpha]: &[u8; 4]) -> bool {
    let signed = |code: u8| f32::from(code) * (2.0 / 255.0) - 1.0;
    let xx = signed(*red);
    let yy = signed(*green);
    let zz = signed(*blue);
    *alpha == 255
        && zz >= 0.0
        && ((1.0 - xx * xx - yy * yy).max(0.0).sqrt() - zz).abs() <= 8.0 / 255.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{
        ImageColorSpace::{Linear, Srgb},
        ImageExtent,
        ImageFormat::*,
    };

    #[test]
    fn desktop_and_mobile_selection_respects_all_levels_channels_and_layers() {
        let extent = ImageExtent::new(4, 4);
        let normal = ImageFlags::NORMAL_MAP;
        let standard = ImageUsage::Standard;
        let plain = ImageFlags::empty();
        let opaque = [128, 128, 255, 255].repeat(16);
        let translucent = [128, 128, 255, 125].repeat(16);
        for (space, flags, pixels, usage, bc, astc, etc2) in [
            (
                Srgb,
                plain,
                &opaque,
                standard,
                Bc7,
                Astc4x4UnormSrgb,
                Etc2Rgba8UnormSrgb,
            ),
            (
                Srgb,
                plain,
                &translucent,
                standard,
                Bc7,
                Astc4x4UnormSrgb,
                Etc2Rgba8UnormSrgb,
            ),
            (
                Srgb,
                ImageFlags::PREMULTIPLIED_ALPHA,
                &opaque,
                standard,
                Bc7,
                Astc4x4UnormSrgb,
                Etc2Rgba8UnormSrgb,
            ),
            (
                Linear,
                normal,
                &opaque,
                standard,
                Bc5,
                Astc4x4Unorm,
                Etc2Rgba8Unorm,
            ),
            (
                Linear,
                normal,
                &translucent,
                standard,
                Bc7,
                Astc4x4Unorm,
                Etc2Rgba8Unorm,
            ),
            (
                Linear,
                plain,
                &opaque,
                standard,
                Bc7,
                Astc4x4Unorm,
                Etc2Rgba8Unorm,
            ),
            (
                Linear,
                plain,
                &opaque,
                ImageUsage::Occlusion,
                Bc4,
                Astc4x4Unorm,
                Etc2Rgb8Unorm,
            ),
            (
                Srgb,
                plain,
                &translucent,
                ImageUsage::AlphaCoverage,
                Rgba8,
                Rgba8,
                Rgba8,
            ),
        ] {
            let image = ImageAsset::new(extent, Rgba8, space, pixels.clone())
                .unwrap()
                .with_flags(flags);
            for (target, expected) in [
                (TextureProfile::Bc, bc),
                (TextureProfile::Astc, astc),
                (TextureProfile::Etc2, etc2),
                (TextureProfile::Rgba8, Rgba8),
            ] {
                assert_eq!(select_format(target, &image, usage), expected);
            }
        }
        for pixel in [[128, 128, 0, 255], [128, 128, 190, 255], [128, 128, 255, 1]] {
            let mut pixels = opaque.clone();
            pixels.extend(pixel.repeat(4));
            let image = ImageAsset::with_mips(extent, Rgba8, Linear, 2, pixels)
                .unwrap()
                .with_flags(normal);
            assert_eq!(select_format(TextureProfile::Bc, &image, standard), Bc7);
        }
        for layers in [
            [opaque.as_slice(), translucent.as_slice()],
            [translucent.as_slice(), opaque.as_slice()],
        ] {
            assert_eq!(
                select_rgba8(
                    TextureProfile::Etc2,
                    extent,
                    Srgb,
                    plain,
                    standard,
                    layers.into_iter()
                ),
                Etc2Rgba8UnormSrgb
            );
        }
    }

    #[test]
    fn automatic_targets_leave_hdr_and_unaligned_bases_intact() {
        let hdr =
            ImageAsset::new(ImageExtent::new(4, 4), Rgba16Float, Linear, vec![0; 128]).unwrap();
        for profile in [
            TextureProfile::Bc,
            TextureProfile::Bc7,
            TextureProfile::Astc,
            TextureProfile::Etc2,
            TextureProfile::Rgba8,
        ] {
            assert_eq!(
                select_format(profile, &hdr, ImageUsage::Standard),
                Rgba16Float
            );
            for (w, h) in [(3, 5), (7, 9), (4, 5), (7, 4)] {
                let image = ImageAsset::new(
                    ImageExtent::new(w, h),
                    Rgba8,
                    Srgb,
                    vec![0; (w * h * 4) as usize],
                )
                .unwrap();
                assert_eq!(select_format(profile, &image, ImageUsage::Standard), Rgba8);
            }
        }
    }
    #[test]
    #[cfg(feature = "cooked-portable")]
    fn astc_read_compatibility_keeps_the_original_footprint() {
        for format in [
            Astc6x6Unorm,
            Astc6x6UnormSrgb,
            Astc8x8Unorm,
            Astc8x8UnormSrgb,
        ] {
            let block = format.block_width();
            let image = ImageAsset::new(
                ImageExtent::new(block, block),
                format,
                format.mobile_color_space().unwrap(),
                vec![0; 16],
            )
            .unwrap();
            let read = ImageAsset::from_cooked(&image.encode_cooked().unwrap()).unwrap();
            assert_eq!(
                select_format(TextureProfile::Astc, &read, ImageUsage::Standard),
                format
            );
        }
    }
}
