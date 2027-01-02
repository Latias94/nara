//! Pooled, ordered fullscreen stages for a camera-scoped post-process pass.

use std::collections::HashMap;

use nara_render_core::{
    Extent2d,
    gpu::{
        GpuAllocationId, GpuContext, GpuEpoch, GraphPass, GraphTexture, PipelineTarget,
        PooledTextureDescriptor, RasterPipeline, RenderPassContext, ResidencyBindGroupCache,
        WgpuRenderError, begin_color_pass, bind_group, binding, post_process::HDR_SCENE_FORMAT,
        sampler_layout_entry,
    },
};
use wgpu::{TextureFormat, TextureSampleType};

use crate::uniform_pages::UniformPages;

const MAX_TEXTURES: usize = 16; // WebGPU Core sampled textures per stage.

/// Keep the physical view and its lifetime token together through graph and history selection.
#[derive(Clone, Copy)]
pub(crate) struct TextureBinding<'a> {
    pub(crate) view: &'a wgpu::TextureView,
    residency: Option<GpuAllocationId>,
}

impl<'a> TextureBinding<'a> {
    pub(crate) fn new(view: &'a wgpu::TextureView, residency: Option<GpuAllocationId>) -> Self {
        Self {
            view,
            residency: residency.filter(|&id| id != GpuAllocationId::UNTRACKED),
        }
    }
}

impl<'a> From<GraphTexture<'a>> for TextureBinding<'a> {
    fn from(texture: GraphTexture<'a>) -> Self {
        Self::new(texture.target.view, texture.allocation_id)
    }
}

// Each cache belongs to one layout with a fixed sampler and uniform binding range.
// Dynamic offsets and the destination format do not affect that binding.
pub(crate) type TextureBindings =
    ResidencyBindGroupCache<(GpuAllocationId, Vec<Option<wgpu::TextureView>>)>;

pub(crate) fn texture_group(
    cache: &mut TextureBindings,
    uniform: GpuAllocationId,
    textures: &[TextureBinding<'_>],
    create: impl FnOnce() -> wgpu::BindGroup,
) -> wgpu::BindGroup {
    if uniform == GpuAllocationId::UNTRACKED {
        return create();
    }
    let mut views = [const { None }; MAX_TEXTURES];
    for (slot, texture) in views.iter_mut().zip(textures) {
        *slot = Some(texture.view.clone());
    }
    let tokens = std::iter::once(Some(uniform)).chain(textures.iter().map(|t| t.residency));
    cache.get_or_create_borrowed(&uniform, &views[..textures.len()], tokens, create)
}

/// A viewport-local intermediate. Half resolution rounds odd dimensions up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MultiPassScratchSpec {
    pub half_resolution: bool,
    /// One of `Rgba16Float`, `Rg16Float` or `R8Unorm`.
    pub format: TextureFormat,
}

impl MultiPassScratchSpec {
    pub fn descriptor(self, extent: Extent2d) -> PooledTextureDescriptor {
        let extent = if self.half_resolution {
            Extent2d {
                width: extent.width.div_ceil(2),
                height: extent.height.div_ceil(2),
            }
        } else {
            extent
        };
        PooledTextureDescriptor::target(extent, self.format)
    }
}

/// A texture bound to one fullscreen stage.
#[derive(Clone, Copy, Debug)]
pub enum MultiPassInput {
    /// The post-process graph's read index and the texture's shader sample type.
    GraphRead(usize, TextureSampleType),
    /// A filterable optional input. The shader must ignore the scene binding when absent.
    OptionalColor(usize),
    /// A previously written intermediate. Scratch textures are filterable floats.
    Scratch(usize),
}

/// A fullscreen draw. Group 0 contains a fragment uniform at binding 0, a filtering
/// sampler at binding 1 and the ordered input textures beginning at binding 2.
#[derive(Clone, Copy, Debug)]
pub struct MultiPassStage {
    pub fragment_entry: &'static str,
    pub inputs: &'static [MultiPassInput],
    /// Index of the scratch output, or `None` to composite into the camera output.
    pub output: Option<usize>,
}

