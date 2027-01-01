use super::*;

// Unlike submitted history, this mirror tracks actual queue writes, including writes
// made before a recording was rejected. The next replay compares against those bytes.
#[derive(Default)]
pub(super) struct PoseBuffer {
    pub(super) used: u64,
    pub(super) buffer: Option<ResidentBuffer>,
    dirty: DirtyRangePolicy,
    pub(super) mirror: PoseMirror,
}

#[derive(Default)]
pub(super) struct PoseMirror {
    resident: Vec<DrawData>,
    pub(super) revisions: Vec<u64>,
    pub(super) stats: PoseUploadStats,
}

#[derive(Default, Debug, PartialEq)]
pub(super) struct PoseUploadStats {
    pub(super) uploaded_bytes: usize,
    pub(super) write_calls: usize,
}

pub(super) fn pose_changes(
    resident: &[DrawData],
    next: &[DrawData],
    mut hints: Option<(&mut [u64], &[u64])>,
) -> Vec<Range<usize>> {
    let mut spans: Vec<Range<usize>> = Vec::new();
    let mut count = 0;
    let hints_valid = hints
        .as_ref()
        .is_some_and(|(old, new)| old.len() == next.len() && new.len() == next.len());
    if !hints_valid {
        hints = None;
    }
    for (chunk, data) in next.chunks(64).enumerate() {
        let start = 64 * chunk;
        let range = start..start + data.len();
        if let Some((old, new)) = hints.as_mut() {
            let old_chunk = &mut old[range.clone()];
            let new_chunk = &new[range.clone()];
            let matched = old_chunk == new_chunk;
            if !matched {
                old_chunk.copy_from_slice(new_chunk);
            }
            if matched && !new_chunk.contains(&0) {
                continue;
            }
        } else if let Some(old) = resident.get(range)
            && bytemuck::cast_slice::<_, u8>(old) == bytemuck::cast_slice::<_, u8>(data)
        {
            continue;
        }
        for (offset, pose) in data.iter().enumerate() {
            let i = start + offset;
            if resident
                .get(i)
                .is_some_and(|old| bytemuck::bytes_of(old) == bytemuck::bytes_of(pose))
            {
                continue;
            }
            if let Some(last) = spans.last_mut()
                && i <= last.end + 4
            {
                count += i + 1 - last.end;
                last.end = i + 1;
            } else {
                spans.push(i..i + 1);
                count += 1;
            }
            if spans.len() > 16 || count > next.len() / 2 {
                if let Some((old, new)) = hints.as_mut() {
                    let tail = start + data.len();
                    old[tail..].copy_from_slice(&new[tail..]);
                }
                return std::iter::once(0..next.len()).collect();
            }
        }
    }
    spans
}

impl PoseBuffer {
    pub(super) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        frame: u64,
        data: &[DrawData],
        revisions: &[u64],
    ) -> GpuResult<(&wgpu::Buffer, Option<GpuAllocationId>)> {
        self.used = frame;
        let bytes = std::mem::size_of_val(data) as u64;
        let limits = context.device.limits();
        let limit = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        if bytes == 0 || bytes > limit {
            return Err(HISTORY_CAPACITY);
        }
        if self.buffer.is_none() {
            // PoseMirror already bounds the span count and decides when to refresh
            // the entire stream. Keep its byte counters exact.
            self.dirty = DirtyRangePolicy::new(1.0);
            self.buffer = Some(ResidentBuffer::new(
                "nara_3d_previous_poses",
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            )?);
        }
        let buffer = self.buffer.as_mut().ok_or(HISTORY_CAPACITY)?;
        if buffer.capacity_bytes() < bytes {
            self.mirror.resident.clear();
            self.mirror.revisions.clear();
        }
        self.mirror.update(data, revisions, |offset, bytes| {
            let start = offset as usize;
            self.dirty.mark(start..start + bytes.len());
        })?;
        buffer.upload(context, data, &mut self.dirty)?;
        Ok((
            buffer.buffer().ok_or(HISTORY_CAPACITY)?,
            buffer.allocation_id(),
        ))
    }
}

impl PoseMirror {
    pub(super) fn update(
        &mut self,
        data: &[DrawData],
        revisions: &[u64],
        mut write: impl FnMut(u64, &[u8]),
    ) -> GpuResult {
        self.resident
            .try_reserve(data.len().saturating_sub(self.resident.len()))
            .map_err(|_| HISTORY_CAPACITY)?;
        let spans = if self.revisions.len() == revisions.len() && revisions.len() == data.len() {
            pose_changes(&self.resident, data, Some((&mut self.revisions, revisions)))
        } else {
            let spans = pose_changes(&self.resident, data, None);
            self.revisions.clear();
            self.revisions.extend_from_slice(revisions);
            spans
        };
        self.resident.resize(data.len(), DrawData::zeroed());
        self.stats = PoseUploadStats::default();
        for span in spans {
            let bytes = bytemuck::cast_slice(&data[span.clone()]);
            write((span.start * size_of::<DrawData>()) as u64, bytes);
            self.stats.uploaded_bytes += bytes.len();
            self.stats.write_calls += 1;
            self.resident[span.clone()].copy_from_slice(&data[span]);
        }
        Ok(())
    }
}
