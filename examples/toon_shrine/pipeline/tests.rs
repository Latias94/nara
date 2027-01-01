use super::*;
use nara::{
    core::{ViewMapping3d, camera::rh::proj::directx},
    render_core::{
        ExtractedViews, PostProcessMode, RenderFrameSourceGeneration, RenderFrameTarget,
        RenderImage2d, RenderImagePacket, ViewPipelineId, build_image_render_frame_packet,
    },
    render_wgpu::{
        GraphPass, PostProcessPass, RasterPipeline, RenderInput, RenderReport, Renderer,
        begin_color_pass, bind_group, binding, readback_rgba8,
    },
};

const EXTENT: Extent2d = Extent2d {
    width: 32,
    height: 32,
};
const CLEAR: ViewLoadOp = ViewLoadOp::ClearViewport(Color::BLACK);

fn full() -> ViewportRect {
    ViewportRect::from_extent(EXTENT).unwrap()
}

fn right() -> ViewportRect {
    ViewportRect::new(16, 0, 16, 32).unwrap()
}

#[test]
fn sky_and_auxiliary_loads_follow_view_coverage() {
    let color = Color::rgba(0.8, 0.4, 0.2, 0.5);
    let clear = wgpu::LoadOp::Clear(premultiplied_clear_color(color));
    for (op, rect, sky, preserve) in [
        (ViewLoadOp::Clear(color), right(), clear, false),
        (ViewLoadOp::ClearViewport(color), full(), clear, false),
        (
            ViewLoadOp::ClearViewport(color),
            right(),
            wgpu::LoadOp::Load,
            true,
        ),
        (ViewLoadOp::Load, right(), wgpu::LoadOp::Load, true),
        (ViewLoadOp::Load, full(), wgpu::LoadOp::Load, false),
    ] {
        let loads = view_loads(op, rect, EXTENT);
        assert_eq!(loads.sky, sky);
        assert_eq!(loads.preserve_aux, preserve);
    }
}

fn renderer() -> Renderer {
    let mut renderer = Renderer::new(OffscreenRunner::request_gpu(None, None).unwrap());
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, ToonShrinePipeline::default())
        .unwrap();
    renderer
}

struct Frame {
    target: RenderFrameTarget,
    report: RenderReport,
    pixels: Vec<u8>,
}

fn render(
    renderer: &mut Renderer,
    mode: PostProcessMode,
    cameras: &[(ViewportRect, ViewLoadOp)],
) -> Frame {
    let mut world = World::new();
    world.insert_resource(ToonSettings {
        shadows_enabled: false,
        ..Default::default()
    });
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
        GlobalTransform::default(),
        ToonMaterial::matte(Color::WHITE),
    ));
    world.spawn((PointLight::default(), GlobalTransform::default()));
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), EXTENT)
        .unwrap()
        .with_post_process_mode(mode);
    let mapping = ViewMapping3d::from_camera(
        Mat4::from_translation(3.0 * Vec3::Z),
        directx::orthographic(-1., 1., -1., 1., 30., 0.1),
    )
    .unwrap();
    let mut views = ExtractedViews::default();
    for (order, &(viewport, load)) in cameras.iter().enumerate() {
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: world.spawn_empty().id(),
            target: RenderTarget::Image(image.image()),
            order: order as i32,
            viewport,
            mapping: mapping.into(),
            load,
        });
    }
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let target = packet.target();
    let (output, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    let pixels = readback_rgba8(renderer.context(), output.native_texture().unwrap()).unwrap();
    Frame {
        target,
        report,
        pixels,
    }
}

#[test]
fn full_viewport_clear_has_no_scene_producer() {
    let frame = render(
        &mut renderer(),
        PostProcessMode::Inherit,
        &[(full(), CLEAR)],
    );
    let graph = frame.report.graph_inspection(frame.target).unwrap();
    let sky = graph
        .passes
        .iter()
        .find(|p| p.name == "toon.sky_dome")
        .unwrap();
    assert!(sky.reads.is_empty());
}

#[test]
fn partial_viewport_clear_reads_the_seeded_scene() {
    let frame = render(
        &mut renderer(),
        PostProcessMode::Inherit,
        &[(right(), CLEAR)],
    );
    let graph = frame.report.graph_inspection(frame.target).unwrap();
    assert!(
        graph.edges.iter().any(
            |edge| graph.passes[edge.from].name == "nara.view.layer_clear"
                && graph.passes[edge.to].name == "toon.sky_dome"
        ),
        "{}",
        graph.to_summary_text()
    );
}

#[test]
fn target_clear_preserves_premultiplied_color_outside_the_viewport() {
    let op = ViewLoadOp::Clear(Color::rgba(1., 0., 0., 0.5));
    let frame = render(&mut renderer(), PostProcessMode::Disabled, &[(right(), op)]);
    // Linear half-red is stored as sRGB, alpha stays linear.
    for row in frame.pixels.chunks_exact(32 * 4) {
        for pixel in row[..16 * 4].chunks_exact(4) {
            assert!(matches!(pixel, [187..=188, 0, 0, 127..=128]), "{pixel:?}");
        }
    }
}

// Encode coverage from the target's final depth and normal versions into red and green.
struct SharedProbe;

