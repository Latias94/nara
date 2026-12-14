use nara_render_core::gpu::GpuAllocationId;
use nara_render_core::gpu::{BindGroupKind, RenderPassContext, bind_group_with_kind, binding};

use super::Binding;

#[derive(Default)]
pub(in crate::gpu) struct GeometryBindings {
    draws: Option<wgpu::Buffer>,
    entries: Vec<GeometryBinding>,
    frame: u64,
}

struct GeometryBinding {
    buffer: wgpu::Buffer,
    residency: GpuAllocationId,
    ranges: [Binding; 4],
    group: wgpu::BindGroup,
    used: u64,
}

impl GeometryBindings {
    pub(in crate::gpu) fn begin_frame(&mut self, frame: u64) {
        self.frame = frame;
        self.prune();
    }

    fn prune(&mut self) {
        self.entries.retain(|entry| {
            self.frame.saturating_sub(entry.used) <= 120 && entry.residency.is_live()
        });
    }

    pub(super) fn get(
        &mut self,
        context: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        draws: &wgpu::Buffer,
        (buffer, residency): (&wgpu::Buffer, GpuAllocationId),
        ranges: [Binding; 4],
    ) -> wgpu::BindGroup {
        if self.draws.as_ref() != Some(draws) {
            self.entries.clear();
            self.draws = Some(draws.clone());
        } else {
            self.prune();
        }
        // A pooled buffer can alternate between render targets with different layouts.
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.buffer == *buffer && entry.ranges == ranges)
        {
            entry.used = self.frame;
            return entry.group.clone();
        }
        let [joints, instances, surfaces, morph] = ranges;
        let group = bind_group_with_kind(
            context.device,
            BindGroupKind::Geometry,
            "nara_3d_geometry",
            layout,
            &[
                binding(0, draws.as_entire_binding()),
                joints.entry(1, buffer),
                instances.entry(2, buffer),
                surfaces.entry(3, buffer),
                morph.entry(4, buffer),
            ],
        );
        if residency.is_live() {
            self.entries.push(GeometryBinding {
                buffer: buffer.clone(),
                residency,
                ranges,
                group: group.clone(),
                used: self.frame,
            });
        }
        group
    }
}
