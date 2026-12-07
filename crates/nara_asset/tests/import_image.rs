#![cfg(all(feature = "authoring", any(feature = "image-import", feature = "cook")))]

use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use nara_asset::{
    AssetMeta,
    image::{
        ImageColorSpace, ImageImportError, ImageImportFilter, ImageImportSettings,
        decode_png_source,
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
    let mut encoded = Vec::new();
    PngEncoder::new(&mut encoded)
        .write_image(&pixels, 1, 1, ExtendedColorType::Rgba8)
        .unwrap();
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
            assert_eq!(&cooked[..6], b"NIMG\x02\x00");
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
    let mut encoded = Vec::new();
    PngEncoder::new(&mut encoded)
        .write_image(&pixels, 2, 2, ExtendedColorType::Rgba8)
        .unwrap();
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
