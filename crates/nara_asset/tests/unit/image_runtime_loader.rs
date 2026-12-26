use std::fs;

use nara_app::App;

use crate::image::{ImageAsset, ImageColorSpace, ImagePlugin, encode_rgba8_png};
use crate::{AssetAppExt, AssetPlugin, AssetServer, Assets, RuntimeAssetSource, load_asset_sync};

#[test]
fn project_png_uses_the_sidecar_color_space() {
    const ID: &str = "0193a100-1111-7000-8000-000000000001";
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let pixels = [12, 78, 134, 255];
    let png = encode_rgba8_png(1, 1, &pixels).unwrap();
    fs::write(assets.join("pixel.png"), png).unwrap();
    fs::write(
        assets.join("pixel.png.meta"),
        format!(r#"(id: "{ID}", importer: "nara.image", settings: (srgb: false))"#),
    )
    .unwrap();

    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_project_dir(project.path(), "assets").unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let path_handle = world
        .resource_mut::<AssetServer>()
        .load_path::<ImageAsset>("pixel.png")
        .unwrap();
    let handle = load_asset_sync::<ImageAsset>(world, ID.parse().unwrap()).unwrap();
    let image = world.resource::<Assets<ImageAsset>>().get(handle).unwrap();
    assert_eq!(handle, path_handle);
    assert_eq!(image.color_space(), ImageColorSpace::Linear);
    assert_eq!(image.pixels(), pixels);
}

#[cfg(feature = "image-import-raster")]
#[test]
fn project_jpeg_and_webp_load_in_source_mode() {
    const JPG_ID: &str = "0193a100-1111-7000-8000-000000000002";
    const WEBP_ID: &str = "0193a100-1111-7000-8000-000000000003";
    // Minimal 1x1 lossless WebP (VP8L) encoding RGBA [12, 78, 134, 255] via RIFF header,
    // plus minimal valid 1x1 baseline JPEG.
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();

    // Write valid 1x1 JPEG (standard JFIF baseline 1x1 solid pixel).
    let jpeg: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0xFF,
        0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xC4, 0x00,
        0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0xFF, 0xC4, 0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xDA, 0x00, 0x08,
        0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0x7F, 0xFF, 0xD9,
    ];
    // Minimal 1x1 lossless WebP (VP8L).
    let webp: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x1A, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x4C, 0x0D, 0x00, 0x00, 0x00, 0x2F, 0x00, 0x00, 0x00, 0x10, 0x07, 0x10, 0x11, 0x11, 0x88,
        0x88, 0xFE, 0x07, 0x00,
    ];
    fs::write(assets.join("photo.jpg"), jpeg).unwrap();
    fs::write(
        assets.join("photo.jpg.meta"),
        format!(r#"(id: "{JPG_ID}", importer: "nara.image", settings: (srgb: true))"#),
    )
    .unwrap();
    fs::write(assets.join("sprite.webp"), webp).unwrap();
    fs::write(
        assets.join("sprite.webp.meta"),
        format!(r#"(id: "{WEBP_ID}", importer: "nara.image", settings: (srgb: false))"#),
    )
    .unwrap();

    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_project_dir(project.path(), "assets").unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let jpg_handle = load_asset_sync::<ImageAsset>(world, JPG_ID.parse().unwrap()).unwrap();
    let jpg_img = world
        .resource::<Assets<ImageAsset>>()
        .get(jpg_handle)
        .unwrap();
    assert_eq!(jpg_img.color_space(), ImageColorSpace::Srgb);
    assert_eq!(jpg_img.extent().width, 1);
    assert_eq!(jpg_img.extent().height, 1);

    let webp_handle = load_asset_sync::<ImageAsset>(world, WEBP_ID.parse().unwrap()).unwrap();
    let webp_img = world
        .resource::<Assets<ImageAsset>>()
        .get(webp_handle)
        .unwrap();
    assert_eq!(webp_img.color_space(), ImageColorSpace::Linear);
    assert_eq!(webp_img.extent().width, 1);
    assert_eq!(webp_img.extent().height, 1);
}

#[cfg(feature = "cooked-portable")]
#[test]
fn cooked_rgba16f_nimg_loads_through_runtime_image_loader() {
    use crate::NpakEntryKind;
    use crate::cooked::{NpakCompression, NpakInput, encode_npak};
    use crate::image::{ImageExtent, ImageFormat, f16_to_f32, f32_to_f16};

    let id: nara_asset_core::AssetId = "0193a100-1111-7000-8000-000000000004".parse().unwrap();
    let mut pixels = Vec::with_capacity(2 * 8);
    for px in [[12.0_f32, 3.0, 0.25, 1.0], [0.2, 0.4, 0.8, 1.0]] {
        for lane in px {
            pixels.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
        }
    }
    let hdr = ImageAsset::new(
        ImageExtent::new(2, 1),
        ImageFormat::Rgba16Float,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap();
    let cooked = hdr.encode_cooked().unwrap();
    let npak = encode_npak(&[NpakInput::new(
        id,
        NpakEntryKind::Image,
        &cooked,
        NpakCompression::None,
    )])
    .unwrap();

    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_bytes(npak).unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<ImageAsset>(world, id).unwrap();
    let loaded = world.resource::<Assets<ImageAsset>>().get(handle).unwrap();
    assert_eq!(loaded.format(), ImageFormat::Rgba16Float);
    assert_eq!(loaded.color_space(), ImageColorSpace::Linear);
    assert_eq!(loaded, &hdr);
    let r = f16_to_f32(u16::from_le_bytes([loaded.pixels()[0], loaded.pixels()[1]]));
    assert!((r - 12.0).abs() < 1e-3);
}

#[cfg(feature = "hdr-import")]
#[test]
fn project_hdr_and_exr_load_in_source_mode() {
    use crate::image::{ImageFormat, encode_rgb32f_hdr, encode_rgba32f_exr, f16_to_f32};

    const HDR_ID: &str = "0193a100-1111-7000-8000-000000000005";
    const EXR_ID: &str = "0193a100-1111-7000-8000-000000000006";

    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();

    let hdr = encode_rgb32f_hdr(4, 2, &[[10.0, 4.0, 0.5]; 8]).unwrap();
    let exr = encode_rgba32f_exr(2, 2, &[[14.0, 2.5, 0.25, 0.75]; 4]).unwrap();

    fs::write(assets.join("sky.hdr"), &hdr).unwrap();
    fs::write(
        assets.join("sky.hdr.meta"),
        format!(
            r#"AssetMeta(id: "{HDR_ID}", importer: "nara.hdr-image", settings: (mipmaps: true, panorama: true))"#
        ),
    )
    .unwrap();
    fs::write(assets.join("studio.exr"), &exr).unwrap();
    fs::write(
        assets.join("studio.exr.meta"),
        format!(r#"AssetMeta(id: "{EXR_ID}", importer: "nara.hdr-image", settings: ())"#),
    )
    .unwrap();

    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_project_dir(project.path(), "assets").unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();

    let hdr_path_handle = world
        .resource_mut::<AssetServer>()
        .load_path::<ImageAsset>("sky.hdr")
        .unwrap();
    let hdr_handle = load_asset_sync::<ImageAsset>(world, HDR_ID.parse().unwrap()).unwrap();
    assert_eq!(hdr_handle, hdr_path_handle);
    let hdr_img = world
        .resource::<Assets<ImageAsset>>()
        .get(hdr_handle)
        .unwrap();
    assert_eq!(hdr_img.format(), ImageFormat::Rgba16Float);
    assert_eq!(hdr_img.color_space(), ImageColorSpace::Linear);
    assert_eq!(hdr_img.mip_level_count(), 3);
    let hdr_r = f16_to_f32(u16::from_le_bytes([
        hdr_img.pixels()[0],
        hdr_img.pixels()[1],
    ]));
    assert!((hdr_r - 10.0).abs() < 0.25, "hdr_r={hdr_r}");

    let exr_path_handle = world
        .resource_mut::<AssetServer>()
        .load_path::<ImageAsset>("studio.exr")
        .unwrap();
    let exr_handle = load_asset_sync::<ImageAsset>(world, EXR_ID.parse().unwrap()).unwrap();
    assert_eq!(exr_handle, exr_path_handle);
    let exr_img = world
        .resource::<Assets<ImageAsset>>()
        .get(exr_handle)
        .unwrap();
    assert_eq!(exr_img.format(), ImageFormat::Rgba16Float);
    assert_eq!(exr_img.color_space(), ImageColorSpace::Linear);
    assert_eq!(exr_img.mip_level_count(), 1);
    let exr_r = f16_to_f32(u16::from_le_bytes([
        exr_img.pixels()[0],
        exr_img.pixels()[1],
    ]));
    let exr_a = f16_to_f32(u16::from_le_bytes([
        exr_img.pixels()[6],
        exr_img.pixels()[7],
    ]));
    assert!((exr_r - 14.0).abs() < 0.05, "exr_r={exr_r}");
    assert!((exr_a - 0.75).abs() < 0.01, "exr_a={exr_a}");
}