impl MultiPassStage {
    pub(super) fn layout_entries(self, uniform_size: u64) -> Vec<wgpu::BindGroupLayoutEntry> {
        let visibility = wgpu::ShaderStages::FRAGMENT;
        let mut entries = vec![
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(uniform_size),
                },
                count: None,
            },
            sampler_layout_entry(1),
        ];
        entries.extend(self.inputs.iter().enumerate().map(|(index, input)| {
            let sample_type = match *input {
                MultiPassInput::GraphRead(_, sample_type) => sample_type,
                MultiPassInput::OptionalColor(_) | MultiPassInput::Scratch(_) => {
                    TextureSampleType::Float { filterable: true }
                }
            };
            wgpu::BindGroupLayoutEntry {
                binding: 2 + index as u32,
                visibility,
                ty: wgpu::BindingType::Texture {
                    sample_type,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }
        }));
        entries
    }
}

/// Records a chain inside one `PostProcessPass` invocation. Use [`Self::plan`] in
/// `plan_view_with_gpu` with the selected viewport's extent and forward `begin_frame`,
/// `abort_frame` and `clear_caches`. The WGSL module provides a fullscreen `vs_main` and one fragment
/// entry per stage. Intermediate fragment positions are viewport-local. The final stage
/// uses the active viewport's scissor and raster coordinates on the full attachment.
pub struct MultiPassEffect {
    label: &'static str,
    shader: &'static str,
    uniform_size: u64,
    scratch: &'static [MultiPassScratchSpec],
    stages: Vec<StageLayout>,
    gpu: Option<EffectGpu>,
    uniforms: UniformPages,
}

struct StageLayout {
    stage: MultiPassStage,
    entries: Vec<wgpu::BindGroupLayoutEntry>,
}

impl StageLayout {
    fn admit(&self, format: TextureFormat, gpu: &GpuContext) -> Result<(), WgpuRenderError> {
        PipelineTarget::Raster {
            colors: &[format],
            samples: 1,
            depth: None,
            vertex_buffers: 0,
        }
        .admit(gpu, self.stage.fragment_entry, &[&self.entries])
    }
}

impl MultiPassEffect {
    /// Validates the ordered scratch dependencies and WebGPU Core binding counts.
    /// `uniform_size` is the size of the shared WGSL uniform, including padding.
    pub fn new(
        label: &'static str,
        shader: &'static str,
        uniform_size: u64,
        scratch: &'static [MultiPassScratchSpec],
        stages: &'static [MultiPassStage],
    ) -> Result<Self, WgpuRenderError> {
        let invalid = |reason| WgpuRenderError::InvalidTarget(reason);
        if uniform_size == 0 || uniform_size > 65_536 || !uniform_size.is_multiple_of(4) {
            return Err(invalid("invalid multi-pass uniform size"));
        }
        if !matches!(stages.last(), Some(stage) if stage.output.is_none()) {
            return Err(invalid(
                "multi-pass effect must end with a camera output stage",
            ));
        }
        if scratch.iter().any(|spec| {
            !matches!(
                spec.format,
                TextureFormat::Rgba16Float | TextureFormat::Rg16Float | TextureFormat::R8Unorm
            )
        }) {
            return Err(invalid("unsupported multi-pass scratch format"));
        }
        let mut written = vec![false; scratch.len()];
        for (index, stage) in stages.iter().enumerate() {
            if stage.inputs.len() > MAX_TEXTURES {
                return Err(invalid(
                    "multi-pass stage exceeds WebGPU Core sampled texture limit",
                ));
            }
            for input in stage.inputs {
                if let MultiPassInput::Scratch(slot) = *input
                    && written.get(slot) != Some(&true)
                {
                    return Err(invalid("multi-pass stage reads unwritten scratch"));
                }
            }
            if let Some(slot) = stage.output {
                let ready = written
                    .get_mut(slot)
                    .filter(|ready| !**ready)
                    .ok_or_else(|| invalid("multi-pass scratch must have exactly one writer"))?;
                *ready = true;
            } else if index + 1 != stages.len() {
                return Err(invalid(
                    "only the final multi-pass stage can write camera output",
                ));
            }
        }
        if written.contains(&false) {
            return Err(invalid("multi-pass effect declares unwritten scratch"));
        }
        Ok(Self {
            label,
            shader,
            uniform_size,
            scratch,
            stages: stages
                .iter()
                .map(|&stage| StageLayout {
                    stage,
                    entries: stage.layout_entries(uniform_size),
                })
                .collect(),
            gpu: None,
            uniforms: UniformPages::EMPTY,
        })
    }

