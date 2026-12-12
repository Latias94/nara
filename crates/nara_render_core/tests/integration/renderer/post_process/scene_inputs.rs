use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{Mat4, Vec2, Vec3, Vec4};
use nara_render_core::{
    RenderFrameSourceGeneration, ViewMapping3d, build_image_render_frame_packet,
    gpu::{
        PostProcessPass, PostProcessStage, PostProcessViewScope, ViewFrameContext3d,
        ViewTemporalContext, begin_color_pass, begin_raster_pass, depth_attachment,
        post_process::{DEPTH_LABEL, NORMAL_LABEL},
    },
    prelude::CustomPostProcess,
    shader::{PostProcessShaderAsset, WeslSource},
};

use super::*;

const EFFECT: PassId = PassId("test.post_process_scene");

fn scene_shader() -> PostProcessShaderAsset {
    PostProcessShaderAsset::from_wesl(WeslSource::new(
        "reflected_scene.post.wesl",
        include_str!("../../shaders/reflected_scene.post.wesl"),
    ))
    .unwrap()
}

#[test]
fn post_process_wesl_import_supplies_the_canonical_view_layout() {
    let shader = scene_shader();
    assert!(shader.wgsl().contains("time_seconds: f32"));
    assert!(!shader.wgsl().contains("import nara::post"));
}

struct SceneAttachments;

impl RenderViewPass for SceneAttachments {
    fn plan(&self, graph: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
        if graph.view_index() == 0 {
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(
                PassId("test.scene_color"),
                nara_render_core::gpu::ViewStepId::new("scene_color"),
                &[],
                &[color],
            );
            graph.set_scene_color(color);
        }
        for (step, label, format) in [
            (
                nara_render_core::gpu::ViewStepId::new(DEPTH_LABEL),
                DEPTH_LABEL,
                wgpu::TextureFormat::Depth32Float,
            ),
            (
                nara_render_core::gpu::ViewStepId::new(NORMAL_LABEL),
                NORMAL_LABEL,
                wgpu::TextureFormat::Rgba16Float,
            ),
        ] {
            if graph.has_shared_transient_consumer(label) {
                let descriptor = PooledTextureDescriptor::target(graph.extent(), format);
                let (texture, first) = graph.shared_transient(
                    label,
                    nara_render_core::gpu::GraphResourceKey::new("test", label),
                    descriptor,
                )?;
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
        step: nara_render_core::gpu::ViewStepId,
        pass: nara_render_core::gpu::ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let binding = if step == nara_render_core::gpu::ViewStepId::new("scene_color") {
            nara_render_core::gpu::GraphResourceKey::SCENE_COLOR
        } else {
            nara_render_core::gpu::GraphResourceKey::new(
                "test",
                if step == nara_render_core::gpu::ViewStepId::new(DEPTH_LABEL) {
                    DEPTH_LABEL
                } else {
                    NORMAL_LABEL
                },
            )
        };
        let target = pass.write(binding)?.target;
        if step == nara_render_core::gpu::ViewStepId::new("scene_color") {
            begin_color_pass(
                context.encoder,
                target.view,
                "test.scene_color",
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            );
            return Ok(());
        }
        let offset = 0.125 * view.order as f32;
        if step == nara_render_core::gpu::ViewStepId::new(DEPTH_LABEL) {
            context.publish_view_frame_context_3d(
                view.id,
                ViewFrameContext3d {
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
                        reset_geometry: true,
                        reset_lighting: true,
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
    let mut app = App::new();
    app.add_plugins(AssetPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(HdrSettings::linear());
    let effect = CustomPostProcess::from_shader(world, scene_shader()).unwrap();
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
    assert_eq!(
        effect.view_scope(world, &packet),
        PostProcessViewScope::Views(ids)
    );
    let passes = renderer.passes_mut();
    passes
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            SceneAttachments,
        )
        .unwrap();
    passes
        .register_post_process(EFFECT, PostProcessStage::AfterView, effect)
        .unwrap();
    let (output, report) = renderer
        .render_to_image(world, &RenderInput::capture(world, packet))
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
