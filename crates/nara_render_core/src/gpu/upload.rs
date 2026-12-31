use std::{marker::PhantomData, ops::Range};

use bytemuck::NoUninit;
use wgpu::BufferUsages as Usage;

use super::{GpuAllocation, GpuAllocationId, GpuEpoch, RenderPassContext, WgpuRenderError};

const ALIGN: usize = wgpu::COPY_BUFFER_ALIGNMENT as usize;

/// Sorted disjoint dirty byte ranges. Clearing retains storage for the next update.
pub struct DirtyRangePolicy {
    ranges: Vec<Range<usize>>,
    full_ratio: f32,
}

impl Default for DirtyRangePolicy {
    fn default() -> Self {
        Self::new(0.5)
    }
}

impl DirtyRangePolicy {
    /// At or above this fraction of dirty bytes, issue one full upload. Zero forces a
    /// full upload on every change. Values are clamped to [0, 1].
    pub fn new(full_ratio: f32) -> Self {
        Self {
            ranges: Vec::new(),
            full_ratio: if full_ratio.is_nan() {
                0.5
            } else {
                full_ratio.clamp(0.0, 1.0)
            },
        }
    }

    pub fn clear(&mut self) {
        self.ranges.clear();
    }
    pub fn ranges(&self) -> &[Range<usize>] {
        &self.ranges
    }

    pub fn mark_elements<T>(&mut self, elements: Range<usize>) {
        let size = size_of::<T>();
        self.mark(elements.start.saturating_mul(size)..elements.end.saturating_mul(size));
    }

    pub fn mark(&mut self, mut range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        let first = self.ranges.partition_point(|r| r.end < range.start);
        let end = first + self.ranges[first..].partition_point(|r| r.start <= range.end);
        if first == end {
            self.ranges.insert(first, range);
        } else {
            range.start = range.start.min(self.ranges[first].start);
            range.end = range.end.max(self.ranges[end - 1].end);
            self.ranges[first] = range;
            self.ranges.drain(first + 1..end);
        }
    }

    /// Clips to the logical length and merges writes sharing a four-byte queue word.
    /// The last word may extend beyond the payload and is zero-padded by the writer.
    fn prepare(&mut self, previous_len: usize, len: usize) {
        self.mark(previous_len..len);
        let mut count = 0;
        let mut dirty = 0;
        for i in 0..self.ranges.len() {
            let r = &self.ranges[i];
            if r.start >= len {
                break;
            }
            dirty += r.end.min(len) - r.start;
            let start = r.start / ALIGN * ALIGN;
            let end = r.end.min(len).next_multiple_of(ALIGN);
            if count > 0 && self.ranges[count - 1].end >= start {
                self.ranges[count - 1].end = end;
            } else {
                self.ranges[count] = start..end;
                count += 1;
            }
        }
        self.ranges.truncate(count);
        if dirty != 0 && dirty as f32 / len as f32 >= self.full_ratio {
            self.ranges.truncate(1);
            self.ranges[0] = 0..len.next_multiple_of(ALIGN);
        }
    }
}

/// A pass-owned allocation. Its ID stops being live when the owner retires, even if
/// a cached bind group still holds a native reference.
pub struct MeteredAllocation<T> {
    resource: T,
    owner: GpuAllocation,
    epoch: GpuEpoch,
    bytes: u64,
    reservation: Option<super::GpuByteReservation>,
}
impl<T> MeteredAllocation<T> {
    pub fn epoch(&self) -> GpuEpoch {
        self.epoch
    }
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
    pub fn id(&self) -> GpuAllocationId {
        self.owner.id()
    }
    pub fn get(&self, epoch: GpuEpoch) -> Result<&T, WgpuRenderError> {
        if self.epoch != epoch {
            return Err(WgpuRenderError::StaleSubmission);
        }
        Ok(&self.resource)
    }
}

