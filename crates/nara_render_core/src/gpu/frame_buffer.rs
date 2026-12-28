use crate::gpu::GpuAllocationId;
use nara_render_settings::RenderMemoryBudget;
use std::cmp::Reverse;

use super::{
    GpuAllocation, GpuContext, GpuEpoch, GpuMap, GpuMapBuffer, GpuSubmission, GpuWorkStatus,
    WgpuNativeWorkStats, WgpuRenderError, work::GpuBoundary,
};

const MAX_SLOTS: usize = RenderMemoryBudget::DEFAULT_DESKTOP_FRAME_RING_SLOTS;
const MAX_CACHED_SIZE: u64 = RenderMemoryBudget::DEFAULT_DESKTOP_FRAME_RING_SINGLE_BYTES;
const MAX_CACHED_BYTES: u64 = RenderMemoryBudget::DEFAULT_DESKTOP_FRAME_RING_BUDGET_BYTES;

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/frame_buffer.rs"]
mod tests;

struct Upload {
    staging: GpuMapBuffer,
    destination: wgpu::Buffer,
    last_used: u64,
    allocation: GpuAllocation,
}

impl Upload {
    fn bytes(&self) -> u64 {
        self.destination.size() + self.staging.buffer().size()
    }
}

/// Reuses mapped staging and device-local buffers after WGPU returns their maps.
pub struct FrameRingBuffer {
    epoch: Option<GpuEpoch>,
    idle: Vec<Upload>,
    recording: Vec<Upload>,
    mapping: Vec<(Upload, GpuMap)>,
    cached_bytes: u64,
    uncached_recording_bytes: u64,
    uncached_in_flight: Vec<(u64, GpuSubmission)>,
    uncached_in_flight_bytes: u64,
    max_cached_bytes: u64,
    max_single_bytes: u64,
    max_slots: usize,
    hard_limit_bytes: u64,
    use_counter: u64,
}

impl Default for FrameRingBuffer {
    fn default() -> Self {
        Self::with_budget(MAX_CACHED_BYTES, MAX_CACHED_SIZE, MAX_SLOTS)
    }
}

impl FrameRingBuffer {
    #[must_use]
    pub fn with_budget(max_cached_bytes: u64, max_single_bytes: u64, max_slots: usize) -> Self {
        Self {
            epoch: None,
            idle: Vec::new(),
            recording: Vec::new(),
            mapping: Vec::new(),
            cached_bytes: 0,
            uncached_recording_bytes: 0,
            uncached_in_flight: Vec::new(),
            uncached_in_flight_bytes: 0,
            max_cached_bytes,
            max_single_bytes,
            max_slots,
            hard_limit_bytes: Self::derive_hard_limit(max_cached_bytes, max_single_bytes),
            use_counter: 0,
        }
    }

    const fn derive_hard_limit(max_cached_bytes: u64, max_single_bytes: u64) -> u64 {
        // Reserve room for one uncached burst pair (staging + destination = 2 * single)
        // on top of the cached pool before rejecting runaway uncached allocations.
        max_cached_bytes.saturating_add(max_single_bytes.saturating_mul(2))
    }

    /// Updates cached pool limits and the combined hard admission ceiling (cached + uncached
    /// in-flight buffers), immediately trimming excess idle slots without dropping in-flight work.
    pub fn set_budget(&mut self, max_cached_bytes: u64, max_single_bytes: u64, max_slots: usize) {
        self.max_cached_bytes = max_cached_bytes;
        self.max_single_bytes = max_single_bytes;
        self.max_slots = max_slots;
        self.hard_limit_bytes = Self::derive_hard_limit(max_cached_bytes, max_single_bytes);
        self.trim_idle();
    }

    /// Total bytes retained in the reusable ring buffer (idle + recording + mapping).
    #[must_use]
    pub const fn cached_bytes(&self) -> u64 {
        self.cached_bytes
    }

    /// Combined active bytes including both cached pairs and temporary uncached in-flight pairs.
    #[must_use]
    pub const fn active_bytes(&self) -> u64 {
        self.cached_bytes
            .saturating_add(self.uncached_recording_bytes)
            .saturating_add(self.uncached_in_flight_bytes)
    }

    #[must_use]
    pub const fn hard_limit_bytes(&self) -> u64 {
        self.hard_limit_bytes
    }

    fn trim_idle(&mut self) {
        let in_flight = self.recording.len() + self.mapping.len();
        while !self.idle.is_empty()
            && (in_flight + self.idle.len() > self.max_slots
                || self.cached_bytes > self.max_cached_bytes)
        {
            let (oldest, _) = self
                .idle
                .iter()
                .enumerate()
                .min_by_key(|(_, slot)| slot.last_used)
                .expect("idle is nonempty");
            self.cached_bytes -= self.idle.swap_remove(oldest).bytes();
        }
    }

