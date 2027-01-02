use crate::gpu::bindings;
use crate::gpu::{GpuResult, Required};
use nara_ecs::bevy_ecs::world::WorldId;
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use crate::gpu::instances::{DrawAppearance, DrawData, InstanceTable};

/// Geometry and appearance always grow and retire together, indexed by the same dense slot.
#[derive(Clone, PartialEq)]
pub(in crate::gpu) struct InstanceStreams {
    pub(super) probe_residency: Option<nara_render_core::gpu::GpuAllocationId>,
    pub(super) draws: wgpu::Buffer,
    pub(super) appearances: wgpu::Buffer,
}

#[derive(Default)]
pub(in crate::gpu) struct InstanceBuffer {
    resident: Option<(WorldId, InstanceStreams)>,
    empty: Option<InstanceStreams>,
}

impl InstanceBuffer {
    pub(in crate::gpu) fn appearances(&self) -> Option<&wgpu::Buffer> {
        self.resident
            .as_ref()
            .map(|(_, streams)| &streams.appearances)
    }

    pub(in crate::gpu) fn release_resident(&mut self) -> bool {
        self.resident.take().is_some()
    }

    pub(in crate::gpu) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        table: &mut InstanceTable,
    ) -> GpuResult<&InstanceStreams> {
        const LABEL: &str = "3D draw buffer";
        const STRIDE: u64 = size_of::<DrawData>() as u64;
        let world = table.world().required("missing 3D instance table")?;
        let limits = context.device.limits();
        let max_slots = limits
            .max_buffer_size
            .min(limits.max_storage_buffer_binding_size)
            / STRIDE;
        let required = table.data.len().max(1) as u64;
        if required > max_slots {
            return Err(WgpuRenderError::Capacity(LABEL));
        }
        let mut create = |slots| {
            let mut storage = |label, stride, usage| {
                bindings::buffer(
                    context,
                    label,
                    slots * stride,
                    bindings::STORAGE_UPLOAD | usage,
                )
            };
            InstanceStreams {
                probe_residency: None,
                draws: storage(LABEL, STRIDE, wgpu::BufferUsages::empty()),
                appearances: storage(
                    "3D instance appearances",
                    size_of::<DrawAppearance>() as u64,
                    wgpu::BufferUsages::COPY_SRC,
                ),
            }
        };
        if table.data.is_empty() {
            self.resident = None;
            return Ok(self.empty.get_or_insert_with(|| create(1)));
        }
        let replace = self
            .resident
            .as_ref()
            .is_none_or(|(resident_world, buffer)| {
                *resident_world != world || buffer.draws.size() / STRIDE < required
            });
        if replace {
            let capacity = required.max(64).next_power_of_two().min(max_slots);
            self.resident = Some((world, create(capacity)));
        }
        let (_, buffer) = self.resident.as_ref().expect("resident draw buffer");
        let draw = upload_stream(
            context,
            &buffer.draws,
            &table.data,
            table.dirty.iter().copied(),
            replace,
        );
        let appearance = upload_stream(
            context,
            &buffer.appearances,
            &table.appearances,
            table.dirty_appearances.iter().copied(),
            replace,
        );
        let slots = if replace {
            table.data.len()
        } else if table.dirty_appearances.is_empty() {
            table.dirty.len()
        } else {
            table.dirty_appearances.len()
                + table
                    .dirty
                    .iter()
                    .filter(|slot| table.dirty_appearances.binary_search(slot).is_err())
                    .count()
        };
        context.record_draw_data_upload(draw + appearance, slots);
        let metrics = table.metrics();
        metrics.draw_upload_bytes += draw;
        metrics.appearance_upload_bytes += appearance;
        table.dirty_appearances.clear();
        // Each revision identifies the exact bytes AND dense index captured by a pose.
        // Leave equal-byte swap replacements at their destination revision.
        use std::sync::atomic::{AtomicU64, Ordering};
        static REVISION: AtomicU64 = AtomicU64::new(1);
        table.pose_revisions.resize(table.data.len(), 0);
        if !table.dirty.is_empty() {
            let base = REVISION.fetch_add(table.dirty.len() as u64, Ordering::Relaxed);
            for (i, &slot) in table.dirty.iter().enumerate() {
                table.pose_revisions[slot] = base + i as u64;
            }
        }
        table.dirty.clear();
        Ok(buffer)
    }
}

fn upload_stream<T: bytemuck::Pod>(
    context: &mut RenderPassContext<'_>,
    buffer: &wgpu::Buffer,
    data: &[T],
    dirty: impl Iterator<Item = usize>,
    replace: bool,
) -> usize {
    if replace {
        let bytes = bytemuck::cast_slice(data);
        context.write_buffer(buffer, 0, bytes);
        return bytes.len();
    }
    let mut slots = dirty.peekable();
    let mut uploaded = 0;
    while let Some(start) = slots.next() {
        let mut end = start + 1;
        while let Some(slot) = slots.next_if(|&slot| slot <= end + 2) {
            end = slot + 1;
        }
        let bytes = bytemuck::cast_slice(&data[start..end]);
        context.write_buffer(buffer, (start * size_of::<T>()) as u64, bytes);
        uploaded += bytes.len();
    }
    uploaded
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/frame_tests.rs"]
mod tests;
