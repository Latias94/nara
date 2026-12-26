use std::{collections::HashMap, mem::size_of, ops::Range, sync::Weak};

use bytemuck::{Pod, Zeroable};
use nara_core::{Affine2, Vec2};
use nara_ecs::Entity;
use nara_render_core::{
    RenderFrameSourceGeneration, ViewMapping2d,
    gpu::{RenderPassContext, WgpuRenderError},
};
use nara_render_data::{MultiMesh2dInstance, MultiMesh2dInstances};

use crate::sprite_render::capacity::Usage;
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
            normal_scale: if source.surface.normal.is_some() {
                1.0
            } else {
                sanitize_normal_scale(source.mesh.normal_scale)
            },
            encoding: normal_encoding(&source.normal),
            padding: [0; 2],
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Transform {
    center: [f32; 2],
    x: [f32; 2],
    y: [f32; 2],
}

type Tint = [f32; 4];

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Attributes {
    uv_min: [f32; 2],
    uv_size: [f32; 2],
    custom_data: [f32; 4],
}

const TRANSFORM: u64 = size_of::<Transform>() as u64;
const TINT: u64 = size_of::<Tint>() as u64;
const ATTRIBUTES: u64 = size_of::<Attributes>() as u64;
const STRIDE: u64 = TRANSFORM + TINT + ATTRIBUTES;

pub(super) const MULTI_MESH_VERTEX_BUFFERS: [Option<wgpu::VertexBufferLayout<'static>>; 3] = [
    Some(wgpu::VertexBufferLayout {
        array_stride: TRANSFORM,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x2],
    }),
    Some(wgpu::VertexBufferLayout {
        array_stride: TINT,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &wgpu::vertex_attr_array![3 => Float32x4],
    }),
    Some(wgpu::VertexBufferLayout {
        array_stride: ATTRIBUTES,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &wgpu::vertex_attr_array![4 => Float32x2, 5 => Float32x2, 6 => Float32x4],
    }),
];

// One allocation, three independently writable vertex streams. Base offsets depend
// on capacity, so growing the visible prefix never moves an existing stream.
pub(super) fn bind_instances(pass: &mut wgpu::RenderPass<'_>, buffer: &wgpu::Buffer) {
    let capacity = buffer.size() / STRIDE;
    let tint = capacity * TRANSFORM;
    let attrs = tint + capacity * TINT;
    pass.set_vertex_buffer(0, buffer.slice(..tint));
    pass.set_vertex_buffer(1, buffer.slice(tint..attrs));
    pass.set_vertex_buffer(2, buffer.slice(attrs..));
}

// A packed CPU mirror doubles as staging. It does not hold the source revision
// alive or force the simulation to copy-on-write on the next edit.
#[derive(Default)]
struct Streams {
    transforms: Vec<Transform>,
    tints: Vec<Tint>,
    attributes: Vec<Attributes>,
}

fn resize_stream<T: Zeroable + Clone>(
    stream: &mut Vec<T>,
    len: usize,
) -> Result<(), WgpuRenderError> {
    stream
        .try_reserve(len.saturating_sub(stream.len()))
        .map_err(|_| WgpuRenderError::Capacity("2D mesh instance staging"))?;
    stream.resize(len, T::zeroed());
    Ok(())
}

impl Streams {
    fn shrink_to(&mut self, target: usize) {
        self.transforms.shrink_to(target);
        self.tints.shrink_to(target);
        self.attributes.shrink_to(target);
    }

    fn resize(&mut self, len: usize) -> Result<(), WgpuRenderError> {
        resize_stream(&mut self.transforms, len)?;
        resize_stream(&mut self.tints, len)?;
        resize_stream(&mut self.attributes, len)
    }

    fn update(&mut self, first: usize, source: &[MultiMesh2dInstance], full: bool) -> [bool; 3] {
        let mut dirty = [full; 3];
        let mut rotation = 0.0_f32;
        let (mut sin, mut cos) = (0.0, 1.0);
        let slots = self.transforms[first..]
            .iter_mut()
            .zip(&mut self.tints[first..])
            .zip(&mut self.attributes[first..]);
        for (instance, ((transform_slot, tint_slot), attrs_slot)) in source.iter().zip(slots) {
            // Aligned grids and groups rotating together share a basis.
            if rotation.to_bits() != instance.rotation.to_bits() {
                rotation = instance.rotation;
                (sin, cos) = rotation.sin_cos();
            }
            let transform = Transform {
                center: instance.translation.to_array(),
                x: (Vec2::new(cos, sin) * instance.scale.x).to_array(),
                y: (Vec2::new(-sin, cos) * instance.scale.y).to_array(),
            };
            let color = instance.color;
            let tint = [color.r, color.g, color.b, color.a];
            let attrs = Attributes {
                uv_min: instance.uv_rect.min.to_array(),
                uv_size: instance.uv_rect.size.to_array(),
                custom_data: instance.custom_data.to_array(),
            };
            // Custom data includes signed zero, so compare the exact vertex bytes.
            update_slot(transform_slot, transform, &mut dirty[0]);
            update_slot(tint_slot, tint, &mut dirty[1]);
            update_slot(attrs_slot, attrs, &mut dirty[2]);
        }
        dirty
    }
}