/// Shared device accounting for view, overlay and submission passes. Writes are queued
/// before all encoded consumers. Encoder-ordered copies use upload_buffer instead.
pub struct PassUploads<'a> {
    pub(super) gpu: &'a super::GpuContext,
    pub(super) resources: &'a mut super::GpuFrameResources,
    pub(super) work: &'a mut super::WgpuNativeWorkStats,
}
impl PassUploads<'_> {
    fn allocate<T>(
        &mut self,
        bytes: u64,
        budget: Option<&super::GpuByteBudget>,
        create: impl FnOnce(&wgpu::Device) -> T,
    ) -> Result<MeteredAllocation<T>, WgpuRenderError> {
        let reservation = budget
            .map(|b| {
                b.reserve(bytes).ok_or(WgpuRenderError::ByteBudget {
                    resource: "pass allocation",
                    requested: bytes,
                    used: b.used(),
                    limit: b.limit(),
                })
            })
            .transpose()?;
        let resource = create(self.gpu.device());
        if cfg!(feature = "gpu-resource-stats") {
            self.work.pass_allocation_bytes = self.work.pass_allocation_bytes.saturating_add(bytes);
        }
        Ok(MeteredAllocation {
            resource,
            owner: GpuAllocation::default(),
            epoch: self.gpu.epoch(),
            bytes,
            reservation,
        })
    }
    pub fn create_buffer(
        &mut self,
        desc: &wgpu::BufferDescriptor<'_>,
        budget: Option<&super::GpuByteBudget>,
    ) -> Result<MeteredAllocation<wgpu::Buffer>, WgpuRenderError> {
        let buffer = self.allocate(desc.size, budget, |device| device.create_buffer(desc))?;
        if cfg!(feature = "gpu-resource-stats") {
            self.work.created_buffer_calls += 1;
            super::trace_gpu_alloc(
                "upload_buffer",
                desc.label,
                format_args!("size={} usage={:?}", desc.size, desc.usage),
            );
        }
        Ok(buffer)
    }
    pub fn create_texture(
        &mut self,
        desc: &wgpu::TextureDescriptor<'_>,
        budget: Option<&super::GpuByteBudget>,
    ) -> Result<MeteredAllocation<wgpu::Texture>, WgpuRenderError> {
        let bytes = super::texture_cache::estimated_allocation_bytes(
            desc,
            self.gpu.memoryless_attachments(),
        );
        let texture = self.allocate(bytes, budget, |device| device.create_texture(desc))?;
        if cfg!(feature = "gpu-resource-stats") {
            self.work.created_texture_calls += 1;
            super::trace_gpu_alloc(
                "upload_texture",
                desc.label,
                format_args!(
                    "size={}x{}x{} fmt={:?}",
                    desc.size.width, desc.size.height, desc.size.depth_or_array_layers, desc.format
                ),
            );
        }
        Ok(texture)
    }
    pub fn write_buffer(&mut self, buffer: &wgpu::Buffer, offset: u64, bytes: &[u8]) {
        self.resources.images.has_pending_queue_writes = true;
        self.gpu.queue().write_buffer(buffer, offset, bytes);
        if cfg!(feature = "gpu-resource-stats") {
            self.work.issued_buffer_write_calls += 1;
            self.work.record_upload(bytes.len());
        }
    }
    pub fn write_texture(
        &mut self,
        target: wgpu::TexelCopyTextureInfo<'_>,
        pixels: &[u8],
        layout: wgpu::TexelCopyBufferLayout,
        extent: wgpu::Extent3d,
    ) {
        self.resources.images.has_pending_queue_writes = true;
        self.gpu
            .queue()
            .write_texture(target, pixels, layout, extent);
        if cfg!(feature = "gpu-resource-stats") {
            self.work.issued_texture_write_calls += 1;
            self.work.record_upload(pixels.len());
        }
    }
    /// Keep the byte charge through queue completion even if the pass releases the owner.
    pub fn retain_charge<T>(&mut self, allocation: &MeteredAllocation<T>) {
        if let Some(charge) = &allocation.reservation {
            self.resources.queue_charges.push(Box::new(charge.clone()));
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BufferGrowth {
    Exact,
    #[default]
    PowerOfTwo,
}

/// Persistent queue-written data. Update once before its consumers in a submission.
/// For independent per-pass snapshots use FrameRingBuffer instead.
pub struct ResidentBuffer {
    label: &'static str,
    usage: Usage,
    resident: Option<MeteredAllocation<wgpu::Buffer>>,
    staged: Option<(
        crate::RenderPresentationStamp,
        MeteredAllocation<wgpu::Buffer>,
        usize,
    )>,
    growth: BufferGrowth,
    generation: u64,
    len: usize,
}

fn growth(capacity: u64, len: u64, limit: u64) -> Result<Option<u64>, WgpuRenderError> {
    if len <= capacity {
        return Ok(None);
    }
    let limit = limit / wgpu::COPY_BUFFER_ALIGNMENT * wgpu::COPY_BUFFER_ALIGNMENT;
    if len > limit {
        return Err(WgpuRenderError::Capacity("resident buffer size"));
    }
    Ok(Some(
        len.max(wgpu::COPY_BUFFER_ALIGNMENT)
            .checked_next_power_of_two()
            .unwrap_or(limit)
            .min(limit),
    ))
}

impl ResidentBuffer {
    pub fn new(label: &'static str, usage: Usage) -> Result<Self, WgpuRenderError> {
        let kinds = Usage::STORAGE | Usage::VERTEX | Usage::INDEX | Usage::UNIFORM;
        if !usage.intersects(kinds)
            || !(kinds | Usage::INDIRECT | Usage::COPY_SRC | Usage::COPY_DST).contains(usage)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid resident buffer usage",
            ));
        }
        Ok(Self {
            label,
            usage: usage | Usage::COPY_DST,
            staged: None,
            resident: None,
            growth: Default::default(),
            generation: 0,
            len: 0,
        })
    }
    #[must_use]
    pub fn with_growth(mut self, growth: BufferGrowth) -> Self {
        self.growth = growth;
        self
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn epoch(&self) -> Option<GpuEpoch> {
        self.resident.as_ref().map(|a| a.epoch)
    }
    pub fn capacity_bytes(&self) -> u64 {
        self.buffer().map_or(0, wgpu::Buffer::size)
    }
    pub fn len_bytes(&self) -> usize {
        self.len
    }
    pub fn buffer(&self) -> Option<&wgpu::Buffer> {
        self.resident.as_ref().map(|r| &r.resource)
    }
    pub fn allocation_id(&self) -> Option<GpuAllocationId> {
        self.resident.as_ref().map(|r| r.owner.id())
    }

    fn allocate_growth(
        &self,
        context: &mut PassUploads<'_>,
        len: u64,
        budget: Option<&super::GpuByteBudget>,
        replace: bool,
    ) -> Result<Option<MeteredAllocation<wgpu::Buffer>>, WgpuRenderError> {
        let current = if !replace && self.epoch() == Some(context.gpu.epoch()) {
            self.capacity_bytes()
        } else {
            0
        };
        let Some(capacity) = growth(current, len, context.gpu.device().limits().max_buffer_size)?
        else {
            return Ok(None);
        };
        let size = match self.growth {
            BufferGrowth::PowerOfTwo => capacity,
            BufferGrowth::Exact => len.next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT),
        };
        context
            .create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some(self.label),
                    size,
                    usage: self.usage,
                    mapped_at_creation: false,
                },
                budget,
            )
            .map(Some)
    }

    fn install(
        &mut self,
        allocation: MeteredAllocation<wgpu::Buffer>,
        len: usize,
        invalidate: impl FnOnce(GpuAllocationId),
    ) {
        if let Some(old) = self.resident.replace(allocation) {
            invalidate(old.id());
        }
        self.generation = self.generation.wrapping_add(1);
        self.len = len;
    }

    /// Stage uninitialized GPU scratch only when capacity or device changes.
    /// Returns whether a replacement needs settlement. Use recording() for bindings.
    pub fn stage_capacity(
        &mut self,
        context: &mut PassUploads<'_>,
        stamp: crate::RenderPresentationStamp,
        bytes: u64,
        budget: Option<&super::GpuByteBudget>,
    ) -> Result<bool, WgpuRenderError> {
        if self.staged.is_some() {
            return Err(WgpuRenderError::TargetsBusy);
        }
        let Some(buffer) = self.allocate_growth(context, bytes, budget, false)? else {
            return Ok(false);
        };
        self.staged = Some((stamp, buffer, 0));
        Ok(true)
    }

    /// Upload a complete replacement, leaving the old contents and caller's dirty
    /// ranges untouched until finish_staged commits the matching recording.
    pub fn stage_upload<T: NoUninit>(
        &mut self,
        context: &mut PassUploads<'_>,
        stamp: crate::RenderPresentationStamp,
        values: &[T],
        budget: Option<&super::GpuByteBudget>,
    ) -> Result<(), WgpuRenderError> {
        if self.staged.is_some() {
            return Err(WgpuRenderError::TargetsBusy);
        }
        let bytes = bytemuck::cast_slice(values);
        let buffer = self
            .allocate_growth(context, bytes.len() as u64, budget, true)?
            .ok_or(WgpuRenderError::InvalidTarget("empty replacement"))?;
        context.retain_charge(&buffer);
        write_range(
            bytes,
            0..bytes.len().next_multiple_of(ALIGN),
            |offset, data| context.write_buffer(&buffer.resource, offset, data),
        );
        self.staged = Some((stamp, buffer, bytes.len()));
        Ok(())
    }

    pub fn recording(&self) -> Option<&MeteredAllocation<wgpu::Buffer>> {
        self.staged
            .as_ref()
            .map(|(_, a, _)| a)
            .or(self.resident.as_ref())
    }

    /// Pass false on abort. A stale callback cannot settle a newer replacement.
    pub fn finish_staged(
        &mut self,
        stamp: crate::RenderPresentationStamp,
        submitted: bool,
        dirty: Option<&mut DirtyRangePolicy>,
        invalidate: impl FnOnce(GpuAllocationId),
    ) -> bool {
        let Some((_, allocation, len)) = self.staged.take_if(|entry| entry.0 == stamp) else {
            return false;
        };
        if submitted {
            self.install(allocation, len, invalidate);
            if len != 0
                && let Some(dirty) = dirty
            {
                dirty.clear();
            }
        }
        true
    }

    /// Supplies the complete CPU snapshot and dirty bytes since the last update. Growth,
    /// epoch changes and newly exposed tails are initialized even when no ranges were marked.
    /// Dirty state is consumed on success. Empty snapshots retain same-device capacity.
    pub fn upload<T: NoUninit>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        values: &[T],
        dirty: &mut DirtyRangePolicy,
    ) -> Result<(), WgpuRenderError> {
        self.upload_metered(&mut context.uploads(), values, dirty, None, |_| {})
    }

    /// Reserve the replacement alongside the live allocation, then invalidate bindings
    /// by old ID. Failed admission leaves the current allocation and dirty ranges intact.
    pub fn upload_metered<T: NoUninit>(
        &mut self,
        context: &mut PassUploads<'_>,
        values: &[T],
        dirty: &mut DirtyRangePolicy,
        budget: Option<&super::GpuByteBudget>,
        mut invalidate: impl FnMut(GpuAllocationId),
    ) -> Result<(), WgpuRenderError> {
        let bytes = bytemuck::cast_slice(values);
        if self.staged.is_some() {
            return Err(WgpuRenderError::TargetsBusy);
        }
        if let Some(allocation) =
            self.allocate_growth(context, bytes.len() as u64, budget, false)?
        {
            self.install(allocation, 0, &mut invalidate);
        } else if self.epoch().is_some_and(|old| old != context.gpu.epoch())
            && let Some(old) = self.resident.take()
        {
            invalidate(old.id());
            self.len = 0;
        }
        if let Some(allocation) = &self.resident {
            context.retain_charge(allocation);
        }
        dirty.prepare(self.len, bytes.len());
        if let Some(buffer) = self.buffer() {
            for range in dirty.ranges() {
                write_range(bytes, range.clone(), |offset, data| {
                    context.write_buffer(buffer, offset, data)
                });
            }
        }
        self.len = bytes.len();
        dirty.clear();
        Ok(())
    }
}

