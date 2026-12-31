use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock, RwLockReadGuard};
use std::{collections::HashMap, mem::size_of, ops::Range, sync::Arc};
use wgpu::BufferUsages;

use crate::gpu::{RenderPassContext, WgpuRenderError, ray_tracing::PooledMeshRtGeometry};
use nara_asset::model::{Indices, MeshAsset};
use nara_core::Aabb3d;
use nara_render_settings::PlatformTier;

use super::{MeshKey, Vertex, pack_vertices};

const VERTEX_STRIDE: u64 = size_of::<Vertex>() as u64;
const INDEX_STRIDE: u64 = size_of::<u32>() as u64;
const PAGE_VERTEX_BYTES: u64 = 4 * 1024 * 1024;
const PAGE_INDEX_BYTES: u64 = 2 * 1024 * 1024;
const DESKTOP_PAGE_VERTEX_BYTES: u64 = 32 * 1024 * 1024;
const DESKTOP_PAGE_INDEX_BYTES: u64 = 16 * 1024 * 1024;
const EMPTY_PAGE_GRACE: u64 = 64;
const DEFAULT_MAX_PAGES: usize = 64;
const DESKTOP_MAX_PAGES: usize = 256;
const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageCapacity {
    vertices: u32,
    indices: u32,
}

impl PageCapacity {
    pub fn new(limits: &wgpu::Limits) -> Self {
        Self::for_tier(limits, PlatformTier::WasmStandard)
    }

    pub fn for_tier(limits: &wgpu::Limits, tier: PlatformTier) -> Self {
        // RT builds read spans directly. Page capacity is independent of storage binding size.
        let (vertices, indices) = if tier == PlatformTier::Desktop {
            (DESKTOP_PAGE_VERTEX_BYTES, DESKTOP_PAGE_INDEX_BYTES)
        } else {
            (PAGE_VERTEX_BYTES, PAGE_INDEX_BYTES)
        };
        let max = limits.max_buffer_size;
        Self {
            vertices: (max.min(vertices) / VERTEX_STRIDE) as u32,
            indices: (max.min(indices) / INDEX_STRIDE) as u32,
        }
    }

    // The tier capacity is a ceiling. Grow both arenas together until the next
    // slab can hold the request, then give each stream at least its live span.
    fn slab(self, page_count: usize, required: Self, remaining: u64) -> Option<Self> {
        if required.vertices > self.vertices
            || required.indices > self.indices
            || required.bytes() > remaining
        {
            return None;
        }
        let max_scale = DESKTOP_PAGE_VERTEX_BYTES / PAGE_VERTEX_BYTES;
        let mut scale = 1u64 << page_count.min(max_scale.ilog2() as usize);
        let mut slab = loop {
            let candidate = Self {
                vertices: self.vertices.min(
                    (PAGE_VERTEX_BYTES.saturating_mul(scale) / VERTEX_STRIDE)
                        .min(u64::from(u32::MAX)) as u32,
                ),
                indices: self.indices.min(
                    (PAGE_INDEX_BYTES.saturating_mul(scale) / INDEX_STRIDE).min(u64::from(u32::MAX))
                        as u32,
                ),
            };
            if (candidate.vertices >= required.vertices && candidate.indices >= required.indices)
                || candidate == self
            {
                break candidate;
            }
            scale = scale.saturating_mul(2);
        };
        if slab.bytes() > remaining {
            let vertex_min = u64::from(required.vertices) * VERTEX_STRIDE;
            let index_min = u64::from(required.indices) * INDEX_STRIDE;
            let index_bytes = (remaining / 3).clamp(index_min, remaining - vertex_min);
            slab.vertices = slab
                .vertices
                .min(((remaining - index_bytes) / VERTEX_STRIDE) as u32);
            slab.indices = slab.indices.min((index_bytes / INDEX_STRIDE) as u32);
        }
        Some(slab)
    }

    fn bytes(self) -> u64 {
        u64::from(self.vertices) * VERTEX_STRIDE + u64::from(self.indices) * INDEX_STRIDE
    }

