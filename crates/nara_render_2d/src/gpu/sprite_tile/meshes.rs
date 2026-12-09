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
    camera::{CameraLayers2d, parallax::ParallaxScratch},
    material::SamplerDescriptor,
    mesh2d::{
        Mesh2dAsset,
        extract::{ExtractedMesh2d, ExtractedMeshes2d},
    },
    picking::hierarchy_root,
    sprite::{PainterOrder, Sprite},
    sprite_render::batching::{
        QueuedSpriteItem, QueuedSpriteItems, SpriteBatch, SpriteBatchKind, SpriteBatches,
    },
    sprite_render::presentation::PickMesh2d,
    tilemap::Tilemap,
};

use nara_render_data::RenderLayers;

use super::{
    Draw, DrawPipelineKey, DrawPipelines, DrawPosition, DrawSource, NativeScene, Projection,
};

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

#[derive(Clone)]
pub(super) struct QueuedMesh {
    source: ExtractedMesh2d,
    transform: MeshInstance,
    pub(super) before: DrawPosition,
}

impl QueuedMesh {
    pub(super) fn unlit(&self) -> bool {
        self.source.unlit
    }
    pub(super) fn alpha_mode(&self) -> crate::material::AlphaMode2d {
        self.source.instance.alpha_mode
    }

    pub(super) fn pick(&self) -> Option<PickMesh2d> {
        self.source.pickable.then(|| PickMesh2d {
            entity: self.source.entity,
            geometry: self.source.geometry.clone(),
            affine: self.source.affine,
            layers: self.source.layers,
        })
    }
}

#[derive(Default)]
struct MeshView {
    draws: Vec<QueuedMesh>,
    layers: RenderLayers,
    placed: usize,
}

/// Retains the per-view queues, ordering scratch and packed instance data across targets.
#[derive(Default)]
pub(super) struct MeshQueue {
    views: Vec<MeshView>,
    hierarchy: HierarchyOrders,
    parallax: ParallaxScratch,
    transforms: Vec<MeshInstance>,
}

impl MeshQueue {
    pub(super) fn clear(&mut self) {
        for view in &mut self.views {
            view.draws.clear();
            view.placed = 0;
        }
        self.hierarchy.indices.clear();
        self.transforms.clear();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.views.iter().all(|view| view.draws.is_empty())
    }

    pub(super) fn for_view(&self, index: usize) -> &[QueuedMesh] {
        self.views.get(index).map_or(&[], |view| &view.draws)
    }

    pub(super) fn layers(&self, index: usize) -> RenderLayers {
        self.views
            .get(index)
            .map_or(RenderLayers::default(), |view| view.layers)
    }

    pub(super) fn capture(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        sprites: &SpriteBatches,
    ) {
        self.clear();
        let Some(meshes) = world
            .get_resource::<ExtractedMeshes2d>()
            .filter(|meshes| !meshes.0.is_empty())
        else {
            return;
        };
        let camera_layers = world.get_resource::<CameraLayers2d>();
        let hierarchy = &mut self.hierarchy;
        for (index, view) in frame.views().iter().enumerate() {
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
                if let Some(pose) = self.parallax.world_placement(world, mesh.entity, mapping) {
                    affine.translation = pose.presented;
                }
                let Some(transform) = MeshInstance::project(mapping, affine, mesh) else {
                    continue;
                };
                hierarchy.capture(world, mesh.entity);
                let mut source = mesh.clone();
                source.affine = affine;
                if self.views.len() <= index {
                    self.views.resize_with(index + 1, MeshView::default);
                }
                let queued = &mut self.views[index];
                queued.layers = layers;
                queued.draws.push(QueuedMesh {
                    source,
                    transform,
                    before: DrawPosition(usize::MAX, 0),
                });
            }
            if let Some(queued) = self.views.get_mut(index) {
                queued.draws.sort_unstable_by(|left, right| {
                    mesh_order(&left.source)
                        .cmp(&mesh_order(&right.source))
                        .then_with(|| {
                            hierarchy
                                .order(left.source.entity)
                                .cmp(hierarchy.order(right.source.entity))
                        })
                });
            }
        }
        if self.is_empty() {
            return;
        }
        let items = world
            .get_resource::<QueuedSpriteItems>()
            .map(QueuedSpriteItems::as_slice);
        let owners = sprites.owners.as_deref();
        let hierarchy = &mut self.hierarchy;
        let mut start = 0;
        for (index, batch) in sprites.as_slice().iter().enumerate() {
            let count = batch.instances.len();
            let range = start..start + count;
            start = range.end;
            let Some(view_index) = frame.local_view_index(batch.view_index) else {
                continue;
            };
            let Some(view) = self.views.get_mut(view_index) else {
                continue;
            };
            let meshes = &mut view.draws;
            let cursor = &mut view.placed;
            if *cursor == meshes.len() {
                continue;
            }
            let entities = owners.and_then(|owners| owners.get(range.clone()));
            // Retained packets can rebuild different batches. Only reuse the sorted queue
            // when its instances still match this packet's geometry and owners.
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
                    || {
                        sprite_order(
                            world,
                            &frame.views()[view_index],
                            batch,
                            instance,
                            entity,
                            &mut self.parallax,
                        )
                    },
                    |items| queued_order(&items[instance]),
                );
                while let Some(mesh) = meshes.get_mut(*cursor) {
                    let mut compare = mesh_order(&mesh.source).cmp(&order);
                    if compare.is_eq()
                        && let Some(entity) = entity
                    {
                        hierarchy.capture(world, entity);
                        compare = hierarchy
                            .order(mesh.source.entity)
                            .cmp(hierarchy.order(entity));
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
    }

    pub(super) fn prepare_transforms(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
    ) -> Result<Option<wgpu::Buffer>, WgpuRenderError> {
        self.transforms.clear();
        self.transforms.extend(
            self.views
                .iter()
                .flat_map(|view| view.draws.iter().map(|mesh| mesh.transform)),
        );
        (!self.transforms.is_empty())
            .then(|| {
                ctx.upload_buffer(
                    "nara_mesh2d_instances",
                    wgpu::BufferUsages::VERTEX,
                    bytemuck::cast_slice(&self.transforms),
                )
            })
            .transpose()
    }
}

#[derive(Default)]
struct HierarchyOrders {
    indices: HashMap<Entity, usize>,
    paths: Vec<(u32, Vec<usize>)>,
}

impl HierarchyOrders {
    fn capture(&mut self, world: &World, entity: Entity) {
        let index = self.indices.len();
        if let std::collections::hash_map::Entry::Vacant(entry) = self.indices.entry(entity) {
            if index == self.paths.len() {
                self.paths.push((0, Vec::new()));
            }
            let (root, path) = &mut self.paths[index];
            *root = hierarchy_root(world, entity, path);
            entry.insert(index);
        }
    }

    fn order(&self, entity: Entity) -> &(u32, Vec<usize>) {
        &self.paths[self.indices[&entity]]
    }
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
    parallax: &mut ParallaxScratch,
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
                let translation = parallax
                    .world_placement(world, entity, mapping)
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

impl NativeScene {
    pub(super) fn prepare_mesh(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        mesh: &QueuedMesh,
        transforms: &wgpu::Buffer,
        instance_index: u32,
        mesh_index: usize,
        target: (wgpu::TextureFormat, bool, bool),
    ) -> Result<Draw, WgpuRenderError> {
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
        Ok(Draw {
            source: DrawSource::Mesh(mesh_index),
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
            normal_map: None,
            normal_binding: None,
            view_binding: None,
            immediates: None,
        })
    }
}
