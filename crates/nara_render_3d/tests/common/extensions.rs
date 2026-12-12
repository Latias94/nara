use std::sync::Arc;

use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MaterialAlphaMode, MeshAsset, MeshAttributes,
    ShadingModel3d,
};
use nara_core::{Color, Mat4, Quat, Vec2, Vec3};
use nara_ecs::{Entity, Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameBuilder,
    RenderFramePacket, RenderFramePacketError, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, GraphPass, PostProcessPass, PostProcessStage, RenderInput, RenderPassContext,
        RenderReport, Renderer, WgpuRenderError, begin_color_pass,
        post_process::{HdrSettings, SelectionOutline},
    },
    graph::PassId,
};
use nara_scene::spatial::{Transform3d, propagate_spatial_3d, register_spatial_3d};

use nara_render_3d::{
    BaseColorRenderImage, Camera3d, CameraShading3d, Gpu3dPass, Mesh3d, MsaaSamples, Outline3d,
    Projection3d, Render3dShared, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage,
    StandardMaterial, vfx::Billboard3d,
};

use self::common::{ImageReadback, wait_for_submission};

const SAMPLE_MODES: [MsaaSamples; 2] = [MsaaSamples::Off, MsaaSamples::X4];
const ORTHOGRAPHIC: Projection3d = Projection3d::Orthographic {
    viewport_height: 2.0,
    near: 0.0,
    far: 8.0,
};

fn request_gpu() -> GpuContext {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let adapter = gpu.adapter().get_info();
    println!(
        "3D extension readback on {:?} ({})",
        adapter.backend, adapter.name
    );
    gpu
}

fn renderer(gpu: &GpuContext, pass: Gpu3dPass) -> Renderer {
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    renderer
}

fn scene_world() -> World {
    let mut world = World::new();
    world.insert_resource(HdrSettings::default());
    world
}

fn image_target(width: u32, height: u32) -> RenderImagePacket {
    RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(width, height).unwrap(),
    )
    .unwrap()
}

fn full_view(image: RenderImagePacket, camera: Entity, pose: Mat4) -> ExtractedView {
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        RenderTarget::Image(image.image()),
        viewport,
        ORTHOGRAPHIC.view_mapping(pose, viewport).unwrap(),
        0,
        Some(Color::BLACK),
    )
}

fn single_target(
    image: RenderImagePacket,
    views: impl IntoIterator<Item = ExtractedView>,
) -> RenderFramePacket {
    let mut extracted = ExtractedViews::default();
    for view in views {
        extracted.push(view);
    }
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &extracted,
        image,
    )
    .unwrap()
    .unwrap()
}

fn unlit(base_color: Color, alpha_mode: MaterialAlphaMode) -> StandardMaterial {
    StandardMaterial(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color,
            alpha_mode,
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        })
        .unwrap(),
    ))
}

fn quad(half: Vec2) -> Mesh3d {
    let positions = [
        -half,
        Vec2::new(half.x, -half.y),
        half,
        Vec2::new(-half.x, half.y),
    ];
    Mesh3d(Arc::new(
        MeshAsset::new(
            positions.map(|position| position.extend(0.0)).to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                tex_coords_0: Some(vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO]),
                ..Default::default()
            },
        )
        .unwrap(),
    ))
}

fn propagate_scene(world: &mut World) {
    register_spatial_3d(world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial_3d);
    schedule.run(world);
}

fn spawn_quad(
    world: &mut World,
    half: Vec2,
    translation: Vec3,
    material: StandardMaterial,
) -> Entity {
    world
        .spawn((
            quad(half),
            Transform3d::from_translation(translation),
            material,
        ))
        .id()
}

#[track_caller]
fn assert_allocation_free(report: &RenderReport) {
    assert_eq!(report.work.created_buffer_calls, 0);
    assert_eq!(report.work.created_texture_calls, 0);
}