    fn page_budget(self, max_pages: usize, max_bytes: u64) -> usize {
        // Desktop pages can be smaller than their ceiling. Charge exact bytes at reservation.
        if self.bytes() > PAGE_VERTEX_BYTES + PAGE_INDEX_BYTES {
            return if max_bytes == 0 { 0 } else { max_pages };
        }
        max_bytes
            .checked_div(self.bytes())
            .unwrap_or(0)
            .min(max_pages as u64) as usize
    }

    pub fn fits(self, mesh: &MeshAsset) -> bool {
        mesh.attributes().skin.is_none()
            && mesh.morph_targets().is_empty()
            && mesh.aux().is_none()
            && (1..=self.vertices as usize).contains(&mesh.positions().len())
            && (1..=self.indices as usize).contains(&mesh.indices().len())
    }
}

/// Sorted disjoint free spans, in vertices or indices. Allocate from the lowest offset.
struct FreeList(Vec<Range<u32>>);

impl FreeList {
    fn new(capacity: u32) -> Self {
        Self(std::iter::once(0..capacity).collect())
    }

    fn find(&self, count: u32) -> Option<usize> {
        self.0
            .iter()
            .position(|span| span.end - span.start >= count)
    }

    fn take(&mut self, slot: usize, count: u32) -> u32 {
        let span = &mut self.0[slot];
        let start = span.start;
        span.start += count;
        if span.start == span.end {
            self.0.remove(slot);
        }
        start
    }

