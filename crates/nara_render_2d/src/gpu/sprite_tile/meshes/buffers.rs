use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_asset::{AssetSlotRevision, Handle};
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use crate::{
    material::SamplerDescriptor,
    mesh2d::{Mesh2dAsset, Mesh2dVertex, extract::ExtractedMesh2d},
    sprite_render::NormalMapState,
};

use super::super::{
    Draw, DrawGeometry, DrawPipelineKey, DrawPipelines, DrawSource, NativeScene, Projection,
    ViewLighting, skin::SkinnedVertex,
};
use super::MeshInstance;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in super::super) struct Vertex {
    position: [f32; 2],
    uv: [f32; 2],
    color: [f32; 4],
}

impl From<Mesh2dVertex> for Vertex {
    fn from(vertex: Mesh2dVertex) -> Self {
        Self {
            position: vertex.position.to_array(),
            uv: vertex.uv.to_array(),
            color: vertex.color,
        }
    }
}

pub(in super::super) const VERTEX_BUFFERS: [Option<wgpu::VertexBufferLayout<'static>>; 2] = [
    Some(wgpu::VertexBufferLayout {
        array_stride: size_of::<Vertex>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x4],
    }),
    Some(wgpu::VertexBufferLayout {
        array_stride: size_of::<MeshInstance>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &wgpu::vertex_attr_array![3 => Float32x2, 4 => Float32x2, 5 => Float32x2, 6 => Float32x4],
    }),
];

#[derive(Clone)]
pub(in super::super) struct Indices {
    pub(in super::super) buffer: wgpu::Buffer,
    pub(in super::super) count: u32,
    pub(in super::super) transforms: wgpu::Buffer,
}

#[derive(Clone)]
struct MeshBuffers {
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
}

struct Residence {
    revision: AssetSlotRevision,
    buffers: MeshBuffers,
    last_used: u64,
}

#[derive(Default)]
pub(in super::super) struct MeshBuffers2d(HashMap<Handle<Mesh2dAsset>, Vec<Residence>>);

impl MeshBuffers2d {
    pub(in super::super) fn prune(&mut self, frame: u64) {
        self.0.retain(|_, revisions| {
            revisions.retain(|entry| frame.saturating_sub(entry.last_used) <= 3);
            !revisions.is_empty()
        });
    }

    fn prepare(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        mesh: &ExtractedMesh2d,
        frame: u64,
    ) -> Result<MeshBuffers, WgpuRenderError> {
        let revisions = self.0.entry(mesh.instance.mesh).or_default();
        if let Some(cached) = revisions
            .iter_mut()
            .find(|entry| entry.revision == mesh.revision)
        {
            cached.last_used = frame;
            return Ok(cached.buffers.clone());
        }
        let skin = mesh.geometry.skin_weights();
        let stride = skin.map_or(size_of::<Vertex>(), |_| size_of::<SkinnedVertex>());
        let limit = ctx.device.limits().max_buffer_size;
        if (mesh.geometry.vertices().len() as u64 * stride as u64)
            .max(mesh.geometry.indices().len() as u64 * 4)
            > limit
        {
            return Err(WgpuRenderError::Capacity(
                "2D mesh geometry exceeds the device buffer limit",
            ));
        }
        let label = "nara_mesh2d_vertices";
        let usage = wgpu::BufferUsages::VERTEX;
        let vertices = if let Some(weights) = skin {
            let vertices = SkinnedVertex::pack(&mesh.geometry, weights);
            upload(ctx, label, usage, bytemuck::cast_slice(&vertices))
        } else {
            let vertices: Vec<_> = mesh
                .geometry
                .vertices()
                .iter()
                .copied()
                .map(Vertex::from)
                .collect();
            upload(ctx, label, usage, bytemuck::cast_slice(&vertices))
        };
        let buffers = MeshBuffers {
            vertices,
            indices: upload(
                ctx,
                "nara_mesh2d_indices",
                wgpu::BufferUsages::INDEX,
                bytemuck::cast_slice(mesh.geometry.indices()),
            ),
        };
        revisions.push(Residence {
            revision: mesh.revision.clone(),
            buffers: buffers.clone(),
            last_used: frame,
        });
        Ok(buffers)
    }
}

fn upload(
    ctx: &mut RenderPassContext<'_>,
    label: &'static str,
    usage: wgpu::BufferUsages,
    bytes: &[u8],
) -> wgpu::Buffer {
    let buffer = ctx.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: bytes.len() as u64,
        usage: usage | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    ctx.write_buffer(&buffer, 0, bytes);
    buffer
}

impl NativeScene {
    pub(in super::super) fn prepare_mesh(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        mesh: &ExtractedMesh2d,
        transforms: &wgpu::Buffer,
        instance_index: u32,
        mesh_index: usize,
        lighting: &ViewLighting,
    ) -> Result<Draw, WgpuRenderError> {
        let buffers = self.meshes.prepare(ctx, mesh, self.frame)?;
        let projection = if mesh.palette.is_some() {
            Projection::SkinnedMesh
        } else {
            Projection::Mesh
        };
        let normal_mapped =
            lighting.snapshot.is_some() && !matches!(mesh.normal, NormalMapState::Absent);
        let mut key = DrawPipelineKey::new(
            lighting.draw_target(ctx.target.format),
            mesh.instance.alpha_mode,
            projection,
            mesh.unlit || normal_mapped,
        )
        .with_texture(mesh.image.as_ref());
        key.normal_mapped = normal_mapped;
        key.flat_lit = lighting.forward() && !mesh.unlit && !key.normal_mapped;
        key.stencil = lighting.stencil;
        let DrawPipelines { color, coverage } =
            self.pipelines
                .stock(ctx.device, &self.textures.layout, key, self.frame)?;
        let texture = self.textures.bind_texture(
            ctx,
            mesh.image.as_ref(),
            SamplerDescriptor::LINEAR_CLAMP,
            self.frame,
        )?;
        let view_binding = mesh
            .palette
            .as_deref()
            .map(|palette| {
                self.palettes.bind(
                    ctx,
                    self.pipelines.skin_layout(ctx.device),
                    mesh.entity,
                    palette,
                    self.frame,
                )
            })
            .transpose()?;
        let normal_map = (key.normal_mapped || key.flat_lit)
            .then(|| self.textures.normal_view(ctx, &mesh.normal))
            .transpose()?;
        Ok(Draw {
            source: DrawSource::Aux(mesh_index),
            pipeline: color,
            coverage_pipeline: coverage,
            unlit: mesh.unlit || key.normal_mapped,
            projection,
            instances: instance_index..instance_index + 1,
            geometry: DrawGeometry::Indexed {
                vertices: buffers.vertices,
                indices: Indices {
                    buffer: buffers.indices,
                    count: mesh.geometry.indices().len() as u32,
                    transforms: transforms.clone(),
                },
            },
            texture,
            material: None,
            normal_map,
            normal_binding: None,
            view_binding,
            view_uniform_offset: None,
            immediates: None,
        })
    }
}