fn raster_pixel(pixels: &[[u8; 4]], extent: Extent2d, x: u32, y: u32) -> [u8; 4] {
    pixels[(y * extent.width + x) as usize]
}

#[track_caller]
fn assert_srgb(actual: [u8; 4], linear: Vec3, tolerance: u8) {
    let expected = linear.to_array().map(|value| {
        let srgb = if value <= 0.0031308 {
            12.92 * value
        } else {
            1.055 * value.powf(1.0 / 2.4) - 0.055
        };
        (srgb * 255.0).round() as u8
    });
    assert!(
        actual
            .into_iter()
            .zip(expected)
            .all(|(a, b)| a.abs_diff(b) <= tolerance)
            && actual[3] == 255,
        "got {actual:?}, expected {expected:?} with opaque alpha"
    );
}

#[derive(Default)]
struct SharedProbe {
    pipeline: Option<wgpu::RenderPipeline>,
    only_target: Option<RenderTarget>,
    outline_mask: bool,
}

fn register_probe(renderer: &mut Renderer) {
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.3d_shared_probe"),
            PostProcessStage::BeforeToneMapping,
            SharedProbe::default(),
        )
        .unwrap();
}

impl PostProcessPass for SharedProbe {
    fn required_view_transients(&self) -> &[&'static str] {
        if self.outline_mask {
            &[Render3dShared::DEPTH_LABEL, Outline3d::MASK_LABEL]
        } else {
            &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL]
        }
    }

    fn plan(
        &self,
        _: &World,
        frame: &RenderFramePacket,
        _: Extent2d,
        _: &wgpu::Device,
    ) -> Result<Option<Vec<nara_render_core::gpu::PooledTextureDescriptor>>, WgpuRenderError> {
        Ok(self
            .only_target
            .is_none_or(|target| target == frame.logical_target())
            .then(Vec::new))
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let depth = graph.read(1)?.target;
        let auxiliary = graph.read(2)?.target;
        let (format, source) = if self.outline_mask {
            (wgpu::TextureFormat::Rgba8Unorm, DEPTH_AND_OUTLINE_PROBE)
        } else {
            (wgpu::TextureFormat::Rgba16Float, SHARED_PROBE)
        };
        assert_eq!(depth.format, wgpu::TextureFormat::Depth32Float);
        assert_eq!(auxiliary.format, format);
        for texture in [depth.view.texture(), auxiliary.view.texture()] {
            assert_eq!(texture.sample_count(), 1);
            assert!(
                texture
                    .usage()
                    .contains(wgpu::TextureUsages::TEXTURE_BINDING)
            );
        }
        let pipeline = self.pipeline.get_or_insert_with(|| {
            pipeline(context.device, source, context.target.format, 1, None, &[])
        });
        let bind_group = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("test.3d_shared_probe"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(depth.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(auxiliary.view),
                    },
                ],
            });
        let mut pass = begin_color_pass(
            context.encoder,
            graph.write(0)?.target.view,
            "test.3d_shared_probe",
            wgpu::LoadOp::Clear(wgpu::Color::BLACK),
        );
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

const SHARED_PROBE: &str = r"
    @group(0) @binding(0) var depth: texture_depth_2d;
    @group(0) @binding(1) var normals: texture_2d<f32>;
    @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
        return vec4f(vec2f(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0, 0.0, 1.0);
    }
    @fragment fn fs(@builtin(position) position: vec4f) -> @location(0) vec4f {
        let pixel = vec2i(position.xy);
        let n = textureLoad(normals, pixel, 0);
        if n.w != 0.0 && n.w != 1.0 { return vec4f(1.0, 0.0, 1.0, 1.0); }
        if pixel.y % 2 == 0 { return vec4f(textureLoad(depth, pixel, 0), n.w, 0.0, 1.0); }
        return vec4f((n.xyz * 0.5 + 0.5) * n.w, 1.0);
    }
";

