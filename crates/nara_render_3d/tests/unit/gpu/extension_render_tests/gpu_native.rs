use super::*;

#[path = "private_audit.rs"]
mod private_audit;
#[path = "private_scale.rs"]
mod private_scale;
#[path = "pso.rs"]
mod pso;
#[cfg(feature = "shader-reflect")]
#[path = "scene_color_graph.rs"]
mod scene_color_graph;
#[cfg(feature = "shader-reflect")]
#[path = "specialization.rs"]
mod specialization;

#[test]
#[ignore = "requires two native WGPU device epochs"]
fn lod_readback_survives_device_replacement_and_missing_tiers() {
    use crate::{LodGroup3d, LodLevel3d, Render3dCorePlugin, Render3dPrepStats};
    use nara_asset::{AssetPlugin, Assets, allocate_anonymous_handle};
    use nara_scene::spatial::SpatialPlugin;
    let mut app = nara_app::App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let base = quad(Vec2::splat(0.75));
    let coarse = allocate_anonymous_handle::<MeshAsset>().unwrap();
    world.spawn((
        base.clone(),
        unlit(Color::WHITE, AlphaMode::Opaque),
        LodGroup3d {
            levels: vec![
                LodLevel3d {
                    mesh: base.0,
                    material: None,
                    max_distance: Some(3.),
                },
                LodLevel3d {
                    mesh: coarse.into(),
                    material: None,
                    max_distance: None,
                },
            ],
            hysteresis: 0.1,
        },
    ));
    let image = image_target(128, 128);
    let gpu = request_gpu();
    let next = request_gpu();
    assert_ne!(gpu.epoch(), next.epoch());
    let mut pass = Gpu3dPass::default();
    pass.device_data(&gpu).unwrap();
    pass.reset_device_epoch(&next);
    assert!(pass.gpu.is_none());
    let mut first = renderer(&gpu, Gpu3dPass::default());
    let mut second = renderer(&next, pass);
    let render = |app: &nara_app::App,
                  gpu: &GpuContext,
                  renderer: &mut Renderer,
                  distance: f32,
                  name: &str| {
        let mut views = ExtractedViews::default();
        views.push(full_view(
            image,
            camera,
            Mat4::from_translation(Vec3::Z * distance),
        ));
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            0,
            &views,
        );
        builder.add_image(image);
        let frame = builder.build().unwrap();
        let output = renderer.render_frame(app.world(), &frame, &[]).unwrap();
        let pixels = common::read_image(gpu, &output.images[0].1);
        renderer.check_errors().unwrap();
        if let Some(dir) = std::env::var_os("NARA_TEST_READBACK_DIR") {
            nara_render_host::write_rgba8_png(
                std::path::PathBuf::from(dir).join(format!("{name}.png")),
                128,
                128,
                bytemuck::cast_slice(&pixels),
            )
            .unwrap();
        }
        pixels.iter().filter(|pixel| pixel[0] > 128).count()
    };
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let fallback = render(&app, &gpu, &mut first, 6., "fallback");
    let triangle = MeshAsset::new(
        vec![
            Vec3::new(-0.75, -0.75, 0.),
            Vec3::new(0.75, -0.75, 0.),
            Vec3::new(0., 0.75, 0.),
        ],
        vec![0, 1, 2],
        MeshAttributes::default(),
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<MeshAsset>>()
        .insert(coarse, triangle);
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let near = render(&app, &gpu, &mut first, 2., "near");
    let far = render(&app, &gpu, &mut first, 6., "far");
    assert_eq!(near, fallback);
    assert!(near > 8000 && far.abs_diff(near / 2) < 128, "{near} {far}");
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<Render3dPrepStats>()
            .lod_groups_rebuilt,
        0
    );
    assert_eq!(render(&app, &next, &mut second, 6., "recovered"), far);
}
