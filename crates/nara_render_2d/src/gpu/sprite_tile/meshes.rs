use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_asset::{AssetSlotRevision, Handle};
use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, World};
use nara_render_core::{
    ExtractedView, RenderFramePacket, ViewMapping2d,
    gpu::{RenderPassContext, WgpuRenderError},
};
use nara_scene::spatial::GlobalTransform2d;

use crate::{
    camera::{CameraLayers2d, parallax},
    material::SamplerDescriptor,
    mesh_picking::hierarchy_order,
    mesh2d::{
        Mesh2dAsset,
        extract::{ExtractedMesh2d, ExtractedMeshes2d},
    },
    sprite::{PainterOrder, Sprite},
    sprite_render::batching::{
        QueuedSpriteItem, QueuedSpriteItems, SpriteBatch, SpriteBatchKind, SpriteBatches,
    },
    tilemap::Tilemap,
};

use super::{Draw, DrawPipelineKey, DrawPipelines, NativeScene, Projection};

// Adapts indexed mesh attributes to the stock sprite fragment interface.
pub(super) const VERTEX_SHADER: &str = r"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) uv: vec2<f32>,
};

@vertex
fn vs_main(
    @location(0) position: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) x: vec2<f32>,
    @location(4) y: vec2<f32>,
    @location(5) origin: vec2<f32>,
    @location(6) tint: vec4<f32>,
) -> VertexOutput {
    let clip = x * position.x + y * position.y + origin;
    return VertexOutput(vec4(clip, 0.0, 1.0), color * tint, uv);
}
";

/// Index of a source sprite batch and the instance before which to draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct DrawPosition(pub(super) usize, pub(super) usize);

#[derive(Clone)]
pub(super) struct QueuedMesh {
    source: ExtractedMesh2d,
    transform: MeshInstance,
    before: DrawPosition,
}

impl QueuedMesh {
    pub(super) fn unlit(&self) -> bool {
        self.source.unlit
    }
    pub(super) fn alpha_mode(&self) -> crate::material::AlphaMode2d {
        self.source.instance.alpha_mode
    }
}

pub(super) fn capture(
    world: &World,
    frame: &RenderFramePacket,
    sprites: &SpriteBatches,
) -> Vec<Vec<QueuedMesh>> {
    let mut views: Vec<Vec<_>> = (0..frame.views().len()).map(|_| Vec::new()).collect();
    let Some(meshes) = world
        .get_resource::<ExtractedMeshes2d>()
        .filter(|meshes| !meshes.0.is_empty())
    else {
        return views;
    };
    let camera_layers = world.get_resource::<CameraLayers2d>();
    let mut hierarchy = HashMap::new();
    for (view, queued) in frame.views().iter().zip(&mut views) {
        let Some(mapping) = view.mapping_2d() else {
            continue;
        };
        let layers =
            CameraLayers2d::for_view(camera_layers, view, |entity| world.get(entity).copied());
        for mesh in meshes
            .0
            .iter()
            .filter(|mesh| layers.intersects(mesh.layers))
        {
            let mut affine = mesh.affine;
            if let Some(pose) = parallax::world_placement(world, mesh.entity, mapping) {
                affine.translation = pose.presented;
            }
            let Some(transform) = MeshInstance::project(mapping, affine, mesh) else {
                continue;
            };
            hierarchy
                .entry(mesh.entity)
                .or_insert_with(|| hierarchy_order(world, mesh.entity));
            queued.push(QueuedMesh {
                source: mesh.clone(),
                transform,
                before: DrawPosition(usize::MAX, 0),
            });
        }
        queued.sort_by(|left, right| {
            mesh_order(&left.source)
                .cmp(&mesh_order(&right.source))
                .then_with(|| hierarchy[&left.source.entity].cmp(&hierarchy[&right.source.entity]))
        });
    }
    if views.iter().all(Vec::is_empty) {
        return views;
    }
    let items = world
        .get_resource::<QueuedSpriteItems>()
        .map(QueuedSpriteItems::as_slice);
    let owners = sprites.owners.as_deref();
    let mut placed = vec![0; views.len()];
    let mut start = 0;
    for (index, batch) in sprites.as_slice().iter().enumerate() {
        let count = batch.instances.len();
        let range = start..start + count;
        start = range.end;
        let Some(view_index) = frame.local_view_index(batch.view_index) else {
            continue;
        };
        let meshes = &mut views[view_index];
        let cursor = &mut placed[view_index];
        if *cursor == meshes.len() {
            continue;
        }
        let entities = owners.and_then(|owners| owners.get(range.clone()));
        // Normal frames share the sorted sprite queue. A retained/reprojected packet can
        // rebuild different batches, so use that queue only when the instances still match.
        let matching = items.and_then(|items| items.get(range)).filter(|items| {
            items
                .iter()
                .zip(&batch.instances)
                .enumerate()
                .all(|(i, (item, instance))| {
                    item.view_index == batch.view_index
                        && item.instance == *instance
                        && entities.is_some_and(|entities| entities[i] == item.entity)
                })
        });
        for instance in 0..count {
            let entity = entities.map(|entities| entities[instance]);
            let order = matching.map_or_else(
                || sprite_order(world, &frame.views()[view_index], batch, instance, entity),
                |items| queued_order(&items[instance]),
            );
            while let Some(mesh) = meshes.get_mut(*cursor) {
                let mut compare = mesh_order(&mesh.source).cmp(&order);
                if compare.is_eq()
                    && let Some(entity) = entity
                {
                    hierarchy
                        .entry(entity)
                        .or_insert_with(|| hierarchy_order(world, entity));
                    compare = hierarchy[&mesh.source.entity].cmp(&hierarchy[&entity]);
                }
                // Existing sprites on the same entity paint before its mesh at equal depth.
                if !compare.is_lt() {
                    break;
                }
                mesh.before = DrawPosition(index, instance);
                *cursor += 1;
            }
            if *cursor == meshes.len() {
                break;
            }
        }
    }
    views
}

