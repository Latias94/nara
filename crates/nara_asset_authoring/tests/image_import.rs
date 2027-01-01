#![cfg(all(feature = "cook", any(unix, windows)))]

use image::{
    ExtendedColorType, ImageEncoder, codecs::jpeg::JpegEncoder, codecs::png::PngEncoder,
    codecs::webp::WebPEncoder,
};
use nara_asset_authoring::{
    AssetMeta, ImportContext, ImporterRegistry,
    cook::{
        HDR_IMAGE_IMPORTER_VERSION, IMAGE_IMPORTER_VERSION, cook_hdr, cook_image, cook_png,
        register_hdr_image_importer, register_image_importer, register_png_importer,
    },
};
use nara_asset_core::{HDR_IMAGE_IMPORTER, ProductCompression};
use nara_asset_formats::image::{
    ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageFlags, ImageFormat, ImageImportError,
    NimgPayloadCodec, decode_png_source, encode_rgb32f_hdr, encode_rgba32f_exr, f16_to_f32,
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
            ImageFormat::Bc7,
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

#[test]
fn raster_importer_cooks_jpeg_and_webp_while_leaving_ktx2_unclaimed() {
    let mut registry = ImporterRegistry::default();
    register_image_importer(&mut registry).unwrap();

    // Verify extension ownership: png/jpg/jpeg/webp claimed by nara.image, ktx2 stays unclaimed
    // so custom KTX2 importers can register on "ktx2" without conflict.
    for file in ["a.png", "a.jpg", "a.jpeg", "a.webp"] {
        let path = nara_asset_core::AssetSourcePath::new(file).unwrap();
        assert_eq!(registry.importer_for_path(&path), Some("nara.image"));
    }
    registry
        .register_limited_path_independent_adapter_with_extensions(
            "custom.ktx2",
            "v1",
            1024,
            &["ktx2"],
            |_, ctx| {
                nara_asset_authoring::ImportedBundle::new(
                    nara_asset_authoring::ImportedProduct::new(
                        nara_asset_core::AssetProductRef::primary(ctx.source_id()),
                        nara_asset_core::NpakEntryKind::Image,
                        Vec::new(),
                        Vec::new(),
                    ),
                    Vec::new(),
                )
            },
        )
        .expect("ktx2 must stay unclaimed for custom KTX2 decoders");
    assert_eq!(
        registry.importer_for_path(&nara_asset_core::AssetSourcePath::new("a.ktx2").unwrap()),
        Some("custom.ktx2")
    );

    // JPEG import + NIMG round-trip.
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 95)
        .write_image(&[230, 30, 50].repeat(16), 4, 4, ExtendedColorType::Rgb8)
        .unwrap();
    let meta = sidecar("(mipmaps: true)");
    let bundle = registry
        .import(&jpeg, &ImportContext::new(&meta, "test"))
        .unwrap();
    let cooked_jpeg = ImageAsset::from_cooked(&bundle.primary().bytes).unwrap();
    assert_eq!(cooked_jpeg.format(), ImageFormat::Rgba8);
    assert_eq!(cooked_jpeg.mip_level_count(), 3);
    assert_eq!(
        cooked_jpeg,
        ImageAsset::from_cooked(&cook_image(&jpeg, &meta).unwrap()).unwrap()
    );

    // WebP lossless import + NIMG round-trip.
    let webp_pixels = [10, 200, 100, 255].repeat(16);
    let mut webp = Vec::new();
    WebPEncoder::new_lossless(&mut webp)
        .write_image(&webp_pixels, 4, 4, ExtendedColorType::Rgba8)
        .unwrap();
    let bundle = registry
        .import(&webp, &ImportContext::new(&meta, "test"))
        .unwrap();
    let cooked_webp = ImageAsset::from_cooked(&bundle.primary().bytes).unwrap();
    assert_eq!(cooked_webp.pixels(), webp_pixels);

    // KTX2 payload explicitly rejected by built-in raster importer.
    let ktx2 = b"\xabKTX 20\xbb\r\n\x1a\n0000000000000000";
    assert!(
        registry
            .import(ktx2, &ImportContext::new(&meta, "test"))
            .is_err()
    );
}