    /// Produces the camera-local graph descriptors in write order, after the scene output.
    pub fn plan(&self, extent: Extent2d) -> Vec<PooledTextureDescriptor> {
        self.scratch
            .iter()
            .map(|spec| spec.descriptor(extent))
            .collect()
    }

    /// The stock stylized passes sample linear HDR scene color and intermediate targets.
    pub(super) fn supports(&self, output: PooledTextureDescriptor, gpu: &GpuContext) -> bool {
        output.format == HDR_SCENE_FORMAT
            && output.sample_count == 1
            && output
                .usage
                .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
            && self.uniform_size <= gpu.device().limits().max_uniform_buffer_binding_size
            && self.stages.iter().all(|layout| {
                let format = layout
                    .stage
                    .output
                    .map_or(output.format, |slot| self.scratch[slot].format);
                let caps = gpu.format_features(format);
                caps.allowed_usages.contains(
                    wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
                ) && caps
                    .flags
                    .contains(wgpu::TextureFormatFeatureFlags::FILTERABLE)
                    && layout.admit(format, gpu).is_ok()
            })
    }

    pub fn begin_frame(&mut self) {
        self.uniforms.reset();
        if let Some(gpu) = &mut self.gpu {
            for stage in &mut gpu.stages {
                stage.bindings.begin_frame();
            }
        }
    }

    pub fn abort_frame(&mut self) {
        self.uniforms.reset();
        if let Some(gpu) = &mut self.gpu {
            for stage in &mut gpu.stages {
                stage.bindings.clear();
            }
        }
    }

    pub fn clear_caches(&mut self) {
        self.gpu = None;
        self.uniforms = UniformPages::EMPTY;
    }