impl SharedProbe {
    const SHADER: &str = r#"
            @group(0) @binding(0) var depth: texture_depth_2d;
            @group(0) @binding(1) var normals: texture_2d<f32>;
            @vertex fn vs_fullscreen(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                let p = array(vec2f(-1,-3), vec2f(-1,1), vec2f(3,1));
                return vec4f(p[i], 0, 1);
            }
            @fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                let p = vec2i(pos.xy);
                return vec4f(select(0., 1., textureLoad(depth, p, 0) > 0.), textureLoad(normals, p, 0).a, 0., 1.);
            }
        "#;
}

impl PostProcessPass for SharedProbe {
    fn required_view_transients(&self) -> &[&'static str] {
        &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL]
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        assert_eq!(pass.read_view_indices(1), &[0, 1]);
        assert_eq!(pass.read_view_indices(2), &[0, 1]);
        let output = pass.write(0)?.target;
        let shader = context
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("test.shared"),
                source: wgpu::ShaderSource::Wgsl(Self::SHADER.into()),
            });
        let pipeline = RasterPipeline::fullscreen(
            "test.shared",
            &shader,
            "fs_main",
            &[Some(output.format.into())],
        )
        .create(context.device);
        let group = bind_group(
            context.device,
            "test.shared",
            &pipeline.get_bind_group_layout(0),
            &[
                binding(
                    0,
                    wgpu::BindingResource::TextureView(pass.read(1)?.target.view),
                ),
                binding(
                    1,
                    wgpu::BindingResource::TextureView(pass.read(2)?.target.view),
                ),
            ],
        );
        let mut draw = begin_color_pass(
            context,
            output.view,
            "test.shared",
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        draw.set_pipeline(&pipeline);
        draw.set_bind_group(0, &group, &[]);
        draw.draw(0..3, 0..1);
        Ok(())
    }
}

#[test]
fn dual_viewports_preserve_shared_depth_and_normals_outside_the_second_view() {
    let mut renderer = renderer();
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.shared"),
            PostProcessStage::AfterToneMapping,
            SharedProbe,
        )
        .unwrap();
    let frame = render(
        &mut renderer,
        PostProcessMode::Inherit,
        &[(full(), CLEAR), (right(), CLEAR)],
    );
    let graph = frame.report.graph_inspection(frame.target).unwrap();
    let indices = |name| {
        graph
            .passes
            .iter()
            .enumerate()
            .filter_map(|(i, pass)| (pass.name == name).then_some(i))
            .collect::<Vec<_>>()
    };
    let cel = indices("toon.cel_main");
    let hull = indices("toon.inverted_hull");
    let sky = indices("toon.sky_dome");
    let probe = indices("test.shared")[0];
    assert_eq!(sky.len(), 2);
    assert!(graph.passes[sky[0]].reads.is_empty());
    assert_eq!(graph.passes[sky[1]].reads.len(), 1);
    for (from, to, label) in [
        (hull[0], cel[1], Render3dShared::DEPTH_LABEL),
        (cel[0], cel[1], Render3dShared::NORMAL_LABEL),
        (hull[1], probe, Render3dShared::DEPTH_LABEL),
        (cel[1], probe, Render3dShared::NORMAL_LABEL),
    ] {
        assert!(
            graph
                .edges
                .iter()
                .any(|e| e.from == from && e.to == to && graph.resources[e.resource].name == label),
            "{from} -> {to} via {label}\n{}",
            graph.to_summary_text()
        );
    }
    // The first cube covers x=8..24. The second viewport begins at 16 and draws at 20..28.
    for (x, coverage) in [(12, 255), (17, 0), (25, 255)] {
        let offset = (16 * 32 + x) * 4;
        assert_eq!(&frame.pixels[offset..offset + 2], &[coverage; 2], "x={x}");
    }
}

#[test]
fn device_migration_drops_gpu_handles_but_keeps_the_captured_frame() {
    let mut renderer = renderer();
    let first = renderer.context().clone();
    let second = OffscreenRunner::request_gpu(None, None).unwrap();
    assert_ne!(first.epoch(), second.epoch());
    render(&mut renderer, PostProcessMode::Inherit, &[(full(), CLEAR)]);
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<ToonShrinePipeline>(ViewPipelineId::RENDER_3D)
        .unwrap();
    assert_eq!(pass.last_epoch, Some(first.epoch()));
    pass.prepare_device(&first);
    assert!(pass.cache.is_some() && pass.meshes.is_some() && pass.prepared_view.is_some());
    assert_eq!(pass.frame_meshes.len(), 1);
    pass.prepare_device(&second);
    assert_eq!(pass.last_epoch, Some(second.epoch()));
    assert!(pass.cache.is_none() && pass.meshes.is_none() && pass.prepared_view.is_none());
    assert!(pass.frame_meshes.is_empty());
    pass.scene_groups.retain(|_| panic!("stale scene binding"));
    pass.shadow_groups
        .retain(|_| panic!("stale shadow binding"));
    assert_eq!(pass.draws.len(), 1);
    assert_eq!(pass.records.len(), 1);
    assert_eq!(pass.point_lights.len(), 1);
    assert_eq!(pass.cuts.len(), 1);
}
