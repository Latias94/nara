use std::time::Duration;

use nara_app::VirtualTime;
use nara_core::{Color, Mat4};
use nara_ecs::World;
use nara_render_core::{
    CapturedRenderTime, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewMapping3d,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer},
};

use super::super::{
    Gpu3dPass,
    readback::{read_image, wait_for_submission},
};
use crate::{Camera3d, CameraCut3d, Mesh3d, PointLight, StandardMaterial};

#[test]
fn low_light_parameters_sanitize_nonfinite_and_extreme_ev_values() {
    use super::{AutoExposure3d, Extent2d, Params, ViewportRect};

    let viewport = ViewportRect::from_extent(Extent2d::new(16, 8).unwrap()).unwrap();
    let defaults = AutoExposure3d::default();
    for value in [f32::NAN, f32::NEG_INFINITY, f32::INFINITY] {
        let params = Params::new(
            AutoExposure3d {
                low_light_threshold_ev: value,
                low_light_bias_ev: value,
                ..defaults
            },
            viewport,
            value,
        );
        assert_eq!(
            params.low_light_threshold_ev,
            defaults.low_light_threshold_ev
        );
        assert_eq!(params.low_light_bias_ev, defaults.low_light_bias_ev);
        assert_eq!(params.adaptation[2], 0.0);
    }
    let params = Params::new(
        AutoExposure3d {
            low_light_threshold_ev: f32::MAX,
            low_light_bias_ev: f32::MIN,
            ..defaults
        },
        viewport,
        1.0,
    );
    assert_eq!(params.low_light_threshold_ev, 20.0);
    assert_eq!(params.low_light_bias_ev, -20.0);
    assert_eq!(params.adaptation[2], 0.25);

    let params = Params::new(
        AutoExposure3d {
            low_light_threshold_ev: f32::MIN,
            low_light_bias_ev: f32::MAX,
            ..defaults
        },
        viewport,
        0.0,
    );
    assert_eq!(params.low_light_threshold_ev, -20.0);
    assert_eq!(params.low_light_bias_ev, 0.0);
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn camera_relative_sub_ulp_triangle_preserves_coverage_depth_and_lighting() {
    use nara_asset::model::{
        Indices, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, MeshTopology,
    };
    use nara_core::Vec3;
    use nara_ecs::Schedule;
    use nara_scene::spatial::{Transform3d, propagate_spatial_3d, register_spatial_3d};
    use std::sync::Arc;

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    assert_eq!(gpu.adapter().get_info().backend, wgpu::Backend::Vulkan);
    let mut renderer = Renderer::new(gpu);
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let mesh = Arc::new(
        MeshAsset::from_streams(
            vec![
                Vec3::new(-0.0035, -0.0035, 0.0),
                Vec3::new(0.0035, -0.0035, 0.0),
                Vec3::new(0.0, 0.0035, 0.0),
            ],
            Indices::U16(vec![0, 1, 2]),
            MeshAttributes::default(),
            MeshTopology::TriangleList,
            Vec::new(),
        )
        .unwrap(),
    );
    let material = |base_color| {
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color,
                roughness: 1.0,
                double_sided: true,
                ..Default::default()
            })
            .unwrap(),
        ))
    };
    let image = RenderImage2d::allocate_handle().unwrap();
    let extent = super::Extent2d::new(256, 256).unwrap();
    let viewport = super::ViewportRect::from_extent(extent).unwrap();
    let image_packet = RenderImagePacket::new(image, extent).unwrap();
    let camera = Camera3d::default();
    let mut render = |origin: Vec3, lateral: f32| {
        let mut world = World::new();
        register_spatial_3d(&mut world);
        let camera_position = origin + Vec3::X * lateral;
        let camera_entity = world
            .spawn((
                nara_render_core::gpu::post_process::HdrSettings::linear(),
                camera,
                Transform3d::from_translation(camera_position),
            ))
            .id();
        for (depth, color) in [
            (0.25, Color::rgb(0.65, 0.015, 0.005)),
            (0.28125, Color::rgb(0.01, 0.7, 0.02)),
        ] {
            world.spawn((
                Mesh3d::from_mesh(Arc::clone(&mesh)),
                material(color),
                Transform3d::from_translation(origin - Vec3::Z * depth),
            ));
        }
        world.spawn((
            PointLight {
                intensity: 0.1,
                range: 1.0,
                ..Default::default()
            },
            Transform3d::from_translation(origin + Vec3::new(0.03125, 0.0625, -0.125)),
        ));
        let mut schedule = Schedule::default();
        schedule.add_systems(propagate_spatial_3d);
        schedule.run(&mut world);
        let mut views = ExtractedViews::default();
        views.push(super::ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            target: RenderTarget::Image(image),
            order: 0,
            viewport,
            mapping: camera
                .view_mapping(Mat4::from_translation(camera_position), viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let packet = build_image_render_frame_packet(source, 1, &views, image_packet)
            .unwrap()
            .unwrap();
        let (output, report) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        wait_for_submission(renderer.context(), report.submission);
        read_image(renderer.context(), &output)
    };
    let far = Vec3::new(100_000.0, 0.0, 100_000.0);
    let baseline = render(Vec3::ZERO, 0.0);
    let translated = render(far, 0.0);
    let center = baseline[128 * 256 + 128];
    assert!(
        center[0] > 30 && center[0] > center[1] * 2,
        "front triangle: {center:?}"
    );
    assert!(baseline.iter().filter(|pixel| pixel[0] > 30).count() > 8);
    assert_eq!(translated, baseline);
    let shifted = render(Vec3::ZERO, 0.0078125);
    assert_ne!(shifted, baseline);
    assert_eq!(render(far, 0.0078125), shifted);
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn histogram_adapts_and_snaps_in_hdr_composite_without_steady_state_allocations() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu);
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let mut world = World::new();
    let camera = world
        .spawn((Camera3d::default(), super::AutoExposure3d::default()))
        .id();
    let image = RenderImage2d::allocate_handle().unwrap();
    let extent = super::Extent2d::new(16, 8).unwrap();
    let viewport = super::ViewportRect::from_extent(extent).unwrap();
    let image_packet = RenderImagePacket::new(image, extent).unwrap();
    let id = RenderViewId::try_acquire().unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut frames = 0;
    let mut render = |world: &World, luminance| {
        frames += 1;
        let mut candidate = vec![super::ExtractedView {
            id,
            camera_entity: camera,
            target: RenderTarget::Image(image),
            order: 0,
            viewport,
            mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
            load: ViewLoadOp::Clear(Color::rgb(luminance, luminance, luminance)),
        }];
        let mut views = ExtractedViews::default();
        views.replace(
            &mut candidate,
            None,
            &Default::default(),
            CapturedRenderTime::new(
                Default::default(),
                VirtualTime {
                    delta: Duration::from_millis(250),
                    elapsed: Duration::from_millis(250 * frames),
                    frame: frames,
                },
                Default::default(),
                Default::default(),
            ),
        );
        let packet = build_image_render_frame_packet(source, frames, &views, image_packet)
            .unwrap()
            .unwrap();
        let (output, report) = renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap();
        wait_for_submission(renderer.context(), report.submission);
        let pixels = read_image(renderer.context(), &output);
        (pixels[0][0], report.work)
    };
    let (dark_snap, _) = render(&world, 0.02);
    let (bright_start, _) = render(&world, 0.5);
    let mut bright_end = bright_start;
    for _ in 0..12 {
        let (pixel, _) = render(&world, 0.5);
        bright_end = pixel;
    }
    assert!(
        bright_end + 10 < bright_start,
        "{bright_start} -> {bright_end}"
    );
    let (dark_start, _) = render(&world, 0.02);
    let mut dark_end = dark_start;
    for _ in 0..12 {
        let (pixel, work) = render(&world, 0.02);
        assert_eq!(work.created_buffer_calls, 0);
        assert_eq!(work.created_texture_calls, 0);
        dark_end = pixel;
    }
    assert!(dark_end > dark_start + 10, "{dark_start} -> {dark_end}");
    world.entity_mut(camera).insert(CameraCut3d::default());
    let (dark_reset, _) = render(&world, 0.02);
    assert_eq!(dark_reset, dark_snap);
    world.entity_mut(camera).remove::<super::AutoExposure3d>();
    let (neutral, _) = render(&world, 0.02);
    assert!(neutral < dark_reset);
}
