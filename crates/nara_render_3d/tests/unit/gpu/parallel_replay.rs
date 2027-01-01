use super::*;

#[test]
fn parallel_camera_depth_and_cascades_match_serial_draw_stats() {
    use crate::{CameraProjection, DirectionalLight, Mesh3d, ShadowConfig3d, geometry};
    use nara_core::{Color, Mat4, Vec3};
    use nara_ecs::{Schedule, World};
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        RenderLayerMask, RenderTarget, RenderViewId, ViewPipelineId, ViewportRect,
        build_image_render_frame_packet,
        gpu::{GpuContext, RenderInput, Renderer},
    };
    use nara_render_settings::{
        GpuDrivenConfig, GpuDrivenMode, RenderThreadingConfig, RenderThreadingMode,
    };
    use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    descriptor.backend_options.noop.features = Some(wgpu::Features::empty());
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig {
        mode: GpuDrivenMode::CpuDirect,
        ..Default::default()
    });
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 128,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        Transform::default(),
    ));
    // Distinct meshes keep the commands separate after instance batching.
    for i in 0..48 {
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.1 + i as f32 * 0.001)).unwrap()),
            Transform::from_translation(Vec3::new(0., 0., -1. - (i % 14) as f32)),
        ));
    }
    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let image = image.with_post_process_mode(nara_render_core::PostProcessMode::Disabled);
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    let target = RenderTarget::Image(image.image());
    for order in 0..2 {
        let mapping = CameraProjection::Orthographic {
            zoom: 1.,
            height: 3.2,
            near: 0.25,
            far: 16.,
        }
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            world.spawn_empty().id(),
            RenderLayerMask::DEFAULT,
            target,
            viewport,
            mapping,
            order,
            (order == 0).then_some(Color::BLACK),
        ));
    }
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let pipeline = ViewPipelineId::RENDER_3D;
    let mut render = |mode| {
        world.insert_resource(RenderThreadingConfig::new(mode));
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(pipeline, Gpu3dPass::default())
            .unwrap();
        let input = RenderInput::capture(&world, packet.clone());
        let (_, report) = renderer.render_to_image(&world, &input).unwrap();
        renderer.poll_gpu().unwrap();
        renderer.check_errors().unwrap();
        assert_eq!(report.threading_status.effective, mode);
        if mode == RenderThreadingMode::SameFrameParallel {
            assert_eq!(
                report.threading_status.parallel_encoders,
                2 * (crate::gpu::shadows::CASCADE_COUNT as u32 + 1)
            );
        }
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap();
        let stats: Vec<_> = packet
            .views()
            .iter()
            .map(|view| pass.view_submission_stats(target, view.id).unwrap())
            .collect();
        (report.draw_calls(packet.target()), stats, report.work)
    };
    let serial = render(RenderThreadingMode::SingleThreaded);
    let parallel = render(RenderThreadingMode::SameFrameParallel);
    assert_eq!(parallel, serial);
}
