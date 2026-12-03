use std::{
    cmp::Reverse,
    sync::{
        Arc, Weak,
        mpsc::{self, Receiver, Sender},
    },
};

use super::{WgpuNativeWorkStats, WgpuRenderError};

const MAX_SLOTS: usize = 24;
const MAX_CACHED_SIZE: u64 = 32 * 1024 * 1024;
const MAX_CACHED_BYTES: u64 = 384 * 1024 * 1024;

#[cfg(all(test, not(target_family = "wasm")))]
mod tests;

struct Upload {
    staging: wgpu::Buffer,
    destination: wgpu::Buffer,
    last_used: u64,
    residency: Option<Arc<()>>,
}

impl Upload {
    fn bytes(&self) -> u64 {
        self.destination.size() + self.staging.size()
    }
}

/// Reuses mapped staging and device-local buffers after WGPU returns their maps.
pub struct FrameRingBuffer {
    returned: Receiver<(Upload, bool)>,
    return_slot: Sender<(Upload, bool)>,
    idle: Vec<Upload>,
    recording: Vec<Upload>,
    mapping: usize,
    cached_bytes: u64,
    use_counter: u64,
}

impl Default for FrameRingBuffer {
    fn default() -> Self {
        let (return_slot, returned) = mpsc::channel();
        Self {
            returned,
            return_slot,
            idle: Vec::new(),
            recording: Vec::new(),
            mapping: 0,
            cached_bytes: 0,
            use_counter: 0,
        }
    }
}

impl FrameRingBuffer {
    pub fn begin_frame(&mut self) {
        for (upload, mapped) in self.returned.try_iter() {
            self.mapping -= 1;
            if mapped {
                self.idle.push(upload);
            } else {
                self.cached_bytes -= upload.bytes();
            }
        }
    }

    /// Call after the encoder was submitted or dropped. WGPU maps after the last GPU use.
    pub fn end_frame(&mut self) {
        for upload in self.recording.drain(..) {
            let return_slot = self.return_slot.clone();
            let staging = upload.staging.clone();
            self.mapping += 1;
            staging.map_async(wgpu::MapMode::Write, .., move |result| {
                let _ = return_slot.send((upload, result.is_ok()));
            });
        }
    }

    pub fn upload(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        self.upload_with_residency(device, encoder, work, label, usage, bytes)
            .map(|(buffer, _)| buffer)
    }

    pub(super) fn upload_with_residency(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<(wgpu::Buffer, Weak<()>), WgpuRenderError> {
        let length = bytes.len() as u64;
        if length == 0 || !length.is_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT) {
            return Err(WgpuRenderError::Validation(format!(
                "{label}: upload must be nonempty and aligned to four bytes"
            )));
        }
        let limit = device.limits().max_buffer_size;
        if length > limit {
            return Err(WgpuRenderError::Capacity(label));
        }
        let usage = usage | wgpu::BufferUsages::COPY_DST;
        let best = self
            .idle
            .iter()
            .enumerate()
            .filter(|(_, slot)| {
                slot.destination.usage() == usage && slot.destination.size() >= length
            })
            .min_by_key(|(_, slot)| (slot.destination.size(), Reverse(slot.last_used)))
            .map(|(index, _)| index);
        let (mut slot, cache) = if let Some(index) = best {
            let slot = self.idle.swap_remove(index);
            self.cached_bytes -= slot.bytes();
            (slot, true)
        } else {
            let pooled_size = length
                .min(MAX_CACHED_SIZE)
                .next_power_of_two()
                .min(limit - limit % wgpu::COPY_BUFFER_ALIGNMENT);
            let cache = length <= MAX_CACHED_SIZE && self.admit(pooled_size * 2);
            let size = if cache { pooled_size } else { length };
            let create = |label, usage, mapped_at_creation| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage,
                    mapped_at_creation,
                })
            };
            let destination = create(label, usage, false);
            let staging = create(
                "nara_frame_upload",
                wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                true,
            );
            work.created_buffer_calls += 2;
            (
                Upload {
                    staging,
                    destination,
                    last_used: 0,
                    residency: cache.then(|| Arc::new(())),
                },
                cache,
            )
        };
        {
            let mut mapping = slot.staging.get_mapped_range_mut(..).map_err(|error| {
                WgpuRenderError::Validation(format!("{label}: frame upload map: {error}"))
            })?;
            mapping.slice(..bytes.len()).copy_from_slice(bytes);
        }
        slot.staging.unmap();
        encoder.copy_buffer_to_buffer(&slot.staging, 0, &slot.destination, 0, length);
        work.issued_buffer_write_calls += 1;
        let destination = slot.destination.clone();
        let residency = slot
            .residency
            .as_ref()
            .map(Arc::downgrade)
            .unwrap_or_default();
        if cache {
            self.use_counter = self.use_counter.saturating_add(1);
            slot.last_used = self.use_counter;
            self.cached_bytes += slot.bytes();
            self.recording.push(slot);
        }
        Ok((destination, residency))
    }

    fn admit(&mut self, bytes: u64) -> bool {
        let in_flight = self.recording.len() + self.mapping;
        if in_flight >= MAX_SLOTS {
            return false;
        }
        if self.cached_bytes + bytes > MAX_CACHED_BYTES {
            let idle_bytes = self.idle.iter().map(Upload::bytes).sum::<u64>();
            if self.cached_bytes - idle_bytes + bytes > MAX_CACHED_BYTES {
                return false;
            }
        }
        while in_flight + self.idle.len() >= MAX_SLOTS
            || self.cached_bytes + bytes > MAX_CACHED_BYTES
        {
            let (oldest, _) = self
                .idle
                .iter()
                .enumerate()
                .min_by_key(|(_, slot)| slot.last_used)
                .expect("admission checked available idle slots");
            self.cached_bytes -= self.idle.swap_remove(oldest).bytes();
        }
        true
    }
}