#[test]
fn hdr_importer_registers_hdr_and_exr_and_cooks_linear_rgba16f_nimg() {
    let mut registry = ImporterRegistry::default();
    register_hdr_image_importer(&mut registry).unwrap();
    assert_eq!(
        registry.importer_for_path(&nara_asset_core::AssetSourcePath::new("sky.hdr").unwrap()),
        Some(HDR_IMAGE_IMPORTER)
    );
    assert_eq!(
        registry.importer_for_path(&nara_asset_core::AssetSourcePath::new("sky.exr").unwrap()),
        Some(HDR_IMAGE_IMPORTER)
    );

    let hdr_meta = AssetMeta::from_ron(
        r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000009",importer:"nara.hdr-image",settings:(mipmaps: true, panorama: true))"#,
    )
    .unwrap();
    assert_eq!(
        registry.resolve(&hdr_meta).unwrap().version(),
        HDR_IMAGE_IMPORTER_VERSION
    );

    let hdr = encode_rgb32f_hdr(8, 4, &[[12.0, 4.0, 0.5]; 32]).unwrap();
    let exr = encode_rgba32f_exr(8, 4, &[[12.0, 4.0, 0.5, 1.0]; 32]).unwrap();
    for (label, source) in [("hdr", hdr), ("exr", exr)] {
        let bundle = registry
            .import(&source, &ImportContext::new(&hdr_meta, "test"))
            .unwrap();
        assert_eq!(
            bundle.primary().bytes,
            cook_hdr(&source, &hdr_meta).unwrap()
        );
        let decoded = ImageAsset::from_cooked(&bundle.primary().bytes).unwrap();
        assert_eq!(decoded.format(), ImageFormat::Rgba16Float, "{label}");
        assert_eq!(decoded.color_space(), ImageColorSpace::Linear, "{label}");
        assert_eq!(decoded.mip_level_count(), 4, "{label}");
        let r = f16_to_f32(u16::from_le_bytes([
            decoded.pixels()[0],
            decoded.pixels()[1],
        ]));
        assert!((r - 12.0).abs() < 0.25, "{label} r={r}");
    }
}

#[test]
fn auto_cache_isolates_texture_targets_and_preserves_every_container_codec() {
    use nara_asset_authoring::cook::ImportCache;
    use nara_asset_core::TextureProfile;
    let dir = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(dir.path()).unwrap();
    let mut registry = ImporterRegistry::default();
    register_image_importer(&mut registry).unwrap();
    let source = png(8, 8, &[128, 128, 255, 255].repeat(64));
    for (setting, codec) in [
        ("None", NimgPayloadCodec::Raw),
        ("Lz4", NimgPayloadCodec::Lz4),
        ("Zstd", NimgPayloadCodec::Zstd),
    ] {
        let meta = sidecar(&format!(
            "(compression:Auto,srgb:false,normal_map:true,mipmaps:true,container_compression:{setting})"
        ));
        let mut hashes = Vec::new();
        for (profile, expected, hit) in [
            (TextureProfile::Bc, ImageFormat::Bc5, false),
            (TextureProfile::Astc, ImageFormat::Astc4x4Unorm, false),
            (TextureProfile::Etc2, ImageFormat::Etc2Rgba8Unorm, false),
            (TextureProfile::Bc, ImageFormat::Bc5, true),
        ] {
            let ctx = ImportContext::new(&meta, "same-platform").with_texture_profile(profile);
            let (bundle, cached) = cache
                .get_or_import_bundle(&registry, &source, &ctx)
                .unwrap();
            assert_eq!(cached, hit);
            let product = bundle.primary();
            assert_eq!(
                product.reference,
                nara_asset_core::AssetProductRef::primary(meta.id())
            );
            assert_eq!(
                ImageAsset::inspect_cooked(&product.bytes)
                    .unwrap()
                    .payload_codec(),
                codec
            );
            let asset = ImageAsset::from_cooked(&product.bytes).unwrap();
            assert_eq!(asset.format(), expected);
            assert_eq!(asset.flags(), ImageFlags::NORMAL_MAP);
            assert_eq!(asset.color_space(), ImageColorSpace::Linear);
            assert_eq!(
                asset.mips().map(|m| m.extent.width).collect::<Vec<_>>(),
                [8, 4, 2, 1]
            );
            if hit {
                assert_eq!(asset.content_hash(), hashes[0]);
            } else {
                assert!(!hashes.contains(&asset.content_hash()));
            }
            hashes.push(asset.content_hash());
        }
    }
}

#[test]
fn etc2_array_layers_keep_one_format_and_bc4_rejects_premultiplication() {
    use nara_asset_core::TextureProfile;
    let mut registry = ImporterRegistry::default();
    register_image_importer(&mut registry).unwrap();
    let meta = sidecar("(mipmaps:true)");
    let ctx = ImportContext::new(&meta, "web").with_texture_profile(TextureProfile::Etc2);
    for alpha in [255, 127] {
        let bundle = registry
            .import(&png(8, 8, &[50, 100, 150, alpha].repeat(64)), &ctx)
            .unwrap();
        let image = ImageAsset::from_cooked(&bundle.primary().bytes).unwrap();
        assert_eq!(image.format(), ImageFormat::Etc2Rgba8UnormSrgb);
    }
    let bad = sidecar("(compression:Bc4, srgb:false, premultiplied_alpha:true)");
    assert!(
        nara_asset_formats::image::ImageImportSettings::from_meta(&bad)
            .unwrap_err()
            .to_string()
            .contains("Bc4")
    );
}

