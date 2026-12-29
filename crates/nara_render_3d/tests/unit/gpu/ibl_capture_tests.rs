use nara_core::{Mat4, Vec3};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderFrameTarget,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer},
    graph::PassId,
};
use nara_render_data_3d::{ReflectionCapture3d, ReflectionCaptureMode};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use crate::gpu::ibl::{FILTERED_CUBE_BYTES, IblCache};
use crate::{
    CameraProjection, EnvironmentMap, Gpu3dPass, Mesh3d, ReflectionProbe3d, StandardMaterial,
    geometry,
};

fn probe() -> ReflectionProbe3d {
    let environment =
        EnvironmentMap::try_cubemap(1, std::array::from_fn(|_| vec![[0.0; 3]])).unwrap();
    ReflectionProbe3d::new(environment, Vec3::ONE)
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn completed_capture_releases_faces_and_offscreen_lru_captures_again() {
    let mut world = World::new();
    register_spatial(&mut world);
    let world_id = world.id();
    let mut capture = ReflectionCapture3d::new(ReflectionCaptureMode::OnDemand);
    capture.resolution = 16;
    capture.refresh();
    let mut amortized =
        ReflectionCapture3d::new(ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 3 });
    amortized.resolution = capture.resolution;
    let [oldest, newest] = [(-20.0, amortized), (20.0, capture)].map(|(x, settings)| {
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.5)).unwrap()),
            StandardMaterial::metal(Color::WHITE, 0.1),
            Transform::from_translation(Vec3::X * x),
        ));
        (
            world_id,
            world
                .spawn((probe(), settings, Transform::from_translation(Vec3::X * x)))
                .id(),
        )
    });
    let camera = world.spawn_empty().id();
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let extent = Extent2d::new(16, 16).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let view = RenderViewId::try_acquire().unwrap();
    let render = |renderer: &mut Renderer, world: &World, sequence, x| {
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: view,
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: CameraProjection::Orthographic {
                zoom: 1.0,
                height: 4.0,
                near: 0.1,
                far: 10.0,
            }
            .view_mapping(Mat4::from_translation(Vec3::new(x, 0.0, 4.0)), viewport)
            .unwrap()
            .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let frame = build_image_render_frame_packet(generation, sequence, &views, image)
            .unwrap()
            .unwrap();
        let (_, report) = renderer
            .render_to_image(world, &RenderInput::capture(world, frame))
            .unwrap();
        crate::gpu::readback::wait_for_submission(&gpu, report.submission.clone());
        report
            .pass_ids(RenderFrameTarget::Image(image))
            .contains(&PassId("3d.probe_capture"))
    };
    fn cache(renderer: &mut Renderer) -> &mut IblCache {
        renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .gpu
            .as_mut()
            .unwrap()
            .ibl
            .cache_mut()
    }

    assert!(render(&mut renderer, &world, 1, -20.0));
    let targets = cache(&mut renderer)
        .pending_capture_targets(oldest)
        .unwrap();
    assert!(render(&mut renderer, &world, 2, -20.0));
    assert!(targets.upgrade().is_none());
    world.get_mut::<ReflectionCapture3d>(oldest.1).unwrap().mode = ReflectionCaptureMode::OnDemand;
    assert!(render(&mut renderer, &world, 3, 20.0));
    assert!(!render(&mut renderer, &world, 4, 0.0));
    let ibl = cache(&mut renderer);
    for key in [oldest, newest] {
        assert!(!ibl.has_pending_capture(key));
        assert!(ibl.has_capture(key));
    }
    ibl.trim_capture_cache(FILTERED_CUBE_BYTES);
    assert!(!ibl.has_capture(oldest));
    assert!(ibl.capture_slot(oldest).is_none());
    assert!(ibl.has_capture(newest));
    assert!(ibl.is_capture_evicted(oldest));
    assert!(render(&mut renderer, &world, 5, -20.0));
    let ibl = cache(&mut renderer);
    ibl.trim_capture_cache(0);
    assert!(ibl.has_capture(oldest));
    assert!(!ibl.has_capture(newest));
    assert!(!render(&mut renderer, &world, 6, -20.0));
    renderer.check_errors().unwrap();
}
