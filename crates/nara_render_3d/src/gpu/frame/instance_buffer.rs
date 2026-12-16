use nara_ecs::bevy_ecs::world::WorldId;
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use crate::gpu::instances::{DrawData, InstanceTable};

#[derive(Default)]
pub(in crate::gpu) struct InstanceBuffer {
    resident: Option<(WorldId, wgpu::Buffer)>,
    empty: Option<wgpu::Buffer>,
}

impl InstanceBuffer {
    pub(in crate::gpu) fn release_resident(&mut self) -> bool {
        self.resident.take().is_some()
    }

    pub(in crate::gpu) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        table: &mut InstanceTable,
    ) -> Result<&wgpu::Buffer, WgpuRenderError> {
        const LABEL: &str = "3D draw buffer";
        const STRIDE: u64 = size_of::<DrawData>() as u64;
        let world = table
            .world()
            .ok_or(WgpuRenderError::InvalidTarget("missing 3D instance table"))?;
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
            context.create_buffer(&wgpu::BufferDescriptor {
                label: Some(LABEL),
                size: slots * STRIDE,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        if table.data.is_empty() {
            self.resident = None;
            return Ok(self.empty.get_or_insert_with(|| create(1)));
        }
        let replace = self
            .resident
            .as_ref()
            .is_none_or(|(resident_world, buffer)| {
                *resident_world != world || buffer.size() / STRIDE < required
            });
        if replace {
            let capacity = required.max(64).next_power_of_two().min(max_slots);
            self.resident = Some((world, create(capacity)));
        }
        let (_, buffer) = self.resident.as_ref().expect("resident draw buffer");
        if replace {
            let bytes = bytemuck::cast_slice(&table.data);
            if !bytes.is_empty() {
                context.write_buffer(buffer, 0, bytes);
                context.record_draw_data_upload(bytes.len(), table.data.len());
            }
        } else {
            let mut slots = table.dirty.iter().copied().peekable();
            let mut uploaded = 0;
            while let Some(start) = slots.next() {
                let mut end = start + 1;
                while let Some(slot) = slots.next_if(|&slot| slot <= end + 2) {
                    end = slot + 1;
                }
                let bytes = bytemuck::cast_slice(&table.data[start..end]);
                context.write_buffer(buffer, start as u64 * STRIDE, bytes);
                uploaded += bytes.len();
            }
            context.record_draw_data_upload(uploaded, table.dirty.len());
        }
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

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/frame_tests.rs"]
mod tests;