fn update_slot<T: Pod>(slot: &mut T, value: T, dirty: &mut bool) {
    if *dirty || bytemuck::bytes_of(slot) != bytemuck::bytes_of(&value) {
        *dirty = true;
        *slot = value;
    }
}

// Retain a briefly offscreen revision, but charge idle revisions against the GPU cache budget.
const UNUSED_REVISION_FRAMES: u64 = 16;
const INSTANCE_CACHE_BYTES: u64 = 64 * 1024 * 1024;

const MAX_GAP: usize = 16;
const MAX_WRITES: usize = 16;

#[derive(Default)]
struct UploadPlan {
    spans: [Vec<Range<usize>>; 3],
    gaps: Vec<usize>,
}

impl UploadPlan {
    fn push(&mut self, range: Range<usize>, dirty: [bool; 3]) {
        for (spans, changed) in self.spans.iter_mut().zip(dirty) {
            if !changed {
                continue;
            }
            if let Some(last) = spans.last_mut()
                && range.start - last.end <= MAX_GAP
            {
                last.end = range.end;
            } else {
                spans.push(range.clone());
            }
        }
    }

    fn coalesce(&mut self, count: usize) {
        // Keep dense planes contiguous. Rank the remaining gaps across all
        // planes together. A write can bridge a gap only within its own plane.
        self.gaps.clear();
        let strides = [TRANSFORM as usize, TINT as usize, ATTRIBUTES as usize];
        let mut writes = 0;
        for (spans, stride) in self.spans.iter_mut().zip(strides) {
            if spans.len() > 1 && spans.iter().map(Range::len).sum::<usize>() > count / 2 {
                spans[0].end = spans.last().unwrap().end;
                spans.truncate(1);
            }
            writes += spans.len();
            self.gaps.extend(
                spans
                    .windows(2)
                    .map(|pair| (pair[1].start - pair[0].end) * stride),
            );
        }
        if writes <= MAX_WRITES {
            return;
        }
        // Rank by extra bytes. For a single fragmented plane, keep coalescing
        // equally cheap gaps. For mixed updates, stop at the shared budget.
        let merges = writes - MAX_WRITES;
        let threshold = *self.gaps.select_nth_unstable(merges - 1).1;
        let mut ties = if writes - self.gaps.len() == 1 {
            usize::MAX
        } else {
            merges - self.gaps.iter().filter(|&&gap| gap < threshold).count()
        };
        for (spans, stride) in self.spans.iter_mut().zip(strides) {
            spans.dedup_by(|next, prior| {
                let cost = (next.start - prior.end) * stride;
                if cost > threshold || (cost == threshold && ties == 0) {
                    return false;
                }
                if cost == threshold {
                    ties -= 1;
                }
                prior.end = next.end;
                true
            });
        }
    }

    fn prepare(
        &mut self,
        streams: &mut Streams,
        instances: &MultiMesh2dInstances,
        previous: Option<u64>,
    ) -> usize {
        for spans in &mut self.spans {
            spans.clear();
        }
        let source = instances.as_slice();
        let mut slots = 0;
        let mut update = |span: Range<usize>| {
            let dirty = streams.update(span.start, &source[span.clone()], previous.is_none());
            if dirty.contains(&true) {
                slots += span.len();
                self.push(span, dirty);
            }
        };
        if let Some(previous) = previous {
            let range = instances.dirty_range_since(previous);
            if range.len() == 1 {
                update(range);
            } else {
                for span in instances.dirty_spans_since(previous) {
                    update(span);
                }
            }
        } else {
            update(0..source.len());
        }
        self.coalesce(source.len());
        slots
    }

    fn upload(
        &self,
        ctx: &mut RenderPassContext<'_>,
        buffer: &wgpu::Buffer,
        streams: &Streams,
        slots: usize,
    ) {
        let capacity = buffer.size() / STRIDE;
        let mut uploaded = 0;
        let planes = [
            (
                TRANSFORM,
                bytemuck::cast_slice::<_, u8>(&streams.transforms),
            ),
            (TINT, bytemuck::cast_slice(&streams.tints)),
            (ATTRIBUTES, bytemuck::cast_slice(&streams.attributes)),
        ];
        let mut base = 0;
        for (ranges, (stride, bytes)) in self.spans.iter().zip(planes) {
            for range in ranges {
                let start = range.start * stride as usize;
                let data = &bytes[start..range.end * stride as usize];
                ctx.write_buffer(buffer, base + start as u64, data);
                uploaded += data.len();
            }
            base += capacity * stride;
        }
        if uploaded > 0 {
            ctx.record_draw_data_upload(uploaded, slots);
        }
    }
}

