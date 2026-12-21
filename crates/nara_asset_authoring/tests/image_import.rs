#![cfg(all(feature = "cook", any(unix, windows)))]

use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use nara_asset_authoring::{
    AssetMeta, ImportContext, ImporterRegistry,
    cook::{IMAGE_IMPORTER_VERSION, cook_png, register_png_importer},
};
use nara_asset_core::ProductCompression;
use nara_asset_formats::image::{
    ImageAsset, ImageAssetCreateError, ImageFlags, ImageFormat, ImageImportError, NimgPayloadCodec,
    decode_png_source,
};

fn sidecar(settings: &str) -> AssetMeta {
    AssetMeta::from_ron(format!(
        "AssetMeta(id:\"0193a100-1111-7000-8000-000000000001\",importer:\"nara.image\",settings:{settings})"
    )).unwrap()
}

fn png(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(pixels, width, height, ExtendedColorType::Rgba8)
        .unwrap();
    bytes
}

#[test]
fn png_baking_selects_the_requested_formats_and_preserves_metadata() {
    let pixels: Vec<_> = (0..64i32 * 64)
        .flat_map(|i| [(i * 19) as u8, (i * 31) as u8, 224, (i * 53) as u8])
        .collect();
    let source = png(64, 64, &pixels);
    let raw = cook_png(
        &source,
        &sidecar("(mipmaps: true, container_compression: None)"),
    )
    .unwrap();
    let original = ImageAsset::from_cooked(&raw).unwrap();
    assert_eq!(original.format(), ImageFormat::Rgba8);
    assert_eq!(original.pixels(), pixels);
    for (settings, format, flags) in [
        (
            "compression: Bc4, srgb: false",
            ImageFormat::Bc4,
            ImageFlags::empty(),
        ),
        ("compression: Bc7", ImageFormat::Bc7, ImageFlags::empty()),
        ("compression: Auto", ImageFormat::Bc7, ImageFlags::empty()),
        (
            "compression: Bc5, normal_map: true, srgb: false",
            ImageFormat::Bc5,
            ImageFlags::NORMAL_MAP,
        ),
        (
            "compression: Auto, normal_map: true, srgb: false, premultiplied_alpha: true",
            ImageFormat::Bc5,
            ImageFlags::NORMAL_MAP | ImageFlags::PREMULTIPLIED_ALPHA,
        ),
    ] {
        let meta = sidecar(&format!(
            "({settings}, mipmaps: true, container_compression: None)"
        ));
        let cooked = cook_png(&source, &meta).unwrap();
        assert!(cooked.len() * 3 < raw.len(), "{settings}");
        let baked = ImageAsset::from_cooked(&cooked).unwrap();
        assert_eq!(baked.format(), format);
        assert_eq!(baked.mip_level_count(), 7);
        assert_eq!(baked.flags(), flags);
        assert_eq!(baked, decode_png_source(&source, &meta).unwrap());
    }
}

#[test]
fn auto_falls_back_on_unaligned_bases_and_normal_mips_are_renormalized() {
    let source = png(
        2,
        2,
        &[
            255, 128, 128, 32, 128, 255, 128, 64, 255, 128, 128, 32, 128, 255, 128, 64,
        ],
    );
    let meta = sidecar("(compression: Auto, normal_map: true, srgb: false, mipmaps: true)");
    let image = decode_png_source(&source, &meta).unwrap();
    assert_eq!(image.format(), ImageFormat::Rgba8);
    assert_eq!(image.flags(), ImageFlags::NORMAL_MAP);
    assert_eq!(image.mips().last().unwrap().bytes, [218, 218, 128, 48]);
    for requested in ["Bc4", "Bc5", "Bc7"] {
        let explicit = sidecar(&format!("(compression: {requested}, srgb: false)"));
        assert!(matches!(
            decode_png_source(&source, &explicit),
            Err(ImageImportError::Mipmaps(
                ImageAssetCreateError::UnalignedBase { .. }
            ))
        ));
    }
    assert!(matches!(
        decode_png_source(&source, &sidecar("(normal_map: true)")),
        Err(ImageImportError::SrgbNormalMap)
    ));
}

#[test]
fn importer_sets_archive_compression_from_the_mip_directory() {
    let compressible = png(32, 32, &[77; 4096]);
    let tiny = png(1, 1, &[123, 87, 11, 35]);
    let mut registry = ImporterRegistry::default();
    register_png_importer(&mut registry).unwrap();
    for (source, settings, codec, expected) in [
        (
            &compressible,
            "Auto",
            NimgPayloadCodec::Lz4,
            ProductCompression::None,
        ),
        (
            &compressible,
            "None",
            NimgPayloadCodec::Raw,
            ProductCompression::Auto,
        ),
        (
            &compressible,
            "Lz4",
            NimgPayloadCodec::Lz4,
            ProductCompression::None,
        ),
        (
            &compressible,
            "Zstd",
            NimgPayloadCodec::Zstd,
            ProductCompression::None,
        ),
        (
            &tiny,
            "Lz4",
            NimgPayloadCodec::Lz4,
            ProductCompression::Auto,
        ),
        (
            &tiny,
            "Zstd",
            NimgPayloadCodec::Zstd,
            ProductCompression::Auto,
        ),
    ] {
        let meta = sidecar(&format!("(container_compression: {settings})"));
        assert_eq!(
            registry.resolve(&meta).unwrap().version(),
            IMAGE_IMPORTER_VERSION
        );
        let bundle = registry
            .import(source, &ImportContext::new(&meta, "test"))
            .unwrap();
        assert_eq!(bundle.primary().compression, expected);
        let header = ImageAsset::inspect_cooked(&bundle.primary().bytes).unwrap();
        assert_eq!(header.payload_codec(), codec);
        assert_eq!(header.recommended_product_compression(), expected);
        assert_eq!(
            header.mip(0).unwrap().is_compressed(),
            expected == ProductCompression::None
        );
    }
}
