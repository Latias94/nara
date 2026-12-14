use bytemuck::Zeroable;
use nara_ecs::Entity;
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::{
    RenderPresentationStamp,
    gpu::{GpuAllocationId, bind_group, buffer_binding, dispatch_compute, texture_binding},
};

use super::{RESOLVE, Resolve, UPDATE, Update, influences::Influences};

pub(super) type TextureBinding<'a> = (&'a wgpu::TextureView, Option<GpuAllocationId>);

pub(super) struct ViewGpu {
    pub(super) camera: Entity,
    pub(super) stamp: RenderPresentationStamp,
    influences: wgpu::Buffer,
    last_influences: Influences,
    uniforms: wgpu::Buffer,
    stride: u64,
    update_groups: [Groups; 2],
    resolve_groups: Groups,
}

impl ViewGpu {
    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        camera: Entity,
        stamp: RenderPresentationStamp,
    ) -> Self {
        let alignment = u64::from(gpu.device().limits().min_uniform_buffer_offset_alignment);
        let stride =
            (size_of::<Update>().max(size_of::<Resolve>()) as u64).div_ceil(alignment) * alignment;
        let uniforms = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("DDGI view uniforms"),
            size: stride * 3,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let influences = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("DDGI dirty regions and emissive proxies"),
            size: size_of::<Influences>() as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            camera,
            stamp,
            influences,
            last_influences: Influences::zeroed(),
            uniforms,
            stride,
            update_groups: Default::default(),
            resolve_groups: Groups::default(),
        }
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

    pub(super) fn prune_bindings(&mut self) {
        for groups in self
            .update_groups
            .iter_mut()
            .chain([&mut self.resolve_groups])
        {
            groups.prune();
        }
    }

    pub(super) fn update(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        pipeline: &wgpu::ComputePipeline,
        cascade: usize,
        uniform: &Update,
        textures: [TextureBinding<'_>; 7],
        workgroups: [u32; 3],
    ) {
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
        dispatch_compute(gpu.encoder(), Some(UPDATE), pipeline, group, workgroups);
    }

    pub(super) fn resolve(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        pipeline: &wgpu::ComputePipeline,
        uniform: &Resolve,
        textures: [TextureBinding<'_>; 7],
        workgroups: [u32; 3],
    ) {
        let offset = self.stride * 2;
        gpu.write_buffer(&self.uniforms, offset, bytemuck::bytes_of(uniform));
        let device = gpu.device();
        let group = self.resolve_groups.get(textures, || {
            let mut entries = Vec::with_capacity(8);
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
            bind_group(
                device,
                RESOLVE,
                &pipeline.get_bind_group_layout(0),
                &entries,
            )
        });
        dispatch_compute(gpu.encoder(), Some(RESOLVE), pipeline, group, workgroups);
    }
}

/// Ping-pong histories and transient attachments can cycle through different physical views.
/// Keep a bounded LRU keyed by the exact handles bound for this dispatch.
#[derive(Default)]
struct Groups(Vec<Group>);

struct Group {
    views: [wgpu::TextureView; 7],
    residency: [Option<GpuAllocationId>; 7],
    binding: wgpu::BindGroup,
}

impl Groups {
    fn prune(&mut self) {
        self.0
            .retain(|entry| entry.residency.iter().flatten().all(|id| id.is_live()));
    }

    fn get(
        &mut self,
        textures: [TextureBinding<'_>; 7],
        create: impl FnOnce() -> wgpu::BindGroup,
    ) -> &wgpu::BindGroup {
        const CAPACITY: usize = 8;
        let residency = textures.map(|(_, id)| id);
        let views = textures.map(|(view, _)| view);
        let entry = if let Some(index) = self
            .0
            .iter()
            .position(|entry| entry.residency == residency && entry.views.iter().eq(views))
        {
            self.0.remove(index)
        } else {
            if self.0.len() == CAPACITY {
                self.0.remove(0);
            }
            Group {
                views: views.map(Clone::clone),
                residency,
                binding: create(),
            }
        };
        self.0.push(entry);
        &self.0.last().expect("just inserted").binding
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/ddgi_residency.rs"]
mod tests;
