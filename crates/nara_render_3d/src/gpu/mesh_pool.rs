use std::{collections::HashMap, mem::size_of, ops::Range};

use nara_asset::model::{Indices, MeshAsset};
use nara_core::Aabb3d;
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use super::mesh::{MeshKey, Vertex, pack_vertices};

const VERTEX_STRIDE: u64 = size_of::<Vertex>() as u64;
const INDEX_STRIDE: u64 = size_of::<u32>() as u64;
const PAGE_VERTEX_BYTES: u64 = 4 * 1024 * 1024;
const PAGE_INDEX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PAGES: usize = 16;
const MAX_BYTES: u64 = 96 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) struct PageCapacity {
    vertices: u32,
    indices: u32,
}

impl PageCapacity {
    pub(super) fn new(limits: &wgpu::Limits) -> Self {
        let max = limits.max_buffer_size;
        Self {
            vertices: (max.min(PAGE_VERTEX_BYTES) / VERTEX_STRIDE) as u32,
            indices: (max.min(PAGE_INDEX_BYTES) / INDEX_STRIDE) as u32,
        }
    }

    fn bytes(self) -> u64 {
        u64::from(self.vertices) * VERTEX_STRIDE + u64::from(self.indices) * INDEX_STRIDE
    }

    fn page_budget(self, max_pages: usize, max_bytes: u64) -> usize {
        max_pages.min((max_bytes / self.bytes()) as usize)
    }

