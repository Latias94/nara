use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_asset::{AssetSlotRevision, Handle};
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use crate::{
    material::SamplerDescriptor,
    mesh2d::{
        Mesh2dAsset, Mesh2dMaterialExtension, Mesh2dVertex, WebGpuFallbackPolicy,
        extract::ExtractedMesh2d,
    },
    sprite_render::NormalMapState,
};

use super::super::{
    Draw, DrawGeometry, DrawPipelineKey, DrawPipelines, DrawSource, MaterialDrawDiagnostic2d,
    MaterialDrawStage2d, MeshMaterialFailure2d, NativeScene, ViewLighting,
    pipeline::{CustomPipelineKey, validate_capture},
    skin::{SkinnedVertex, SkinningLimits},
    textures::SpriteTextureCache,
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
        attributes: &MeshInstance::VERTEX_ATTRIBUTES,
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
        streamed: bool,
    ) -> Result<MeshBuffers, WgpuRenderError> {
        // Waves publish new geometry every frame. Keep transient buffers in the
        // frame ring instead of populating the persistent revision cache.
        if streamed && mesh.geometry.skin_weights().is_none() {
            let vertices: Vec<Vertex> = mesh
                .geometry
                .vertices()
                .iter()
                .copied()
                .map(Vertex::from)
                .collect();
            let [vertices, indices] = ctx.upload_pooled_batch([
                (
                    "nara_water2d_vertices",
                    wgpu::BufferUsages::VERTEX,
                    bytemuck::cast_slice(&vertices),
                ),
                (
                    "nara_water2d_indices",
                    wgpu::BufferUsages::INDEX,
                    bytemuck::cast_slice(mesh.geometry.indices()),
                ),
            ])?;
            return Ok(MeshBuffers { vertices, indices });
        }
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
            revision: mesh.revision,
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

impl ExtractedMesh2d {
    pub(in super::super) fn pipeline_key(
        &self,
        format: wgpu::TextureFormat,
        lighting: &ViewLighting,
        skinning: SkinningLimits,
    ) -> Result<DrawPipelineKey, WgpuRenderError> {
        let mesh = self;
        let projection = skinning.projection(mesh.palette.as_deref())?;
        let normal_mapped = lighting.snapshot.is_some()
            && !mesh.unlit
            && !matches!(mesh.normal, NormalMapState::Absent);
        let mut key = DrawPipelineKey::new(
            lighting.draw_target(format),
            mesh.instance.alpha_mode,
            projection,
            mesh.unlit || normal_mapped,
        )
        .with_texture(mesh.image.as_ref());
        key.normal_mapped = normal_mapped;
        key.flat_lit = lighting.forward() && !key.normal_mapped;
        key.use_view_lighting(lighting);
        key.stencil = lighting.stencil;
        key.mesh_displacement = mesh.material.as_ref().is_some_and(|material| {
            matches!(
                material.extension(),
                Mesh2dMaterialExtension::VertexDisplacement { .. }
            )
        });
        Ok(key)
    }
}

impl NativeScene {
    fn mesh_material(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        mesh: &ExtractedMesh2d,
        key: DrawPipelineKey,
        uniform: Option<(&super::super::pipeline::UniformBuffer, u32)>,
    ) -> Result<Option<(DrawPipelines, wgpu::BindGroup)>, WgpuRenderError> {
        let Some(material) = &mesh.material else {
            return Ok(None);
        };
        let binding = material;
        let generation = binding.generation();
        let policy = material.fallback();
        let epoch = ctx.epoch;
        let diagnostics = &self.diagnostics;
        let frame = self.frame;
        let pipeline = CustomPipelineKey::new(key, generation);
        let stage = |reason| MaterialDrawStage2d::Mesh {
            entity: mesh.entity,
            policy,
            reason,
        };
        let reject = |reason, error: WgpuRenderError| {
            diagnostics.push(
                pipeline,
                frame,
                MaterialDrawDiagnostic2d {
                    epoch,
                    generation: generation.clone(),
                    error: error.clone(),
                    stage: stage(reason),
                    format: key.format,
                    alpha: key.alpha,
                    mixed: key.mixed,
                },
            );
            match policy {
                WebGpuFallbackPolicy::Stock => Ok(None),
                WebGpuFallbackPolicy::Require if matches!(error, WgpuRenderError::TargetsBusy) => {
                    Err(error)
                }
                WebGpuFallbackPolicy::Require => Err(WgpuRenderError::Validation(format!(
                    "mesh {:?} requires material {:?} ({reason:?}): {error}",
                    mesh.entity,
                    generation.declaration().id(),
                ))),
            }
        };
        let Some(capture) = &mesh.capture else {
            return reject(
                MeshMaterialFailure2d::MissingTexture,
                WgpuRenderError::InvalidTarget("mesh material texture unavailable at extraction"),
            );
        };
        if let Err(error) = validate_capture(capture) {
            return reject(MeshMaterialFailure2d::InvalidCapture, error);
        }
        let waker = ctx.gpu_context().callbacks().redraw_waker();
        // Request the original error for every mesh, including a Stock draw sharing
        // its pipeline with a Require draw. Pending validation is a distinct state.
        let pipelines =
            match self
                .pipelines
                .custom(key, generation, frame, epoch, waker.as_ref(), true)
            {
                Ok(Some(pipelines)) => pipelines,
                Err(error) => {
                    return reject(MeshMaterialFailure2d::PipelineRejected, error.clone());
                }
                Ok(None) => {
                    return reject(
                        MeshMaterialFailure2d::PipelinePending,
                        WgpuRenderError::TargetsBusy,
                    );
                }
            };
        let mut views = super::super::pipeline::MaterialViews::default();
        for (slot, image) in &capture.textures {
            match SpriteTextureCache::texture_view(ctx, *slot, image) {
                Ok(view) => {
                    diagnostics.admitted((
                        epoch,
                        pipeline,
                        stage(MeshMaterialFailure2d::TextureBinding(*slot)),
                    ));
                    views.set(view)?;
                }
                Err(
                    error @ (WgpuRenderError::TargetsBusy
                    | WgpuRenderError::Capacity(_)
                    | WgpuRenderError::InvalidTarget(_)
                    | WgpuRenderError::Validation(_)),
                ) => {
                    if matches!(error, WgpuRenderError::TargetsBusy)
                        && let Some(waker) = &waker
                    {
                        waker.wake_by_ref();
                    }
                    return reject(MeshMaterialFailure2d::TextureBinding(*slot), error);
                }
                Err(error) => return Err(error),
            }
        }
        let Some((buffer, offset)) = uniform else {
            return reject(
                MeshMaterialFailure2d::MissingUniform,
                WgpuRenderError::Capacity("missing mesh material"),
            );
        };
        let group = self.uniforms.bind(
            ctx.device,
            &pipelines.layout,
            buffer.binding(u64::from(offset), binding.gpu_uniform().len() as u64),
            views.as_slice(),
            self.frame,
        );
        Ok(Some((pipelines.draw.clone(), group)))
    }

    pub(in super::super) fn prepare_mesh(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        mesh: &ExtractedMesh2d,
        (transforms, uniform, view_offset): (
            &wgpu::Buffer,
            Option<(&super::super::pipeline::UniformBuffer, u32)>,
            Option<u64>,
        ),
        instance_index: u32,
        (mesh_index, draw): (usize, &super::QueuedGeometry),
        lighting: &ViewLighting,
    ) -> Result<Draw, WgpuRenderError> {
        let mut key = mesh.pipeline_key(ctx.target.format, lighting, self.skinning)?;
        let snapshot = draw.samples_snapshot();
        key.premultiplied_texture |= snapshot;
        let streamed = matches!(draw.geometry, super::Geometry::Mesh { streamed: true, .. });
        let buffers = self.meshes.prepare(ctx, mesh, self.frame, streamed)?;
        let (pipelines, material) = match self.mesh_material(ctx, mesh, key, uniform)? {
            Some((pipelines, group)) => (pipelines, Some(group)),
            None => (
                self.pipelines.stock(
                    ctx.device,
                    ctx.pipeline_cache(),
                    &self.textures.layout,
                    key,
                    self.frame,
                )?,
                None,
            ),
        };
        let DrawPipelines { color, coverage } = pipelines;
        let texture = (!snapshot)
            .then(|| {
                self.textures.bind_texture(
                    ctx,
                    mesh.image.as_ref(),
                    SamplerDescriptor::LINEAR_CLAMP,
                    self.frame,
                )
            })
            .transpose()?;
        let view_binding = mesh
            .palette
            .as_deref()
            .map(|palette| {
                let view = if material.is_some() {
                    Some(
                        uniform
                            .map(|(buffer, _)| &buffer.0)
                            .zip(view_offset)
                            .ok_or(WgpuRenderError::Capacity("missing skinned material view"))?,
                    )
                } else {
                    None
                };
                self.palettes.bind(
                    ctx,
                    self.pipelines.skin_layout(ctx.device, material.is_some()),
                    mesh.entity,
                    palette,
                    view,
                    self.frame,
                )
            })
            .transpose()?;
        let draw_lighting =
            self.prepare_surface(ctx, key, &mesh.normal, &mesh.surface, draw.lighting_offset)?;
        Ok(Draw {
            cutoff_offset: self.push_cutoff(key),
            source: DrawSource::Aux(mesh_index),
            pipeline: color,
            coverage_pipeline: coverage,
            unlit: mesh.unlit || key.normal_mapped,
            projection: key.projection,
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
            material,
            lighting: draw_lighting,
            view_binding,
            view_uniform_offset: None,
            immediates: None,
        })
    }
}
