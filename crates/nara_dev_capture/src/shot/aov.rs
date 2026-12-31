use std::sync::Arc;

use nara_dev_protocol::visual_verification::{Aov, CaptureSettings, VisualProbe};
use nara_ecs::World;
use nara_render_3d::Render3dShared;
use nara_render_core::gpu::{
    GpuContext, GraphPass, GraphTexture, PooledTextureDescriptor, PostProcessPass,
    PostProcessViewScope, RenderPassContext, WgpuRenderError, begin_color_pass, wgpu,
};
use nara_render_core::{
    Extent2d, RenderFramePacket, RenderFrameTarget, ViewDimension, graph::PassId,
};

use crate::shot::{
    readback::TextureReadback, scene_meshes::SceneMeshes, som::SomCapture, wire::CaptureSomCoverage,
};

pub const PASS: PassId = PassId("nara.shot.readback");

/// An explicit graph consumer for the final frame's shared 3D raster attachments.
/// The post-process seam requires a full color output, so its first draw copies scene color.
pub struct CapturePass {
    labels: Vec<&'static str>,
    depth: bool,
    normals: bool,
    som: Option<SomCapture>,
    pipelines: Option<CopyPipelines>,
    outputs: Vec<(RenderFrameTarget, ViewReadbacks)>,
}

#[derive(Default)]
pub struct ViewReadbacks {
    pub depth: Option<TextureReadback>,
    pub normals: Option<TextureReadback>,
    pub entity_ids: Option<TextureReadback>,
    pub som: Option<CaptureSomCoverage>,
}

impl CapturePass {
    pub fn new(settings: &CaptureSettings, meshes: Option<Arc<SceneMeshes>>) -> Option<Self> {
        let depth =
            settings.aovs.contains(&Aov::Depth) || settings.probes.contains(&VisualProbe::Zfight);
        let normals = settings.aovs.contains(&Aov::Normal);
        let som = meshes
            .filter(|_| settings.aovs.contains(&Aov::EntityId))
            .map(SomCapture::new);
        let mut labels = Vec::new();
        if depth || som.is_some() {
            labels.push(Render3dShared::DEPTH_LABEL);
        }
        if normals {
            labels.push(Render3dShared::NORMAL_LABEL);
        }
        (!labels.is_empty()).then(|| Self {
            labels,
            depth,
            normals,
            som,
            pipelines: None,
            outputs: Vec::new(),
        })
    }

    fn scratch(
        &self,
        extent: Extent2d,
        transient_saves_memory: bool,
    ) -> Vec<PooledTextureDescriptor> {
        let descriptor = |format| PooledTextureDescriptor::target(extent, format);
        let mut scratch = Vec::new();
        if self.depth {
            scratch.push(descriptor(wgpu::TextureFormat::R32Uint));
        }
        if self.normals {
            scratch.push(descriptor(wgpu::TextureFormat::Rgba8Unorm));
        }
        if self.som.is_some() {
            scratch.push(descriptor(wgpu::TextureFormat::R32Uint));
            scratch.push(
                PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    ..descriptor(wgpu::TextureFormat::Depth32Float)
                }
                .with_transient_attachment(transient_saves_memory),
            );
        }
        scratch
    }

    pub fn take(&mut self, target: RenderFrameTarget) -> Option<ViewReadbacks> {
        let index = self
            .outputs
            .iter()
            .position(|(saved, _)| *saved == target)?;
        Some(self.outputs.swap_remove(index).1)
    }

    pub fn take_mapping(&mut self) -> Vec<crate::shot::wire::CaptureSomMapping> {
        if self
            .outputs
            .iter()
            .any(|(_, view)| view.entity_ids.is_some())
            && let Some(som) = &mut self.som
        {
            return std::mem::take(&mut som.mapping);
        }
        Vec::new()
    }
}

impl PostProcessPass for CapturePass {
    fn view_scope(&self, _: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        let view = frame
            .views()
            .iter()
            .find(|view| view.dimension() == ViewDimension::ThreeD);
        PostProcessViewScope::Views(view.map(|view| view.id).into_iter().collect())
    }

    fn required_view_transients(&self) -> &[&'static str] {
        &self.labels
    }

    fn plan_with_gpu(
        &self,
        _world: &World,
        frame: &RenderFramePacket,
        extent: Extent2d,
        gpu: &GpuContext,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        if !frame
            .views()
            .iter()
            .any(|view| view.dimension() == ViewDimension::ThreeD)
        {
            return Ok(None);
        }
        Ok(Some(self.scratch(extent, gpu.transient_saves_memory())))
    }

    fn begin_frame(&mut self) {
        self.outputs.clear();
    }

    fn abort_frame(&mut self) {
        self.outputs.clear();
    }

    fn prepare_view(
        &mut self,
        world: &World,
        _: &RenderFramePacket,
        invocation: nara_render_core::gpu::PostProcessInvocation<'_>,
    ) {
        if let (Some(som), Some(&view)) = (&mut self.som, invocation.view) {
            som.prepare(world, view);
        }
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let needs_depth = self.depth || self.som.is_some();
        let pipelines = self
            .pipelines
            .get_or_insert_with(|| CopyPipelines::new(context.device, self.depth, self.normals));
        copy(
            context,
            &pipelines.color,
            0,
            graph.read(0)?.target.view,
            graph.write(0)?.target.view,
        );
        let mut write = 1;
        let mut output = ViewReadbacks::default();
        if let Some(pipeline) = &pipelines.depth {
            let source = graph.read(1)?;
            let target = graph.write(write)?;
            copy(context, pipeline, 1, source.target.view, target.target.view);
            output.depth = Some(readback(context, target)?);
            write += 1;
        }
        if let Some(pipeline) = &pipelines.normals {
            let source = graph.read(1 + usize::from(needs_depth))?;
            let target = graph.write(write)?;
            copy(context, pipeline, 0, source.target.view, target.target.view);
            output.normals = Some(readback(context, target)?);
            write += 1;
        }
        if let Some(som) = &mut self.som {
            let target = graph.write(write)?;
            let view_proj = context
                .active_view_id()
                .and_then(|id| context.view_frame_context_3d(id))
                .map(|frame| frame.view_proj);
            let coverage = som.record(
                context,
                view_proj,
                target.target.view,
                graph.write(write + 1)?.target.view,
                graph.read(1)?.target.view,
            )?;
            output.entity_ids = Some(readback(context, target)?);
            output.som = Some(coverage);
        }
        self.outputs.push((context.frame.target(), output));
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipelines = None;
        self.outputs.clear();
    }
}

