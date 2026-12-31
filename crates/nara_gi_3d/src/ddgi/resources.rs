use bytemuck::Zeroable;
use nara_ecs::Entity;
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::{
    RenderPresentationStamp,
    gpu::{
        GpuAllocationId, bind_group, buffer_binding, dispatch_compute, sampler_binding,
        texture_binding,
    },
};

use super::{RESOLVE, Resolve, UPDATE, Update, influences::Influences};

pub(super) type TextureBinding<'a> = (&'a wgpu::TextureView, Option<GpuAllocationId>);

pub(super) struct ViewGpu {
    pub(super) camera: Entity,
    pub(super) stamp: RenderPresentationStamp,
    uniforms: wgpu::Buffer,
    resolve_groups: Groups,
    pub(super) probes: Option<ProbeUpdateGpu>,
}
pub(super) struct ProbeUpdateGpu {
    influences: wgpu::Buffer,
    last_influences: Influences,
    uniforms: wgpu::Buffer,
    stride: u64,
    update_groups: [Groups; 2],
}

impl ViewGpu {
    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        camera: Entity,
        stamp: RenderPresentationStamp,
    ) -> Result<Self, nara_render_core::gpu::WgpuRenderError> {
        let epoch = gpu.epoch;
        let uniforms = gpu
            .uploads()
            .create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some("nara_ddgi_view_uniforms"),
                    size: size_of::<Resolve>() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
                None,
            )?
            .get(epoch)?
            .clone();
        Ok(Self {
            camera,
            stamp,
            uniforms,
            resolve_groups: Groups::default(),
            probes: None,
        })
    }
    pub(super) fn prune_bindings(&mut self) {
        self.resolve_groups.prune();
        if let Some(probes) = &mut self.probes {
            for groups in &mut probes.update_groups {
                groups.prune();
            }
        }
    }
}
impl ProbeUpdateGpu {
    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<Self, nara_render_core::gpu::WgpuRenderError> {
        let epoch = gpu.epoch;
        let stride = (size_of::<Update>() as u64).next_multiple_of(u64::from(
            gpu.device().limits().min_uniform_buffer_offset_alignment,
        ));
        let uniforms = gpu
            .uploads()
            .create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some(UPDATE),
                    size: stride * 2,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
                None,
            )?
            .get(epoch)?
            .clone();
        let influences = gpu
            .uploads()
            .create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some("nara_ddgi_dirty_regions_and_emissive_proxies"),
                    size: size_of::<Influences>() as u64,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
                None,
            )?
            .get(epoch)?
            .clone();
        Ok(Self {
            influences,
            last_influences: Influences::zeroed(),
            uniforms,
            stride,
            update_groups: Default::default(),
        })
    }

    pub(super) fn write_influences(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        influences: Influences,
    ) {
        // This buffer belongs to one target/view. Both cascade dispatches read the same snapshot.
        let bytes = bytemuck::bytes_of(&influences);
        if bytes != bytemuck::bytes_of(&self.last_influences) {
            gpu.write_buffer(&self.influences, 0, bytes);
            self.last_influences = influences;
        }
    }

    pub(super) fn update(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        tracing: &super::tracing::UpdatePipeline<'_>,
        cascade: usize,
        uniform: &Update,
        textures: [TextureBinding<'_>; 7],
        workgroups: [u32; 3],
    ) {
        let pipeline = tracing.pipeline;
        let offset = self.stride * cascade as u64;
        gpu.write_buffer(&self.uniforms, offset, bytemuck::bytes_of(uniform));
        let device = gpu.device();
        let group = self.update_groups[cascade].get(textures, || {
            let mut entries = Vec::with_capacity(9);
            entries.push(buffer_binding(
                0,
                &self.uniforms,
                offset,
                wgpu::BufferSize::new(size_of::<Update>() as u64),
            ));
            entries.extend(
                textures
                    .iter()
                    .enumerate()
                    .map(|(i, (view, _))| texture_binding(i as u32 + 1, view)),
            );
            entries.push(buffer_binding(8, &self.influences, 0, None));
            bind_group(device, UPDATE, &pipeline.get_bind_group_layout(0), &entries)
        });
        gpu.insert_debug_marker("3d.ddgi.update");
        if let Some(scene) = tracing.scene {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_3d_ddgi_update_rt"),
                timestamp_writes: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.set_bind_group(1, scene, &[]);
            pass.dispatch_workgroups(workgroups[0], workgroups[1], workgroups[2]);
        } else {
            dispatch_compute(gpu.encoder(), Some(UPDATE), pipeline, &group, workgroups);
        }
    }
}
impl ViewGpu {
    pub(super) fn resolve(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        pipeline: &wgpu::ComputePipeline,
        sampler: &wgpu::Sampler,
        uniform: &Resolve,
        textures: [TextureBinding<'_>; 7],
        workgroups: [u32; 3],
    ) {
        let offset = 0;
        gpu.write_buffer(&self.uniforms, offset, bytemuck::bytes_of(uniform));
        let device = gpu.device();
        let group = self.resolve_groups.get(textures, || {
            let mut entries = Vec::with_capacity(9);
            entries.push(buffer_binding(
                0,
                &self.uniforms,
                offset,
                wgpu::BufferSize::new(size_of::<Resolve>() as u64),
            ));
            entries.extend(
                textures
                    .iter()
                    .enumerate()
                    .map(|(i, (view, _))| texture_binding(i as u32 + 1, view)),
            );
            entries.push(sampler_binding(8, sampler));
            bind_group(
                device,
                RESOLVE,
                &pipeline.get_bind_group_layout(0),
                &entries,
            )
        });
        gpu.insert_debug_marker("3d.ddgi.resolve");
        dispatch_compute(gpu.encoder(), Some(RESOLVE), pipeline, &group, workgroups);
    }
}

/// Ping-pong histories and transient attachments can cycle through different physical views.
/// Keep a bounded LRU keyed by the exact handles bound for this dispatch.
type GroupKey = [(wgpu::TextureView, Option<GpuAllocationId>); 7];
struct Groups(nara_render_core::gpu::ResidencyBindGroupCache<GroupKey>);
impl Default for Groups {
    fn default() -> Self {
        Self(nara_render_core::gpu::ResidencyBindGroupCache::new(8, 3))
    }
}
impl Groups {
    fn prune(&mut self) {
        self.0.begin_frame();
    }
    fn get(
        &mut self,
        textures: [TextureBinding<'_>; 7],
        create: impl FnOnce() -> wgpu::BindGroup,
    ) -> wgpu::BindGroup {
        self.0.optional(
            textures.map(|(v, id)| (v.clone(), id)),
            textures.map(|(_, id)| id),
            create,
        )
    }
}
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/ddgi_residency.rs"]
mod tests;
