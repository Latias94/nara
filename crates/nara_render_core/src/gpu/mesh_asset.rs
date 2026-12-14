//! GPU packing and paged residency for immutable mesh assets.

use std::{
    hash::{Hash, Hasher},
    mem::size_of,
    ops::Range,
    sync::Arc,
};

use super::{GpuMesh, GpuMeshIndexBuffer, GpuMeshUpload, RenderPassContext, WgpuRenderError};
use bytemuck::{Pod, Zeroable};
use nara_asset::model::{Indices, MeshAsset, MeshAuxVertex, MeshTopology};
use nara_core::{Vec2, Vec3, Vec4};

/// Maps the topology of a packed mesh to its raster topology.
pub fn primitive_topology(topology: MeshTopology) -> wgpu::PrimitiveTopology {
    match topology {
        MeshTopology::TriangleList => wgpu::PrimitiveTopology::TriangleList,
        MeshTopology::LineList => wgpu::PrimitiveTopology::LineList,
        MeshTopology::PointList => wgpu::PrimitiveTopology::PointList,
    }
}

// The key keeps the immutable allocation alive, so its address cannot be recycled for a
// different asset while the GPU cache owns it. Cloning and editing an asset gives it a new key.
#[derive(Clone)]
pub struct MeshKey(pub Arc<MeshAsset>);

impl PartialEq for MeshKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for MeshKey {}

impl Hash for MeshKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct Vertex {
    position: [f32; 3],
    normal: [f32; 3],
    tangent: [f32; 4],
    uv0: [f32; 2],
    uv1: [f32; 2],
    color: [f32; 4],
    joints: [u16; 4],
    weights: [f32; 4],
}

impl Vertex {
    pub const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &wgpu::vertex_attr_array![
            0 => Float32x3, 1 => Float32x3, 2 => Float32x4, 3 => Float32x2,
            4 => Float32x2, 5 => Float32x4, 6 => Uint16x4, 7 => Float32x4
        ],
    };
}

/// The optional second vertex buffer for meshes with auxiliary data.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct AuxVertex {
    normal_thickness: [f32; 4],
    motion_accumulation: [f32; 4],
    cluster_flags: [u32; 2],
}

impl AuxVertex {
    pub const BUFFER_SLOT: u32 = 2;
    pub const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &wgpu::vertex_attr_array![9 => Float32x4, 10 => Float32x4, 11 => Uint32x2],
    };
}

impl From<&MeshAuxVertex> for AuxVertex {
    fn from(vertex: &MeshAuxVertex) -> Self {
        let [normal_x, normal_y, normal_z] = vertex.geo_normal;
        Self {
            normal_thickness: [normal_x, normal_y, normal_z, vertex.thickness],
            motion_accumulation: [
                vertex.wind_bend_weight,
                vertex.wind_tip_weight,
                vertex.wind_phase,
                vertex.accumulation_weight,
            ],
            cluster_flags: [vertex.cluster_id, vertex.part_flags],
        }
    }
}

pub fn pack_vertices(mesh: &MeshAsset, vertices: &mut Vec<Vertex>) {
    fn at<T: Copy>(stream: &Option<Vec<T>>, index: usize, fallback: T) -> T {
        stream.as_ref().map_or(fallback, |values| values[index])
    }

    let streams = mesh.attributes();
    vertices.clear();
    vertices.extend(
        mesh.positions()
            .iter()
            .enumerate()
            .map(|(index, position)| {
                let skin = streams.skin.as_ref().map(|values| values[index]);
                Vertex {
                    position: position.to_array(),
                    normal: at(&streams.normals, index, Vec3::ZERO).to_array(),
                    tangent: at(&streams.tangents, index, Vec4::ZERO).to_array(),
                    uv0: at(&streams.tex_coords_0, index, Vec2::ZERO).to_array(),
                    uv1: at(&streams.tex_coords_1, index, Vec2::ZERO).to_array(),
                    color: at(&streams.colors, index, Vec4::ONE).to_array(),
                    joints: skin.map_or([0; 4], |skin| skin.joints),
                    weights: skin.map_or([0.0; 4], |skin| skin.weights),
                }
            }),
    );
}

pub fn mesh_upload<'a>(mesh: &'a MeshAsset, vertices: &'a [Vertex]) -> GpuMeshUpload<'a> {
    let indices = match mesh.indices() {
        Indices::U16(indices) => (bytemuck::cast_slice(indices), wgpu::IndexFormat::Uint16),
        Indices::U32(indices) => (bytemuck::cast_slice(indices), wgpu::IndexFormat::Uint32),
    };
    GpuMeshUpload {
        vertices: bytemuck::cast_slice(vertices),
        vertex_stride: Vertex::LAYOUT.array_stride,
        indices: Some(indices),
        aux: mesh.aux(),
    }
}

pub fn upload_wireframe_indices(
    context: &mut RenderPassContext<'_>,
    source: &MeshAsset,
    mesh: &GpuMesh,
) -> Result<GpuMeshIndexBuffer, WgpuRenderError> {
    fn upload<T: Pod + Ord>(
        context: &mut RenderPassContext<'_>,
        indices: &[T],
        ranges: impl Iterator<Item = Range<u32>>,
        format: wgpu::IndexFormat,
    ) -> Result<Option<GpuMeshIndexBuffer>, WgpuRenderError> {
        let edges = triangle_edges(indices, ranges)?;
        (!edges.is_empty())
            .then(|| {
                GpuMeshIndexBuffer::upload(
                    context,
                    "nara_3d_wireframe_indices",
                    bytemuck::cast_slice(&edges),
                    format,
                )
            })
            .transpose()
    }

    let ranges = index_ranges(source);
    let indices = match source.indices() {
        Indices::U16(indices) => upload(context, indices, ranges, wgpu::IndexFormat::Uint16),
        Indices::U32(indices) => upload(context, indices, ranges, wgpu::IndexFormat::Uint32),
    }?;
    if let Some(indices) = indices {
        return Ok(indices);
    }
    // Cache an empty draw using the existing buffer when every triangle collapses to a vertex.
    let mut indices = mesh.indices.clone().ok_or(WgpuRenderError::InvalidTarget(
        "3D wireframe requires mesh indices",
    ))?;
    indices.count = 0;
    Ok(indices)
}

fn triangle_edges<T: Copy + Ord>(
    indices: &[T],
    ranges: impl Iterator<Item = Range<u32>>,
) -> Result<Vec<[T; 2]>, WgpuRenderError> {
    let mut edges = Vec::new();
    for range in ranges {
        let indices = &indices[range.start as usize..range.end as usize];
        edges
            .try_reserve(indices.len())
            .map_err(|_| WgpuRenderError::Capacity("3D wireframe edges"))?;
        for &[a, b, c] in indices.as_chunks::<3>().0 {
            for (a, b) in [(a, b), (b, c), (c, a)] {
                if a != b {
                    edges.push([a.min(b), a.max(b)]);
                }
            }
        }
    }
    edges.sort_unstable();
    edges.dedup();
    Ok(edges)
}

pub fn index_ranges(mesh: &MeshAsset) -> impl Iterator<Item = Range<u32>> + '_ {
    mesh.submeshes()
        .is_empty()
        .then(|| 0..mesh.indices().len() as u32)
        .into_iter()
        .chain(
            mesh.submeshes()
                .iter()
                .map(|range| range.first_index..range.first_index + range.index_count),
        )
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/mesh_asset.rs"]
mod tests;

#[path = "mesh_pool.rs"]
mod pool;
pub use pool::{MeshPool, PageCapacity, PooledMesh};
