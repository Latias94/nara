use std::fs;

use ::image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use nara_app::App;

use crate::image::{ImageAsset, ImageColorSpace, ImagePlugin};
use crate::{AssetAppExt, AssetPlugin, AssetServer, Assets, RuntimeAssetSource, load_asset_sync};

#[test]
fn project_png_uses_the_sidecar_color_space() {
    const ID: &str = "0193a100-1111-7000-8000-000000000001";
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let pixels = [12, 78, 134, 255];
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&pixels, 1, 1, ExtendedColorType::Rgba8)
        .unwrap();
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
