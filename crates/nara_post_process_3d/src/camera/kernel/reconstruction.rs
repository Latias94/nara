//! The graph owns all history textures. Only immutable pipelines and upload pages survive here.
use super::*;
use crate::camera::{TaaSettings, bounded};
use nara_render_core::{
    ImageRegion,
    gpu::{
        HistoryTransactionId, ReconstructionBinding, ReconstructionContext, ReconstructionHistory,
        ReconstructionHistoryBinding, ReconstructionMode as Mode, ReconstructionPass,
        ReconstructionRequirements, RegionUniform, RenderPassRegistry, ResolvedViewPlan,
    },
};
use std::collections::HashMap;

#[derive(Clone, Copy)]
struct Quality {
    settings: TaaSettings,
    projection: nara_core::Mat4,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniform {
    render: RegionUniform,
    display: RegionUniform,
    previous: RegionUniform,
    jitter: [f32; 4],
    exposure: [f32; 4],
    parameters: [f32; 4],
    projection: [f32; 4],
}
const SIZE: Option<wgpu::BufferSize> = wgpu::BufferSize::new(size_of::<Uniform>() as u64);
const DEPTH: wgpu::TextureFormat = wgpu::TextureFormat::R16Float;
const fn load_only(index: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        ..texture_layout_entry(index)
    }
}
pub(super) const ENTRIES: [wgpu::BindGroupLayoutEntry; 10] = [
    wgpu::BindGroupLayoutEntry {
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: SIZE,
        },
        ..RASTER_LAYOUT[0]
    },
    sampler_layout_entry(1),
    texture_layout_entry(2),
    RASTER_LAYOUT[3],
    texture_layout_entry(4),
    texture_layout_entry(5),
    load_only(6),
    texture_layout_entry(7),
    load_only(8),
    texture_layout_entry(9),
];
// Each pipeline owns its layout and its device's immutable uniform/sampler pair.
// A physical allocation can have many layer or mip views.
#[derive(Clone, Hash, PartialEq, Eq)]
struct BindingKey {
    inputs: [(Option<GpuAllocationId>, wgpu::TextureView); 8],
}
type ViewBindings<K, V> =
    HashMap<nara_render_core::gpu::TemporalViewId, nara_render_core::gpu::BindingCache<K, V>>;
struct Pipeline {
    groups: ViewBindings<BindingKey, wgpu::BindGroup>,
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
}
struct Resources {
    device: wgpu::Device,
    shader: wgpu::ShaderModule,
    sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
    uploads: wgpu::util::StagingBelt,
    pipelines: [Option<Pipeline>; 3],
}
impl Resources {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara.reconstruct"),
                source: wgpu::ShaderSource::Wgsl(crate::builtin::RECONSTRUCT().into()),
            }),
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                min_filter: wgpu::FilterMode::Linear,
                mag_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }),
            uniform: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara.reconstruct"),
                size: size_of::<Uniform>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            uploads: wgpu::util::StagingBelt::new(device.clone(), 256),
            pipelines: [None, None, None],
        }
    }
}
/// Built-in spatial and temporal reconstruction, instantiated on the device thread.
pub struct BuiltinReconstruction {
    resources: Option<Resources>,
    snapshots: HashMap<HistoryTransactionId, Quality>,
    defaults: Option<Quality>,
    #[cfg(not(target_family = "wasm"))]
    external: Option<crate::external_upscaler::ExternalSession>,
}
impl BuiltinReconstruction {
    /// Standalone users supply the reverse-Z projection for depth validation.
    pub fn new(settings: TaaSettings, projection: nara_core::Mat4) -> Self {
        Self::with_defaults(Some(Quality {
            settings,
            projection,
        }))
    }
    fn with_defaults(defaults: Option<Quality>) -> Self {
        Self {
            #[cfg(not(target_family = "wasm"))]
            external: None,
            resources: None,
            snapshots: HashMap::new(),
            defaults,
        }
    }
    pub fn install(registry: &mut RenderPassRegistry) -> Result<(), WgpuRenderError> {
        registry.register_reconstruction(Self::camera_kernel())
    }
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn install_external(
        registry: &mut RenderPassRegistry,
        session: crate::external_upscaler::ExternalSession,
    ) -> Result<(), WgpuRenderError> {
        let mut kernel = Self::camera_kernel();
        kernel.external = Some(session);
        registry.register_reconstruction(kernel)
    }
    pub(crate) fn camera_kernel() -> Self {
        Self::with_defaults(None)
    }
}
fn region(r: ImageRegion) -> Result<RegionUniform, WgpuRenderError> {
    r.try_into()
        .map_err(|_| WgpuRenderError::InvalidTarget("invalid reconstruction region"))
}
impl ReconstructionPass for BuiltinReconstruction {
    #[cfg(not(target_family = "wasm"))]
    fn supports_pipelined_execution(&self) -> bool {
        self.external.is_none()
    }
    #[cfg(not(target_family = "wasm"))]
    fn into_thread_pass(self: Box<Self>) -> Option<nara_render_core::gpu::ThreadReconstruction> {
        // Native adapters own thread-affine sessions. Only built-in resources can move.
        let Self {
            resources,
            snapshots,
            defaults,
            external: None,
        } = *self
        else {
            return None;
        };
        Some(Box::new(move || {
            Box::new(Self {
                resources,
                snapshots,
                defaults,
                external: None,
            })
        }))
    }

