//! GPU counter banks, per-submission recording and readback.

use super::*;

const COUNTER_BUFFER_SIZE: u64 = (GPU_COUNTER_COUNT * size_of::<u32>()) as u64;

/// Latest completed counter bank and the submission whose commands wrote it.
#[derive(Clone, Debug)]
pub struct GpuCounterSample {
    pub ticket: SubmissionTicket,
    pub values: [u32; GPU_COUNTER_COUNT],
}

impl GpuCounterSample {
    pub fn read(&self, range: GpuCounterRange) -> &[u32] {
        let indices = range.indices();
        &self.values[indices.start as usize..indices.end as usize]
    }
}

/// GPU-writable counter banks and their readbacks, owned by one device epoch.
pub(in crate::gpu) struct GpuCounterPool {
    epoch: GpuEpoch,
    slots: [CounterSlot; SLOT_COUNT],
    next_slot: usize,
}

struct CounterSlot {
    storage: wgpu::Buffer,
    readback: GpuMapBuffer,
    pending: Option<GpuMap>,
    completed: Option<(SubmissionTicket, [u32; GPU_COUNTER_COUNT])>,
}

pub(in crate::gpu) struct CounterRecording {
    index: usize,
    storage: wgpu::Buffer,
    pub(in crate::gpu) used: bool,
}

impl CounterRecording {
    pub(in crate::gpu) fn buffer(&mut self, encoder: &mut wgpu::CommandEncoder) -> &wgpu::Buffer {
        if !self.used {
            encoder.clear_buffer(&self.storage, 0, None);
            self.used = true;
        }
        &self.storage
    }
}

impl GpuCounterPool {
    pub(in crate::gpu) fn new(context: &GpuContext) -> Result<Self, WgpuRenderError> {
        context.owner()?.check_live()?;
        let device = context.device();
        let limits = device.limits();
        if limits.max_storage_buffers_per_shader_stage == 0
            || COUNTER_BUFFER_SIZE
                > limits
                    .max_buffer_size
                    .min(limits.max_storage_buffer_binding_size)
        {
            return Err(WgpuRenderError::Capacity("GPU counter buffer"));
        }
        let slots = std::array::from_fn(|_| {
            let storage = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_gpu_counters"),
                size: COUNTER_BUFFER_SIZE,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let readback = context.create_map_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_gpu_counter_readback"),
                size: COUNTER_BUFFER_SIZE,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            context.record_compute_buffer_creation();
            context.record_compute_buffer_creation();
            CounterSlot {
                storage,
                readback,
                pending: None,
                completed: None,
            }
        });
        Ok(Self {
            epoch: context.epoch(),
            slots,
            next_slot: 0,
        })
    }

    pub(in crate::gpu) fn begin(&mut self, epoch: GpuEpoch) -> Option<CounterRecording> {
        if self.epoch != epoch {
            return None;
        }
        let index = (0..SLOT_COUNT)
            .map(|offset| (self.next_slot + offset) % SLOT_COUNT)
            .find(|&index| self.slots[index].pending.is_none())?;
        self.next_slot = (index + 1) % SLOT_COUNT;
        Some(CounterRecording {
            index,
            storage: self.slots[index].storage.clone(),
            used: false,
        })
    }

    pub(in crate::gpu) fn resolve(
        &self,
        recording: &CounterRecording,
        encoder: &mut wgpu::CommandEncoder,
    ) {
        if recording.used {
            encoder.copy_buffer_to_buffer(
                &recording.storage,
                0,
                self.slots[recording.index].readback.buffer(),
                0,
                COUNTER_BUFFER_SIZE,
            );
        }
    }

    pub(in crate::gpu) fn submit(
        &mut self,
        recording: CounterRecording,
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
        submission: &GpuSubmission,
    ) {
        if recording.used {
            let slot = &mut self.slots[recording.index];
            slot.pending = context
                .map_buffer_owned(owner, submission, &slot.readback, wgpu::MapMode::Read)
                .ok();
        }
    }

    pub(in crate::gpu) fn collect(&mut self, epoch: GpuEpoch) {
        if self.epoch != epoch {
            return;
        }
        for slot in &mut self.slots {
            let Some(map) = slot
                .pending
                .take_if(|map| map.status(epoch) != GpuWorkStatus::Pending)
            else {
                continue;
            };
            if let Some(values) = read_mapped(&slot.readback, &map, epoch, |data| {
                let words: &[[u8; 4]; GPU_COUNTER_COUNT] =
                    data.as_chunks::<4>().0.try_into().ok()?;
                Some(words.map(u32::from_le_bytes))
            }) {
                slot.completed = Some((map.ticket(), values));
            }
        }
    }

    pub(in crate::gpu) fn latest(&self) -> Option<GpuCounterSample> {
        let (ticket, values) = self
            .slots
            .iter()
            .filter_map(|slot| slot.completed.as_ref())
            .max_by_key(|(ticket, _)| ticket.serial)?;
        Some(GpuCounterSample {
            ticket: *ticket,
            values: *values,
        })
    }

    pub(in crate::gpu) fn for_submission(&self, ticket: SubmissionTicket) -> Option<&[u32]> {
        if self.epoch != ticket.epoch {
            return None;
        }
        self.slots.iter().find_map(|slot| {
            let (sample_ticket, values) = slot.completed.as_ref()?;
            (*sample_ticket == ticket).then_some(values.as_slice())
        })
    }
}