    fn settle_uncached(&mut self) {
        let mut completed = 0u64;
        self.uncached_in_flight.retain(|(bytes, submission)| {
            if submission.status() == GpuWorkStatus::Pending {
                true
            } else {
                completed = completed.saturating_add(*bytes);
                false
            }
        });
        self.uncached_in_flight_bytes = self.uncached_in_flight_bytes.saturating_sub(completed);
    }

    pub fn begin_frame(&mut self, epoch: GpuEpoch) {
        if self.epoch != Some(epoch) {
            let max_cached_bytes = self.max_cached_bytes;
            let max_single_bytes = self.max_single_bytes;
            let max_slots = self.max_slots;
            let hard_limit_bytes = self.hard_limit_bytes;
            *self = Self {
                epoch: Some(epoch),
                max_cached_bytes,
                max_single_bytes,
                max_slots,
                hard_limit_bytes,
                ..Self::with_budget(max_cached_bytes, max_single_bytes, max_slots)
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
        self.settle_uncached();
        self.trim_idle();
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
        let uncached = std::mem::take(&mut self.uncached_recording_bytes);
        if uncached > 0
            && let Some(submission) = submission
            && submission.status() == GpuWorkStatus::Pending
        {
            self.uncached_in_flight_bytes = self.uncached_in_flight_bytes.saturating_add(uncached);
            self.uncached_in_flight.push((uncached, submission.clone()));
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
    ) -> Result<(wgpu::Buffer, GpuAllocationId), WgpuRenderError> {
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
                .min(self.max_single_bytes.max(wgpu::COPY_BUFFER_ALIGNMENT))
                .next_power_of_two()
                .min(limit - limit % wgpu::COPY_BUFFER_ALIGNMENT);
            let cache = length <= self.max_single_bytes && self.admit(pooled_size * 2);
            let size = if cache { pooled_size } else { length };
            if !cache {
                let pair_bytes = size.saturating_mul(2);
                self.admit_uncached(pair_bytes)?;
            }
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
            #[cfg(feature = "gpu-resource-stats")]
            {
                work.created_buffer_calls += 2;
            }
            (
                Upload {
                    staging,
                    destination,
                    last_used: 0,
                    allocation: GpuAllocation::default(),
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
        if cfg!(feature = "gpu-resource-stats") {
            work.issued_buffer_write_calls += 1;
            work.record_upload(bytes.len());
        }
        let destination = slot.destination.clone();
        let allocation = slot.allocation.id();
        if cache {
            self.use_counter = self.use_counter.saturating_add(1);
            slot.last_used = self.use_counter;
            self.cached_bytes += slot.bytes();
            self.recording.push(slot);
        } else {
            self.uncached_recording_bytes =
                self.uncached_recording_bytes.saturating_add(slot.bytes());
        }
        Ok((destination, allocation))
    }

    fn admit_uncached(&mut self, pair_bytes: u64) -> Result<(), WgpuRenderError> {
        let mut active = self.active_bytes();
        while active.saturating_add(pair_bytes) > self.hard_limit_bytes {
            let Some((oldest, _)) = self
                .idle
                .iter()
                .enumerate()
                .min_by_key(|(_, slot)| slot.last_used)
            else {
                return Err(WgpuRenderError::ByteBudget {
                    resource: "frame ring upload buffers",
                    requested: pair_bytes,
                    used: active,
                    limit: self.hard_limit_bytes,
                });
            };
            let evicted = self.idle.swap_remove(oldest).bytes();
            self.cached_bytes -= evicted;
            active = self.active_bytes();
        }
        Ok(())
    }

    fn admit(&mut self, bytes: u64) -> bool {
        let in_flight = self.recording.len() + self.mapping.len();
        if self.max_slots == 0 || in_flight >= self.max_slots {
            return false;
        }
        let uncached_bytes = self
            .uncached_recording_bytes
            .saturating_add(self.uncached_in_flight_bytes);
        let idle_bytes = self.idle.iter().map(Upload::bytes).sum::<u64>();
        let min_cached = self.cached_bytes - idle_bytes;
        if min_cached.saturating_add(bytes) > self.max_cached_bytes
            || min_cached
                .saturating_add(uncached_bytes)
                .saturating_add(bytes)
                > self.hard_limit_bytes
        {
            return false;
        }
        while in_flight + self.idle.len() >= self.max_slots
            || self.cached_bytes.saturating_add(bytes) > self.max_cached_bytes
            || self.active_bytes().saturating_add(bytes) > self.hard_limit_bytes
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