    fn free(&mut self, mut span: Range<u32>) {
        let at = self.0.partition_point(|free| free.end < span.start);
        if let Some(left) = self.0.get(at).filter(|left| left.end == span.start) {
            span.start = left.start;
            self.0.remove(at);
        }
        if let Some(right) = self.0.get(at).filter(|right| right.start == span.end) {
            span.end = right.end;
            self.0.remove(at);
        }
        self.0.insert(at, span);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Allocation {
    page_id: usize,
    base_vertex: u32,
    vertex_count: u32,
    first_index: u32,
    index_count: u32,
}

struct Page {
    capacity: PageCapacity,
    vertices: FreeList,
    indices: FreeList,
    live: usize,
    empty_since: Option<u64>,
    buffers: Option<PageBuffers>,
}

impl Page {
    fn new(capacity: PageCapacity) -> Self {
        Self {
            capacity,
            vertices: FreeList::new(capacity.vertices),
            indices: FreeList::new(capacity.indices),
            live: 0,
            empty_since: None,
            buffers: None,
        }
    }

    fn allocate(&mut self, page_id: usize, vertices: u32, indices: u32) -> Option<Allocation> {
        let vertex_slot = self.vertices.find(vertices)?;
        let index_slot = self.indices.find(indices)?;
        self.live += 1;
        self.empty_since = None;
        Some(Allocation {
            page_id,
            base_vertex: self.vertices.take(vertex_slot, vertices),
            vertex_count: vertices,
            first_index: self.indices.take(index_slot, indices),
            index_count: indices,
        })
    }

    fn free(&mut self, allocation: Allocation) {
        self.vertices
            .free(allocation.base_vertex..allocation.base_vertex + allocation.vertex_count);
        self.indices
            .free(allocation.first_index..allocation.first_index + allocation.index_count);
        self.live -= 1;
    }
}

#[derive(Clone)]
struct PageBuffers {
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
}

#[derive(Clone)]
pub struct PooledMesh {
    allocation: Allocation,
    buffers: PageBuffers,
    pub local_bounds: Aabb3d,
}

impl PooledMesh {
    /// Pool-local page slot, valid while this allocation is resident.
    pub fn page_id(&self) -> usize {
        self.allocation.page_id
    }

    /// Full-page indirect draws can keep both buffers bound across allocations.
    pub fn shares_page(&self, other: &Self) -> bool {
        self.buffers.vertices == other.buffers.vertices
            && self.buffers.indices == other.buffers.indices
    }

    pub fn base_vertex(&self) -> i32 {
        // Page sizes are capped well below i32::MAX vertices.
        self.allocation.base_vertex as i32
    }

    pub fn first_index(&self) -> u32 {
        self.allocation.first_index
    }

    pub fn bind(&self, pass: &mut wgpu::RenderPass<'_>, full_page: bool) {
        let a = self.allocation;
        let range = |size, offset: u32, count: u32, stride| {
            if full_page {
                0..size
            } else {
                u64::from(offset) * stride..u64::from(offset + count) * stride
            }
        };
        let PageBuffers { vertices, indices } = &self.buffers;
        let v = vertices.size();
        let i = indices.size();
        let vertex = range(v, a.base_vertex, a.vertex_count, VERTEX_STRIDE);
        let index = indices.slice(range(i, a.first_index, a.index_count, INDEX_STRIDE));
        pass.set_vertex_buffer(0, vertices.slice(vertex));
        pass.set_index_buffer(index, wgpu::IndexFormat::Uint32);
    }
}

struct Resident {
    allocation: Allocation,
    uploaded: bool,
    used: u64,
}

/// A read guard pins page spans until the build has been submitted. Cloning a
/// buffer handle alone would not prevent a concurrent prune from reusing its bytes.
#[derive(Clone)]
pub struct RtMeshPoolHandle(Arc<RwLock<RtMeshPoolIndex>>);

pub struct RtMeshPoolIndex {
    alive: bool,
    revision: u64,
    device_generation: u64,
    meshes: HashMap<MeshKey, (Allocation, PageBuffers)>,
}

impl Default for RtMeshPoolHandle {
    fn default() -> Self {
        Self(Arc::new(RwLock::new(RtMeshPoolIndex {
            alive: true,
            revision: 0,
            device_generation: 0,
            meshes: HashMap::new(),
        })))
    }
}

impl RtMeshPoolHandle {
    pub fn read(&self) -> RwLockReadGuard<'_, RtMeshPoolIndex> {
        self.0.read().unwrap_or_else(|e| e.into_inner())
    }
    fn write(&self) -> std::sync::RwLockWriteGuard<'_, RtMeshPoolIndex> {
        self.0.write().unwrap_or_else(|e| e.into_inner())
    }
    pub fn revision(&self) -> u64 {
        self.read().revision
    }
    pub fn is_alive(&self) -> bool {
        self.read().alive
    }
    /// For a whole scene, use one read guard and call its lookup for every mesh.
    pub fn lookup<'a>(&'a self, key: &'a MeshKey) -> Option<(usize, RtMeshLease<'a>)> {
        let index = self.read();
        let page = index.meshes.get(key)?.0.page_id;
        Some((page, RtMeshLease { index, key }))
    }
}

pub struct RtMeshLease<'a> {
    index: RwLockReadGuard<'a, RtMeshPoolIndex>,
    key: &'a MeshKey,
}
impl RtMeshLease<'_> {
    pub fn geometry(&self) -> PooledMeshRtGeometry<'_> {
        self.index.lookup(self.key).expect("leased RT mesh").1
    }
}
impl RtMeshPoolIndex {
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn is_alive(&self) -> bool {
        self.alive
    }
    pub fn lookup(&self, key: &MeshKey) -> Option<(usize, PooledMeshRtGeometry<'_>)> {
        let (key, (allocation, buffers)) = self.meshes.get_key_value(key)?;
        Some((
            allocation.page_id,
            buffers.geometry(key, *allocation, self.device_generation),
        ))
    }
    fn publish(
        &mut self,
        generation: u64,
        key: &MeshKey,
        allocation: Allocation,
        buffers: &PageBuffers,
    ) {
        self.device_generation = generation;
        self.meshes
            .insert(key.clone(), (allocation, buffers.clone()));
        self.revision += 1;
    }
    fn retain(&mut self, meshes: &HashMap<MeshKey, Resident>) {
        let before = self.meshes.len();
        self.meshes.retain(|key, _| meshes.contains_key(key));
        if before != self.meshes.len() {
            self.revision += 1;
        }
    }
}
impl PageBuffers {
    fn geometry<'a>(
        &'a self,
        key: &'a MeshKey,
        a: Allocation,
        device_generation: u64,
    ) -> PooledMeshRtGeometry<'a> {
        PooledMeshRtGeometry {
            vertex_buffer: &self.vertices,
            index_buffer: &self.indices,
            base_vertex: a.base_vertex,
            vertex_count: a.vertex_count,
            vertex_stride: VERTEX_STRIDE,
            first_index: a.first_index,
            index_count: a.index_count,
            key,
            device_generation,
        }
    }
}