fn mesh_order(mesh: &ExtractedMesh2d) -> PainterOrder {
    PainterOrder {
        layer: 0,
        z: mesh.z,
        sort_key: 0,
        sort_y: 0.0,
    }
}

fn queued_order(item: &QueuedSpriteItem) -> PainterOrder {
    PainterOrder {
        layer: item.layer,
        z: item.world_z,
        sort_key: item.sort_key,
        sort_y: item.world_sort_y,
    }
}

fn sprite_order(
    world: &World,
    view: &ExtractedView,
    batch: &SpriteBatch,
    instance: usize,
    owner: Option<Entity>,
) -> PainterOrder {
    let mut order = PainterOrder {
        layer: batch.layer,
        z: 0.0,
        sort_key: batch.sort_key,
        sort_y: 0.0,
    };
    let Some(entity) = owner.or_else(|| batch.tile_chunk.as_ref().map(|chunk| chunk.entity)) else {
        return order;
    };
    let Some(global) = world.get::<GlobalTransform2d>(entity) else {
        return order;
    };
    order.z = global.z();
    let Some(mapping) = view.mapping_2d() else {
        return order;
    };
    let affine = global.affine();
    order.sort_y = match batch.kind {
        SpriteBatchKind::Sprite => world
            .get::<Sprite>(entity)
            .and_then(|sprite| sprite.y_sort_anchor)
            .map_or(0.0, |anchor| {
                let translation = parallax::world_placement(world, entity, mapping)
                    .map_or(affine.translation, |pose| pose.presented);
                (affine.matrix2 * anchor + translation).y
            }),
        SpriteBatchKind::Tilemap => world
            .get::<Tilemap>(entity)
            .and_then(|map| map.y_sort_anchor)
            .map_or(0.0, |anchor| {
                (mapping.clip_to_world(batch.instances[instance].center) + affine.matrix2 * anchor)
                    .y
            }),
        SpriteBatchKind::Trail => 0.0,
    };
    order
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct MeshInstance {
    x: [f32; 2],
    y: [f32; 2],
    origin: [f32; 2],
    tint: [f32; 4],
}

impl MeshInstance {
    fn project(mapping: ViewMapping2d, affine: Affine2, mesh: &ExtractedMesh2d) -> Option<Self> {
        let x = mapping.world_vector_to_clip(affine.matrix2.x_axis);
        let y = mapping.world_vector_to_clip(affine.matrix2.y_axis);
        let origin = mapping.world_to_clip(affine.translation);
        if !x.is_finite() || !y.is_finite() || !origin.is_finite() {
            return None;
        }
        let min = mesh.geometry.bounds_min().as_dvec2();
        let max = mesh.geometry.bounds_max().as_dvec2();
        let x = x.as_dvec2();
        let y = y.as_dvec2();
        let origin = origin.as_dvec2();
        let x0 = x * min.x;
        let x1 = x * max.x;
        let y0 = y * min.y;
        let y1 = y * max.y;
        let low = origin + x0.min(x1) + y0.min(y1);
        let high = origin + x0.max(x1) + y0.max(y1);
        let margin =
            (origin.abs() + x0.abs().max(x1.abs()) + y0.abs().max(y1.abs()) + Vec2::ONE.as_dvec2())
                * (8.0 * f64::from(f32::EPSILON));
        if !(low.cmple(Vec2::ONE.as_dvec2() + margin) & high.cmpge(-Vec2::ONE.as_dvec2() - margin))
            .all()
        {
            return None;
        }
        Some(Self {
            x: x.as_vec2().to_array(),
            y: y.as_vec2().to_array(),
            origin: origin.as_vec2().to_array(),
            tint: mesh.instance.tint_channels(),
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Vertex {
    position: [f32; 2],
    uv: [f32; 2],
    color: [f32; 4],
}

pub(super) const VERTEX_BUFFERS: [Option<wgpu::VertexBufferLayout<'static>>; 2] = [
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
pub(super) struct Indices {
    pub(super) buffer: wgpu::Buffer,
    pub(super) count: u32,
    pub(super) transforms: wgpu::Buffer,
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
pub(super) struct MeshBuffers2d(HashMap<Handle<Mesh2dAsset>, Vec<Residence>>);

impl MeshBuffers2d {
    pub(super) fn prune(&mut self, frame: u64) {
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
        let limit = ctx.device.limits().max_buffer_size;
        if (mesh.geometry.vertices().len() as u64 * size_of::<Vertex>() as u64)
            .max(mesh.geometry.indices().len() as u64 * 4)
            > limit
        {
            return Err(WgpuRenderError::Capacity(
                "2D mesh geometry exceeds the device buffer limit",
            ));
        }
        let vertices: Vec<_> = mesh
            .geometry
            .vertices()
            .iter()
            .map(|vertex| Vertex {
                position: vertex.position.to_array(),
                uv: vertex.uv.to_array(),
                color: vertex.color,
            })
            .collect();
        let buffers = MeshBuffers {
            vertices: upload(
                ctx,
                "nara_mesh2d_vertices",
                wgpu::BufferUsages::VERTEX,
                bytemuck::cast_slice(&vertices),
            ),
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

pub(super) fn prepare_transforms(
    ctx: &mut RenderPassContext<'_>,
    views: &[Vec<QueuedMesh>],
) -> Result<Option<wgpu::Buffer>, WgpuRenderError> {
    let transforms: Vec<_> = views
        .iter()
        .flat_map(|meshes| meshes.iter().map(|mesh| mesh.transform))
        .collect();
    (!transforms.is_empty())
        .then(|| {
            ctx.upload_buffer(
                "nara_mesh2d_instances",
                wgpu::BufferUsages::VERTEX,
                bytemuck::cast_slice(&transforms),
            )
        })
        .transpose()
}

impl NativeScene {
    pub(super) fn prepare_mesh(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        mesh: &QueuedMesh,
        transforms: &wgpu::Buffer,
        instance_index: u32,
        target: (wgpu::TextureFormat, bool, bool),
    ) -> Result<(DrawPosition, Draw), WgpuRenderError> {
        let buffers = self.meshes.prepare(ctx, &mesh.source, self.frame)?;
        let key = DrawPipelineKey::new(target, mesh.alpha_mode(), Projection::Mesh, mesh.unlit());
        let DrawPipelines { color, coverage } =
            self.pipelines
                .stock(ctx.device, &self.textures.layout, key, self.frame)?;
        let texture = self.textures.bind(
            ctx,
            mesh.source.image.as_ref(),
            SamplerDescriptor::LINEAR_CLAMP,
            self.frame,
        )?;
        Ok((
            mesh.before,
            Draw {
                pipeline: color,
                coverage_pipeline: coverage,
                unlit: mesh.unlit(),
                projection: Projection::Mesh,
                buffer: buffers.vertices,
                instances: instance_index..instance_index + 1,
                indexed: Some(Indices {
                    buffer: buffers.indices,
                    count: mesh.source.geometry.indices().len() as u32,
                    transforms: transforms.clone(),
                }),
                texture,
                material: None,
                view_binding: None,
                immediates: None,
            },
        ))
    }
}

/// Splits a batch only where meshes fall between its instances. The placement is relative to
/// the original batch even if material promotion drops or splits a subset of the sprites.
pub(super) fn interleave(
    sprites: Vec<(DrawPosition, Draw)>,
    meshes: Vec<(DrawPosition, Draw)>,
) -> Vec<Draw> {
    let mut merged = Vec::with_capacity(sprites.len() + meshes.len());
    let mut meshes = meshes.into_iter().peekable();
    for (start, mut sprite) in sprites {
        let first = sprite.instances.start;
        let count = sprite.instances.len();
        let end = DrawPosition(start.0, start.1 + count);
        while let Some((before, _)) = meshes.peek().filter(|(before, _)| *before < end) {
            let split = if *before <= start {
                first
            } else {
                first + (before.1 - start.1) as u32
            };
            if split > sprite.instances.start {
                merged.push(Draw {
                    instances: sprite.instances.start..split,
                    ..sprite.clone()
                });
                sprite.instances.start = split;
            }
            if let Some((_, mesh)) = meshes.next() {
                merged.push(mesh);
            }
        }
        merged.push(sprite);
    }
    merged.extend(meshes.map(|(_, mesh)| mesh));
    merged
}
