use nara_render_core::gpu::GpuAllocationId;
use nara_render_core::gpu::{BindGroupKind, RenderPassContext, bind_group_with_kind, binding};

use super::{Binding, InstanceStreams, SharedSceneUpload};
use crate::gpu::morph::{MorphFrame, MorphSource};

#[derive(Default)]
pub(in crate::gpu) struct GeometryBindings {
    arena: crate::gpu::morph::MorphArena,
    morph: Option<wgpu::Buffer>,
    entries: Vec<GeometryBinding>,
    frame: u64,
}

struct GeometryBinding {
    streams: InstanceStreams,
    frame_buffer: wgpu::Buffer,
    frame_residency: GpuAllocationId,
    shared_buffer: wgpu::Buffer,
    shared_residency: GpuAllocationId,
    morph_uses_shared: bool,
    ranges: [Binding; 4],
    group: wgpu::BindGroup,
    used: u64,
}

impl GeometryBindings {
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn copied_current_morph(&self) -> bool {
        self.arena.copied_current_morph
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn morph_buffer(&self) -> &wgpu::Buffer {
        self.morph.as_ref().expect("resident morph arena")
    }

    pub(in crate::gpu) fn begin_frame(&mut self, frame: u64) {
        self.arena.pending_copy = false;
        self.arena.copied_current_morph = false;
        self.frame = frame;
        self.prune();
    }

    pub(in crate::gpu) fn discard_recording(&mut self) {
        self.arena.copied_current_morph = false;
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
            self.frame.saturating_sub(entry.used) <= 120
                && entry
                    .streams
                    .probe_residency
                    .is_none_or(GpuAllocationId::is_live)
                && entry.frame_residency.is_live()
                && entry.shared_residency.is_live()
        });
    }

    pub(super) fn get(
        &mut self,
        context: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        streams: &InstanceStreams,
        (buffer, residency): (&wgpu::Buffer, GpuAllocationId),
        shared: &SharedSceneUpload,
        (instances, target_morph, frame): (Binding, Option<Binding>, &MorphFrame),
    ) -> Result<wgpu::BindGroup, nara_render_core::gpu::WgpuRenderError> {
        let morph_uses_shared = target_morph.is_none();
        let morph = target_morph.unwrap_or(shared.current_morph);
        let morph_buffer = if morph_uses_shared {
            &shared.buffer
        } else {
            buffer
        };
        let ranges = [shared.joints, instances, shared.surfaces, morph];
        let resident = self.arena.prepare(
            context,
            frame,
            MorphSource {
                buffer: morph_buffer,
                binding: morph,
                current_only: morph_uses_shared,
            },
        )?;
        if self.morph != resident {
            self.morph = resident;
            self.entries.clear();
        } else {
            self.prune();
        }
        // A pooled buffer can alternate between render targets with different layouts.
        if let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.streams == *streams
                && entry.frame_buffer == *buffer
                && entry.frame_residency == residency
                && entry.shared_buffer == shared.buffer
                && entry.shared_residency == shared.residency
                && entry.morph_uses_shared == morph_uses_shared
                && entry.ranges == ranges
        }) {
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
                joints.entry(1, &shared.buffer),
                instances.entry(2, buffer),
                surfaces.entry(3, &shared.buffer),
                self.morph.as_ref().map_or_else(
                    || morph.entry(4, morph_buffer),
                    |b| binding(4, b.as_entire_binding()),
                ),
            ],
        );
        if residency.is_live()
            && shared.residency.is_live()
            && streams.probe_residency.is_none_or(GpuAllocationId::is_live)
        {
            self.entries.push(GeometryBinding {
                streams: streams.clone(),
                frame_buffer: buffer.clone(),
                frame_residency: residency,
                shared_buffer: shared.buffer.clone(),
                shared_residency: shared.residency,
                morph_uses_shared,
                ranges,
                group: group.clone(),
                used: self.frame,
            });
        }
        Ok(group)
    }
}
