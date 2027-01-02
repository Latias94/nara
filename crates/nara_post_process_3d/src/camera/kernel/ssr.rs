use std::collections::HashMap;

#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::{PipelineTarget, ray_tracing::scene_layout_entries};
use nara_render_core::{
    Extent2d, RenderTarget, RenderViewId, ViewportRect,
    gpu::{
        DepthPyramid, GpuAllocation, GpuAllocationId, HizPipelines, RenderPassContext,
        WgpuRenderError, create_compute_pipeline, ray_tracing::RtSceneSnapshot,
    },
};

use super::{CameraDraw, CameraTexture, RASTER_LAYOUT, TextureBindings};

const HIZ_IDLE_FRAMES: u64 = 4;

struct SsrHizView {
    pyramid: DepthPyramid,
    residency: GpuAllocation,
    origin_buf: wgpu::Buffer,
    origin: Option<[u32; 2]>,
    last_used: u64,
}

pub(super) struct SsrKernel {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    bindings: TextureBindings,
    hiz_pipelines: Option<HizPipelines>,
    hiz_views: HashMap<(RenderTarget, RenderViewId), SsrHizView>,
    fallback_hiz: wgpu::TextureView,
    frame_seq: u64,
    #[cfg(not(target_family = "wasm"))]
    hardware: Option<nara_render_3d::RtTracePipeline>,
}

pub(super) fn ssr_layout_entries() -> [wgpu::BindGroupLayoutEntry; 10] {
    let mut entries = [RASTER_LAYOUT[0]; 10];
    for (slot, entry) in entries.iter_mut().zip(RASTER_LAYOUT) {
        *slot = wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::COMPUTE,
            ..entry
        };
    }
    entries[8] = wgpu::BindGroupLayoutEntry {
        binding: 8,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: wgpu::TextureFormat::Rgba16Float,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    };
    entries[9] = wgpu::BindGroupLayoutEntry {
        binding: 9,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    entries
}

fn pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    label: &str,
    source: &str,
    layouts: &[Option<&wgpu::BindGroupLayout>],
) -> wgpu::ComputePipeline {
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: layouts,
        immediate_size: 0,
    });
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    create_compute_pipeline(
        device,
        &wgpu::ComputePipelineDescriptor {
            label: Some(label),
            module: &module,
            layout: Some(&pipeline_layout),
            entry_point: Some("cs_ssr"),
            compilation_options: Default::default(),
            cache,
        },
    )
}

