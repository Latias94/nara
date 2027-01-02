//! One periodic Perlin-Worley field per installed world and device epoch.
use super::{GpuInitialization, shader_module, single_group_compute, texture_entry};
use crate::shader::builtin::{
    CLOUDS_NOISE_3D, CLOUDS_NOISE_3D_GENERATE_NOISE_WORKGROUP_SIZE, dispatch,
};
use nara_render_3d::{
    EffectPsoContext3d, EffectPsoOwnerId, EffectPsoPassKind, EffectPsoRecipeKey3d, EffectPsoView3d,
    PsoPrewarmOutcome, RenderFeature3dPrepare,
};
use nara_render_core::gpu::GpuEpoch;
use std::sync::Arc;

const SIZE: u32 = 64;
const LABEL: &str = "nara_world_volume_noise";
const OWNER: EffectPsoOwnerId = EffectPsoOwnerId("nara.world.volume_noise");
const ENTRIES: [&str; 2] = ["generate_noise", "generate_weather"];

#[derive(Clone)]
pub(crate) struct WorldVolumeNoise(Arc<super::CacheSlot<Option<Epoch>>>, u64);

impl Default for WorldVolumeNoise {
    fn default() -> Self {
        // Recipe IDs are local to the running renderer. Clones share an ID and cache,
        // while the persistent shader fingerprint stays independent of registration order.
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(Arc::default(), NEXT.fetch_add(2, Ordering::Relaxed))
    }
}

struct Epoch {
    id: Option<GpuEpoch>,
    device: wgpu::Device,
    shader: wgpu::ShaderModule,
    pipelines: [Option<wgpu::ComputePipeline>; 2],
    field: Option<Field>,
}

struct Field {
    view: wgpu::TextureView,
    group: wgpu::BindGroup,
    initialization: GpuInitialization,
}

pub(crate) fn noise_entry(index: usize) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: wgpu::TextureFormat::Rgba8Unorm,
            view_dimension: if index == 0 {
                wgpu::TextureViewDimension::D3
            } else {
                wgpu::TextureViewDimension::D2
            },
        },
        ..super::storage_image_layout(index as u32)
    }
}

impl Epoch {
    fn pipeline(
        &mut self,
        index: usize,
        cache: Option<&wgpu::PipelineCache>,
    ) -> &wgpu::ComputePipeline {
        self.pipelines[index].get_or_insert_with(|| {
            single_group_compute(
                &self.device,
                cache,
                &self.shader,
                ENTRIES[index],
                &[noise_entry(index)],
            )
        })
    }
}

