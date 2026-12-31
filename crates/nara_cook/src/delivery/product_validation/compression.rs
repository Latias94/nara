use super::{Compression, spec};
use nara_asset::{
    NpakEntryKind, ProductCompression,
    cooked::{MAX_NPAK_LZ4_BYTES, NpakCompression},
    image::ImageAsset,
};
use nara_audio::AudioCodec;

/// Minimum cooked NIMG v1 payload size (64 KiB) above which multi-mip images stay outer-raw
/// (`NpakCompression::None`) so runtime loaders can range-read prefixes and individual mips.
const STREAMABLE_IMAGE_MIN_BYTES: usize = 64 * 1024;

/// Unified post-bytes outer NPAK compression decision executed AFTER final product bytes are
/// resolved. Guarantees NIC1 cache hits, Baozi imports, external importers, and texture-profile
/// re-encodes all follow the exact same streaming policy:
/// - Multi-mip `NIMG v1` (`mip_level_count > 1`) larger than 64 KiB -> `NpakCompression::None`.
/// - Streamable `NAUD v1` (`OggVorbis` / `Opus`) -> `NpakCompression::None`.
/// - Single-mip or small assets and `PcmWav` audio compress normally.
pub(in crate::delivery) fn resolve_delivery_compression(
    kind: NpakEntryKind,
    final_bytes: &[u8],
    hint: ProductCompression,
) -> NpakCompression {
    let default_compress = match spec(kind).compression {
        Compression::Stream => return NpakCompression::None,
        Compression::Image => {
            if let Ok(header) = ImageAsset::inspect_cooked(final_bytes) {
                if header.mip_level_count() > 1 && final_bytes.len() > STREAMABLE_IMAGE_MIN_BYTES {
                    return NpakCompression::None;
                }
                if hint == ProductCompression::Auto
                    && header.recommended_product_compression() == ProductCompression::None
                {
                    return NpakCompression::None;
                }
            }
            final_bytes.len() >= 1_024
        }
        Compression::Audio => {
            if let Ok(codec) = nara_audio::cooked_audio_codec(final_bytes)
                && matches!(codec, AudioCodec::OggVorbis | AudioCodec::Opus)
            {
                return NpakCompression::None;
            }
            true
        }
        Compression::Always => true,
        Compression::BySize => final_bytes.len() >= 1_024,
    };
    match hint {
        ProductCompression::None => NpakCompression::None,
        ProductCompression::Lz4 => NpakCompression::Lz4,
        ProductCompression::Zstd => NpakCompression::Zstd,
        ProductCompression::Auto if !default_compress => NpakCompression::None,
        ProductCompression::Auto if final_bytes.len() <= MAX_NPAK_LZ4_BYTES => NpakCompression::Lz4,
        ProductCompression::Auto => NpakCompression::Zstd,
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use nara_asset::image::{
        ImageColorSpace, ImageExtent, ImageFormat, NimgCompression, NimgEncodeOptions,
    };

    fn multi_mip_nimg(width: u32, height: u32, compression: NimgCompression) -> Vec<u8> {
        let extent = ImageExtent::new(width, height);
        let count = extent.mip_level_count();
        let mut pixels = Vec::new();
        for level in 0..count {
            let ext = extent.mip_extent(level).unwrap();
            let len = (ext.width * ext.height * 4) as usize;
            // Incompressible pattern so NIMG size exceeds 64 KiB even under Lz4.
            pixels.extend((0..len).map(|i| ((i.wrapping_mul(251) ^ (i >> 3)) & 0xFF) as u8));
        }
        ImageAsset::with_mips(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            count,
            pixels,
        )
        .unwrap()
        .encode_cooked_with(NimgEncodeOptions {
            compression,
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn post_bytes_policy_keeps_large_multi_mip_images_and_ogg_opus_audio_uncompressed() {
        let large_multi = multi_mip_nimg(256, 256, NimgCompression::Raw);
        assert!(large_multi.len() > STREAMABLE_IMAGE_MIN_BYTES);
        for hint in [
            ProductCompression::Auto,
            ProductCompression::None,
            ProductCompression::Lz4,
            ProductCompression::Zstd,
        ] {
            assert_eq!(
                resolve_delivery_compression(NpakEntryKind::Image, &large_multi, hint),
                NpakCompression::None
            );
        }

        // Single-mip small raw NIMG still compresses normally under Auto/Lz4.
        let small_single = ImageAsset::new(
            ImageExtent::new(32, 32),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![0x55; 32 * 32 * 4],
        )
        .unwrap()
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Raw,
            ..Default::default()
        })
        .unwrap();
        assert!(small_single.len() >= 1_024 && small_single.len() <= STREAMABLE_IMAGE_MIN_BYTES);
        assert_eq!(
            resolve_delivery_compression(
                NpakEntryKind::Image,
                &small_single,
                ProductCompression::Auto
            ),
            NpakCompression::Lz4
        );

        // Synthetic valid NAUD v1 headers for Vorbis (1), Opus (3), and PcmWav (2).
        let make_naud = |codec: u16| {
            let mut buf = Vec::with_capacity(64);
            buf.extend_from_slice(b"NAUD");
            buf.extend_from_slice(&1u16.to_le_bytes());
            buf.extend_from_slice(&codec.to_le_bytes());
            buf.extend_from_slice(&48_000u32.to_le_bytes());
            buf.extend_from_slice(&2u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&480u64.to_le_bytes());
            buf.extend_from_slice(&[0u8; 40]);
            buf
        };
        for codec in [1u16, 3u16] {
            let naud = make_naud(codec);
            for hint in [
                ProductCompression::Auto,
                ProductCompression::Lz4,
                ProductCompression::Zstd,
            ] {
                assert_eq!(
                    resolve_delivery_compression(NpakEntryKind::Audio, &naud, hint),
                    NpakCompression::None
                );
            }
        }
        let wav_naud = make_naud(2);
        assert_eq!(
            resolve_delivery_compression(NpakEntryKind::Audio, &wav_naud, ProductCompression::Auto),
            NpakCompression::Lz4
        );
    }
}
