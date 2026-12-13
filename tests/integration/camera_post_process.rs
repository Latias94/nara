use std::time::Duration;

use nara::{
    DefaultPlugins,
    app::App,
    prelude::{BloomSettings, Color, OffscreenRunner, RenderTarget, ScreenFadeSettings},
    render_core::{Extent2d, RenderFrameTarget, graph::PassId},
    render_wgpu::wgpu,
};

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn desktop_default_plugins_render_camera_components_without_pass_setup() {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("Camera effects"))
        .unwrap();
    let gpu = OffscreenRunner::request_gpu(Some(wgpu::Backends::VULKAN), None).unwrap();
    let extent = Extent2d::new(24, 24).unwrap();
    let mut builder = OffscreenRunner::builder(gpu, app, extent, Default::default()).unwrap();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let mut expected = Vec::new();

    #[cfg(feature = "presentation-2d")]
    {
        use nara::prelude::Camera2d;

        world.spawn((
            Camera2d::default()
                .with_target(RenderTarget::Image(primary.image()))
                .with_clear_color(Color::WHITE),
            BloomSettings::default(),
            ScreenFadeSettings {
                enabled: true,
                color: Color::rgb(1.0, 0.0, 0.0),
                alpha: 1.0,
            },
        ));
        expected.push((primary, [255, 0, 0, 255], false));
    }

    #[cfg(feature = "render-3d")]
    {
        use nara::prelude::{Camera3d, Mesh3d, StandardMaterial, TaaSettings, Transform3d, Vec3};

        #[cfg(feature = "presentation-2d")]
        let primary = {
            use nara::render_core::{RenderImage2d, RenderImagePacket, RenderImageTargets};
            let image =
                RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
            world.resource_mut::<RenderImageTargets>().insert(image);
            image
        };
        world.spawn((
            Camera3d::default().with_target(RenderTarget::Image(primary.image())),
            BloomSettings::default(),
            ScreenFadeSettings {
                enabled: true,
                color: Color::rgb(0.0, 1.0, 0.0),
                alpha: 1.0,
            },
            TaaSettings::default(),
        ));
        world.spawn((
            Mesh3d::from_mesh(nara::render3d::geometry::cuboid(Vec3::ONE).unwrap()),
            Transform3d::from_xyz(0.0, 0.0, -3.0),
            StandardMaterial::unlit(Color::WHITE),
        ));
        expected.push((primary, [0, 255, 0, 255], true));
    }

    let mut runner = builder.start().unwrap();
    let output = runner.step(Duration::ZERO).unwrap();
    for (image, color, taa) in expected {
        let passes = output.report.pass_ids(RenderFrameTarget::Image(image));
        assert!(passes.contains(&PassId("nara.bloom.extract")));
        assert_eq!(passes.contains(&PassId("nara.3d.taa")), taa);
        let pixels = runner.readback_target(&output, image.image()).unwrap();
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == color)
        );
    }
}
