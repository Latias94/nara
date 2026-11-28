use std::{
    hash::{Hash, Hasher},
    mem::size_of,
    sync::Arc,
};

use bytemuck::{Pod, Zeroable};
use nara_asset::model::{Indices, MeshAsset};
use nara_core::{Vec2, Vec3, Vec4};
use nara_render_core::gpu::GpuMeshUpload;

// The key keeps the immutable allocation alive, so its address cannot be recycled for a
// different asset while the GPU cache owns it. Cloning and editing an asset gives it a new key.
#[derive(Clone)]
pub(super) struct MeshKey(pub(super) Arc<MeshAsset>);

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
pub(super) struct Vertex {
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
    pub(super) const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &wgpu::vertex_attr_array![
            0 => Float32x3, 1 => Float32x3, 2 => Float32x4, 3 => Float32x2,
            4 => Float32x2, 5 => Float32x4, 6 => Uint16x4, 7 => Float32x4
        ],
    };
}

pub(super) fn pack_vertices(mesh: &MeshAsset, vertices: &mut Vec<Vertex>) {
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

pub(super) fn mesh_upload<'a>(mesh: &'a MeshAsset, vertices: &'a [Vertex]) -> GpuMeshUpload<'a> {
    let indices = match mesh.indices() {
        Indices::U16(indices) => (bytemuck::cast_slice(indices), wgpu::IndexFormat::Uint16),
        Indices::U32(indices) => (bytemuck::cast_slice(indices), wgpu::IndexFormat::Uint32),
    };
    GpuMeshUpload {
        vertices: bytemuck::cast_slice(vertices),
        vertex_stride: Vertex::LAYOUT.array_stride,
        indices: Some(indices),
    }
}