    pub(super) fn fits(self, mesh: &MeshAsset) -> bool {
        mesh.attributes().skin.is_none()
            && mesh.morph_targets().is_empty()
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

struct PageSpace {
    vertices: FreeList,
    indices: FreeList,
    live: usize,
}

impl PageSpace {
    fn new(capacity: PageCapacity) -> Self {
        Self {
            vertices: FreeList::new(capacity.vertices),
            indices: FreeList::new(capacity.indices),
            live: 0,
        }
    }

    fn allocate(&mut self, page_id: usize, vertices: u32, indices: u32) -> Option<Allocation> {
        let vertex_slot = self.vertices.find(vertices)?;
        let index_slot = self.indices.find(indices)?;
        self.live += 1;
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

struct Page<T> {
    space: PageSpace,
    buffers: T,
}

#[derive(Clone)]
struct PageBuffers {
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
}

#[derive(Clone)]
pub(super) struct PooledMesh {
    allocation: Allocation,
    buffers: PageBuffers,
    pub(super) local_bounds: Aabb3d,
}

impl PooledMesh {
    pub(super) fn base_vertex(&self) -> i32 {
        // Page sizes are capped well below i32::MAX vertices.
        self.allocation.base_vertex as i32
    }

    pub(super) fn first_index(&self) -> u32 {
        self.allocation.first_index
    }

    pub(super) fn bind(&self, pass: &mut wgpu::RenderPass<'_>, full_page: bool) {
        let a = self.allocation;
        let vertex = if full_page {
            self.buffers.vertices.slice(..)
        } else {
            self.buffers.vertices.slice(
                u64::from(a.base_vertex) * VERTEX_STRIDE
                    ..u64::from(a.base_vertex + a.vertex_count) * VERTEX_STRIDE,
            )
        };
        let index = if full_page {
            self.buffers.indices.slice(..)
        } else {
            self.buffers.indices.slice(
                u64::from(a.first_index) * INDEX_STRIDE
                    ..u64::from(a.first_index + a.index_count) * INDEX_STRIDE,
            )
        };
        pass.set_vertex_buffer(0, vertex);
        pass.set_index_buffer(index, wgpu::IndexFormat::Uint32);
    }
}

struct Resident {
    allocation: Allocation,
    uploaded: bool,
    used: u64,
}

#[derive(Default)]
pub(super) struct MeshPool {
    pages: Vec<Option<Page<Option<PageBuffers>>>>,
    meshes: HashMap<MeshKey, Resident>,
    indices: Vec<u32>,
}

impl MeshPool {
    pub(super) fn stats(&self) -> (usize, u64) {
        self.pages
            .iter()
            .flatten()
            .filter_map(|page| page.buffers.as_ref())
            .fold((0, 0), |(count, bytes), buffers| {
                (
                    count + 1,
                    bytes + buffers.vertices.size() + buffers.indices.size(),
                )
            })
    }

    pub(super) fn prune(&mut self, frame: u64) {
        // Never recycle a span during recording. Later submissions' queue uploads are
        // ordered after earlier draws from that span, even while those draws are in flight.
        self.meshes.retain(|key, resident| {
            if frame.saturating_sub(resident.used) <= 3 && std::sync::Arc::strong_count(&key.0) > 1
            {
                return true;
            }
            let allocation = resident.allocation;
            if let Some(page) = &mut self.pages[allocation.page_id] {
                page.space.free(allocation);
            }
            false
        });
        for page in &mut self.pages {
            if page.as_ref().is_some_and(|page| page.space.live == 0) {
                *page = None;
            }
        }
        self.pages.truncate(
            self.pages
                .iter()
                .rposition(Option::is_some)
                .map_or(0, |id| id + 1),
        );
    }

    // Reserve geometry during graph planning, so budget misses can take the direct route.
    pub(super) fn admit(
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
        if !capacity.fits(mesh) {
            return Ok(false);
        }
        self.meshes.try_reserve(1).map_err(|_| "3D pooled meshes")?;
        let counts = (mesh.positions().len() as u32, mesh.indices().len() as u32);
        let page_budget = capacity.page_budget(MAX_PAGES, MAX_BYTES);
        let Some((allocation, _)) =
            allocate_page(&mut self.pages, capacity, counts, page_budget, || None)?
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

    pub(super) fn resident(&self, key: &MeshKey) -> Option<PooledMesh> {
        let resident = self.meshes.get(key).filter(|resident| resident.uploaded)?;
        let allocation = resident.allocation;
        Some(PooledMesh {
            allocation,
            buffers: self.pages[allocation.page_id]
                .as_ref()?
                .buffers
                .as_ref()?
                .clone(),
            local_bounds: key.0.bounds(),
        })
    }

    pub(super) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        key: &MeshKey,
        vertices: &mut Vec<Vertex>,
    ) -> Result<Option<PooledMesh>, WgpuRenderError> {
        let Some(resident) = self.meshes.get_mut(key) else {
            return Ok(None);
        };
        if !resident.uploaded {
            let allocation = resident.allocation;
            let page = self.pages[allocation.page_id]
                .as_mut()
                .expect("reserved page");
            let capacity = PageCapacity::new(&context.device.limits());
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
            let buffers = page.buffers.get_or_insert_with(|| PageBuffers {
                vertices: page_buffer(
                    context,
                    "nara_3d_mesh_vertices",
                    u64::from(capacity.vertices) * VERTEX_STRIDE,
                    wgpu::BufferUsages::VERTEX,
                ),
                indices: page_buffer(
                    context,
                    "nara_3d_mesh_indices",
                    u64::from(capacity.indices) * INDEX_STRIDE,
                    wgpu::BufferUsages::INDEX,
                ),
            });
            context.write_buffer(
                &buffers.vertices,
                u64::from(allocation.base_vertex) * VERTEX_STRIDE,
                bytemuck::cast_slice(vertices),
            );
            context.write_buffer(
                &buffers.indices,
                u64::from(allocation.first_index) * INDEX_STRIDE,
                bytemuck::cast_slice(indices),
            );
            resident.uploaded = true;
        }
        Ok(self.resident(key))
    }
}

fn allocate_page<T>(
    pages: &mut Vec<Option<Page<T>>>,
    capacity: PageCapacity,
    (vertices, indices): (u32, u32),
    max_pages: usize,
    create: impl FnOnce() -> T,
) -> Result<Option<(Allocation, &T)>, &'static str> {
    let existing = pages
        .iter_mut()
        .enumerate()
        .find_map(|(id, page)| page.as_mut()?.space.allocate(id, vertices, indices));
    let allocation = if let Some(existing) = existing {
        existing
    } else {
        if pages.iter().flatten().count() >= max_pages {
            return Ok(None);
        }
        let id = pages
            .iter()
            .position(Option::is_none)
            .unwrap_or(pages.len());
        let mut space = PageSpace::new(capacity);
        let allocation = space
            .allocate(id, vertices, indices)
            .ok_or("3D mesh pool page")?;
        if id == pages.len() {
            pages.try_reserve(1).map_err(|_| "3D mesh pool pages")?;
            pages.push(None);
        }
        pages[id] = Some(Page {
            space,
            buffers: create(),
        });
        allocation
    };
    let page = pages[allocation.page_id].as_ref().expect("reserved page");
    Ok(Some((allocation, &page.buffers)))
}

fn page_buffer(
    context: &mut RenderPassContext<'_>,
    label: &str,
    size: u64,
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    context.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: usage | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_coalesces_both_sides_of_a_freed_span() {
        let mut spans = FreeList::new(12);
        let a = spans.take(0, 4);
        let b = spans.take(0, 4);
        spans.free(a..a + 4);
        spans.free(b..b + 4);
        assert_eq!(spans.0.len(), 1);
        assert_eq!(spans.0[0], 0..12);
    }

    #[test]
    fn a_full_index_arena_never_reserves_vertices() {
        let mut page = PageSpace::new(PageCapacity {
            vertices: 12,
            indices: 6,
        });
        let a = page.allocate(0, 4, 6).unwrap();
        assert_eq!(page.allocate(0, 2, 3), None);
        page.free(a);
        let b = page.allocate(0, 12, 6).unwrap();
        assert_eq!((b.base_vertex, b.first_index), (0, 0));
    }

    #[test]
    fn a_full_page_spills_and_eviction_recovers_the_original_offsets() {
        let capacity = PageCapacity {
            vertices: 8,
            indices: 24,
        };
        let mut pages = Vec::new();
        let (a, _) = allocate_page(&mut pages, capacity, (5, 12), 2, || ())
            .unwrap()
            .unwrap();
        let (b, _) = allocate_page(&mut pages, capacity, (5, 12), 2, || ())
            .unwrap()
            .unwrap();
        assert_eq!((a.page_id, b.page_id), (0, 1));
        assert!(
            allocate_page(&mut pages, capacity, (5, 12), 2, || panic!(
                "budget exceeded"
            ))
            .unwrap()
            .is_none()
        );
        let first = &mut pages[0].as_mut().unwrap().space;
        first.free(a);
        assert_eq!(first.live, 0);
        let (reused, _) = allocate_page(&mut pages, capacity, (5, 12), 2, || ())
            .unwrap()
            .unwrap();
        assert_eq!(reused, a);
        assert_eq!(pages.len(), 2);
    }
}

#[cfg(test)]
#[test]
fn the_geometry_pool_honors_both_page_and_byte_budgets() {
    let capacity = PageCapacity::new(&wgpu::Limits::default());
    let bytes = capacity.bytes();
    assert_eq!(capacity.page_budget(10, bytes - 1), 0);
    assert_eq!(capacity.page_budget(10, bytes * 2), 2);
    assert_eq!(capacity.page_budget(1, bytes * 2), 1);
}
