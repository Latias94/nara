use crate::gpu::GpuAllocationId;
use nara_render_settings::RenderMemoryBudget;
use std::{cmp::Reverse, ops::Range};

use super::{
    GpuAllocation, GpuContext, GpuEpoch, GpuMap, GpuMapBuffer, GpuSubmission, GpuWorkStatus,
    WgpuNativeWorkStats, WgpuRenderError, work::GpuBoundary,
};

const MAX_SLOTS: usize = RenderMemoryBudget::DEFAULT_DESKTOP_FRAME_RING_SLOTS;
const MAX_CACHED_SIZE: u64 = RenderMemoryBudget::DEFAULT_DESKTOP_FRAME_RING_SINGLE_BYTES;
const MAX_CACHED_BYTES: u64 = RenderMemoryBudget::DEFAULT_DESKTOP_FRAME_RING_BUDGET_BYTES;
const MIN_RANGE_ARENA_BYTES: u64 = 64 * 1024;

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/frame_buffer.rs"]
mod tests;

struct PooledSlot {
    size: u64,
    reuse: Option<Upload>,
}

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

struct RangeArena {
    usage: wgpu::BufferUsages,
    buffer: wgpu::Buffer,
    cursor: u64,
    last_used: u64,
}

impl RangeArena {
    fn bytes(&self) -> u64 {
        self.buffer.size()
    }
}

fn range_alignment(usage: wgpu::BufferUsages, limits: &wgpu::Limits) -> u64 {
    let mut align = wgpu::COPY_BUFFER_ALIGNMENT;
    if usage.contains(wgpu::BufferUsages::UNIFORM) {
        align = align.max(u64::from(limits.min_uniform_buffer_offset_alignment));
    }
    if usage.contains(wgpu::BufferUsages::STORAGE) {
        align = align.max(u64::from(limits.min_storage_buffer_offset_alignment));
    }
    align
}

/// Reuses mapped staging and device-local buffers after WGPU returns their maps.
pub struct FrameRingBuffer {
    epoch: Option<GpuEpoch>,
    idle: Vec<Upload>,
    recording: Vec<Upload>,
    mapping: Vec<(Upload, GpuMap)>,
    range_idle: Vec<RangeArena>,
    range_recording: Vec<RangeArena>,
    range_in_flight: Vec<(RangeArena, GpuSubmission)>,
    cached_bytes: u64,
    uncached_recording_bytes: u64,
    uncached_range_writes: bool,
    uncached_in_flight: Vec<(u64, GpuSubmission)>,
    uncached_in_flight_bytes: u64,
    max_cached_bytes: u64,
    max_single_bytes: u64,
    max_slots: usize,
    pressure: nara_core::MemoryPressureLevel,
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
            range_idle: Vec::new(),
            range_recording: Vec::new(),
            range_in_flight: Vec::new(),
            cached_bytes: 0,
            uncached_recording_bytes: 0,
            uncached_range_writes: false,
            uncached_in_flight: Vec::new(),
            uncached_in_flight_bytes: 0,
            max_cached_bytes,
            max_single_bytes,
            max_slots,
            hard_limit_bytes: Self::derive_hard_limit(max_cached_bytes, max_single_bytes),
            pressure: Default::default(),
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

    // Retention must never lower admission for recording or mapped pairs.
    pub(super) fn set_pressure(&mut self, pressure: nara_core::MemoryPressureLevel) {
        if pressure != nara_core::MemoryPressureLevel::Nominal
            && let Some(epoch) = self.epoch
        {
            // A suspended host may never enter begin_frame to recycle completed maps.
            self.settle_mappings(epoch);
        }
        if pressure > self.pressure {
            let keep = self.idle_slot_count() / 2;
            while self.idle_slot_count() > keep {
                self.evict_oldest();
            }
        }
        self.pressure = pressure;
        self.trim_idle();
    }