impl SsrKernel {
    pub(super) fn new(context: &mut RenderPassContext<'_>) -> Self {
        let device = context.device;
        let cache = context.pipeline_cache();
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_ssr_layout"),
            entries: &ssr_layout_entries(),
        });
        let pipeline = pipeline(
            device,
            cache,
            "nara_ssr",
            crate::builtin::SSR(),
            &[Some(&layout)],
        );
        let fallback_extent = wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        };
        let fallback_texture = context.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_ssr_hiz_fallback"),
            size: fallback_extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        context.uploads().write_texture(
            fallback_texture.as_image_copy(),
            bytemuck::bytes_of(&0.0_f32),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            fallback_extent,
        );
        let fallback_hiz = fallback_texture.create_view(&Default::default());
        Self {
            pipeline,
            layout,
            bindings: TextureBindings::default(),
            hiz_pipelines: None,
            hiz_views: HashMap::new(),
            fallback_hiz,
            frame_seq: 0,
            #[cfg(not(target_family = "wasm"))]
            hardware: None,
        }
    }

    pub(super) fn begin_planning(&mut self) {
        #[cfg(not(target_family = "wasm"))]
        if let Some(hardware) = &mut self.hardware {
            hardware.begin_frame();
        }
    }

    pub(super) fn begin_frame(&mut self) {
        self.frame_seq = self.frame_seq.saturating_add(1);
        let now = self.frame_seq;
        self.hiz_views
            .retain(|_, view| now.saturating_sub(view.last_used) <= HIZ_IDLE_FRAMES);
        for view in self.hiz_views.values_mut() {
            view.pyramid.prune_seeds();
        }
        self.bindings.begin_frame();
    }

    pub(super) fn abort_frame(&mut self) {
        self.bindings.clear();
        for view in self.hiz_views.values_mut() {
            view.pyramid.prune_seeds();
        }
        #[cfg(not(target_family = "wasm"))]
        if let Some(hardware) = &mut self.hardware {
            hardware.clear();
        }
    }

    fn prepare_hiz(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view_id: RenderViewId,
        viewport: ViewportRect,
        allocation: Extent2d,
        depth: (&wgpu::TextureView, Option<GpuAllocationId>),
    ) -> (wgpu::TextureView, Option<GpuAllocationId>) {
        let active = viewport.extent();
        let gpu = context.gpu_context();
        let supported = active.width > 0
            && active.height > 0
            && (active.width > 1 || active.height > 1)
            && gpu.device().limits().max_storage_textures_per_shader_stage >= 1
            && gpu
                .format_features(wgpu::TextureFormat::R32Float)
                .allowed_usages
                .contains(DepthPyramid::USAGE);
        if !supported {
            return (self.fallback_hiz.clone(), None);
        }
        let allocation = Extent2d {
            width: allocation.width.max(active.width),
            height: allocation.height.max(active.height),
        };
        let pipelines = self
            .hiz_pipelines
            .get_or_insert_with(|| HizPipelines::new(context.device, context.pipeline_cache()));
        let key = (context.frame.logical_target(), view_id);
        let now = self.frame_seq;
        let entry = self.hiz_views.entry(key).or_insert_with(|| SsrHizView {
            pyramid: DepthPyramid::new(context, pipelines, allocation),
            residency: GpuAllocation::default(),
            origin_buf: context.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_ssr_hiz_origin"),
                size: 16,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            origin: None,
            last_used: now,
        });
        if entry.pyramid.extent != allocation {
            entry.pyramid = DepthPyramid::new(context, pipelines, allocation);
            entry.residency = GpuAllocation::default();
        }
        entry.last_used = now;
        let origin = [viewport.physical_x, viewport.physical_y];
        if entry.origin != Some(origin) {
            let padded = [origin[0], origin[1], 0u32, 0u32];
            context.write_buffer(&entry.origin_buf, 0, bytemuck::bytes_of(&padded));
            entry.origin = Some(origin);
        }
        context.record_scope("3d.ssr.hiz", |context| {
            entry
                .pyramid
                .record_nearest(context, pipelines, depth, &entry.origin_buf, active);
        });
        (entry.pyramid.view.clone(), Some(entry.residency.id()))
    }

    #[cfg(not(target_family = "wasm"))]
    fn select(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: Option<&RtSceneSnapshot>,
    ) -> (&wgpu::ComputePipeline, [u32; 3], Option<wgpu::BindGroup>) {
        let portable = crate::builtin::SSR_CS_SSR_WORKGROUP_SIZE;
        let Some(scene) = scene.filter(|scene| {
            scene.epoch == context.epoch
                && scene.instance_count > 0
                && context.gpu_context().supports_inline_ray_query()
        }) else {
            if let Some(hardware) = &mut self.hardware {
                hardware.clear();
            }
            return (&self.pipeline, portable, None);
        };
        let rt_workgroup = crate::builtin::SSR_RT_CS_SSR_WORKGROUP_SIZE;
        if self.hardware.is_none()
            && PipelineTarget::admit_compute(
                context.gpu_context(),
                "nara_ssr_rt",
                &[&ssr_layout_entries(), &scene_layout_entries()],
                rt_workgroup,
                16,
            )
            .is_err()
        {
            return (&self.pipeline, portable, None);
        }
        let hardware = self.hardware.get_or_insert_with(|| {
            nara_render_3d::RtTracePipeline::new(
                context.device,
                "nara_ssr_rt_scene",
                true,
                |layout| {
                    pipeline(
                        context.device,
                        context.pipeline_cache(),
                        "nara_ssr_rt",
                        crate::builtin::SSR_RT(),
                        &[Some(&self.layout), Some(layout)],
                    )
                },
            )
        });
        let (group, created) = hardware.group(context.device, scene);
        if created {
            context.record_post_process_bind_group_creation();
        }
        (&hardware.pipeline, rt_workgroup, Some(group))
    }
}

impl CameraDraw<'_> {
    /// Returns whether this dispatch actually used inline ray queries.
    pub(in crate::camera) fn dispatch_ssr(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view_id: RenderViewId,
        (viewport, hiz_allocation): (ViewportRect, Extent2d),
        depth_source: (&wgpu::TextureView, Option<GpuAllocationId>),
        scene: Option<&RtSceneSnapshot>,
        textures: [CameraTexture<'_>; 7],
    ) -> Result<bool, WgpuRenderError> {
        let device = &mut *self.device;
        let ssr = device
            .ssr
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget("missing SSR compute kernel"))?;
        let (hiz_view, hiz_residency) =
            ssr.prepare_hiz(context, view_id, viewport, hiz_allocation, depth_source);
        let all_textures = [
            textures[0],
            textures[1],
            textures[2],
            textures[3],
            textures[4],
            textures[5],
            textures[6],
            CameraTexture::new(&hiz_view, hiz_residency),
        ];
        let group = self.uniform.group(
            context,
            &mut ssr.bindings,
            "nara_ssr",
            &ssr.layout,
            &device.sampler,
            &all_textures,
        );
        #[cfg(not(target_family = "wasm"))]
        let (pipeline, workgroup, scene_group) = ssr.select(context, scene);
        #[cfg(target_family = "wasm")]
        let (pipeline, workgroup, scene_group) = {
            let _ = scene;
            (
                &ssr.pipeline,
                crate::builtin::SSR_CS_SSR_WORKGROUP_SIZE,
                None::<wgpu::BindGroup>,
            )
        };
        let extent = viewport.extent();
        let [x, y, _] = workgroup;
        context.record_scope("3d.ssr.trace", |context| {
            let mut pass = context.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_ssr"),
                timestamp_writes: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &group, &[self.uniform.dynamic_offset]);
            if let Some(scene) = &scene_group {
                pass.set_bind_group(1, scene, &[]);
            }
            pass.dispatch_workgroups(extent.width.div_ceil(x), extent.height.div_ceil(y), 1);
        });
        Ok(scene_group.is_some())
    }
}
