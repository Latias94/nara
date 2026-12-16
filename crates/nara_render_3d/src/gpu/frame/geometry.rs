use nara_render_core::gpu::GpuAllocationId;
use nara_render_core::gpu::{BindGroupKind, RenderPassContext, bind_group_with_kind, binding};

use super::{Binding, InstanceStreams};

#[derive(Default)]
pub(in crate::gpu) struct GeometryBindings {
    streams: Option<InstanceStreams>,
    arena: crate::gpu::morph::MorphArena,
    morph: Option<wgpu::Buffer>,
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
        self.arena.pending_copy = false;
        self.frame = frame;
        self.prune();
    }

    pub(in crate::gpu) fn discard_recording(&mut self) {
        // A layout migration is only persistent after the encoder is submitted.
        if self.arena.pending_copy {
            *self = Self {
                frame: self.frame,
                ..Default::default()
            };
        }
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
        streams: &InstanceStreams,
        (buffer, residency): (&wgpu::Buffer, GpuAllocationId),
        ranges: [Binding; 4],
        frame: &crate::gpu::morph::MorphFrame,
    ) -> Result<wgpu::BindGroup, nara_render_core::gpu::WgpuRenderError> {
        let resident = self
            .arena
            .prepare(context, frame, buffer, ranges[3].offset)?;
        if self.streams.as_ref() != Some(streams) || self.morph != resident {
            self.morph = resident;
            self.entries.clear();
            self.streams = Some(streams.clone());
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
            return Ok(entry.group.clone());
        }
        let [joints, instances, surfaces, morph] = ranges;
        let group = bind_group_with_kind(
            context.device,
            BindGroupKind::Geometry,
            "nara_3d_geometry",
            layout,
            &[
                binding(0, streams.draws.as_entire_binding()),
                binding(7, streams.appearances.as_entire_binding()),
                joints.entry(1, buffer),
                instances.entry(2, buffer),
                surfaces.entry(3, buffer),
                self.morph.as_ref().map_or_else(
                    || morph.entry(4, buffer),
                    |b| binding(4, b.as_entire_binding()),
                ),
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
        Ok(group)
    }
}