    fn idle_slot_count(&self) -> usize {
        self.idle.len() + self.range_idle.len()
    }

    fn pinned_slot_count(&self) -> usize {
        self.recording.len()
            + self.mapping.len()
            + self.range_recording.len()
            + self.range_in_flight.len()
    }

    fn trim_idle(&mut self) {
        use nara_core::MemoryPressureLevel::*;
        let retained = match self.pressure {
            Nominal => self.max_slots,
            Elevated => self.max_slots / 4,
            Critical => 0,
        };
        let in_flight = self.pinned_slot_count();
        while self.idle_slot_count() > 0
            && (self.idle_slot_count() > retained
                || in_flight + self.idle_slot_count() > self.max_slots
                || self.cached_bytes > self.max_cached_bytes)
        {
            self.evict_oldest().expect("idle is nonempty");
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
                pressure: self.pressure,
                hard_limit_bytes,
                ..Self::with_budget(max_cached_bytes, max_single_bytes, max_slots)
            };
        }
        self.settle_mappings(epoch);
        self.trim_idle();
    }

    fn settle_mappings(&mut self, epoch: GpuEpoch) {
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
        for (mut arena, submission) in self.range_in_flight.extract_if(.., |(_, submission)| {
            submission.status() != GpuWorkStatus::Pending
        }) {
            if submission.status() == GpuWorkStatus::Complete {
                arena.cursor = 0;
                self.range_idle.push(arena);
            } else {
                self.cached_bytes -= arena.bytes();
            }
        }
        self.settle_uncached();
    }

    pub(super) fn recording_staging(&self) -> impl Iterator<Item = &GpuMapBuffer> {
        self.recording.iter().map(|upload| &upload.staging)
    }

    pub(super) fn has_recording_ranges(&self) -> bool {
        !self.range_recording.is_empty() || self.uncached_range_writes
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
        for mut arena in self.range_recording.drain(..) {
            match submission.map(GpuSubmission::status) {
                Some(GpuWorkStatus::Complete) => {
                    arena.cursor = 0;
                    self.range_idle.push(arena);
                }
                Some(GpuWorkStatus::Pending) => {
                    self.range_in_flight
                        .push((arena, submission.expect("pending submission").clone()));
                }
                _ => {
                    self.cached_bytes -= arena.bytes();
                }
            }
        }
        self.uncached_range_writes = false;
        let uncached = std::mem::take(&mut self.uncached_recording_bytes);
        if uncached > 0
            && let Some(submission) = submission
            && submission.status() == GpuWorkStatus::Pending
        {
            self.uncached_in_flight_bytes = self.uncached_in_flight_bytes.saturating_add(uncached);
            self.uncached_in_flight.push((uncached, submission.clone()));
        }
    }

    /// Suballocates a 4-byte-aligned (or usage-aligned) byte range inside a pooled frame ring
    /// buffer, packing multiple small per-pass uploads into a single GPU buffer per usage.
    pub fn upload_range(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<(wgpu::Buffer, Range<u64>), WgpuRenderError> {
        self.begin_frame(context.epoch());
        let limits = context.device().limits();
        let limit = limits.max_buffer_size;
        Self::validate_upload(label, bytes, limit)?;
        let length = bytes.len() as u64;
        let align = range_alignment(usage, &limits);
        let full_usage = usage | wgpu::BufferUsages::COPY_DST;
        for arena in self.range_recording.iter_mut().rev() {
            if arena.usage != full_usage {
                continue;
            }
            if let Some(start) = arena.cursor.checked_next_multiple_of(align)
                && let Some(end) = start.checked_add(length)
                && end <= arena.buffer.size()
            {
                context.queue().write_buffer(&arena.buffer, start, bytes);
                if cfg!(feature = "gpu-resource-stats") {
                    work.issued_buffer_write_calls += 1;
                    work.record_upload(bytes.len());
                }
                arena.cursor = end;
                self.use_counter = self.use_counter.saturating_add(1);
                arena.last_used = self.use_counter;
                return Ok((arena.buffer.clone(), start..end));
            }
        }
        if let Some((index, _)) = self
            .range_idle
            .iter()
            .enumerate()
            .filter(|(_, arena)| arena.usage == full_usage && arena.buffer.size() >= length)
            .min_by_key(|(_, arena)| (arena.buffer.size(), Reverse(arena.last_used)))
        {
            let mut arena = self.range_idle.swap_remove(index);
            context.queue().write_buffer(&arena.buffer, 0, bytes);
            if cfg!(feature = "gpu-resource-stats") {
                work.issued_buffer_write_calls += 1;
                work.record_upload(bytes.len());
            }
            arena.cursor = length;
            self.use_counter = self.use_counter.saturating_add(1);
            arena.last_used = self.use_counter;
            let buffer = arena.buffer.clone();
            self.range_recording.push(arena);
            return Ok((buffer, 0..length));
        }

        let aligned_limit = limit - limit % wgpu::COPY_BUFFER_ALIGNMENT;
        let aligned_max_single =
            self.max_single_bytes - self.max_single_bytes % wgpu::COPY_BUFFER_ALIGNMENT;
        let pinned_slots = self.pinned_slot_count();
        let idle_bytes = self.idle.iter().map(Upload::bytes).sum::<u64>()
            + self.range_idle.iter().map(RangeArena::bytes).sum::<u64>();
        let hard_free = self
            .hard_limit_bytes
            .checked_sub(self.uncached_recording_bytes)
            .and_then(|v| v.checked_sub(self.uncached_in_flight_bytes));
        let cached_free = hard_free
            .map(|hard| self.max_cached_bytes.min(hard))
            .and_then(|budget| budget.checked_sub(self.cached_bytes - idle_bytes));

        let cached_size = if pinned_slots < self.max_slots
            && length <= aligned_max_single
            && let Some(free) = cached_free
        {
            let min_chunk = MIN_RANGE_ARENA_BYTES
                .min(aligned_max_single)
                .min(self.max_cached_bytes)
                .max(wgpu::COPY_BUFFER_ALIGNMENT);
            let preferred = length
                .max(min_chunk)
                .checked_next_power_of_two()
                .unwrap_or(aligned_limit)
                .min(aligned_max_single)
                .min(aligned_limit);
            let rounded = length
                .checked_next_power_of_two()
                .unwrap_or(aligned_limit)
                .min(aligned_max_single)
                .min(aligned_limit);
            if preferred <= free {
                Some(preferred)
            } else if rounded <= free {
                Some(rounded)
            } else if length <= free {
                Some(length)
            } else {
                None
            }
        } else {
            None
        };

        let (size, cached) = match cached_size {
            Some(size) => {
                while self.idle_slot_count() > 0
                    && (pinned_slots + self.idle_slot_count() >= self.max_slots
                        || self.cached_bytes.saturating_add(size) > self.max_cached_bytes
                        || self.active_bytes().saturating_add(size) > self.hard_limit_bytes)
                {
                    self.evict_oldest().expect("idle is nonempty");
                }
                (size, true)
            }
            None => {
                self.admit_uncached(length)?;
                (length, false)
            }
        };

        let buffer = context.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage: full_usage,
            mapped_at_creation: false,
        });
        #[cfg(feature = "gpu-resource-stats")]
        {
            work.created_buffer_calls += 1;
            super::trace_gpu_alloc(
                "frame_range_arena",
                Some(label),
                format_args!("size={size} usage={full_usage:?}"),
            );
        }
        context.queue().write_buffer(&buffer, 0, bytes);
        if cfg!(feature = "gpu-resource-stats") {
            work.issued_buffer_write_calls += 1;
            work.record_upload(bytes.len());
        }
        if cached {
            self.use_counter = self.use_counter.saturating_add(1);
            self.cached_bytes += size;
            let result = buffer.clone();
            self.range_recording.push(RangeArena {
                usage: full_usage,
                buffer,
                cursor: length,
                last_used: self.use_counter,
            });
            Ok((result, 0..length))
        } else {
            self.uncached_recording_bytes = self.uncached_recording_bytes.saturating_add(size);
            self.uncached_range_writes = true;
            Ok((buffer, 0..length))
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
        let limit = context.device().limits().max_buffer_size;
        Self::validate_upload(label, bytes, limit)?;
        let request = (label, usage, bytes);
        let pooled = self.reserve_pooled(context.epoch(), limit, &[request]);
        if pooled.is_none() {
            self.admit_uncached((bytes.len() as u64).saturating_mul(2))?;
        }
        self.record_upload(context, encoder, work, request, pooled.map(|[slot]| slot))
    }

    /// Uploads streams in request order using only pooled staging/destination pairs.
    /// Capacity rejection leaves the ring, encoder and work counters untouched. Call
    /// [`Self::begin_frame`] to reclaim completed mappings before admission.
    pub fn upload_pooled_batch<const N: usize>(
        &mut self,
        context: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        requests: [(&'static str, wgpu::BufferUsages, &[u8]); N],
    ) -> Result<[wgpu::Buffer; N], WgpuRenderError> {
        let limit = context.device().limits().max_buffer_size;
        for &(label, _, bytes) in &requests {
            Self::validate_upload(label, bytes, limit)?;
        }
        let slots = self
            .reserve_pooled(context.epoch(), limit, &requests)
            .ok_or(WgpuRenderError::Capacity("frame ring pooled upload batch"))?;
        let mut buffers = [const { None }; N];
        for (i, slot) in slots.into_iter().enumerate() {
            buffers[i] = Some(
                self.record_upload(context, encoder, work, requests[i], Some(slot))?
                    .0,
            );
        }
        Ok(buffers.map(|buffer| buffer.expect("every reserved slot was uploaded")))
    }

    fn validate_upload(
        label: &'static str,
        bytes: &[u8],
        limit: u64,
    ) -> Result<(), WgpuRenderError> {
        let length = bytes.len() as u64;
        if length == 0 || !length.is_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT) {
            return Err(WgpuRenderError::Validation(format!(
                "{label}: upload must be nonempty and aligned to four bytes"
            )));
        }
        if length > limit {
            return Err(WgpuRenderError::Capacity(label));
        }
        Ok(())
    }

    fn reserve_pooled<const N: usize>(
        &mut self,
        epoch: GpuEpoch,
        limit: u64,
        requests: &[(&'static str, wgpu::BufferUsages, &[u8]); N],
    ) -> Option<[PooledSlot; N]> {
        // Recording and mapping pairs are pinned. Every idle pair can be replaced,
        // so fresh rounded sizes give an exact lower bound for the batch.
        let mut slots = [const {
            PooledSlot {
                size: 0,
                reuse: None,
            }
        }; N];
        if N == 0 {
            return Some(slots);
        }
        let mut free_slots = self.max_slots;
        let mut free_bytes = self.max_cached_bytes;
        let mut idle_bytes = 0;
        if self.epoch == Some(epoch) {
            free_slots = free_slots.checked_sub(self.pinned_slot_count())?;
            let hard = self
                .hard_limit_bytes
                .checked_sub(self.uncached_recording_bytes)?
                .checked_sub(self.uncached_in_flight_bytes)?;
            idle_bytes = self.idle.iter().map(Upload::bytes).sum::<u64>()
                + self.range_idle.iter().map(RangeArena::bytes).sum::<u64>();
            free_bytes = free_bytes
                .min(hard)
                .checked_sub(self.cached_bytes - idle_bytes)?;
        }
        let remaining_slots = free_slots.checked_sub(N)?;
        for (slot, &(_, _, bytes)) in slots.iter_mut().zip(requests) {
            let length = bytes.len() as u64;
            if length > self.max_single_bytes {
                return None;
            }
            slot.size = length
                .checked_next_power_of_two()?
                .min(limit - limit % wgpu::COPY_BUFFER_ALIGNMENT);
            free_bytes = free_bytes.checked_sub(slot.size.checked_mul(2)?)?;
        }

        // Admission succeeded. Claim large requests first so smaller ones cannot
        // steal their matches. Oversized reuse may spend only the remaining slack.
        if self.epoch != Some(epoch) {
            self.begin_frame(epoch);
        }
        let mut order: [usize; N] = std::array::from_fn(|i| i);
        order.sort_unstable_by_key(|&i| Reverse(slots[i].size));
        for i in order {
            let usage = requests[i].1 | wgpu::BufferUsages::COPY_DST;
            let slot = &mut slots[i];
            let best = self
                .idle
                .iter()
                .enumerate()
                .filter(|(_, pair)| {
                    pair.destination.usage() == usage && pair.destination.size() >= slot.size
                })
                .min_by_key(|(_, pair)| (pair.destination.size(), Reverse(pair.last_used)));
            if let Some((index, pair)) = best
                && let Some(left) = free_bytes.checked_sub(pair.bytes() - 2 * slot.size)
            {
                free_bytes = left;
                idle_bytes -= pair.bytes();
                self.cached_bytes -= pair.bytes();
                slot.reuse = Some(self.idle.swap_remove(index));
            }
        }
        while self.idle_slot_count() > remaining_slots || idle_bytes > free_bytes {
            idle_bytes -= self
                .evict_oldest()
                .expect("only idle pairs exceed reservation");
        }
        Some(slots)
    }

    fn record_upload(
        &mut self,
        context: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        (label, usage, bytes): (&'static str, wgpu::BufferUsages, &[u8]),
        pooled: Option<PooledSlot>,
    ) -> Result<(wgpu::Buffer, GpuAllocationId), WgpuRenderError> {
        let length = bytes.len() as u64;
        let cache = pooled.is_some();
        let (size, reuse) = pooled.map_or((length, None), |slot| (slot.size, slot.reuse));
        let mut slot = if let Some(slot) = reuse {
            slot
        } else {
            let device = context.device();
            let usage = usage | wgpu::BufferUsages::COPY_DST;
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
                super::trace_gpu_alloc(
                    "frame_upload_pair",
                    Some(label),
                    format_args!("size={size} usage={usage:?}"),
                );
            }
            Upload {
                staging,
                destination,
                last_used: 0,
                allocation: GpuAllocation::default(),
            }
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
            if self.evict_oldest().is_none() {
                return Err(WgpuRenderError::ByteBudget {
                    resource: "frame ring upload buffers",
                    requested: pair_bytes,
                    used: active,
                    limit: self.hard_limit_bytes,
                });
            }
            active = self.active_bytes();
        }
        Ok(())
    }

    fn evict_oldest(&mut self) -> Option<u64> {
        let pair = self
            .idle
            .iter()
            .enumerate()
            .min_by_key(|(_, slot)| slot.last_used)
            .map(|(index, slot)| (index, slot.last_used));
        let range = self
            .range_idle
            .iter()
            .enumerate()
            .min_by_key(|(_, arena)| arena.last_used)
            .map(|(index, arena)| (index, arena.last_used));
        let bytes = match (pair, range) {
            (Some((i, p_used)), Some((_, r_used))) if p_used <= r_used => {
                self.idle.swap_remove(i).bytes()
            }
            (_, Some((i, _))) => self.range_idle.swap_remove(i).bytes(),
            (Some((i, _)), None) => self.idle.swap_remove(i).bytes(),
            (None, None) => return None,
        };
        self.cached_bytes -= bytes;
        Some(bytes)
    }
}
