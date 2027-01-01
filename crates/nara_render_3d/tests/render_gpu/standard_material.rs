use nara_asset::{
    AssetProductRef,
    image::SamplerDescriptor,
    model::{
        Material3dAsset, Material3dDescriptor, ShadingModel3d, TextureBinding3d, TextureUvSet,
        UvTransform2d,
    },
};
use nara_core::Vec2;
use nara_render_3d::StandardMaterial;
use std::sync::Arc;

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn pbr_sharp_bilinear_preserves_texel_interiors_and_antialiases_boundaries() {
    use nara_app::{App, FixedTime};
    use nara_asset::{
        AssetBatch, AssetPlugin, AssetServer,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    };
    use nara_render_3d::{Camera, CameraProjection, Mesh3d, Render3dCorePlugin, geometry};
    use nara_render_core::{Extent2d, RenderPlugin, RenderTarget};
    use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig, write_rgba8_png};
    use nara_scene::spatial::{SpatialPlugin, Transform};
    let gpu = crate::offscreen_gpu();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
    ))
    .unwrap();
    let mut builder = OffscreenRunner::builder(
        gpu,
        app,
        Extent2d::new(192, 96).unwrap(),
        OffscreenRunnerConfig::default(),
    )
    .unwrap();
    let target = RenderTarget::Image(builder.primary_image().image());
    let world = builder.app_mut().world_mut().unwrap();
    world.spawn((
        nara_render_core::gpu::post_process::HdrSettings::linear(),
        Camera {
            target,
            projection: CameraProjection::Orthographic {
                zoom: 1.0,
                height: 4.0,
                near: 0.1,
                far: 10.0,
            },
            ..Camera::pbr_3d()
        },
    ));
    let product = AssetProductRef::from_bytes([0x53; 32]).unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(product)
        .unwrap();
    let texels = (0..16)
        .flat_map(|i| {
            if (i + i / 4) % 2 == 0 {
                [255; 4]
            } else {
                [0, 0, 0, 255]
            }
        })
        .collect();
    // AssetPlugin installs AssetStates. Publish the product and its slot revision together.
    let mut images = AssetBatch::default();
    images.stage(
        handle,
        Some(
            ImageAsset::new(
                ImageExtent::new(4, 4),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                texels,
            )
            .unwrap(),
        ),
    );
    images.commit(world).unwrap();
    assert!(
        nara_asset::AssetResolver::resolve(
            world,
            Some(&nara_asset::AssetSlot::<ImageAsset>::Product(product))
        )
        .value
        .is_some()
    );
    for (x, sharp_bilinear) in [(-2.0, false), (2.0, true)] {
        let material = Material3dDescriptor {
            sharp_bilinear,
            shading_model: ShadingModel3d::Unlit,
            base_color_texture: Some(TextureBinding3d {
                texture: product.into(),
                sampler: SamplerDescriptor::LINEAR_CLAMP,
                uv_set: TextureUvSet::Uv0,
                uv_transform: UvTransform2d::IDENTITY,
            }),
            ..Default::default()
        };
        // Align boundaries with sample centers for a measurable half-coverage pixel.
        world.spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::splat(3.5)).unwrap()),
            Transform::from_xyz(x + 0.5 / 24.0, 0.0, -3.0),
            StandardMaterial::from_asset(Arc::new(Material3dAsset::new(material).unwrap())),
        ));
    }
    let mut runner = builder.start().unwrap();
    let frame = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let pixels = runner.readback_primary(&frame).unwrap();
    if let Some(dir) = std::env::var_os("NARA_VISUAL_OUT_DIR") {
        std::fs::create_dir_all(&dir).unwrap();
        write_rgba8_png(
            std::path::PathBuf::from(dir).join("pbr_sharp_bilinear.png"),
            192,
            96,
            &pixels,
        )
        .unwrap();
    }
    let row = |start: usize| {
        (start..start + 13)
            .map(|x| pixels[(37 * 192 + x) * 4])
            .collect::<Vec<_>>()
    };
    let linear = row(42);
    let sharp = row(138);
    let transitions = |row: &[u8]| row.iter().filter(|&&v| (8..247).contains(&v)).count();
    assert!(
        transitions(&linear) >= 10 && transitions(&sharp) == 1 && sharp[5].abs_diff(sharp[7]) > 245,
        "linear {linear:?}, sharp {sharp:?}"
    );
}
