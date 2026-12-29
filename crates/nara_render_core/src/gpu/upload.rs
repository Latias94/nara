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

struct ResidentAllocation {
    buffer: wgpu::Buffer,
    owner: GpuAllocation,
    epoch: GpuEpoch,
}

/// Persistent queue-written data. Update once before its consumers in a submission.
/// For independent per-pass snapshots use FrameRingBuffer instead.
pub struct ResidentBuffer {
    label: &'static str,
    usage: Usage,
    resident: Option<ResidentAllocation>,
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
        if !usage.intersects(kinds) || !(kinds | Usage::COPY_SRC | Usage::COPY_DST).contains(usage)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid resident buffer usage",
            ));
        }
        Ok(Self {
            label,
            usage: usage | Usage::COPY_DST,
            resident: None,
            len: 0,
        })
    }
    pub fn capacity_bytes(&self) -> u64 {
        self.buffer().map_or(0, wgpu::Buffer::size)
    }
    pub fn len_bytes(&self) -> usize {
        self.len
    }
    pub fn buffer(&self) -> Option<&wgpu::Buffer> {
        self.resident.as_ref().map(|r| &r.buffer)
    }
    pub fn allocation_id(&self) -> Option<GpuAllocationId> {
        self.resident.as_ref().map(|r| r.owner.id())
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
        let bytes = bytemuck::cast_slice(values);
        let epoch = context.gpu_context().epoch();
        if self.resident.as_ref().is_some_and(|r| r.epoch != epoch) {
            self.resident = None;
            self.len = 0;
        }
        let capacity = self.capacity_bytes();
        if bytes.len() as u64 > capacity {
            let limit = context.device.limits().max_buffer_size;
            if let Some(size) = growth(capacity, bytes.len() as u64, limit)? {
                self.resident = Some(ResidentAllocation {
                    buffer: context.create_buffer(&wgpu::BufferDescriptor {
                        label: Some(self.label),
                        size,
                        usage: self.usage,
                        mapped_at_creation: false,
                    }),
                    owner: GpuAllocation::default(),
                    epoch,
                });
                self.len = 0;
            }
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
