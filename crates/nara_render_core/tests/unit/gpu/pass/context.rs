use nara_core::{Mat4, Vec2, Vec3, Vec4};
use nara_ecs::Entity;

use super::*;
use crate::{
    Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderTarget, ViewLoadOp, ViewMapping3d,
    ViewportRect, build_image_render_frame_packet,
};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn view_3d_metadata_is_isolated_by_view_and_cleared_between_submissions() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let extent = Extent2d::new(4, 4).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let packet = RenderImagePacket::new(image, extent).unwrap();
    let first = RenderViewId::try_acquire().unwrap();
    let second = first.subview(0);
    let missing = RenderViewId::try_acquire().unwrap();
    let mut views = ExtractedViews::default();
    for id in [first, second] {
        views.push(ExtractedView {
            id,
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::Image(image),
            order: 0,
            viewport,
            mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
            load: if id == first {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::Load
            },
        });
    }
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let frame = build_image_render_frame_packet(source, 1, &views, packet)
        .unwrap()
        .unwrap();
    let next = build_image_render_frame_packet(source, 2, &views, packet)
        .unwrap()
        .unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let texture = create_sampled_texture(
        gpu.device(),
        "metadata test",
        wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        },
        format,
    );
    let target = RenderTargetView {
        view: &texture.create_view(&Default::default()),
        extent,
        format,
    };
    let mut resources = GpuFrameResources::new(&gpu);
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    let mut work = WgpuNativeWorkStats::default();
    let metadata = ViewFrameContext3d {
        view_proj: Mat4::IDENTITY,
        inv_view_proj: Mat4::IDENTITY,
        projection: Mat4::IDENTITY,
        jitter_pixels: Vec2::ZERO,
        previous_jitter_pixels: Vec2::ZERO,
        view_to_prev_clip: Mat4::IDENTITY,
        camera_position: Vec3::X,
        viewport,
        attachment_extent: extent,
        scene_color_bounds: Vec4::new(0.125, 0.125, 0.875, 0.875),
        sun_direction: Vec3::NEG_Y,
        sun_radiance: nara_core::LinearRgb::WHITE,
        ambient_color: nara_core::LinearRgb::BLACK,
        sky_horizon: nara_core::LinearRgb::BLACK,
        sky_zenith: nara_core::LinearRgb::BLACK,
        fog_color: nara_core::LinearRgb::BLACK,
        fog_params: Vec4::ZERO,
        fog_mode: 0,
        temporal: ViewTemporalContext {
            prev_world_to_clip: Mat4::IDENTITY,
            prev_relative_world_to_clip: Mat4::IDENTITY,
            prev_origin: Vec3::X,
            prev_forward: Vec3::NEG_Z,
            world_origin_offset: [0.0; 3],
            time_seconds: 0.0,
            delta_seconds: 0.0,
            frame_index: 0,
            reset_geometry: true,
            reset_lighting: true,
            target: RenderTarget::Image(image),
            submission_sequence: 1,
        },
    };
    let other = ViewFrameContext3d {
        camera_position: Vec3::Y,
        ..metadata
    };
    resources.begin_frame(gpu.epoch());
    {
        let mut context = RenderPassContext::new(
            &gpu,
            &mut encoder,
            target,
            &frame,
            &mut work,
            &mut resources,
        );
        context.publish_view_frame_context_3d(first, metadata);
        assert!(context.view_frame_context_3d(second).is_none());
        context.publish_view_frame_context_3d(second, other);
        assert_eq!(context.view_frame_context_3d(first), Some(&metadata));
        assert_eq!(context.view_frame_context_3d(second), Some(&other));
        assert!(context.view_frame_context_3d(missing).is_none());
    }
    resources.begin_frame(gpu.epoch());
    let mut context =
        RenderPassContext::new(&gpu, &mut encoder, target, &next, &mut work, &mut resources);
    assert!(context.view_frame_context_3d(first).is_none());
    assert!(context.view_frame_context_3d(second).is_none());
    context.publish_view_frame_context_3d(first, other);
    assert_eq!(context.view_frame_context_3d(first), Some(&other));
}
