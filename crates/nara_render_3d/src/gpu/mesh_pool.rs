use std::{collections::HashMap, mem::size_of, ops::Range};

use nara_asset::model::{Indices, MeshAsset};
use nara_core::Aabb3d;
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use super::mesh::{MeshKey, Vertex, pack_vertices};

const VERTEX_STRIDE: u64 = size_of::<Vertex>() as u64;
const INDEX_STRIDE: u64 = size_of::<u32>() as u64;
const PAGE_VERTEX_BYTES: u64 = 4 * 1024 * 1024;
const PAGE_INDEX_BYTES: u64 = 2 * 1024 * 1024;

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
    mesh: PooledMesh,
    used: u64,
}

#[derive(Default)]
pub(super) struct MeshPool {
    pages: Vec<Option<Page<PageBuffers>>>,
    meshes: HashMap<MeshKey, Resident>,
    indices: Vec<u32>,
}

impl MeshPool {
    pub(super) fn stats(&self) -> (usize, u64) {
        self.pages
            .iter()
            .flatten()
            .fold((0, 0), |(count, bytes), page| {
                (
                    count + 1,
                    bytes + page.buffers.vertices.size() + page.buffers.indices.size(),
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
            let allocation = resident.mesh.allocation;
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

    pub(super) fn get_or_upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        key: &MeshKey,
        frame: u64,
        vertices: &mut Vec<Vertex>,
    ) -> Result<Option<PooledMesh>, WgpuRenderError> {
        if let Some(resident) = self.meshes.get_mut(key) {
            resident.used = frame;
            return Ok(Some(resident.mesh.clone()));
        }
        let capacity = PageCapacity::new(&context.device.limits());
        let mesh = &key.0;
        if !capacity.fits(mesh) {
            return Ok(None);
        }
        let counts = (mesh.positions().len() as u32, mesh.indices().len() as u32);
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
        self.meshes
            .try_reserve(1)
            .map_err(|_| WgpuRenderError::Capacity("3D pooled meshes"))?;
        let (allocation, buffers) =
            allocate_page(&mut self.pages, capacity, counts, || PageBuffers {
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
            })?;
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
        let pooled = PooledMesh {
            allocation,
            buffers: buffers.clone(),
            local_bounds: mesh.bounds(),
        };
        self.meshes.insert(
            key.clone(),
            Resident {
                mesh: pooled.clone(),
                used: frame,
            },
        );
        Ok(Some(pooled))
    }
}

fn allocate_page<T>(
    pages: &mut Vec<Option<Page<T>>>,
    capacity: PageCapacity,
    (vertices, indices): (u32, u32),
    create: impl FnOnce() -> T,
) -> Result<(Allocation, &T), WgpuRenderError> {
    let existing = pages
        .iter_mut()
        .enumerate()
        .find_map(|(id, page)| page.as_mut()?.space.allocate(id, vertices, indices));
    let allocation = if let Some(existing) = existing {
        existing
    } else {
        let id = pages
            .iter()
            .position(Option::is_none)
            .unwrap_or(pages.len());
        let mut space = PageSpace::new(capacity);
        let allocation = space
            .allocate(id, vertices, indices)
            .ok_or(WgpuRenderError::Capacity("3D mesh pool page"))?;
        if id == pages.len() {
            pages
                .try_reserve(1)
                .map_err(|_| WgpuRenderError::Capacity("3D mesh pool pages"))?;
            pages.push(None);
        }
        pages[id] = Some(Page {
            space,
            buffers: create(),
        });
        allocation
    };
    let page = pages[allocation.page_id]
        .as_ref()
        .ok_or(WgpuRenderError::InvalidTarget("missing 3D mesh pool page"))?;
    Ok((allocation, &page.buffers))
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
        let (a, _) = allocate_page(&mut pages, capacity, (5, 12), || ()).unwrap();
        let (b, _) = allocate_page(&mut pages, capacity, (5, 12), || ()).unwrap();
        assert_eq!((a.page_id, b.page_id), (0, 1));
        let first = &mut pages[0].as_mut().unwrap().space;
        first.free(a);
        assert_eq!(first.live, 0);
        let (reused, _) = allocate_page(&mut pages, capacity, (5, 12), || ()).unwrap();
        assert_eq!(reused, a);
        assert_eq!(pages.len(), 2);
    }
}
