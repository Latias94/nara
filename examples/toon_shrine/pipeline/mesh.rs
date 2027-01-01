//! Vertex layout and one-time position welding for the inverted hull.

use nara::asset::model::Indices;
use nara::{
    prelude::*,
    render_wgpu::{
        GpuMesh, GpuMeshCache, GpuMeshUpload, RenderPassContext, WgpuRenderError,
        mesh_asset::MeshKey, wgpu,
    },
};
use std::{collections::HashMap, sync::Arc};

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ToonVertex {
    position: [f32; 3],
    normal: [f32; 3],
    /// Position-welded smooth normal so inverted-hull extrusion never cracks hard cube edges.
    smooth_normal: [f32; 3],
}

pub(super) fn vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<ToonVertex>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &[
            wgpu::VertexAttribute {
                offset: std::mem::offset_of!(ToonVertex, position) as u64,
                shader_location: 0,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: std::mem::offset_of!(ToonVertex, normal) as u64,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: std::mem::offset_of!(ToonVertex, smooth_normal) as u64,
                shader_location: 2,
                format: wgpu::VertexFormat::Float32x3,
            },
        ],
    }
}

fn welded_vertices(positions: &[Vec3], normals: Option<&[Vec3]>) -> Vec<ToonVertex> {
    // Weld coincident positions at millimetre precision without changing the cel normals.
    let key = |p: Vec3| p.to_array().map(|v| (v * 1000.0).round() as i32);
    let normal = |i: usize| normals.and_then(|ns| ns.get(i)).copied().unwrap_or(Vec3::Y);
    let mut sums = HashMap::with_capacity(positions.len());
    for (i, &p) in positions.iter().enumerate() {
        *sums.entry(key(p)).or_insert(Vec3::ZERO) += normal(i);
    }
    positions
        .iter()
        .enumerate()
        .map(|(i, &p)| {
            let raw = normal(i);
            let sum = sums[&key(p)];
            let smooth = if sum.length_squared() > 1e-6 {
                sum.normalize()
            } else {
                raw
            };
            ToonVertex {
                position: p.to_array(),
                normal: raw.to_array(),
                smooth_normal: smooth.to_array(),
            }
        })
        .collect()
}

pub(super) fn ensure_mesh(
    context: &mut RenderPassContext<'_>,
    cache: &mut GpuMeshCache<MeshKey>,
    mesh: &Arc<MeshAsset>,
    frame: u64,
) -> Result<GpuMesh, WgpuRenderError> {
    let key = MeshKey(Arc::clone(mesh));
    if let Some(mesh) = cache.resident(&key, frame) {
        return Ok(mesh);
    }
    let vertices = welded_vertices(mesh.positions(), mesh.attributes().normals.as_deref());
    let indices = match mesh.indices() {
        Indices::U16(data) => (bytemuck::cast_slice(data), wgpu::IndexFormat::Uint16),
        Indices::U32(data) => (bytemuck::cast_slice(data), wgpu::IndexFormat::Uint32),
    };
    cache.get_or_upload(
        context,
        key,
        GpuMeshUpload {
            vertices: bytemuck::cast_slice(&vertices),
            vertex_stride: size_of::<ToonVertex>() as u64,
            indices: Some(indices),
            aux: None,
        },
        frame,
    )
}

#[test]
fn welding_preserves_face_normals_and_handles_opposing_faces() {
    let positions = [Vec3::ZERO, Vec3::ZERO, Vec3::X, Vec3::X];
    let normals = [Vec3::X, Vec3::Y, Vec3::Z, -Vec3::Z];
    let vertices = welded_vertices(&positions, Some(&normals));
    for (vertex, normal) in vertices.iter().zip(normals) {
        assert_eq!(vertex.normal, normal.to_array());
    }
    let smooth = (Vec3::X + Vec3::Y).normalize().to_array();
    assert_eq!(vertices[0].smooth_normal, smooth);
    assert_eq!(vertices[1].smooth_normal, smooth);
    assert_eq!(vertices[2].smooth_normal, normals[2].to_array());
    assert_eq!(vertices[3].smooth_normal, normals[3].to_array());
}
