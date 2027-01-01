//! A submission-scoped vertex arena. Reserve a fresh write span, record all consumers
//! (including motion reads), then commit the ticket or discard the unsubmitted batch.
use super::{ComputeBuffer, GpuContext, GpuEpoch, WgpuRenderError, invalid};
use crate::gpu::{SubmissionTicket, mesh_asset::MeshKey};
use std::{collections::HashMap, ops::Range};

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DeformedVertex {
    pub position: [f32; 4],
    pub normal: [f32; 4],
    pub tangent: [f32; 4],
}
const STRIDE: u64 = size_of::<DeformedVertex>() as u64;
const _: () = assert!(STRIDE == 48);

#[derive(Clone, Hash, Eq, PartialEq)]
pub struct DeformationKey {
    pub mesh: MeshKey,
    pub lod: u16,
    pub palette_owner: u64,
    pub palette_generation: u64,
    pub palette_slot: u32,
    pub morph_signature: u64,
    pub output_layout: u8,
    pub winding: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeformedAllocation {
    /// Byte range to write. Bind only this slice so arrayLength matches the vertex count.
    pub current: Range<u64>,
    /// Last submitted pose, valid through completion of this batch's ticket.
    pub previous: Option<Range<u64>>,
}

/// One buffer per epoch. Ranges rotate between write and history roles. A slow GPU
/// can temporarily pin extra spans, but the arena never grows beyond its byte budget.
pub struct DeformedVertexPool {
    epoch: GpuEpoch,
    budget: u64,
    alignment: u64,
    binding_limit: u64,
    buffer: Option<ComputeBuffer>,
    free: Vec<Range<u64>>,
    current: HashMap<DeformationKey, Range<u64>>,
    pending: HashMap<DeformationKey, Range<u64>>,
    retired: Vec<(u64, Range<u64>)>,
    last_serial: u64,
}

impl DeformedVertexPool {
    /// CPU planning is independent of buffer creation. Offsets obey storage alignment.
    pub fn new(
        epoch: GpuEpoch,
        budget: u64,
        limits: &wgpu::Limits,
    ) -> Result<Self, WgpuRenderError> {
        ComputeBuffer::validate(budget, Self::usage(), limits)?;
        Ok(Self {
            epoch,
            budget,
            binding_limit: super::core_limits(limits).max_storage_buffer_binding_size,
            alignment: u64::from(limits.min_storage_buffer_offset_alignment.max(4)),
            buffer: None,
            free: std::iter::once(0..budget).collect(),
            current: HashMap::new(),
            pending: HashMap::new(),
            retired: Vec::new(),
            last_serial: 0,
        })
    }
    fn usage() -> wgpu::BufferUsages {
        use wgpu::BufferUsages as U;
        U::STORAGE | U::VERTEX | U::COPY_DST | U::COPY_SRC
    }
    /// Allocate under the renderer's existing GPU owner and error scope.
    /// The async standalone path acquires its own owner and cannot nest here.
    pub fn prepare_in_frame(
        &mut self,
        context: &mut crate::gpu::RenderPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        super::check_epoch(context.gpu_context(), self.epoch)?;
        let limits = context.device.limits();
        if !self
            .alignment
            .is_multiple_of(u64::from(limits.min_storage_buffer_offset_alignment))
        {
            return Err(invalid("deformation arena alignment mismatch"));
        }
        ComputeBuffer::validate(self.budget, Self::usage(), &limits)?;
        self.buffer.get_or_insert_with(|| {
            ComputeBuffer::from_validated(
                context.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("nara_deformed_vertices"),
                    size: self.budget,
                    usage: Self::usage(),
                    mapped_at_creation: false,
                }),
                self.epoch,
            )
        });
        Ok(())
    }

    pub async fn prepare_async(
        &mut self,
        gpu: &GpuContext,
    ) -> Result<&ComputeBuffer, WgpuRenderError> {
        super::check_epoch(gpu, self.epoch)?;
        if !self.alignment.is_multiple_of(u64::from(
            gpu.device().limits().min_storage_buffer_offset_alignment,
        )) {
            return Err(invalid("deformation arena alignment mismatch"));
        }
        if self.buffer.is_none() {
            self.buffer = Some(
                ComputeBuffer::new_async(gpu, "nara_deformed_vertices", self.budget, Self::usage())
                    .await?,
            );
        }
        Ok(self.buffer.as_ref().expect("prepared arena"))
    }
    pub fn buffer(&self) -> Option<&ComputeBuffer> {
        self.buffer.as_ref()
    }
    pub fn active_entries(&self) -> usize {
        self.current.len()
            + self
                .pending
                .keys()
                .filter(|key| !self.current.contains_key(*key))
                .count()
    }
    /// Live payload bytes, excluding alignment gaps and retired history.
    pub fn active_bytes(&self) -> u64 {
        self.current
            .values()
            .chain(self.pending.values())
            .map(|r| r.end - r.start)
            .sum()
    }
    pub fn retired_bytes(&self) -> u64 {
        self.retired.iter().map(|(_, r)| r.end - r.start).sum()
    }
    pub fn allocate(
        &mut self,
        key: DeformationKey,
        vertices: u32,
    ) -> Result<DeformedAllocation, WgpuRenderError> {
        if vertices == 0 || self.pending.contains_key(&key) {
            return Err(invalid("empty or duplicate deformation in batch"));
        }
        let size = u64::from(vertices) * STRIDE;
        if size > self.binding_limit {
            return Err(WgpuRenderError::Capacity("deformed vertex slice"));
        }
        let (i, start) = self
            .free
            .iter()
            .enumerate()
            .find_map(|(i, r)| {
                let start = r.start.checked_next_multiple_of(self.alignment)?;
                (start + size <= r.end).then_some((i, start))
            })
            .ok_or(WgpuRenderError::Capacity("deformed vertex arena"))?;
        let current = start..start + size;
        let slot = self.free.remove(i);
        if slot.end > current.end {
            self.free.insert(i, current.end..slot.end);
        }
        if slot.start < start {
            self.free.insert(i, slot.start..start);
        }
        let previous = self
            .current
            .get(&key)
            .filter(|r| r.end - r.start == size)
            .cloned();
        self.pending.insert(key, current.clone());
        Ok(DeformedAllocation { current, previous })
    }
    /// Commit only after successful submission. The previous pose's last reader is
    /// this ticket, even when the ticket that originally wrote it already completed.
    pub fn commit(&mut self, ticket: SubmissionTicket) -> Result<(), WgpuRenderError> {
        if ticket.epoch != self.epoch || ticket.serial <= self.last_serial {
            return Err(WgpuRenderError::StaleSubmission);
        }
        self.last_serial = ticket.serial;
        for (key, span) in self.pending.drain() {
            if let Some(old) = self.current.insert(key, span) {
                self.retired.push((ticket.serial, old));
            }
        }
        Ok(())
    }
    /// Commit an exhaustive frame. Keys absent from it can no longer supply
    /// consecutive history, including draws which fell back under budget pressure.
    pub fn commit_frame(&mut self, ticket: SubmissionTicket) -> Result<(), WgpuRenderError> {
        if ticket.epoch != self.epoch || ticket.serial <= self.last_serial {
            return Err(WgpuRenderError::StaleSubmission);
        }
        self.retired
            .extend(self.current.drain().map(|(_, span)| (ticket.serial, span)));
        std::mem::swap(&mut self.pending, &mut self.current);
        self.last_serial = ticket.serial;
        Ok(())
    }
    pub fn cancel(&mut self, key: &DeformationKey) {
        if let Some(span) = self.pending.remove(key) {
            self.free.push(span);
            self.coalesce();
        }
    }
    pub fn discard(&mut self) {
        self.free.extend(self.pending.drain().map(|(_, span)| span));
        self.coalesce();
    }
    /// Remove a host after its last submitted use.
    pub fn release(&mut self, key: &DeformationKey) -> Result<(), WgpuRenderError> {
        if self.pending.contains_key(key) {
            return Err(invalid(
                "commit or discard the pending deformation before release",
            ));
        }
        if let Some(span) = self.current.remove(key) {
            self.retired.push((self.last_serial, span));
        }
        Ok(())
    }
    pub fn retire_completed(&mut self, completed_serial: u64) {
        let before = self.free.len();
        self.retired.retain(|(serial, span)| {
            if *serial <= completed_serial {
                self.free.push(span.clone());
                false
            } else {
                true
            }
        });
        if self.free.len() != before {
            self.coalesce();
        }
    }
    fn coalesce(&mut self) {
        self.free.sort_unstable_by_key(|span| span.start);
        self.free.dedup_by(|next, prior| {
            if prior.end == next.start {
                prior.end = next.end;
                true
            } else {
                false
            }
        });
    }
}