struct ResidentInstances {
    usage: Usage,
    streams: Streams,
    buffer: wgpu::Buffer,
    revision: Weak<u64>,
    last_used: u64,
}

#[derive(Default)]
pub(super) struct MultiMeshBuffers {
    uploads: UploadPlan,
    revisions: HashMap<u64, ResidentInstances>,
    owners: HashMap<(RenderFrameSourceGeneration, Entity), (u64, u64)>,
    eviction_order: Vec<(u64, u64)>,
}

impl ResidentInstances {
    fn shrink(&mut self, ctx: &mut RenderPassContext<'_>, target: usize) {
        self.buffer = allocate(ctx, target as u64);
        self.streams.shrink_to(target);
    }

    fn shrink_target(&mut self, frame: u64, count: usize) -> Option<usize> {
        if self.last_used == frame {
            return None;
        }
        if self.last_used.saturating_add(1) != frame {
            self.usage = Usage::default();
        }
        self.last_used = frame;
        self.usage.observe(count);
        self.usage
            .finish((self.buffer.size() / STRIDE) as usize, 1024)
    }
}

fn allocate(ctx: &mut RenderPassContext<'_>, capacity: u64) -> wgpu::Buffer {
    ctx.create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_multi_mesh_2d_instances"),
        size: capacity * STRIDE,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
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
        let len = instances.as_slice().len();
        if let Some(resident) = self.revisions.get_mut(&revision) {
            if let Some(target) = resident.shrink_target(frame, len) {
                resident.shrink(ctx, target);
                let slots = self.uploads.prepare(&mut resident.streams, instances, None);
                self.uploads
                    .upload(ctx, &resident.buffer, &resident.streams, slots);
            }
            self.owners.insert(owner, (revision, frame));
            return Ok(resident.buffer.clone());
        }
        let stride = STRIDE;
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
        let (mut resident, mut previous) = match previous {
            Some((id, resident)) if resident.buffer.size() >= count * stride => {
                (resident, Some(id))
            }
            _ => (
                ResidentInstances {
                    buffer: allocate(ctx, count.next_power_of_two().min(limit)),
                    streams: Streams::default(),
                    revision: Weak::new(),
                    last_used: frame,
                    usage: Usage::default(),
                },
                None,
            ),
        };
        if resident.streams.transforms.len() != len {
            previous = None;
        }
        resident.streams.resize(len)?;
        if let Some(target) = resident.shrink_target(frame, len) {
            resident.shrink(ctx, target);
            previous = None;
        }
        let slots = self
            .uploads
            .prepare(&mut resident.streams, instances, previous);
        self.uploads
            .upload(ctx, &resident.buffer, &resident.streams, slots);
        let buffer = resident.buffer.clone();
        resident.revision = instances.weak_revision();
        self.owners.insert(owner, (revision, frame));
        self.revisions.insert(revision, resident);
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
        lighting_offset: Option<u32>,
    ) -> Result<Draw, WgpuRenderError> {
        let buffer =
            self.multi_meshes
                .prepare(ctx, mesh.entity, &mesh.mesh.instances, self.frame)?;
        let normal_mapped = !mesh.unlit && lighting.normal_mapped_multi(mesh);
        let mut key = DrawPipelineKey::new(
            lighting.draw_target(ctx.target.format),
            mesh.mesh.alpha_mode,
            Projection::MultiMesh,
            mesh.unlit || normal_mapped,
        )
        .with_texture(mesh.texture.as_ref());
        key.normal_mapped = normal_mapped;
        key.flat_lit = lighting.forward() && !key.normal_mapped;
        key.use_view_lighting(lighting);
        key.stencil = lighting.stencil;
        let DrawPipelines { color, coverage } = self.pipelines.stock(
            ctx.device,
            ctx.pipeline_cache(),
            &self.textures.layout,
            key,
            self.frame,
        )?;
        let texture = self.textures.bind_texture(
            ctx,
            mesh.texture.as_ref(),
            SamplerDescriptor::LINEAR_CLAMP,
            self.frame,
        )?;
        let draw_lighting =
            self.prepare_surface(ctx, key, &mesh.normal, &mesh.surface, lighting_offset)?;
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
            cutoff_offset: self.push_cutoff(key),
            source: DrawSource::Aux(index),
            pipeline: color,
            coverage_pipeline: coverage,
            unlit: mesh.unlit || key.normal_mapped,
            projection: Projection::MultiMesh,
            geometry: super::DrawGeometry::MultiMesh(buffer),
            instances: 0..mesh.mesh.visible_instances().len() as u32,
            texture,
            material: None,
            lighting: draw_lighting,
            view_binding: Some(binding),
            view_uniform_offset: Some(uniform.1),
            immediates: None,
        })
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/sprite_tile/multi_mesh/tests.rs"]
mod tests;