#[cfg(not(target_family = "wasm"))]
const _: fn() = || {
    fn assert_send<T: Send>() {}
    fn assert_shared<T: Send + Sync>() {}
    assert_send::<MeshPool>();
    assert_shared::<RtMeshPoolHandle>();
};

impl Drop for MeshPool {
    fn drop(&mut self) {
        if let Some(handle) = self.rt.get() {
            let mut index = handle.write();
            index.alive = false;
            index.meshes.clear();
            index.revision += 1;
        }
    }
}

#[derive(Default)]
pub struct MeshPool {
    rt: OnceLock<RtMeshPoolHandle>,
    device_generation: u64,
    queue: Option<wgpu::Queue>,
    staging: Arc<AtomicU64>,
    retiring: Arc<AtomicU64>,
    pages: Vec<Option<Page>>,
    page_limit: Option<usize>,
    byte_limit: Option<u64>,
    capacity: Option<PageCapacity>,
    meshes: HashMap<MeshKey, Resident>,
    indices: Vec<u32>,
}

/// Allocated capacity includes the effective bytes. Never add these two figures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MeshPoolMemorySnapshot {
    pub allocated_page_bytes: u64,
    pub effective_used_bytes: u64,
    /// Pending upload payload, excluding driver alignment overhead.
    pub staging_bytes: u64,
    /// Detached pages awaiting queue completion.
    pub in_flight_retirement_bytes: u64,
    pub active_allocations: usize,
    pub page_count: usize,
    pub device_generation: u64,
}

impl Allocation {
    fn bytes(self) -> u64 {
        u64::from(self.vertex_count) * VERTEX_STRIDE + u64::from(self.index_count) * INDEX_STRIDE
    }
}

impl PageBuffers {
    fn bytes(&self) -> u64 {
        self.vertices.size() + self.indices.size()
    }
}

fn release_page(slot: &mut Option<Page>) -> u64 {
    slot.take()
        .and_then(|page| page.buffers)
        .map_or(0, |buffers| buffers.bytes())
}

// Dropping an abandoned encoder also drops the callback and releases its charge.
struct PendingBytes(Arc<AtomicU64>, u64);

impl PendingBytes {
    fn charge(counter: &Arc<AtomicU64>, bytes: u64) -> Self {
        counter.fetch_add(bytes, Ordering::Relaxed);
        Self(Arc::clone(counter), bytes)
    }
}

impl Drop for PendingBytes {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::Relaxed);
    }
}

impl MeshPool {
    pub fn rt_handle(&self) -> RtMeshPoolHandle {
        self.rt.get_or_init(Default::default).clone()
    }

    fn prune_rt(&self) {
        if let Some(handle) = self.rt.get() {
            handle.write().retain(&self.meshes);
        }
    }