fn readback(
    context: &mut RenderPassContext<'_>,
    input: GraphTexture<'_>,
) -> Result<TextureReadback, WgpuRenderError> {
    let texture = input.texture.ok_or(WgpuRenderError::InvalidTarget(
        "capture scratch texture is missing",
    ))?;
    TextureReadback::record(context.gpu_context(), context.encoder, texture)
}

struct CopyPipelines {
    color: wgpu::RenderPipeline,
    depth: Option<wgpu::RenderPipeline>,
    normals: Option<wgpu::RenderPipeline>,
}

impl CopyPipelines {
    fn new(device: &wgpu::Device, depth: bool, normals: bool) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara-shot graph readback"),
            source: wgpu::ShaderSource::Wgsl(crate::som::builtin::SHOT_READBACK.into()),
        });
        let pipeline = |entry_point, format| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("nara-shot graph readback"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_fullscreen"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry_point),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        Self {
            color: pipeline("fs_color", wgpu::TextureFormat::Rgba16Float),
            depth: depth.then(|| pipeline("fs_depth", wgpu::TextureFormat::R32Uint)),
            normals: normals.then(|| pipeline("fs_normal", wgpu::TextureFormat::Rgba8Unorm)),
        }
    }
}

fn copy(
    context: &mut RenderPassContext<'_>,
    pipeline: &wgpu::RenderPipeline,
    binding: u32,
    source: &wgpu::TextureView,
    target: &wgpu::TextureView,
) {
    let group = context
        .device
        .create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara-shot graph readback source"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry {
                binding,
                resource: wgpu::BindingResource::TextureView(source),
            }],
        });
    let mut pass = begin_color_pass(
        context,
        target,
        "nara-shot graph readback",
        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
    );
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, &group, &[]);
    pass.draw(0..3, 0..1);
    drop(pass);
    context.record_draw_calls(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_render_core::{
        ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, RenderViewId, ViewMapping3d, ViewportRect,
        build_image_render_frame_packet,
    };
    use wgpu::{TextureFormat, TextureUsages as Usage};

    fn entity_ids() -> CapturePass {
        let mut settings = CaptureSettings::default();
        settings.aovs.insert(Aov::EntityId);
        CapturePass::new(&settings, Some(Arc::new(SceneMeshes::default()))).unwrap()
    }

    fn assert_som(scratch: &[PooledTextureDescriptor], extent: Extent2d, saves: bool) {
        let [ids, depth] = scratch else {
            panic!("expected IDs and private depth")
        };
        assert_eq!(
            *ids,
            PooledTextureDescriptor::target(extent, TextureFormat::R32Uint)
        );
        assert!(ids.usage.contains(Usage::COPY_SRC));
        assert!(!ids.usage.contains(Usage::TRANSIENT_ATTACHMENT));
        assert_eq!(depth.format, TextureFormat::Depth32Float);
        assert_eq!(depth.size, ids.size);
        let mut usage = Usage::RENDER_ATTACHMENT;
        usage.set(Usage::TRANSIENT_ATTACHMENT, saves);
        assert_eq!(depth.usage, usage);
    }

    #[test]
    fn som_only_opts_private_depth_into_transient_storage() {
        let extent = Extent2d::new(32, 16).unwrap();
        let pass = entity_ids();
        for saves in [false, true] {
            assert_som(&pass.scratch(extent, saves), extent, saves);
        }
    }

    fn check_plan(backend: wgpu::Backends, saves: bool) {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = backend;
        desc.backend_options.noop.enable = backend == wgpu::Backends::NOOP;
        let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
        assert_eq!(gpu.transient_saves_memory(), saves);
        let extent = Extent2d::new(32, 16).unwrap();
        let mut world = World::new();
        let image = RenderImage2d::allocate_handle().unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            world.spawn_empty().id(),
            Default::default(),
            RenderTarget::Image(image),
            ViewportRect::from_extent(extent).unwrap(),
            ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
            0,
            Some(nara_render_core::Color::BLACK),
        ));
        let frame = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            RenderImagePacket::new(image, extent).unwrap(),
        )
        .unwrap()
        .unwrap();
        let scratch = entity_ids()
            .plan_with_gpu(&world, &frame, extent, &gpu)
            .unwrap()
            .unwrap();
        assert_som(&scratch, extent, saves);
    }

    #[test]
    fn som_plan_with_gpu_retains_backed_depth_on_noop() {
        // Standalone capture builds do not enable wgpu's optional NOOP backend.
        if wgpu::Instance::enabled_backend_features().contains(wgpu::Backends::NOOP) {
            check_plan(wgpu::Backends::NOOP, false);
        }
    }

    #[test]
    #[ignore = "requires a Metal adapter with memoryless attachments"]
    fn som_plan_with_gpu_uses_transient_depth_on_metal() {
        check_plan(wgpu::Backends::METAL, true);
    }
}