    fn prepare_views(
        &mut self,
        world: &nara_ecs::World,
        views: &mut dyn Iterator<Item = (&nara_render_core::ExtractedView, ResolvedViewPlan)>,
    ) {
        self.snapshots.clear();
        if self.defaults.is_some() {
            return;
        }
        for (view, plan) in views {
            // A combined world-to-clip matrix cannot recover the near plane. Seed on missing projection.
            if matches!(plan.reconstruction, Mode::BuiltinTier0 | Mode::BuiltinTier1)
                && let Some(t) = plan.transaction
                && let Some(projection) = view.mapping_3d().and_then(|m| m.view_to_clip_matrix())
            {
                let settings = world
                    .get::<TaaSettings>(view.camera_entity)
                    .copied()
                    .unwrap_or_default();
                self.snapshots.insert(
                    t.id(),
                    Quality {
                        settings,
                        projection,
                    },
                );
            }
        }
    }
    fn requirements(
        &self,
        plan: &ResolvedViewPlan,
    ) -> Result<ReconstructionRequirements, WgpuRenderError> {
        let mode = plan.reconstruction;
        #[cfg(not(target_family = "wasm"))]
        if let Mode::External(id) = mode {
            let view = plan
                .transaction
                .ok_or(WgpuRenderError::StaleSubmission)?
                .view();
            return self
                .external
                .as_ref()
                .ok_or(WgpuRenderError::DeviceUnavailable)?
                .requirements(view, id);
        }
        #[cfg(target_family = "wasm")]
        if matches!(mode, Mode::External(_)) {
            return Err(WgpuRenderError::DeviceUnavailable);
        }
        Ok(ReconstructionRequirements {
            output: HDR_SCENE_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            history: matches!(mode, Mode::BuiltinTier0 | Mode::BuiltinTier1).then_some(
                ReconstructionHistory {
                    color: HDR_SCENE_FORMAT,
                    depth: DEPTH,
                    statistics: (mode == Mode::BuiltinTier1)
                        .then_some(wgpu::TextureFormat::Rgba8Unorm),
                },
            ),
        })
    }
    #[cfg(not(target_family = "wasm"))]
    fn history_hook(&mut self) -> Option<&mut dyn nara_render_core::gpu::HistoryHook> {
        self.external
            .as_mut()
            .map(|s| s as &mut dyn nara_render_core::gpu::HistoryHook)
    }
    fn retire_views(&mut self, matches: &dyn Fn(nara_render_core::gpu::TemporalViewId) -> bool) {
        if let Some(r) = &mut self.resources {
            for pipeline in r.pipelines.iter_mut().flatten() {
                pipeline.groups.retain(|view, groups| {
                    groups.retain(|key| {
                        key.inputs
                            .iter()
                            .all(|(id, _)| id.is_none_or(|id| id.is_live()))
                    });
                    !matches(*view)
                });
            }
        }
    }
    fn abort_frame(&mut self) {
        self.snapshots.clear();
        #[cfg(not(target_family = "wasm"))]
        if let Some(session) = &self.external {
            session.abort_frame();
        }
    }
    fn clear_caches(&mut self) {
        self.resources = None;
        self.snapshots.clear();
    }
    fn record(
        &mut self,
        ctx: ReconstructionContext<'_>,
        b: ReconstructionBinding<'_>,
    ) -> Result<(), WgpuRenderError> {
        let device = ctx.device;
        let (index, entry, count) = match b.plan.reconstruction {
            #[cfg(not(target_family = "wasm"))]
            Mode::External(id) => {
                return self
                    .external
                    .as_ref()
                    .ok_or(WgpuRenderError::DeviceUnavailable)?
                    .record(ctx, b, id);
            }
            Mode::Spatial => (0, "fs_spatial", 3),
            Mode::BuiltinTier0 => (1, "fs_tier0", 9),
            Mode::BuiltinTier1 => (2, "fs_tier1", 10),
            _ => {
                return Err(WgpuRenderError::InvalidTarget(
                    "unprepared reconstruction backend",
                ));
            }
        };
        let limits = device.limits();
        let targets = index + 1;
        if limits.max_color_attachments < targets as u32
            || limits.max_color_attachment_bytes_per_sample < [8, 10, 18][index]
            || limits.max_sampled_textures_per_shader_stage < count as u32 - 2
        {
            return Err(WgpuRenderError::Capacity("reconstruction layout"));
        }
        let quality = b
            .plan
            .transaction
            .and_then(|t| self.snapshots.remove(&t.id()))
            .or(self.defaults);
        let p = quality.map_or(nara_core::Mat4::ZERO, |q| q.projection);
        let settings = quality.map_or_else(TaaSettings::default, |q| q.settings);
        let sampling = b.plan.sampling;
        let [x, y] = sampling.current.jitter_pixels.to_array();
        let [px, py] = sampling
            .previous
            .map_or([0.; 2], |s| s.jitter_pixels.to_array());
        if ![x, y, px, py].iter().all(|v| v.is_finite()) || !p.is_finite() {
            return Err(WgpuRenderError::InvalidTarget(
                "non-finite reconstruction camera",
            ));
        }
        let display = region(b.output.region)?;
        let mut uniform = Uniform {
            render: region(b.color.region)?,
            display,
            previous: display,
            jitter: [x, y, px, py],
            exposure: [1., 1., 0., 0.],
            parameters: [
                bounded(settings.blend_factor, 0., 0.99),
                bounded(settings.variance_gamma, 0., 4.),
                0.06,
                0.04,
            ],
            projection: [p.z_axis.z, p.z_axis.w, p.w_axis.z, p.w_axis.w],
        };
        let mut textures = [b.color; 8];
        let mut outputs = [b.output.target.view; 3];
        if index != 0 {
            let t = b.temporal.ok_or(WgpuRenderError::InvalidTarget(
                "missing reconstruction inputs",
            ))?;
            let ReconstructionHistoryBinding::Builtin {
                previous,
                candidate,
            } = t.history
            else {
                return Err(WgpuRenderError::InvalidTarget("missing built-in history"));
            };
            let inputs = t.inputs;
            if [inputs.motion, inputs.reactive, inputs.depth]
                .iter()
                .any(|v| v.region != b.color.region)
                || candidate.color.target.view != b.output.target.view
                || candidate.color.region != b.output.region
                || candidate.depth.region != b.output.region
                || candidate
                    .statistics
                    .is_some_and(|t| t.region != b.output.region)
                || candidate.statistics.is_some() != (index == 2)
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "inconsistent reconstruction attachments",
                ));
            }
            let exp = inputs.exposure;
            let valid = quality.is_some()
                && previous.is_some()
                && sampling.previous.is_some()
                && b.plan.reset == nara_render_core::gpu::TemporalReset::NONE
                && [exp.scene_pre_exposure, exp.previous_pre_exposure]
                    .iter()
                    .all(|e| e.is_finite() && *e > 0.);
            if valid {
                uniform.exposure = [
                    exp.scene_pre_exposure,
                    exp.previous_pre_exposure,
                    f32::from(exp.display_exposure.is_some()),
                    1.,
                ];
            }
            textures[1] = inputs.depth;
            textures[2] = inputs.motion;
            textures[3] = inputs.reactive;
            if let Some(e) = exp.display_exposure {
                textures[4] = e;
            }
            if let Some(prev) = previous {
                if prev.depth.region != prev.color.region
                    || prev.statistics.is_some() != (index == 2)
                    || prev
                        .statistics
                        .is_some_and(|s| s.region != prev.color.region)
                {
                    return Err(WgpuRenderError::InvalidTarget(
                        "inconsistent previous regions",
                    ));
                }
                uniform.previous = region(prev.color.region)?;
                textures[5] = prev.color;
                textures[6] = prev.depth;
                if let Some(stats) = prev.statistics {
                    textures[7] = stats;
                }
            }
            outputs[1] = candidate.depth.target.view;
            if let Some(stats) = candidate.statistics {
                outputs[2] = stats.target.view;
            }
        }
        if self.resources.as_ref().is_some_and(|r| r.device != *device) {
            self.resources = None;
        }
        let r = self.resources.get_or_insert_with(|| Resources::new(device));
        let pipeline = r.pipelines[index].get_or_insert_with(|| {
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(entry),
                entries: &ENTRIES[..count],
            });
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(entry),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
            let formats =
                [HDR_SCENE_FORMAT, DEPTH, wgpu::TextureFormat::Rgba8Unorm].map(|f| Some(f.into()));
            let pipeline = RasterPipeline {
                vertex: (&r.shader, "vs_main"),
                layout: Some(&pl),
                ..RasterPipeline::fullscreen(entry, &r.shader, entry, &formats[..targets])
            }
            .create(device);
            Pipeline {
                layout,
                pipeline,
                groups: Default::default(),
            }
        });
        // Encoder-ordered copies keep simultaneous views independent without a queue handle.
        r.uploads
            .write_buffer(ctx.encoder, &r.uniform, 0, SIZE.unwrap())
            .copy_from_slice(bytemuck::bytes_of(&uniform));
        r.uploads.finish_and_recall_on_submit(ctx.encoder);
        let entries = std::array::from_fn::<_, 10, _>(|i| {
            binding(
                i as u32,
                match i {
                    0 => r.uniform.as_entire_binding(),
                    1 => wgpu::BindingResource::Sampler(&r.sampler),
                    _ => wgpu::BindingResource::TextureView(textures[i - 2].target.view),
                },
            )
        });
        let key = BindingKey {
            inputs: textures.map(|t| (t.allocation_id, t.target.view.clone())),
        };
        let capacity = b.plan.transaction.map_or(1, |t| t.version_count());
        let group = pipeline
            .groups
            .entry(b.view)
            .or_default()
            .get_or_create_bounded(
                &key,
                b.plan.transaction.map_or(0, |t| t.id().serial),
                capacity,
                || {
                    nara_render_core::gpu::bind_group_with_kind(
                        device,
                        nara_render_core::gpu::BindGroupKind::PostProcess,
                        entry,
                        &pipeline.layout,
                        &entries[..count],
                    )
                },
            );
        let load =
            crate::Coverage::for_target(b.output.region.active, b.output.region.allocation).load();
        let attachments = outputs.map(|v| color_attachment(v, load, None));
        nara_render_core::gpu::encoder_group(ctx.encoder, "nara.reconstruct", |encoder| {
            let mut pass = begin_raster_pass(encoder, entry, &attachments[..targets], None);
            let [x, y, w, h] = display.active_rect;
            pass.set_scissor_rect(x, y, w, h);
            pass.set_pipeline(&pipeline.pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..3, 0..1);
        });
        Ok(())
    }
}

#[test]
fn tracked_layers_have_distinct_binding_keys() {
    use nara_render_core::gpu::{GpuAllocation, GpuContext};
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
    let texture = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 2,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: HDR_SCENE_FORMAT,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let allocation = GpuAllocation::default();
    let layer = |base_array_layer| {
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2),
            base_array_layer,
            array_layer_count: Some(1),
            ..Default::default()
        });
        BindingKey {
            inputs: std::array::from_fn(|_| (Some(allocation.id()), view.clone())),
        }
    };
    let a = layer(0);
    assert!(a == a.clone());
    assert!(a != layer(1));
}