    /// Attribute a page once across its uploaded meshes. The lowest live offset takes
    /// the slack, so summing charges never multiplies capacity by the number of meshes.
    /// Empty pages during the grace period remain visible in the pool snapshot only.
    pub fn visit_memory_charges(&self, mut visit: impl FnMut(&MeshKey, u64, u64)) {
        let mut pages = vec![(0_u64, u32::MAX); self.pages.len()];
        for mesh in self.meshes.values().filter(|mesh| mesh.uploaded) {
            let a = mesh.allocation;
            let (used, first) = &mut pages[a.page_id];
            *used += a.bytes();
            *first = (*first).min(a.base_vertex);
        }
        for (key, mesh) in &self.meshes {
            if !mesh.uploaded {
                continue;
            }
            let a = mesh.allocation;
            let (used, first) = pages[a.page_id];
            let slack = if a.base_vertex == first {
                self.pages[a.page_id]
                    .as_ref()
                    .and_then(|page| page.buffers.as_ref())
                    .map_or(0, |buffers| buffers.bytes().saturating_sub(used))
            } else {
                0
            };
            visit(key, a.bytes(), a.bytes() + slack);
        }
    }

    #[must_use]
    pub fn memory_snapshot(&self) -> MeshPoolMemorySnapshot {
        self.snapshot(self.stats(), self.meshes.values())
    }

