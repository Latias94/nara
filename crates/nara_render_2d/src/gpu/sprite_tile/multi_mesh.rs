use std::{collections::HashMap, mem::size_of, ops::Range, sync::Weak};

use bytemuck::{Pod, Zeroable};
use nara_core::{Affine2, Vec2};
use nara_ecs::Entity;
use nara_render_core::{
    RenderFrameSourceGeneration, ViewMapping2d,
    gpu::{RenderPassContext, WgpuRenderError},
};
use nara_render_data::{MultiMesh2dInstance, MultiMesh2dInstances};

use crate::{
    material::SamplerDescriptor, sprite::sanitize_normal_scale,
    sprite_render::subtrees::ExtractedMultiMesh2d,
};

use super::{
    Draw, DrawPipelineKey, DrawPipelines, DrawSource, NativeScene, Projection, ViewLighting,
    geometry::normal_encoding,
};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct MultiMeshUniform {
    clip_axes: [f32; 4],
    clip_center_and_half_size: [f32; 4],
    world_axes: [f32; 4],
    normal_scale: f32,
    encoding: u32,
    padding: [u32; 2],
}

pub(super) const MULTI_MESH_UNIFORM_BYTES: u64 = size_of::<MultiMeshUniform>() as u64;

impl MultiMeshUniform {
    pub(super) fn project(
        source: &ExtractedMultiMesh2d,
        affine: Affine2,
        mapping: ViewMapping2d,
    ) -> Option<Self> {
        let size = source.mesh.size;
        let bounds = source.mesh.instances.local_bounds(size)?;
        let x = mapping.world_vector_to_clip(affine.matrix2.x_axis);
        let y = mapping.world_vector_to_clip(affine.matrix2.y_axis);
        let center = mapping.world_to_clip(affine.translation);
        if !x.is_finite() || !y.is_finite() || !center.is_finite() {
            return None;
        }
        // The local box transformed directly into clip space also bounds the world-space
        // quads under affine cameras, without inflating it through an intermediate world box.
        let x_bounds = [bounds.min.x, bounds.max.x].map(|value| x.as_dvec2() * f64::from(value));
        let y_bounds = [bounds.min.y, bounds.max.y].map(|value| y.as_dvec2() * f64::from(value));
        let origin = center.as_dvec2();
        let low = origin + x_bounds[0].min(x_bounds[1]) + y_bounds[0].min(y_bounds[1]);
        let high = origin + x_bounds[0].max(x_bounds[1]) + y_bounds[0].max(y_bounds[1]);
        let one = Vec2::ONE.as_dvec2();
        let margin = (origin.abs()
            + x_bounds[0].abs().max(x_bounds[1].abs())
            + y_bounds[0].abs().max(y_bounds[1].abs())
            + one)
            * (16.0 * f64::from(f32::EPSILON));
        if bounds.min.is_finite()
            && bounds.max.is_finite()
            && !(low.cmple(one + margin) & high.cmpge(-one - margin)).all()
        {
            return None;
        }
        Some(Self {
            clip_axes: [x.x, x.y, y.x, y.y],
            clip_center_and_half_size: [center.x, center.y, size.x * 0.5, size.y * 0.5],
            world_axes: affine.matrix2.to_cols_array(),
            normal_scale: sanitize_normal_scale(source.mesh.normal_scale),
            encoding: normal_encoding(&source.normal),
            padding: [0; 2],
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Instance {
    center: [f32; 2],
    x: [f32; 2],
    y: [f32; 2],
    color: [f32; 4],
    uv_min: [f32; 2],
    uv_size: [f32; 2],
    custom_data: [f32; 4],
}

impl From<&MultiMesh2dInstance> for Instance {
    fn from(instance: &MultiMesh2dInstance) -> Self {
        let (sin, cos) = instance.rotation.sin_cos();
        let color = instance.color;
        Self {
            center: instance.translation.to_array(),
            x: (Vec2::new(cos, sin) * instance.scale.x).to_array(),
            y: (Vec2::new(-sin, cos) * instance.scale.y).to_array(),
            color: [color.r, color.g, color.b, color.a],
            uv_min: instance.uv_rect.min.to_array(),
            uv_size: instance.uv_rect.size.to_array(),
            custom_data: instance.custom_data.to_array(),
        }
    }
}

pub(super) const MULTI_MESH_VERTEX_BUFFERS: [Option<wgpu::VertexBufferLayout<'static>>; 1] =
    [Some(wgpu::VertexBufferLayout {
        array_stride: size_of::<Instance>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &wgpu::vertex_attr_array![
            0 => Float32x2, 1 => Float32x2, 2 => Float32x2, 3 => Float32x4,
            4 => Float32x2, 5 => Float32x2, 6 => Float32x4,
        ],
    })];

// Retain a briefly offscreen revision, but charge idle revisions against the GPU cache budget.
const UNUSED_REVISION_FRAMES: u64 = 16;
const INSTANCE_CACHE_BYTES: u64 = 64 * 1024 * 1024;

// Keep small gaps in the staging copy to trade a few vertices for fewer queue writes.
fn upload_spans(instances: &MultiMesh2dInstances, previous: u64) -> Vec<Range<usize>> {
    const MAX_GAP: usize = 16;
    const MAX_WRITES: usize = 16;
    let mut spans = instances.dirty_spans_since(previous);
    spans.dedup_by(|next, prior| {
        if next.start - prior.end > MAX_GAP {
            return false;
        }
        prior.end = next.end;
        true
    });
    if spans.len() > 1
        && (spans.len() > MAX_WRITES
            || spans.iter().map(Range::len).sum::<usize>() > instances.as_slice().len() / 2)
    {
        spans[0].end = spans.last().unwrap().end;
        spans.truncate(1);
    }
    spans
}

struct ResidentInstances {
    buffer: wgpu::Buffer,
    revision: Weak<u64>,
    last_used: u64,
}

#[derive(Default)]
pub(super) struct MultiMeshBuffers {
    revisions: HashMap<u64, ResidentInstances>,
    owners: HashMap<(RenderFrameSourceGeneration, Entity), (u64, u64)>,
    staging: Vec<Instance>,
    eviction_order: Vec<(u64, u64)>,
}

impl MultiMeshBuffers {
    pub(super) fn prune(&mut self, frame: u64) {
        self.prune_to_budget(frame, INSTANCE_CACHE_BYTES);
    }

    fn prune_to_budget(&mut self, frame: u64, budget: u64) {
        let mut bytes = 0;
        self.revisions.retain(|_, resident| {
            if frame.saturating_sub(resident.last_used) > UNUSED_REVISION_FRAMES {
                return false;
            }
            bytes += resident.buffer.size();
            true
        });
        if bytes > budget {
            let last_rendered_frame = frame.saturating_sub(1);
            self.eviction_order.clear();
            // Keep the last frame's working set even when it exceeds the cache budget.
            // WGPU retains buffers referenced by encoders and submissions after eviction.
            self.eviction_order.extend(self.revisions.iter().filter_map(
                |(&revision, resident)| {
                    (resident.last_used < last_rendered_frame)
                        .then_some((resident.last_used, revision))
                },
            ));
            self.eviction_order.sort_unstable();
            for &(_, revision) in &self.eviction_order {
                if let Some(resident) = self.revisions.remove(&revision) {
                    bytes -= resident.buffer.size();
                }
                if bytes <= budget {
                    break;
                }
            }
        }
        self.owners.retain(|_, (revision, used_at)| {
            frame.saturating_sub(*used_at) <= 3 && self.revisions.contains_key(revision)
        });
    }

    fn prepare(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        entity: Entity,
        instances: &MultiMesh2dInstances,
        frame: u64,
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        let owner = (ctx.frame.source_generation(), entity);
        let revision = instances.revision();
        if let Some(resident) = self.revisions.get_mut(&revision) {
            resident.last_used = frame;
            self.owners.insert(owner, (revision, frame));
            return Ok(resident.buffer.clone());
        }
        let stride = size_of::<Instance>() as u64;
        let count = instances.as_slice().len() as u64;
        let limit = ctx.device.limits().max_buffer_size / stride;
        if count > limit || count > u64::from(u32::MAX) {
            return Err(WgpuRenderError::Capacity(
                "2D mesh instance buffer exceeds device limits",
            ));
        }
        // A submitted draw can outlive CPU extraction. Recycle this owner's previous
        // buffer only after every CPU copy of that revision is gone and this submission
        // has no reference to it. Other owners can render the same resident revision.
        let previous = self
            .owners
            .get(&owner)
            .map(|(previous, _)| *previous)
            .filter(|previous| {
                self.revisions.get(previous).is_some_and(|resident| {
                    resident.last_used != frame && resident.revision.strong_count() == 0
                })
            })
            .and_then(|previous| {
                self.revisions
                    .remove(&previous)
                    .map(|resident| (previous, resident))
            });
        let (buffer, spans) = if let Some((previous, resident)) = previous
            && resident.buffer.size() >= count * stride
        {
            (resident.buffer, upload_spans(instances, previous))
        } else {
            (
                ctx.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("nara_multi_mesh_2d_instances"),
                    size: count.next_power_of_two().min(limit) * stride,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
                std::iter::once(0..count as usize).collect(),
            )
        };
        self.staging.clear();
        self.staging
            .try_reserve(spans.iter().map(Range::len).max().unwrap_or_default())
            .map_err(|_| WgpuRenderError::Capacity("2D mesh instance staging"))?;
        for range in spans {
            self.staging.clear();
            self.staging.extend(
                instances.as_slice()[range.clone()]
                    .iter()
                    .map(Instance::from),
            );
            let bytes = bytemuck::cast_slice(&self.staging);
            ctx.write_buffer(&buffer, range.start as u64 * stride, bytes);
            ctx.record_draw_data_upload(bytes.len(), range.len());
        }
        self.owners.insert(owner, (revision, frame));
        self.revisions.insert(
            revision,
            ResidentInstances {
                buffer: buffer.clone(),
                revision: instances.weak_revision(),
                last_used: frame,
            },
        );
        Ok(buffer)
    }
}

impl NativeScene {
    pub(super) fn prepare_multi_mesh(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        mesh: &ExtractedMultiMesh2d,
        lighting: &ViewLighting,
        uniform: (&wgpu::Buffer, u32),
        index: usize,
    ) -> Result<Draw, WgpuRenderError> {
        let buffer =
            self.multi_meshes
                .prepare(ctx, mesh.entity, &mesh.mesh.instances, self.frame)?;
        let mut key = DrawPipelineKey::new(
            lighting.draw_target(ctx.target.format),
            mesh.mesh.alpha_mode,
            Projection::MultiMesh,
            mesh.unlit || lighting.normal_mapped_multi(mesh),
        )
        .with_texture(mesh.texture.as_ref());
        key.normal_mapped = lighting.normal_mapped_multi(mesh);
        key.flat_lit = lighting.forward() && !mesh.unlit && !key.normal_mapped;
        key.stencil = lighting.stencil;
        let DrawPipelines { color, coverage } =
            self.pipelines
                .stock(ctx.device, &self.textures.layout, key, self.frame)?;
        let texture = self.textures.bind_texture(
            ctx,
            mesh.texture.as_ref(),
            SamplerDescriptor::LINEAR_CLAMP,
            self.frame,
        )?;
        let normal_map = (key.normal_mapped || key.flat_lit)
            .then(|| self.textures.normal_view(ctx, &mesh.normal))
            .transpose()?;
        let layout = self.pipelines.multi_mesh_layout.as_ref().ok_or_else(|| {
            WgpuRenderError::Validation("the MultiMesh2d view layout is missing".into())
        })?;
        let binding = self.multi_mesh_uniforms.bind_with_kind(
            ctx.device,
            layout,
            wgpu::BufferBinding {
                buffer: uniform.0,
                offset: 0,
                size: wgpu::BufferSize::new(MULTI_MESH_UNIFORM_BYTES),
            },
            Vec::new(),
            self.frame,
            nara_render_core::gpu::BindGroupKind::Geometry,
        );
        Ok(Draw {
            source: DrawSource::Aux(index),
            pipeline: color,
            coverage_pipeline: coverage,
            unlit: mesh.unlit || key.normal_mapped,
            projection: Projection::MultiMesh,
            geometry: super::DrawGeometry::Quads(buffer),
            instances: 0..mesh.mesh.visible_instances().len() as u32,
            texture,
            material: None,
            normal_map,
            normal_binding: None,
            view_binding: Some(binding),
            view_uniform_offset: Some(uniform.1),
            immediates: None,
        })
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/sprite_tile/multi_mesh/tests.rs"]
mod tests;