struct FeatureQuad {
    stage: RenderFeature3dStage,
    vertices: [[f32; 6]; 6],
    pipeline: Option<(wgpu::TextureFormat, u32, wgpu::RenderPipeline)>,
    buffer: Option<wgpu::Buffer>,
}

impl FeatureQuad {
    fn new(stage: RenderFeature3dStage, [left, bottom, right, top]: [f32; 4], depth: f32, color: Vec3) -> Self {
        let vertices = [
            (left, bottom),
            (right, bottom),
            (right, top),
            (left, bottom),
            (right, top),
            (left, top),
        ]
        .map(|(x, y)| [x, y, depth, color.x, color.y, color.z]);
        Self {
            stage,
            vertices,
            pipeline: None,
            buffer: None,
        }
    }
}

impl RenderFeature3d for FeatureQuad {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor::new(self.stage)
    }

    fn prepare(
        &mut self,
        _frame: &nara_render_3d::ViewFrameContext3d,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        assert_eq!(view.camera_position, Vec3::ZERO);
        assert_eq!(view.viewport, view.view.viewport);
        assert_eq!(view.color_format, wgpu::TextureFormat::Rgba16Float);
        assert_eq!(view.depth_format, wgpu::TextureFormat::Depth32Float);
        assert!((view.view_proj * view.inv_view_proj).abs_diff_eq(Mat4::IDENTITY, 1e-5));
        if self.pipeline.as_ref().is_none_or(|(format, samples, _)| {
            (*format, *samples) != (view.color_format, view.sample_count)
        }) {
            self.pipeline = Some((
                view.color_format,
                view.sample_count,
                pipeline(
                    gpu.device(),
                    FEATURE_QUAD,
                    view.color_format,
                    view.sample_count,
                    Some(view.depth_format),
                    &[Some(wgpu::VertexBufferLayout {
                        array_stride: size_of::<[f32; 6]>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x3],
                    })],
                ),
            ));
        }
        self.buffer = Some(gpu.upload_buffer(
            "test.feature_quad",
            wgpu::BufferUsages::VERTEX,
            bytemuck::cast_slice(&self.vertices),
        )?);
        Ok(())
    }

    fn draw(
        &mut self,
        _frame: &nara_render_3d::ViewFrameContext3d,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        pass.set_pipeline(&self.pipeline.as_ref().unwrap().2);
        pass.set_vertex_buffer(0, self.buffer.take().unwrap().slice(..));
        pass.draw(0..6, 0..1);
        Ok(())
    }
}

const FEATURE_QUAD: &str = r"
    struct Vertex { @builtin(position) position: vec4f, @location(0) color: vec3f }
    @vertex fn vs(@location(0) position: vec3f, @location(1) color: vec3f) -> Vertex {
        return Vertex(vec4f(position, 1.0), color);
    }
    @fragment fn fs(vertex: Vertex) -> @location(0) vec4f { return vec4f(vertex.color, 1.0); }
";

fn pipeline(
    device: &wgpu::Device,
    source: &str,
    format: wgpu::TextureFormat,
    samples: u32,
    depth: Option<wgpu::TextureFormat>,
    buffers: &[Option<wgpu::VertexBufferLayout<'_>>],
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers,
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: depth.map(|format| wgpu::DepthStencilState {
            format,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Greater),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: samples,
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    })
}

const DEPTH_AND_OUTLINE_PROBE: &str = r"
    @group(0) @binding(0) var depth: texture_depth_2d;
    @group(0) @binding(1) var outline: texture_2d<f32>;
    @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
        return vec4f(vec2f(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0, 0.0, 1.0);
    }
    @fragment fn fs(@builtin(position) position: vec4f) -> @location(0) vec4f {
        let pixel = vec2i(position.xy);
        return vec4f(textureLoad(depth, pixel, 0), textureLoad(outline, pixel, 0).a, 0.0, 1.0);
    }
";