    fn snapshot<'a>(
        &self,
        (page_count, allocated_page_bytes): (usize, u64),
        residents: impl Iterator<Item = &'a Resident>,
    ) -> MeshPoolMemorySnapshot {
        let mut snapshot = MeshPoolMemorySnapshot {
            page_count,
            allocated_page_bytes,
            device_generation: self.device_generation,
            staging_bytes: self.staging.load(Ordering::Relaxed),
            in_flight_retirement_bytes: self.retiring.load(Ordering::Relaxed),
            ..Default::default()
        };
        for resident in residents.filter(|mesh| mesh.uploaded) {
            snapshot.active_allocations += 1;
            snapshot.effective_used_bytes += resident.allocation.bytes();
        }
        snapshot
    }

    fn retire(&self, bytes: u64) {
        if bytes != 0
            && let Some(queue) = &self.queue
        {
            let pending = PendingBytes::charge(&self.retiring, bytes);
            queue.on_submitted_work_done(move || drop(pending));
        }
    }

    /// Evict all spans without changing the configured page budget.
    pub fn clear(&mut self) {
        self.retire(self.stats().1);
        self.pages.clear();
        self.meshes.clear();
        self.prune_rt();
    }

    /// Shrink between submissions, releasing empty pages first without renumbering survivors.
    pub fn set_budget(&mut self, capacity: PageCapacity, bytes: Option<u64>) {
        let max_pages = if bytes.is_some() {
            DESKTOP_MAX_PAGES
        } else {
            DEFAULT_MAX_PAGES
        };
        let bytes = bytes.unwrap_or(DEFAULT_MAX_BYTES);
        if self
            .capacity
            .replace(capacity)
            .is_some_and(|old| old != capacity)
        {
            // Existing free spans and GPU buffers belong to the previous page geometry.
            self.clear();
        }
        let limit = capacity
            .page_budget(max_pages, bytes)
            .max(usize::from(bytes > 0 && capacity.bytes() > 0));
        let same_pages = self.page_limit.replace(limit) == Some(limit);
        if self.byte_limit.replace(bytes) == Some(bytes) && same_pages {
            return;
        }
        let mut excess = self.pages.iter().flatten().count().saturating_sub(limit);
        let mut reserved: u64 = self
            .pages
            .iter()
            .flatten()
            .map(|p| p.capacity.bytes())
            .sum();
        if excess == 0 && reserved <= bytes {
            return;
        }
        let mut retired = 0;
        for empty_only in [true, false] {
            for slot in self.pages.iter_mut().rev() {
                if (excess > 0 || reserved > bytes)
                    && let Some(page) = slot
                    && (!empty_only || page.live == 0)
                {
                    reserved -= page.capacity.bytes();
                    retired += release_page(slot);
                    excess = excess.saturating_sub(1);
                }
            }
        }
        self.meshes
            .retain(|_, mesh| self.pages[mesh.allocation.page_id].is_some());
        self.prune_rt();
        self.retire(retired);
    }

    pub fn stats(&self) -> (usize, u64) {
        let mut stats = (0, 0);
        let pages = self.pages.iter().flatten();
        for page in pages.filter_map(|p| p.buffers.as_ref()) {
            stats.0 += 1;
            stats.1 += page.bytes();
        }
        stats
    }

    pub fn prune(&mut self, frame: u64) {
        // Never recycle a span during recording. Later submissions' queue uploads are
        // ordered after earlier draws from that span, even while those draws are in flight.
        let before = self.meshes.len();
        let rt = self.rt.get().map(RtMeshPoolHandle::read);
        self.meshes.retain(|key, resident| {
            let owners = 1 + usize::from(
                rt.as_ref()
                    .is_some_and(|index| index.meshes.contains_key(key)),
            );
            if frame.saturating_sub(resident.used) <= 3 && Arc::strong_count(&key.0) > owners {
                return true;
            }
            let allocation = resident.allocation;
            if let Some(page) = &mut self.pages[allocation.page_id] {
                page.free(allocation);
            }
            false
        });
        drop(rt);
        let mut retired = 0;
        for slot in &mut self.pages {
            if let Some(page) = slot
                && page.live == 0
                && frame.saturating_sub(*page.empty_since.get_or_insert(frame)) >= EMPTY_PAGE_GRACE
            {
                retired += release_page(slot);
            }
        }
        if before != self.meshes.len() {
            self.prune_rt();
        }
        self.retire(retired);
        while self.pages.last().is_some_and(Option::is_none) {
            self.pages.pop();
        }
    }

    // Reserve geometry during graph planning, so budget misses can take the direct route.
    pub fn admit(
        &mut self,
        key: &MeshKey,
        capacity: PageCapacity,
        frame: u64,
    ) -> Result<bool, &'static str> {
        if let Some(resident) = self.meshes.get_mut(key) {
            resident.used = frame;
            return Ok(true);
        }
        let mesh = &key.0;
        let capacity = *self.capacity.get_or_insert(capacity);
        if !capacity.fits(mesh) {
            return Ok(false);
        }
        self.meshes.try_reserve(1).map_err(|_| "3D pooled meshes")?;
        let counts = (mesh.positions().len() as u32, mesh.indices().len() as u32);
        let limit = *self
            .page_limit
            .get_or_insert_with(|| capacity.page_budget(DEFAULT_MAX_PAGES, DEFAULT_MAX_BYTES));
        let Some(allocation) = allocate_page(
            &mut self.pages,
            capacity,
            counts,
            limit,
            self.byte_limit.unwrap_or(DEFAULT_MAX_BYTES),
        )?
        else {
            return Ok(false);
        };
        self.meshes.insert(
            key.clone(),
            Resident {
                allocation,
                uploaded: false,
                used: frame,
            },
        );
        Ok(true)
    }

    /// Includes reservations made during planning, before GPU upload.
    pub fn resident_page_id(&self, key: &MeshKey) -> Option<usize> {
        self.meshes.get(key).map(|mesh| mesh.allocation.page_id)
    }

    /// Only uploaded triangle lists on opt-in devices are eligible. Build before pruning
    /// or reusing the allocation, as for a pooled raster draw.
    pub fn pooled_mesh_rt_geometry(&self, key: &MeshKey) -> Option<PooledMeshRtGeometry<'_>> {
        let (key, resident) = self.meshes.get_key_value(key)?;
        if !resident.uploaded || key.0.topology() != nara_asset::model::MeshTopology::TriangleList {
            return None;
        }
        let a = resident.allocation;
        let buffers = self.pages[a.page_id].as_ref()?.buffers.as_ref()?;
        if !buffers.vertices.usage().contains(BufferUsages::BLAS_INPUT) {
            return None;
        }
        Some(buffers.geometry(key, a, self.device_generation))
    }

    pub fn resident(&self, key: &MeshKey) -> Option<PooledMesh> {
        let resident = self.meshes.get(key).filter(|resident| resident.uploaded)?;
        let allocation = resident.allocation;
        Some(PooledMesh {
            allocation,
            buffers: self.pages[allocation.page_id].as_ref()?.buffers.clone()?,
            local_bounds: key.0.bounds(),
        })
    }

    pub fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        key: &MeshKey,
        vertices: &mut Vec<Vertex>,
    ) -> Result<Option<PooledMesh>, WgpuRenderError> {
        self.ensure_uploaded(context, key, vertices)?;
        Ok(self.resident(key))
    }

    /// Materialize an existing reservation before its first consumer, if any.
    pub fn ensure_uploaded(
        &mut self,
        context: &mut RenderPassContext<'_>,
        key: &MeshKey,
        vertices: &mut Vec<Vertex>,
    ) -> Result<(), WgpuRenderError> {
        let Some(resident) = self.meshes.get_mut(key) else {
            return Ok(());
        };
        if !resident.uploaded {
            let allocation = resident.allocation;
            let page = self.pages[allocation.page_id]
                .as_mut()
                .expect("reserved page");
            let capacity = page.capacity;
            let mesh = &key.0;
            let indices = match mesh.indices() {
                Indices::U16(indices) => {
                    self.indices.clear();
                    self.indices
                        .try_reserve(indices.len())
                        .map_err(|_| WgpuRenderError::Capacity("3D pooled mesh indices"))?;
                    self.indices.extend(indices.iter().copied().map(u32::from));
                    &self.indices
                }
                Indices::U32(indices) => indices,
            };
            pack_vertices(mesh, vertices);
            let buffers = page.buffers.get_or_insert_with(|| {
                let usage_flags = BufferUsages::COPY_DST;
                #[cfg(not(target_family = "wasm"))]
                let usage_flags = if context.gpu_context().supports_inline_ray_query() {
                    usage_flags | BufferUsages::BLAS_INPUT | BufferUsages::STORAGE
                } else {
                    usage_flags
                };
                let mut create = |label, size, usage| {
                    context.create_buffer(&wgpu::BufferDescriptor {
                        label: Some(label),
                        size,
                        usage: usage | usage_flags,
                        mapped_at_creation: false,
                    })
                };
                let v = u64::from(capacity.vertices) * VERTEX_STRIDE;
                let i = u64::from(capacity.indices) * INDEX_STRIDE;
                PageBuffers {
                    vertices: create("nara_3d_mesh_vertices", v, BufferUsages::VERTEX),
                    indices: create("nara_3d_mesh_indices", i, BufferUsages::INDEX),
                }
            });
            let base = u64::from(allocation.base_vertex) * VERTEX_STRIDE;
            let first = u64::from(allocation.first_index) * INDEX_STRIDE;
            context.write_buffer(&buffers.vertices, base, bytemuck::cast_slice(vertices));
            context.write_buffer(&buffers.indices, first, bytemuck::cast_slice(indices));
            self.device_generation = context.epoch.get();
            self.queue.get_or_insert_with(|| context.queue.clone());
            let pending = PendingBytes::charge(&self.staging, allocation.bytes());
            context
                .encoder
                .on_submitted_work_done(move || drop(pending));
            resident.uploaded = true;
            if buffers.vertices.usage().contains(BufferUsages::BLAS_INPUT)
                && mesh.topology() == nara_asset::model::MeshTopology::TriangleList
            {
                self.rt.get_or_init(Default::default).write().publish(
                    self.device_generation,
                    key,
                    allocation,
                    buffers,
                );
            }
        }
        Ok(())
    }
}

