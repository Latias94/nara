use nara_asset::{
    RuntimeAssetSource,
    cooked::NpakArchive,
    image::{ImageAssetLoader, ImageColorSpace, ImageExtent, ImageFormat, encode_rgba8_png},
    prepare_asset,
};
use nara_cook::{delivery::cook_project, process::ProjectTrust};
use nara_core::AssetId;
use std::fs;

#[test]
fn png_sidecars_cook_mobile_mips_and_load_from_npak() {
    use ImageFormat::*;
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    let extent = ImageExtent {
        width: 7,
        height: 5,
    };
    let pixels: Vec<_> = (0..35)
        .flat_map(|i| {
            if i % 7 < 4 {
                [220, 20, 10, 64]
            } else {
                [10, 30, 210, 192]
            }
        })
        .collect();
    let png = encode_rgba8_png(extent.width, extent.height, &pixels).unwrap();
    let mut manifest =
        String::from("[project]\nname='Mobile'\nversion='0.1.0'\n[delivery]\nassets=[\n");
    let mut cases = Vec::new();
    for (codec, linear, gamma) in [
        ("Etc2Rgb8", Etc2Rgb8Unorm, Etc2Rgb8UnormSrgb),
        ("Etc2Rgba8", Etc2Rgba8Unorm, Etc2Rgba8UnormSrgb),
        ("Astc4x4", Astc4x4Unorm, Astc4x4UnormSrgb),
    ] {
        for (srgb, format, color) in [
            (false, linear, ImageColorSpace::Linear),
            (true, gamma, ImageColorSpace::Srgb),
        ] {
            for mipmaps in [false, true] {
                let id = format!("0193a100-1111-7000-8000-{:012x}", cases.len());
                manifest.push_str(&format!("'{id}',\n"));
                fs::write(assets.join(format!("{id}.png")), &png).unwrap();
                fs::write(assets.join(format!("{id}.png.meta")), format!(
                    r#"AssetMeta(id: "{id}", importer: "nara.image", settings: (compression: {codec}, srgb: {srgb}, mipmaps: {mipmaps}))"#
                )).unwrap();
                cases.push((id.parse::<AssetId>().unwrap(), format, color, mipmaps));
            }
        }
    }
    manifest.push_str("]\n");
    fs::write(root.join("nara.toml"), manifest).unwrap();
    let cooked = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert_eq!(cooked.assets, cases.len());
    let source =
        RuntimeAssetSource::from_npak_archive(NpakArchive::open(&cooked.archive).unwrap().into());
    for (id, format, color, mipmaps) in cases {
        let loaded = prepare_asset(&source, id, &ImageAssetLoader).unwrap();
        let image = loaded.value();
        assert_eq!(
            (image.extent(), image.format(), image.color_space()),
            (extent, format, color)
        );
        assert_eq!(
            image.mip_level_count(),
            if mipmaps { extent.mip_level_count() } else { 1 }
        );
        let decoded = image.clone().decode_base_rgba8().unwrap();
        assert_eq!(decoded.extent(), extent);
        assert_eq!(decoded.pixels().len(), pixels.len());
        let rgba = decoded.pixels();
        assert!(rgba[0] > 180 && rgba[6 * 4 + 2] > 180);
        if matches!(format, Etc2Rgb8Unorm | Etc2Rgb8UnormSrgb) {
            assert_eq!(rgba[3], 255);
        } else {
            assert!(rgba[3] < 100 && rgba[6 * 4 + 3] > 150);
        }
    }
}