#[test]
fn exhaustive_frames_discard_aborted_writes_and_expire_budget_misses() {
    let epoch = crate::gpu::DeviceLifecycle::default()
        .begin_request()
        .unwrap();
    let ticket = |serial| SubmissionTicket { epoch, serial };
    let key = DeformationKey {
        mesh: MeshKey(std::sync::Arc::new(
            nara_asset::model::MeshAsset::new(
                vec![
                    nara_core::Vec3::ZERO,
                    nara_core::Vec3::X,
                    nara_core::Vec3::Y,
                ],
                vec![0, 1, 2],
                Default::default(),
            )
            .unwrap(),
        )),
        lod: 0,
        palette_owner: 1,
        palette_generation: 0,
        palette_slot: 0,
        morph_signature: 0,
        output_layout: 0,
        winding: 0,
    };
    let mut pool = DeformedVertexPool::new(epoch, 512, &wgpu::Limits::default()).unwrap();
    let first = pool.allocate(key.clone(), 3).unwrap();
    pool.commit_frame(ticket(1)).unwrap();
    let aborted = pool.allocate(key.clone(), 3).unwrap();
    pool.discard();
    let retry = pool.allocate(key.clone(), 3).unwrap();
    assert_eq!(retry, aborted);
    assert_eq!(retry.previous, Some(first.current));
    pool.commit_frame(ticket(3)).unwrap();
    pool.retire_completed(2);
    assert!(pool.allocate(key.clone(), 3).is_err());
    pool.commit_frame(ticket(4)).unwrap();
    pool.retire_completed(3);
    assert_eq!(pool.retired_bytes(), 144);
    assert!(pool.allocate(key, 3).unwrap().previous.is_none());
}