fn allocate_page(
    pages: &mut Vec<Option<Page>>,
    capacity: PageCapacity,
    (vertices, indices): (u32, u32),
    max_pages: usize,
    max_bytes: u64,
) -> Result<Option<Allocation>, &'static str> {
    for (id, page) in pages.iter_mut().enumerate() {
        if let Some(page) = page
            && let Some(a) = page.allocate(id, vertices, indices)
        {
            return Ok(Some(a));
        }
    }
    let id = pages
        .iter()
        .position(Option::is_none)
        .unwrap_or(pages.len());
    let count = pages.iter().flatten().count();
    if count >= max_pages {
        return Ok(None);
    }
    let reserved: u64 = pages.iter().flatten().map(|p| p.capacity.bytes()).sum();
    let Some(capacity) = capacity.slab(
        count,
        PageCapacity { vertices, indices },
        max_bytes.saturating_sub(reserved),
    ) else {
        return Ok(None);
    };
    if id == pages.len() {
        pages.try_reserve(1).map_err(|_| "3D mesh pool pages")?;
        pages.push(None);
    }
    let mut space = Page::new(capacity);
    let allocation = space
        .allocate(id, vertices, indices)
        .ok_or("3D mesh pool page")?;
    pages[id] = Some(space);
    Ok(Some(allocation))
}