fn write_range(bytes: &[u8], range: Range<usize>, mut write: impl FnMut(u64, &[u8])) {
    let end = range.end.min(bytes.len()) / ALIGN * ALIGN;
    if end > range.start {
        write(range.start as u64, &bytes[range.start..end]);
    }
    if range.end > end {
        let mut tail = [0; ALIGN];
        tail[..bytes.len() - end].copy_from_slice(&bytes[end..]);
        write(end as u64, &tail);
    }
}

/// Byte range within a single frame payload, excluding inter-binding padding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameUploadSlice<T> {
    pub offset: u64,
    pub size: wgpu::BufferSize,
    marker: PhantomData<T>,
}

/// Packs already shader-layout-compatible data into one aligned FrameRingBuffer payload.
/// Reuse via clear after recording the payload. Offsets are relative to the upload base.
pub struct FrameUploadBuilder {
    bytes: Vec<u8>,
    uniform: (usize, u64),
    storage: (usize, u64),
    limit: u64,
}
impl FrameUploadBuilder {
    pub fn new(limits: &wgpu::Limits) -> Self {
        Self {
            bytes: Vec::new(),
            uniform: (
                (limits.min_uniform_buffer_offset_alignment as usize).max(ALIGN),
                limits.max_uniform_buffer_binding_size,
            ),
            storage: (
                (limits.min_storage_buffer_offset_alignment as usize).max(ALIGN),
                limits.max_storage_buffer_binding_size,
            ),
            limit: limits.max_buffer_size,
        }
    }
    pub fn clear(&mut self) {
        self.bytes.clear();
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn push_uniform<T: NoUninit>(
        &mut self,
        value: &T,
    ) -> Result<FrameUploadSlice<T>, WgpuRenderError> {
        self.push(std::slice::from_ref(value), self.uniform)
    }
    pub fn push_storage<T: NoUninit>(
        &mut self,
        values: &[T],
    ) -> Result<FrameUploadSlice<T>, WgpuRenderError> {
        if !size_of_val(values).is_multiple_of(wgpu::wgt::STORAGE_BINDING_SIZE_ALIGNMENT as usize) {
            return Err(WgpuRenderError::InvalidTarget(
                "unaligned storage binding size",
            ));
        }
        self.push(values, self.storage)
    }
    fn push<T: NoUninit>(
        &mut self,
        values: &[T],
        (alignment, binding_limit): (usize, u64),
    ) -> Result<FrameUploadSlice<T>, WgpuRenderError> {
        let data = bytemuck::cast_slice(values);
        let size = wgpu::BufferSize::new(data.len() as u64)
            .ok_or(WgpuRenderError::InvalidTarget("empty frame binding"))?;
        if size.get() > binding_limit {
            return Err(WgpuRenderError::Capacity("frame binding size"));
        }
        let overflow = WgpuRenderError::Capacity("frame upload payload");
        let offset = self
            .bytes
            .len()
            .checked_next_multiple_of(alignment)
            .ok_or_else(|| overflow.clone())?;
        let end = offset
            .checked_add(data.len())
            .and_then(|n| n.checked_next_multiple_of(ALIGN))
            .filter(|&n| n as u64 <= self.limit)
            .ok_or_else(|| overflow.clone())?;
        self.bytes
            .try_reserve(end - self.bytes.len())
            .map_err(|_| overflow)?;
        self.bytes.resize(offset, 0);
        self.bytes.extend_from_slice(data);
        self.bytes.resize(end, 0);
        Ok(FrameUploadSlice {
            offset: offset as u64,
            size,
            marker: PhantomData,
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/upload.rs"]
mod tests;
