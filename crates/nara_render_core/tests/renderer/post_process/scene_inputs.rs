use nara_asset::{Assets, allocate_anonymous_handle};
use nara_core::{Mat4, Vec2, Vec3, Vec4};
use nara_render_core::{
    RenderFrameSourceGeneration, ViewMapping3d, build_image_render_frame_packet,
    gpu::{
        PostProcessPass, PostProcessStage, PostProcessViewScope, View3dMetadata,
        ViewTemporalContext, begin_color_pass, begin_raster_pass, depth_attachment,
        post_process::{DEPTH_LABEL, NORMAL_LABEL, VELOCITY_LABEL},
    },
    prelude::CustomPostProcess,
    shader::PostProcessShaderAsset,
};

use super::*;

const EFFECT: PassId = PassId("test.post_process_scene");

#[test]
fn post_process_declares_each_texture_once_in_binding_order() {
    let shader = allocate_anonymous_handle().unwrap();
    let effect = CustomPostProcess::new(shader);
    assert!(effect.required_view_transients().is_empty());
    let effect = effect
        .with_view_uniform()
        .with_velocity()
        .with_normals()
        .with_depth()
        .with_normals();
    assert_eq!(
        effect.required_view_transients(),
        &[DEPTH_LABEL, NORMAL_LABEL, VELOCITY_LABEL]
    );
    assert_eq!(
        CustomPostProcess::new(shader)
            .with_velocity()
            .required_view_transients(),
        &[VELOCITY_LABEL]
    );
}

struct SceneAttachments;

impl RenderViewPass for SceneAttachments {
    fn plan(&self, graph: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
        if graph.view_index() == 0 {
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(PassId("test.scene_color"), 2, &[], &[color]);
            graph.set_scene_color(color);
        }
        for (step, label, format) in [
            (0, DEPTH_LABEL, wgpu::TextureFormat::Depth32Float),
            (1, NORMAL_LABEL, wgpu::TextureFormat::Rgba16Float),
        ] {
            if graph.has_shared_transient_consumer(label) {
                let descriptor = PooledTextureDescriptor::target(graph.extent(), format);
                let (texture, first) = graph.shared_transient(label, descriptor)?;
                let texture = if first {
                    texture
                } else {
                    graph.next_version(texture)
                };
                graph.add_pass(PassId(label), step, &[], &[texture]);
            }
        }
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: u8,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let target = pass.write(0)?.target;
        if step == 2 {
            begin_color_pass(
                context.encoder,
                target.view,
                "test.scene_color",
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            );
            return Ok(());
        }
        let offset = 0.125 * view.order as f32;
        if step == 0 {
            context.publish_view_3d_metadata(
                view.id,
                View3dMetadata {
                    view_proj: Mat4::from_translation(Vec3::NEG_Z * 0.125),
                    inv_view_proj: Mat4::from_translation(Vec3::Z * 0.125),
                    projection: Mat4::IDENTITY,
                    jitter_pixels: Vec2::ZERO,
                    camera_position: Vec3::X * offset,
                    viewport: view.viewport,
                    attachment_extent: target.extent,
                    scene_color_bounds: Vec4::ZERO,
                    sun_direction: Vec3::NEG_Y,
                    sun_radiance: Vec3::ONE,
                    ambient_color: Vec3::ZERO,
                    sky_horizon: Vec3::ZERO,
                    sky_zenith: Vec3::ZERO,
                    fog_color: Vec3::ZERO,
                    fog_params: Vec4::ZERO,
                    fog_mode: 0,
                    temporal: ViewTemporalContext {
                        prev_world_to_clip: Mat4::IDENTITY,
                        prev_relative_world_to_clip: Mat4::IDENTITY,
                        prev_origin: Vec3::ZERO,
                        prev_forward: Vec3::NEG_Z,
                        world_origin_offset: [0.0; 3],
                        time_seconds: 0.125 + offset,
                        delta_seconds: 0.0,
                        frame_index: 0,
                        history_reset: true,
                        target: view.target,
                        submission_sequence: 1,
                    },
                },
            );
            begin_raster_pass(
                context.encoder,
                DEPTH_LABEL,
                &[],
                Some(depth_attachment(
                    target.view,
                    Some(wgpu::LoadOp::Clear(0.125 + offset)),
                    wgpu::StoreOp::Store,
                )),
            );
        } else {
            begin_color_pass(
                context.encoder,
                target.view,
                NORMAL_LABEL,
                wgpu::LoadOp::Clear(wgpu::Color {
                    g: f64::from(0.25 + offset),
                    ..wgpu::Color::BLACK
                }),
            );
        }
        Ok(())
    }
}

#[test]
#[ignore = "requires a native Vulkan WGPU adapter"]
fn custom_post_process_binds_3d_depth_normals_and_distinct_view_uniforms() {
    let mut renderer = vulkan_renderer();
    let mut world = World::new();
    world.insert_resource(HdrSettings::linear());
    let handle = allocate_anonymous_handle().unwrap();
    world.init_resource::<Assets<PostProcessShaderAsset>>();
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(
            handle,
            PostProcessShaderAsset::from_wgsl(include_str!(
                "../../shaders/post_process_scene.wesl"
            ))
            .unwrap(),
        );
    let extent = Extent2d::new(48, 16).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut views = ExtractedViews::default();
    let mut ids = Vec::new();
    for index in 0..3 {
        let id = RenderViewId::try_acquire().unwrap();
        let viewport = ViewportRect::new(index * 16, 0, 16, 16).unwrap();
        let mapping = if index < 2 {
            ids.push(id);
            ViewMapping3d::new(Mat4::IDENTITY).unwrap().into()
        } else {
            ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into()
        };
        views.push(ExtractedView {
            id,
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::Image(image.image()),
            order: index as i32,
            viewport,
            mapping,
            load: ViewLoadOp::ClearViewport(Color::BLACK),
        });
    }
    let packet = build_image_render_frame_packet(source, 1, &views, image)
        .unwrap()
        .unwrap();
    let effect = CustomPostProcess::new(handle)
        .with_normals()
        .with_view_uniform()
        .with_depth();
    assert_eq!(
        effect.view_scope(&world, &packet),
        PostProcessViewScope::Views(ids)
    );
    let passes = renderer.passes_mut();
    passes
        .register_view_pass(ViewDimension::ThreeD, SceneAttachments)
        .unwrap();
    passes
        .register_post_process(EFFECT, PostProcessStage::AfterView, effect)
        .unwrap();
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    assert!(
        report
            .pass_ids(RenderFrameTarget::Image(image))
            .contains(&EFFECT)
    );
    let context = renderer.context();
    let pixels = read(
        context.device(),
        context.queue(),
        output.native_texture().unwrap(),
        extent,
    );
    for (index, pixel) in pixels.iter().enumerate() {
        let expected = match (index % extent.width as usize) / 16 {
            0 => [137, 137, 137, 255],
            1 => [188, 165, 165, 255],
            _ => [0, 0, 0, 255],
        };
        assert!(
            pixel
                .iter()
                .zip(expected)
                .all(|(actual, expected)| actual.abs_diff(expected) <= 1),
            "pixel {index}: {pixel:?}, expected {expected:?}"
        );
    }
    write_readback_proof("custom-post-process-3d-scene.png", extent, &[&pixels]);
}