#[test]
fn snapshot_separates_capacity_live_spans_and_pending_transfers() {
    let capacity = PageCapacity {
        vertices: 16,
        indices: 24,
    };
    let mut page = Page::new(capacity);
    let pool = MeshPool::default();
    let residents = [true, false].map(|uploaded| Resident {
        allocation: page.allocate(0, 4, 6).unwrap(),
        uploaded,
        used: 1,
    });
    let bytes = 4 * VERTEX_STRIDE + 24;
    let staging = PendingBytes::charge(&pool.staging, bytes);
    let retiring = PendingBytes::charge(&pool.retiring, capacity.bytes());
    let snapshot = pool.snapshot((1, capacity.bytes()), residents.iter());
    assert_eq!(snapshot.active_allocations, 1);
    assert_eq!(snapshot.effective_used_bytes, bytes);
    assert_eq!(snapshot.allocated_page_bytes, 4 * bytes);
    assert_eq!(snapshot.staging_bytes, bytes);
    assert_eq!(snapshot.in_flight_retirement_bytes, capacity.bytes());
    drop((staging, retiring));
    assert_eq!(pool.memory_snapshot(), MeshPoolMemorySnapshot::default());
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/mesh_pool.rs"]
mod tests;

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn rt_handle_follows_residency_and_expires_with_its_pool() {
    use nara_core::Vec3;
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop.enable = true;
    let gpu = crate::gpu::GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    let key = MeshKey(Arc::new(
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            Default::default(),
        )
        .unwrap(),
    ));
    let buffer = |usage| {
        gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_rt_test_page"),
            size: 512,
            usage,
            mapped_at_creation: false,
        })
    };
    let page = PageBuffers {
        vertices: buffer(BufferUsages::VERTEX),
        indices: buffer(BufferUsages::INDEX),
    };
    let mut pool = MeshPool::default();
    let handle = pool.rt_handle();
    let capacity = PageCapacity {
        vertices: 4,
        indices: 6,
    };
    for frame in [1, 6, 11, 16] {
        let before = handle.revision();
        assert!(pool.admit(&key, capacity, frame).unwrap());
        assert!(handle.lookup(&key).is_none());
        let allocation = pool.meshes[&key].allocation;
        handle
            .write()
            .publish(gpu.epoch().get(), &key, allocation, &page);
        assert!(handle.revision() > before);
        let reader = handle.clone();
        let mesh = key.clone();
        let vertices = std::thread::spawn(move || {
            let (id, lease) = reader.lookup(&mesh).unwrap();
            assert_eq!(id, 0);
            lease.geometry().vertex_buffer.clone()
        })
        .join()
        .unwrap();
        assert_eq!(vertices, page.vertices);
        let uploaded = handle.revision();
        if frame == 1 {
            pool.prune(frame + 4);
        } else if frame == 6 {
            pool.set_budget(capacity, Some(0));
            pool.set_budget(capacity, None);
        } else if frame == 11 {
            pool.clear();
        } else {
            break;
        }
        assert!(handle.lookup(&key).is_none());
        assert!(handle.revision() > uploaded);
    }
    let revision = handle.revision();
    drop(pool);
    assert!(!handle.is_alive());
    assert!(handle.lookup(&key).is_none());
    assert!(handle.revision() > revision);
}