    /// Uploads one uniform for this invocation and encodes the ordered fullscreen draws.
    pub fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        uniform: &[u8],
    ) -> Result<(), WgpuRenderError> {
        if uniform.len() as u64 != self.uniform_size {
            return Err(WgpuRenderError::InvalidTarget(
                "wrong multi-pass uniform size",
            ));
        }
        context
            .active_view_id()
            .ok_or(WgpuRenderError::InvalidTarget("missing active effect view"))?;
        let viewport = context
            .active_viewport()
            .ok_or(WgpuRenderError::InvalidTarget(
                "multi-pass effect requires an active view",
            ))?;
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.epoch != context.epoch)
        {
            self.clear_caches();
        }
        let device = context.device;
        if self.uniform_size > device.limits().max_uniform_buffer_binding_size {
            return Err(WgpuRenderError::Capacity("multi-pass uniform binding size"));
        }
        let label = self.label;
        for (i, layout) in self.stages.iter().enumerate() {
            let format = graph
                .write(layout.stage.output.map_or(0, |slot| 1 + slot))?
                .target
                .format;
            if self
                .gpu
                .as_ref()
                .is_none_or(|gpu| !gpu.stages[i].pipelines.contains_key(&format))
            {
                layout.admit(format, context.gpu_context())?;
            }
        }
        let gpu = self.gpu.get_or_insert_with(|| {
            EffectGpu::new(
                device,
                context.epoch,
                label,
                self.shader,
                self.uniform_size,
                &self.stages,
            )
        });
        let slice = self.uniforms.upload(context, label, gpu.stride, uniform)?;
        for (layout, native) in self.stages.iter().zip(&mut gpu.stages) {
            let stage = layout.stage;
            let output = graph.write(stage.output.map_or(0, |slot| 1 + slot))?.target;
            if let Some(slot) = stage.output {
                let expected = self.scratch[slot].descriptor(viewport.extent());
                if output.extent.width != expected.size.width
                    || output.extent.height != expected.size.height
                    || output.format != expected.format
                {
                    return Err(WgpuRenderError::InvalidTarget(
                        "multi-pass scratch differs from active viewport",
                    ));
                }
            }
            let mut textures = [TextureBinding::new(output.view, None); MAX_TEXTURES];
            for (slot, input) in textures.iter_mut().zip(stage.inputs) {
                *slot = match *input {
                    MultiPassInput::GraphRead(index, _) => graph.read(index),
                    MultiPassInput::OptionalColor(index) => {
                        graph.read(if graph.has_read(index) { index } else { 0 })
                    }
                    MultiPassInput::Scratch(slot) => graph.write(1 + slot),
                }?
                .into();
            }
            let pipeline_cache = context.pipeline_cache();
            let pipeline = native.pipelines.entry(output.format).or_insert_with(|| {
                RasterPipeline {
                    vertex: (&gpu.shader, "vs_main"),
                    layout: Some(&native.pipeline_layout),
                    cache: pipeline_cache,
                    ..RasterPipeline::fullscreen(
                        label,
                        &gpu.shader,
                        stage.fragment_entry,
                        &[Some(output.format.into())],
                    )
                }
                .create(device)
            });
            let group = texture_group(
                &mut native.bindings,
                slice.id,
                &textures[..stage.inputs.len()],
                || {
                    let entries = std::array::from_fn::<_, { MAX_TEXTURES + 2 }, _>(|i| {
                        use wgpu::BindingResource::{Buffer, Sampler, TextureView};
                        binding(
                            i as u32,
                            match i {
                                0 => Buffer(wgpu::BufferBinding {
                                    buffer: slice.buffer,
                                    offset: 0,
                                    size: wgpu::BufferSize::new(self.uniform_size),
                                }),
                                1 => Sampler(&gpu.sampler),
                                _ => TextureView(textures[i - 2].view),
                            },
                        )
                    });
                    context.record_post_process_bind_group_creation();
                    bind_group(
                        device,
                        label,
                        &native.layout,
                        &entries[..stage.inputs.len() + 2],
                    )
                },
            );
            let coverage = if stage.output.is_some() {
                crate::Coverage::Full
            } else {
                crate::Coverage::for_target(viewport, output.extent)
            };
            let mut pass = begin_color_pass(context, output.view, label, coverage.load());
            if stage.output.is_none() {
                nara_render_core::gpu::set_viewport(&mut pass, viewport);
            }
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &group, &[slice.dynamic_offset]);
            pass.draw(0..3, 0..1);
            drop(pass);
            context.record_draw_calls(1);
        }
        Ok(())
    }
}

struct StageGpu {
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    pipelines: HashMap<TextureFormat, wgpu::RenderPipeline>,
    bindings: TextureBindings,
}

struct EffectGpu {
    epoch: GpuEpoch,
    stride: u64,
    shader: wgpu::ShaderModule,
    sampler: wgpu::Sampler,
    stages: Vec<StageGpu>,
}

