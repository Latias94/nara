use std::{
    cmp::Reverse,
    sync::{Arc, Weak},
};

use super::{
    GpuContext, GpuEpoch, GpuMap, GpuMapBuffer, GpuSubmission, GpuWorkStatus, WgpuNativeWorkStats,
    WgpuRenderError, work::GpuBoundary,
};

const MAX_SLOTS: usize = 128;
const MAX_CACHED_SIZE: u64 = 32 * 1024 * 1024;
const MAX_CACHED_BYTES: u64 = 384 * 1024 * 1024;

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/frame_buffer.rs"]
mod tests;

struct Upload {
    staging: GpuMapBuffer,
    destination: wgpu::Buffer,
    last_used: u64,
    residency: Option<Arc<()>>,
}

impl Upload {
    fn bytes(&self) -> u64 {
        self.destination.size() + self.staging.buffer().size()
    }
}

/// Reuses mapped staging and device-local buffers after WGPU returns their maps.
#[derive(Default)]
pub struct FrameRingBuffer {
    epoch: Option<GpuEpoch>,
    idle: Vec<Upload>,
    recording: Vec<Upload>,
    mapping: Vec<(Upload, GpuMap)>,
    cached_bytes: u64,
    use_counter: u64,
}

impl FrameRingBuffer {
    pub fn begin_frame(&mut self, epoch: GpuEpoch) {
        if self.epoch != Some(epoch) {
            *self = Self {
                epoch: Some(epoch),
                ..Default::default()
            };
        }
        for (upload, map) in self
            .mapping
            .extract_if(.., |(_, map)| map.status(epoch) != GpuWorkStatus::Pending)
        {
            if map.status(epoch) == GpuWorkStatus::Complete {
                self.idle.push(upload);
            } else {
                self.cached_bytes -= upload.bytes();
            }
        }
    }

    pub(super) fn recording_staging(&self) -> impl Iterator<Item = &GpuMapBuffer> {
        self.recording.iter().map(|upload| &upload.staging)
    }

    pub(super) fn finish_mapped(&mut self, maps: Vec<Result<GpuMap, WgpuRenderError>>) {
        let mut maps = maps.into_iter();
        for upload in self.recording.drain(..) {
            if let Some(Ok(map)) = maps.next() {
                self.mapping.push((upload, map));
            } else {
                self.cached_bytes -= upload.bytes();
            }
        }
    }

    pub(super) fn end_frame(
        &mut self,
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
        submission: Option<&GpuSubmission>,
    ) {
        for upload in self.recording.drain(..) {
            if let Some(submission) = submission
                && let Ok(map) = context.map_buffer_owned(
                    owner,
                    submission,
                    &upload.staging,
                    wgpu::MapMode::Write,
                )
            {
                self.mapping.push((upload, map));
            } else {
                self.cached_bytes -= upload.bytes();
            }
        }
    }

    pub fn upload(
        &mut self,
        context: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        self.upload_with_residency(context, encoder, work, label, usage, bytes)
            .map(|(buffer, _)| buffer)
    }

    pub(super) fn upload_with_residency(
        &mut self,
        context: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<(wgpu::Buffer, Weak<()>), WgpuRenderError> {
        self.begin_frame(context.epoch());
        let device = context.device();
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
            let destination = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            });
            let staging = context.create_map_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_frame_upload"),
                size,
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            });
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
            let mut mapping = slot
                .staging
                .buffer()
                .get_mapped_range_mut(..)
                .map_err(|error| {
                    WgpuRenderError::Validation(format!("{label}: frame upload map: {error}"))
                })?;
            mapping.slice(..bytes.len()).copy_from_slice(bytes);
        }
        slot.staging.buffer().unmap();
        encoder.copy_buffer_to_buffer(slot.staging.buffer(), 0, &slot.destination, 0, length);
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
        let in_flight = self.recording.len() + self.mapping.len();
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