#[test]
fn cutout_settings_validate_before_decoding() {
    use nara_asset_formats::image::ImageImportSettings;
    for code in [0, 255] {
        assert!(matches!(
            ImageImportSettings::from_meta(&sidecar(&format!(
                "(mipmaps:true,alpha_cutoff:Some({code}))"
            ))),
            Err(ImageImportError::InvalidAlphaCutoff(_))
        ));
    }
    for codec in ["Bc4", "Bc5", "Etc2Rgb8"] {
        assert!(matches!(
            ImageImportSettings::from_meta(&sidecar(&format!(
                "(mipmaps:true,alpha_cutoff:Some(128),compression:{codec})"
            ))),
            Err(ImageImportError::CutoutLosesAlpha(_))
        ));
    }
    assert!(matches!(
        ImageImportSettings::from_meta(&sidecar("(alpha_cutoff:Some(1))")),
        Err(ImageImportError::CutoffRequiresMips)
    ));
    assert!(matches!(
        ImageImportSettings::from_meta(&sidecar(
            "(premultiplied_alpha:true,alpha_edge_dilation:Some(1))"
        )),
        Err(ImageImportError::Mipmaps(
            ImageAssetCreateError::PremultipliedDilation
        ))
    ));
}

#[test]
fn cache_distinguishes_cutout_settings_material_inputs_and_exact_consumers() {
    use nara_asset_authoring::cook::ImportCache;
    use nara_asset_core::{AssetProductRef, TextureConstraints, TextureProfile};
    let dir = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(dir.path()).unwrap();
    let mut registry = ImporterRegistry::default();
    register_image_importer(&mut registry).unwrap();
    let mut pixels = [32, 92, 130, 0].repeat(16);
    pixels[..4].copy_from_slice(&[90, 10, 255, 255]);
    let source = png(4, 4, &pixels);
    let mut constraints = TextureConstraints::default();
    let primary = AssetProductRef::primary(sidecar("()").id());
    let run = |constraints: &TextureConstraints, cutoff, radius, codec: &str, hit| {
        let meta = sidecar(&format!(
            "(mipmaps:true,compression:{codec},alpha_cutoff:Some({cutoff}),alpha_edge_dilation:Some({radius}))"
        ));
        let ctx = ImportContext::new(&meta, "host")
            .with_texture_profile(TextureProfile::Astc)
            .with_texture_constraints(constraints);
        let (bundle, cached) = cache
            .get_or_import_bundle(&registry, &source, &ctx)
            .unwrap();
        assert_eq!(cached, hit);
        ImageAsset::from_cooked(&bundle.primary().bytes).unwrap()
    };
    constraints.masks.insert(primary);
    constraints.alpha_cutoffs.insert(128);
    let image = run(&constraints, 128, 1, "Astc4x4", false);
    assert_eq!(image.format(), ImageFormat::Astc4x4UnormSrgb);
    run(&constraints, 128, 1, "Astc4x4", true);
    run(&constraints, 129, 1, "Astc4x4", false);
    run(&constraints, 128, 2, "Astc4x4", false);
    let lossless = run(&constraints, 128, 2, "Rgba8", false);
    assert_eq!(lossless.format(), ImageFormat::Rgba8);
    assert_eq!(&lossless.pixels()[8..12], &[90, 10, 255, 0]);
    assert_eq!(
        &lossless.mips().nth(1).unwrap().bytes[4..8],
        &[90, 10, 255, 0]
    );
    constraints.alpha_cutoffs.insert(192);
    run(&constraints, 128, 1, "Astc4x4", false);
    constraints.alpha_cutoffs.insert(200);
    run(&constraints, 128, 1, "Astc4x4", false);
    constraints.rgba8.insert(primary);
    let exact = run(&constraints, 128, 1, "Astc4x4", false);
    assert_eq!(exact.format(), ImageFormat::Rgba8);
    assert_eq!(exact.pixels(), pixels);
}

#[test]
fn bc7_cutouts_verify_the_decoded_chain_at_the_authored_threshold() {
    use nara_asset_formats::image::{ImageExtent, decode_block_compressed_to_rgba8};
    let pixels: Vec<_> = (0..16)
        .flat_map(|i| {
            [
                (i * 41) as u8,
                (i * 127) as u8,
                (i * 73) as u8,
                97 + (i % 7) as u8,
            ]
        })
        .collect();
    let expected = ImageAsset::new(
        ImageExtent::new(4, 4),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels.clone(),
    )
    .unwrap()
    .generate_alpha_coverage_mips(100.0 / 255.0)
    .unwrap();
    let candidate = expected.clone().compress(ImageFormat::Bc7).unwrap();
    let count = |bytes: &[u8]| {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] >= 100)
            .count()
    };
    let drift = expected
        .mips()
        .zip(candidate.mips())
        .any(|(original, compressed)| {
            let decoded = decode_block_compressed_to_rgba8(ImageFormat::Bc7, compressed).unwrap();
            count(original.bytes) != count(&decoded)
        });
    assert!(drift, "fixture must exercise BC7 coverage loss");
    let result = decode_png_source(
        &png(4, 4, &pixels),
        &sidecar("(mipmaps:true,alpha_cutoff:Some(100),compression:Bc7)"),
    )
    .unwrap();
    assert_eq!(result, expected);
}