impl EffectGpu {
    fn new(
        device: &wgpu::Device,
        epoch: GpuEpoch,
        label: &'static str,
        shader: &'static str,
        uniform_size: u64,
        stages: &[StageLayout],
    ) -> Self {
        Self {
            epoch,
            stride: UniformPages::aligned_stride(device, uniform_size),
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(shader.into()),
            }),
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(label),
                min_filter: wgpu::FilterMode::Linear,
                mag_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }),
            stages: stages
                .iter()
                .map(|stage| {
                    let layout =
                        device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                            label: Some(label),
                            entries: &stage.entries,
                        });
                    let pipeline_layout =
                        device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                            label: Some(label),
                            bind_group_layouts: &[Some(&layout)],
                            immediate_size: 0,
                        });
                    StageGpu {
                        layout,
                        pipeline_layout,
                        pipelines: HashMap::new(),
                        bindings: TextureBindings::default(),
                    }
                })
                .collect(),
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn record_rejects_uniform_size_exceeding_device_binding_limit() {
    use nara_render_core::{
        Color, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderLayerMask, RenderTarget, ViewMapping3d, ViewPipelineId,
        ViewportRect, build_image_render_frame_packet,
        gpu::{
            PostProcessPass, PostProcessStage, RenderInput, RenderViewPass, Renderer, ViewGraph,
            ViewPassResources, ViewStepId,
        },
        graph::PassId,
    };
    use std::cell::RefCell;
    use std::rc::Rc;

    const STAGES: &[MultiPassStage] = &[MultiPassStage {
        fragment_entry: "fs_main",
        inputs: &[MultiPassInput::GraphRead(
            0,
            TextureSampleType::Float { filterable: true },
        )],
        output: None,
    }];

    struct NoopViewPass;

    impl RenderViewPass for NoopViewPass {
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            _: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(PassId("test.view"), ViewStepId::new("view"), &[], &[color]);
            graph.set_scene_color(color);
            Ok(())
        }

        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: &ExtractedView,
            _: ViewStepId,
            _: ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    struct OversizedPass {
        effect: MultiPassEffect,
        result: Rc<RefCell<Option<Result<(), WgpuRenderError>>>>,
    }

    impl PostProcessPass for OversizedPass {
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            graph: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            let uniform = vec![0u8; self.effect.uniform_size as usize];
            let res = self.effect.record(context, graph, &uniform);
            assert!(
                self.effect.gpu.is_none(),
                "EffectGpu must not be created when uniform_size exceeds device binding limit"
            );
            *self.result.borrow_mut() = Some(res);
            Ok(())
        }
    }

    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    desc.backend_options.noop.limits = Some(wgpu::Limits {
        max_uniform_buffer_binding_size: 16_384,
        ..wgpu::Limits::downlevel_defaults()
    });
    let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
    assert_eq!(
        gpu.device().limits().max_uniform_buffer_binding_size,
        16_384
    );

    let effect = MultiPassEffect::new("oversized", "", 32_768, &[], STAGES).unwrap();
    let result = Rc::new(RefCell::new(None));
    let mut renderer = Renderer::new(gpu);
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, NoopViewPass)
        .unwrap();
    renderer
        .passes_mut()
        .register_pipeline_post_process(
            ViewPipelineId::RENDER_3D,
            PassId("test.oversized_multipass"),
            PostProcessStage::AfterView,
            OversizedPass {
                effect,
                result: Rc::clone(&result),
            },
        )
        .unwrap();

    let mut world = nara_ecs::World::new();
    let extent = Extent2d::new(16, 16).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        nara_render_core::RenderViewId::try_acquire().unwrap(),
        world.spawn_empty().id(),
        RenderLayerMask::ALL,
        RenderTarget::Image(image.image()),
        ViewportRect::from_extent(extent).unwrap(),
        ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
        0,
        Some(Color::BLACK),
    ));
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let packet = build_image_render_frame_packet(source, 1, &views, image)
        .unwrap()
        .unwrap();
    let input = RenderInput::capture(&world, packet);
    renderer.render_to_image(&world, &input).unwrap();

    assert!(matches!(
        result.borrow().as_ref(),
        Some(Err(WgpuRenderError::Capacity(
            "multi-pass uniform binding size"
        )))
    ));
}