impl WorldVolumeNoise {
    pub fn collect(&self, out: &mut Vec<EffectPsoRecipeKey3d>, weather: bool) {
        // Both compute pipelines are independent of the render target.
        for variant in 0..=u64::from(weather) {
            let key = EffectPsoRecipeKey3d {
                owner: OWNER,
                pass: EffectPsoPassKind::Compute,
                view: EffectPsoView3d {
                    color_format: wgpu::TextureFormat::Rgba8Unorm,
                    depth_format: None,
                    sample_count: 1,
                },
                variant: self.1 | variant,
            };
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }

    pub fn prewarm(
        &self,
        ctx: &EffectPsoContext3d<'_>,
        key: &EffectPsoRecipeKey3d,
    ) -> PsoPrewarmOutcome {
        if key.owner != OWNER
            || key.pass != EffectPsoPassKind::Compute
            || key.variant & !1 != self.1
        {
            return PsoPrewarmOutcome::Unsupported;
        }
        let index = (key.variant & 1) as usize;
        let mut state = self.0.checkout();
        if state
            .as_ref()
            .is_some_and(|s| s.device == *ctx.device && s.pipelines[index].is_some())
        {
            return PsoPrewarmOutcome::Resident { cache_hit: true };
        }
        if !ctx.allow_dispatch {
            return PsoPrewarmOutcome::Pending;
        }
        if nara_render_core::gpu::PipelineTarget::admit_compute(
            ctx.device,
            ENTRIES[index],
            &[&[noise_entry(index)]],
            [
                CLOUDS_NOISE_3D_GENERATE_NOISE_WORKGROUP_SIZE,
                crate::shader::builtin::CLOUDS_NOISE_3D_GENERATE_WEATHER_WORKGROUP_SIZE,
            ][index],
            0,
        )
        .is_err()
        {
            return PsoPrewarmOutcome::Unsupported;
        }
        Self::epoch(&mut state, ctx.device, None).pipeline(index, ctx.pipeline_cache);
        PsoPrewarmOutcome::Resident { cache_hit: false }
    }

    // Prewarm runs after clear_caches but has no epoch token. Adopt the real
    // token on first use. Device equality alone is scoped to a wgpu instance.
    fn epoch<'a>(
        slot: &'a mut Option<Epoch>,
        device: &wgpu::Device,
        id: Option<GpuEpoch>,
    ) -> &'a mut Epoch {
        if slot.as_ref().is_some_and(|s| {
            s.device != *device || s.id.zip(id).is_some_and(|(old, new)| old != new)
        }) {
            *slot = None;
        }
        let epoch = slot.get_or_insert_with(|| Epoch {
            id,
            device: device.clone(),
            shader: shader_module(device, LABEL, CLOUDS_NOISE_3D()),
            pipelines: [None, None],
            field: None,
        });
        epoch.id = id.or(epoch.id);
        epoch
    }

    pub fn clear(&self) {
        self.0.clear();
    }

    pub fn weather_pipeline(
        &self,
        gpu: &RenderFeature3dPrepare<'_, '_>,
    ) -> Result<wgpu::ComputePipeline, nara_render_core::gpu::WgpuRenderError> {
        nara_render_core::gpu::PipelineTarget::admit_compute(
            gpu.gpu_context(),
            ENTRIES[1],
            &[&[noise_entry(1)]],
            crate::shader::builtin::CLOUDS_NOISE_3D_GENERATE_WEATHER_WORKGROUP_SIZE,
            0,
        )?;
        Ok(Self::epoch(
            &mut self.0.checkout(),
            gpu.device(),
            Some(gpu.gpu_context().epoch()),
        )
        .pipeline(1, gpu.pipeline_cache())
        .clone())
    }

    pub fn read(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<wgpu::TextureView, nara_render_core::gpu::WgpuRenderError> {
        let mut state = self.0.checkout();
        let epoch = Self::epoch(&mut state, gpu.device(), Some(gpu.gpu_context().epoch()));
        if epoch.pipelines[0].is_none() {
            nara_render_core::gpu::PipelineTarget::admit_compute(
                gpu.gpu_context(),
                ENTRIES[0],
                &[&[noise_entry(0)]],
                CLOUDS_NOISE_3D_GENERATE_NOISE_WORKGROUP_SIZE,
                0,
            )?;
        }
        let pipeline = epoch.pipeline(0, gpu.pipeline_cache()).clone();
        let field = epoch.field.get_or_insert_with(|| {
            let view = gpu
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(LABEL),
                    size: wgpu::Extent3d {
                        width: SIZE,
                        height: SIZE,
                        depth_or_array_layers: SIZE,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D3,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::STORAGE_BINDING
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                })
                .create_view(&Default::default());
            let group = nara_render_core::gpu::GpuContext::create_bind_group(
                gpu.device(),
                &wgpu::BindGroupDescriptor {
                    label: Some(LABEL),
                    layout: &pipeline.get_bind_group_layout(0),
                    entries: &[texture_entry(0, &view)],
                },
            );
            Field {
                view,
                group,
                initialization: GpuInitialization::default(),
            }
        });
        field.initialization.run(gpu, |gpu| {
            gpu.record_scope("world.volume_noise", |gpu| {
                let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some(LABEL),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&pipeline);
                pass.set_bind_group(0, &field.group, &[]);
                let [x, y, z] = dispatch::dispatch_workgroups_3d(
                    [SIZE; 3],
                    CLOUDS_NOISE_3D_GENERATE_NOISE_WORKGROUP_SIZE,
                );
                pass.dispatch_workgroups(x, y, z);
            });
        });
        Ok(field.view.clone())
    }
}
