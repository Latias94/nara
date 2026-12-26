use nara_asset::{
    AssetMeta,
    image::{
        ImageColorSpace, ImageImportError, ImageImportFilter, ImageImportSettings,
        decode_png_source, encode_rgba8_png,
    },
};

fn sidecar(importer: &str, settings: &str) -> AssetMeta {
    AssetMeta::from_ron(format!(
        "AssetMeta(id:\"0193a100-1111-7000-8000-000000000001\",importer:\"{importer}\",settings:{settings})"
    ))
    .unwrap()
}

#[test]
fn png_import_obeys_source_color_profile_in_development_and_cook() {
    let pixels = [51, 99, 131, 189];
    let encoded = encode_rgba8_png(1, 1, &pixels).unwrap();
    let default = sidecar("nara.image", "()");
    let linear = sidecar("nara.image", "(srgb: false, filter: Linear)");
    assert_eq!(
        ImageImportSettings::from_meta(&linear).unwrap().filter,
        ImageImportFilter::Linear
    );
    for (meta, expected) in [
        (default, ImageColorSpace::Srgb),
        (linear, ImageColorSpace::Linear),
    ] {
        let imported = decode_png_source(&encoded, &meta).unwrap();
        assert_eq!(imported.pixels(), pixels);
        assert_eq!(imported.color_space(), expected);
        #[cfg(feature = "cook")]
        {
            let cooked = nara_asset::cook::cook_png(&encoded, &meta).unwrap();
            assert_eq!(&cooked[..6], b"NIMG\x01\x00");
            assert_eq!(
                nara_asset::image::ImageAsset::from_cooked(&cooked).unwrap(),
                imported
            );
        }
    }
    assert!(matches!(
        decode_png_source(&encoded, &sidecar("nara.image", "(sgrb: false)")),
        Err(ImageImportError::Settings(_))
    ));
    assert!(matches!(
        decode_png_source(&encoded, &sidecar("nara.raw", "()")),
        Err(ImageImportError::WrongImporter(_))
    ));
}

#[test]
fn png_import_accepts_mipmapped_assets_without_changing_base_pixels() {
    let pixels = [
        0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255,
    ];
    let encoded = encode_rgba8_png(2, 2, &pixels).unwrap();
    let meta = sidecar("nara.image", "(mipmaps: true)");
    let image = decode_png_source(&encoded, &meta).unwrap();
    assert_eq!(image.pixels(), pixels);
    assert_eq!(image.mip_level_count(), 2);
    assert_eq!(image.mips().nth(1).unwrap().bytes, [188, 188, 188, 255]);
    #[cfg(feature = "cook")]
    assert_eq!(
        nara_asset::image::ImageAsset::from_cooked(
            &nara_asset::cook::cook_png(&encoded, &meta).unwrap()
        )
        .unwrap(),
        image
    );
}

#[cfg(all(feature = "hdr-import", feature = "cook"))]
#[test]
fn hdr_and_exr_import_round_trip_through_cooked_nimg_v1() {
    use nara_asset::image::{
        ImageAsset, ImageFormat, decode_hdr_source, encode_rgb32f_hdr, encode_rgba32f_exr,
        f16_to_f32,
    };

    let meta = sidecar("nara.hdr-image", "(mipmaps: true, panorama: true)");
    let hdr = encode_rgb32f_hdr(8, 4, &[[14.0, 2.5, 0.5]; 32]).unwrap();
    let exr = encode_rgba32f_exr(8, 4, &[[14.0, 2.5, 0.5, 1.0]; 32]).unwrap();
    for source in [hdr, exr] {
        let imported = decode_hdr_source(&source, &meta).unwrap();
        assert_eq!(imported.format(), ImageFormat::Rgba16Float);
        assert_eq!(imported.color_space(), ImageColorSpace::Linear);
        assert_eq!(imported.mip_level_count(), 4);
        let cooked = nara_asset::cook::cook_hdr(&source, &meta).unwrap();
        let decoded = ImageAsset::from_cooked(&cooked).unwrap();
        assert_eq!(decoded, imported);
        let r = f16_to_f32(u16::from_le_bytes([
            decoded.pixels()[0],
            decoded.pixels()[1],
        ]));
        assert!((r - 14.0).abs() < 0.25);
    }
}
