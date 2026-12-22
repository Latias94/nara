use nara_app::App;
use nara_render_core::plugin;

#[test]
fn canvas_plugin_key_includes_scale_and_sampling() {
    use nara_render_core::{PixelArtPreset2d, WorldCanvas};
    let preset = PixelArtPreset2d::default();
    for other in [
        preset,
        preset.with_integer_scaling(false),
        preset.with_nearest_sampling(false),
    ] {
        let mut app = App::new();
        app.add_plugins(plugin(WorldCanvas::from_pixel_art(preset)))
            .unwrap();
        assert_eq!(
            app.add_plugins(plugin(WorldCanvas::from_pixel_art(other)))
                .is_ok(),
            other == preset
        );
    }
}

#[cfg(feature = "wgpu")]
#[test]
fn runtime_requests_both_grading_luts_at_zero_blend() {
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource,
        image::{ImageAsset, ImageAssetLoader, ImageColorSpace, ImageExtent, ImageFormat},
        source::asset_id_path,
    };
    use nara_core::vfs::MemoryAssetSource;
    use nara_render_core::prelude::{ColorGradingLut, ColorGradingSettings};

    let products = [1, 2].map(|last| {
        AssetProductRef::primary(
            format!("0193a100-1111-7000-8000-{last:012}")
                .parse()
                .unwrap(),
        )
    });
    let [primary, secondary] =
        products.map(|product| ColorGradingLut::try_from_image(2, product).unwrap());
    let mut app = App::new();
    app.add_plugins((AssetPlugin, plugin(None))).unwrap();
    app.register_asset_loader(ImageAssetLoader).unwrap();
    let mut files = MemoryAssetSource::new();
    for (product, channel) in products.into_iter().zip([0, 255]) {
        let lut = ImageAsset::new(
            ImageExtent::new(2, 4),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![channel; 32],
        )
        .unwrap();
        files
            .insert(
                &asset_id_path(product.source_id()),
                lut.encode_cooked().unwrap(),
            )
            .unwrap();
    }
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        products.map(|product| (product.source_id(), NpakEntryKind::Image)),
    ))
    .unwrap();
    app.world_mut()
        .unwrap()
        .spawn(ColorGradingSettings::with_lut_blend(
            primary, secondary, 0.0,
        ));
    let requested = |app: &App, product| {
        app.world()
            .resource::<AssetServer>()
            .get_product_handle::<ImageAsset>(product)
            .is_some()
    };
    assert!(products.iter().all(|&product| !requested(&app, product)));
    app.update().unwrap();
    assert!(products.iter().all(|&product| requested(&app, product)));
}
