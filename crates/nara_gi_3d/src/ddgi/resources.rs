use bytemuck::Zeroable;
use nara_ecs::Entity;
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::{
    RenderPresentationStamp,
    gpu::{
        GpuAllocationId, MeteredAllocation, WgpuRenderError, bind_group, buffer_binding,
        dispatch_compute, sampler_binding, texture_binding,
    },
};

use super::{RESOLVE, Resolve, UPDATE, Update, influences::Influences};

pub(super) type TextureBinding<'a> = (&'a wgpu::TextureView, Option<GpuAllocationId>);

pub(super) struct ViewGpu {
    pub(super) camera: Entity,
    pub(super) stamp: RenderPresentationStamp,
    pub(super) fallback: Option<&'static str>,
    pub(super) recording_stamp: RenderPresentationStamp,
    uniforms: MeteredAllocation<wgpu::Buffer>,
    resolve_groups: Groups,
    pub(super) probes: Option<ProbeUpdateGpu>,
}
pub(super) struct ProbeUpdateGpu {
    influences: MeteredAllocation<wgpu::Buffer>,
    last_influences: Influences,
    uniforms: MeteredAllocation<wgpu::Buffer>,
    stride: u64,
    update_groups: [Groups; 2],
}

impl ViewGpu {
    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        camera: Entity,
        stamp: RenderPresentationStamp,
    ) -> Result<Self, nara_render_core::gpu::WgpuRenderError> {
        let uniforms = gpu.uploads().create_buffer(
            &wgpu::BufferDescriptor {
                label: Some("nara_ddgi_view_uniforms"),
                size: size_of::<Resolve>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
            None,
        )?;
        Ok(Self {
            camera,
            stamp,
            recording_stamp: stamp,
            fallback: None,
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
    pub(super) fn prune_retired_bindings(&mut self) {
        self.resolve_groups.prune_retired();
        if let Some(probes) = &mut self.probes {
            for groups in &mut probes.update_groups {
                groups.prune_retired();
            }
        }
    }
}
impl ProbeUpdateGpu {
    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<Self, nara_render_core::gpu::WgpuRenderError> {
        let stride = (size_of::<Update>() as u64).next_multiple_of(u64::from(
            gpu.device().limits().min_uniform_buffer_offset_alignment,
        ));
        let uniforms = gpu.uploads().create_buffer(
            &wgpu::BufferDescriptor {
                label: Some(UPDATE),
                size: stride * 2,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
            None,
        )?;
        let influences = gpu.uploads().create_buffer(
            &wgpu::BufferDescriptor {
                label: Some("nara_ddgi_dirty_regions_and_emissive_proxies"),
                size: size_of::<Influences>() as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
            None,
        )?;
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
    ) -> Result<(), WgpuRenderError> {
        // This buffer belongs to one target/view. Both cascade dispatches read the same snapshot.
        let bytes = bytemuck::bytes_of(&influences);
        if bytes != bytemuck::bytes_of(&self.last_influences) {
            let buffer = self.influences.get(gpu.epoch)?;
            gpu.write_buffer(buffer, 0, bytes);
            self.last_influences = influences;
        }
        Ok(())
    }

    pub(super) fn update(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        tracing: &crate::tracing::Selected<'_>,
        cascades: [CascadeDispatch<'_>; 2],
    ) -> Result<(), WgpuRenderError> {
        let uniforms = self.uniforms.get(gpu.epoch)?;
        let influences = self.influences.get(gpu.epoch)?;
        let groups = std::array::from_fn::<_, 2, _>(|index| {
            let CascadeDispatch {
                uniform, textures, ..
            } = &cascades[index];
            let offset = self.stride * index as u64;
            gpu.write_buffer(uniforms, offset, bytemuck::bytes_of(uniform));
            self.update_groups[index].get(*textures, || {
                let entries = entries(
                    uniforms,
                    offset,
                    size_of::<Update>(),
                    textures,
                    buffer_binding(8, influences, 0, None),
                );
                bind_group(
                    gpu.device(),
                    UPDATE,
                    &tracing.pipeline.get_bind_group_layout(0),
                    &entries,
                )
            })
        });
        gpu.record_scope("3d.ddgi.update", |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(UPDATE),
                timestamp_writes: None,
            });
            pass.set_pipeline(tracing.pipeline);
            if let Some(scene) = &tracing.scene {
                pass.set_bind_group(1, scene, &[]);
            }
            for (group, cascade) in groups.iter().zip(cascades) {
                pass.set_bind_group(0, group, &[]);
                let [x, y, z] = cascade.counts;
                pass.dispatch_workgroups(x, y, z);
            }
        });
        Ok(())
    }
}

pub(super) struct CascadeDispatch<'a> {
    pub uniform: Update,
    pub textures: [TextureBinding<'a>; 7],
    pub counts: [u32; 3],
}

fn entries<'a>(
    buffer: &'a wgpu::Buffer,
    offset: u64,
    size: usize,
    textures: &[TextureBinding<'a>; 7],
    last: wgpu::BindGroupEntry<'a>,
) -> [wgpu::BindGroupEntry<'a>; 9] {
    let [a, b, c, d, e, f, g] = textures.map(|(view, _)| view);
    [
        buffer_binding(0, buffer, offset, wgpu::BufferSize::new(size as u64)),
        texture_binding(1, a),
        texture_binding(2, b),
        texture_binding(3, c),
        texture_binding(4, d),
        texture_binding(5, e),
        texture_binding(6, f),
        texture_binding(7, g),
        last,
    ]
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
    ) -> Result<(), WgpuRenderError> {
        let uniforms = self.uniforms.get(gpu.epoch)?;
        gpu.write_buffer(uniforms, 0, bytemuck::bytes_of(uniform));
        let device = gpu.device();
        let group = self.resolve_groups.get(textures, || {
            let entries = entries(
                uniforms,
                0,
                size_of::<Resolve>(),
                &textures,
                sampler_binding(8, sampler),
            );
            bind_group(
                device,
                RESOLVE,
                &pipeline.get_bind_group_layout(0),
                &entries,
            )
        });
        gpu.record_scope("3d.ddgi.resolve", |gpu| {
            dispatch_compute(gpu, Some(RESOLVE), pipeline, &group, workgroups);
        });
        Ok(())
    }
}

/// Ping-pong histories and transient attachments can cycle through different physical views.
/// Keep a bounded LRU keyed by the exact handles bound for this dispatch.
type GroupKey = [(wgpu::TextureView, Option<GpuAllocationId>); 7];
struct Groups(nara_render_core::gpu::ResidencyBindGroupCache<GroupKey>);
impl Default for Groups {
    fn default() -> Self {
        Self(nara_render_core::gpu::ResidencyBindGroupCache::rotating(12))
    }
}
impl Groups {
    fn prune(&mut self) {
        self.0.begin_frame();
    }
    fn prune_retired(&mut self) {
        self.0.prune_retired();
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
