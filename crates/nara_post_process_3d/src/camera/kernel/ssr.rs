#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::{
    PipelineTarget, ResidencyBindGroupCache, bind_group, binding, ray_tracing::scene_layout_entries,
};
use nara_render_core::{
    Extent2d,
    gpu::{
        RenderPassContext, WgpuRenderError, create_compute_pipeline, ray_tracing::RtSceneSnapshot,
    },
};

use super::{CameraDraw, CameraTexture, RASTER_LAYOUT, TextureBindings};

pub(super) struct SsrKernel {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    bindings: TextureBindings,
    #[cfg(not(target_family = "wasm"))]
    hardware: Option<Hardware>,
}

#[cfg(not(target_family = "wasm"))]
struct Hardware {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    scenes: ResidencyBindGroupCache<(wgpu::Buffer, Vec<()>)>,
}

pub(super) fn ssr_layout_entries() -> [wgpu::BindGroupLayoutEntry; 9] {
    let mut entries = [RASTER_LAYOUT[0]; 9];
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

#[cfg(not(target_family = "wasm"))]
impl Hardware {
    fn new(context: &RenderPassContext<'_>, inputs: &wgpu::BindGroupLayout) -> Self {
        let layout = context
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("nara_ssr_rt_scene"),
                entries: &scene_layout_entries(),
            });
        let pipeline = pipeline(
            context.device,
            context.pipeline_cache(),
            "nara_ssr_rt",
            crate::builtin::SSR_RT(),
            &[Some(inputs), Some(&layout)],
        );
        // Keep the active TLAS slot warm across steady frames while expiring it once idle.
        Self {
            pipeline,
            layout,
            scenes: ResidencyBindGroupCache::new(1, 1),
        }
    }

    fn group(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &RtSceneSnapshot,
    ) -> wgpu::BindGroup {
        // Each builder slot pairs its TLAS with a unique metadata buffer. Keep no Arc or Weak
        // to the snapshot, so the builder can recover exclusive access after submission.
        self.scenes
            .get_or_create_borrowed(&scene.meta_buffer, &[], [], || {
                context.record_post_process_bind_group_creation();
                bind_group(
                    context.device,
                    "nara_ssr_rt_scene",
                    &self.layout,
                    &[
                        binding(0, scene.tlas.as_binding()),
                        binding(1, scene.meta_buffer.as_entire_binding()),
                    ],
                )
            })
    }
}

impl SsrKernel {
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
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
        Self {
            pipeline,
            layout,
            bindings: TextureBindings::default(),
            #[cfg(not(target_family = "wasm"))]
            hardware: None,
        }
    }

    pub(super) fn begin_planning(&mut self) {
        #[cfg(not(target_family = "wasm"))]
        if let Some(hardware) = &mut self.hardware {
            hardware.scenes.begin_frame();
        }
    }

    pub(super) fn begin_frame(&mut self) {
        self.bindings.begin_frame();
    }

    pub(super) fn abort_frame(&mut self) {
        self.bindings.clear();
        #[cfg(not(target_family = "wasm"))]
        if let Some(hardware) = &mut self.hardware {
            hardware.scenes.clear();
        }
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
                hardware.scenes.clear();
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
        let hardware = self
            .hardware
            .get_or_insert_with(|| Hardware::new(context, &self.layout));
        let group = hardware.group(context, scene);
        (&hardware.pipeline, rt_workgroup, Some(group))
    }
}

impl CameraDraw<'_> {
    /// Returns whether this dispatch actually used inline ray queries.
    pub(in crate::camera) fn dispatch_ssr(
        &mut self,
        context: &mut RenderPassContext<'_>,
        extent: Extent2d,
        scene: Option<&RtSceneSnapshot>,
        textures: [CameraTexture<'_>; 7],
    ) -> Result<bool, WgpuRenderError> {
        let device = &mut *self.device;
        let ssr = device
            .ssr
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget("missing SSR compute kernel"))?;
        let group = self.uniform.group(
            context,
            &mut ssr.bindings,
            "nara_ssr",
            &ssr.layout,
            &device.sampler,
            &textures,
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
        let [x, y, _] = workgroup;
        context.insert_debug_marker("3d.ssr.trace");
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
        Ok(scene_group.is_some())
    }
}
