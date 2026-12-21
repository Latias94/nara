use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_asset::Handle;
use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, World};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderImage2d, ViewMapping2d,
    gpu::{RenderPassContext, WgpuRenderError},
};
use nara_scene::spatial::GlobalTransform2d;

use crate::{
    camera::{CameraLayers2d, parallax::ParallaxScratch},
    mesh2d::{
        Mesh2dMaterialExtension,
        extract::{ExtractedMesh2d, ExtractedMeshes2d},
    },
    sprite::{PainterOrder, SiblingIndices, Sprite, sanitize_normal_scale},
    sprite_render::{
        NormalMapState, PreparedTexture2d,
        batching::{QueuedSpriteItems, SpriteBatch, SpriteBatchKind, SpriteBatches},
        painter_order,
        presentation::PickMesh2d,
        subtrees::{ExtractedMultiMesh2d, ExtractedSubtrees},
        surface::LightingDraw2d,
    },
    tilemap::Tilemap,
};

use nara_render_data::{AlphaMode, RenderLayers};

use super::{
    Draw, DrawPosition, NativeScene, ViewLighting, append_uniform,
    canvas::CanvasViews,
    geometry::{ReceiverQuery, normal_encoding},
    multi_mesh::MultiMeshUniform,
    particles::{ExtractedEmitter, ParticleViewUniform},
};

mod buffers;
pub(super) use buffers::{Indices, MeshBuffers2d, VERTEX_BUFFERS, Vertex};

#[derive(Clone, Copy)]
enum Geometry {
    Mesh {
        source: usize,
        transform: MeshInstance,
    },
    MultiMesh {
        source: usize,
        uniform: MultiMeshUniform,
    },
    Particles {
        source: usize,
        uniform: ParticleViewUniform,
    },
}

pub(super) struct QueuedGeometry {
    geometry: Geometry,
    pub(super) order: PainterOrder,
    pub(super) entity: Entity,
    pub(super) unlit: bool,
    pub(super) alpha_mode: AlphaMode,
    pub(super) normal_candidate: bool,
    pub(super) surface_candidate: bool,
    pub(super) before: DrawPosition,
    uniform_offset: Option<u32>,
    lighting_offset: Option<u32>,
}

#[derive(Default)]
struct MeshView {
    draws: Vec<QueuedGeometry>,
    layers: RenderLayers,
    placed: usize,
}

/// Retains the per-view queues, ordering scratch and packed instance data across targets.
#[derive(Default)]
pub(super) struct GeometryQueue {
    views: Vec<MeshView>,
    mesh_sources: Vec<ExtractedMesh2d>,
    multi_mesh_sources: Vec<ExtractedMultiMesh2d>,
    pub(super) particles: Vec<ExtractedEmitter>,
    hierarchy: HierarchyOrders,
    parallax: ParallaxScratch,
    transforms: Vec<MeshInstance>,
}

impl GeometryQueue {
    fn extracted(world: &World) -> (&[ExtractedMesh2d], &[ExtractedMultiMesh2d]) {
        let meshes = world
            .get_resource::<ExtractedMeshes2d>()
            .map_or(&[][..], |meshes| meshes.0.as_slice());
        let multi_meshes = world
            .get_resource::<ExtractedSubtrees>()
            .map_or(&[][..], |extracted| extracted.multi_meshes.as_slice());
        (meshes, multi_meshes)
    }

    pub(super) fn read_frame_images(
        world: &World,
        frame: &RenderFramePacket,
        sprites: &SpriteBatches,
        canvas: &mut CanvasViews,
        produced: impl Fn(Handle<RenderImage2d>) -> bool,
        read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) {
        let (meshes, multi_meshes) = Self::extracted(world);
        if !meshes
            .iter()
            .flat_map(ExtractedMesh2d::textures)
            .chain(multi_meshes.iter().filter_map(|mesh| mesh.texture.as_ref()))
            .any(|texture| texture.target().is_some())
        {
            return;
        }
        let mut draws = Self::default();
        draws.capture(world, frame, sprites, canvas, &[]);
        for mesh in &draws.mesh_sources {
            if let Some(image) = mesh.image.as_ref().and_then(PreparedTexture2d::target) {
                read(image);
            }
            // Missing extras reach mesh_material for per-draw policy and diagnostics.
            // Every present producer still participates in ordering and cycle detection.
            if let Some(material) = &mesh.capture {
                for (_, texture) in &material.textures {
                    if let Some(image) = texture.target().filter(|image| produced(*image)) {
                        read(image);
                    }
                }
            }
        }
        draws
            .multi_mesh_sources
            .iter()
            .filter_map(|mesh| mesh.texture.as_ref()?.target())
            .for_each(read);
    }

    pub(super) fn clear(&mut self) {
        for view in &mut self.views {
            view.draws.clear();
            view.placed = 0;
        }
        self.mesh_sources.clear();
        self.multi_mesh_sources.clear();
        self.particles.clear();
        self.hierarchy.clear();
        self.transforms.clear();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.views.iter().all(|view| view.draws.is_empty())
    }

    pub(super) fn for_view(&self, index: usize) -> &[QueuedGeometry] {
        self.views.get(index).map_or(&[], |view| &view.draws)
    }

    pub(super) fn custom_meshes(&self, view: usize) -> impl Iterator<Item = &ExtractedMesh2d> {
        self.for_view(view).iter().filter_map(|draw| {
            let Geometry::Mesh { source, .. } = draw.geometry else {
                return None;
            };
            let mesh = &self.mesh_sources[source];
            mesh.material.is_some().then_some(mesh)
        })
    }

    pub(super) fn layers(&self, index: usize) -> RenderLayers {
        self.views
            .get(index)
            .map_or(RenderLayers::default(), |view| view.layers)
    }

    pub(super) fn pick(&self, view: usize, draw: usize) -> Option<PickMesh2d> {
        let Geometry::Mesh { source, .. } = self.for_view(view).get(draw)?.geometry else {
            return None;
        };
        let mesh = &self.mesh_sources[source];
        mesh.pickable.then(|| PickMesh2d {
            entity: mesh.entity,
            geometry: mesh.geometry.clone(),
            affine: mesh.affine,
            layers: mesh.layers,
            palette: mesh.palette.clone(),
        })
    }

    pub(super) fn capture(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        sprites: &SpriteBatches,
        canvas: &mut CanvasViews,
        particles: &[ExtractedEmitter],
    ) {
        self.clear();
        self.particles.extend_from_slice(particles);
        let (meshes, multi_meshes) = Self::extracted(world);
        if meshes.is_empty() && multi_meshes.is_empty() && particles.is_empty() {
            return;
        }
        let camera_layers = world.get_resource::<CameraLayers2d>();
        let hierarchy = &mut self.hierarchy;
        if self.views.len() < frame.views().len() {
            self.views
                .resize_with(frame.views().len(), MeshView::default);
        }
        for (index, view) in frame.views().iter().enumerate() {
            let Some(mapping) = view.mapping_2d() else {
                continue;
            };
            let layers =
                CameraLayers2d::for_view(camera_layers, view, |entity| world.get(entity).copied());
            let queued = &mut self.views[index];
            queued.layers = layers;
            let mut canvas = canvas.view_capture(world, index, view);
            for mesh in meshes.iter().filter(|mesh| layers.intersects(mesh.layers)) {
                let order = mesh_order(mesh);
                if canvas
                    .as_mut()
                    .is_some_and(|canvas| !canvas.candidate(mesh.entity, order))
                {
                    continue;
                }
                let mut affine = mesh.affine;
                if let Some(pose) = self.parallax.world_placement(world, mesh.entity, mapping) {
                    affine.translation = pose.presented;
                }
                let Some(transform) = MeshInstance::project(mapping, affine, mesh) else {
                    continue;
                };
                if let Some(canvas) = &mut canvas {
                    canvas.draw(mesh.entity);
                }
                hierarchy.capture(world, mesh.entity);
                let source = self.mesh_sources.len();
                self.mesh_sources.push(ExtractedMesh2d {
                    affine,
                    ..mesh.clone()
                });
                queued.draws.push(QueuedGeometry {
                    geometry: Geometry::Mesh { source, transform },
                    entity: mesh.entity,
                    order,
                    unlit: mesh.unlit,
                    alpha_mode: mesh.instance.alpha_mode,
                    normal_candidate: !mesh.unlit && !matches!(mesh.normal, NormalMapState::Absent),
                    surface_candidate: mesh.surface.authored,
                    before: DrawPosition(usize::MAX, 0),
                    uniform_offset: None,
                    lighting_offset: None,
                });
            }
            for mesh in multi_meshes
                .iter()
                .filter(|mesh| layers.intersects(mesh.layers))
            {
                let order = PainterOrder {
                    layer: mesh.mesh.layer,
                    z: mesh.global.z() + mesh.mesh.z_order,
                    sort_key: 0,
                    sort_y: 0.0,
                };
                if !order.z.is_finite() {
                    continue;
                }
                if canvas
                    .as_mut()
                    .is_some_and(|canvas| !canvas.candidate(mesh.entity, order))
                {
                    continue;
                }
                let mut affine = mesh.global.affine();
                if let Some(pose) = self.parallax.world_placement(world, mesh.entity, mapping) {
                    affine.translation = pose.presented;
                }
                let Some(uniform) = MultiMeshUniform::project(mesh, affine, mapping) else {
                    continue;
                };
                if let Some(canvas) = &mut canvas {
                    canvas.draw(mesh.entity);
                }
                hierarchy.capture(world, mesh.entity);
                let source = self.multi_mesh_sources.len();
                self.multi_mesh_sources.push(mesh.clone());
                queued.draws.push(QueuedGeometry {
                    geometry: Geometry::MultiMesh { source, uniform },
                    entity: mesh.entity,
                    order,
                    unlit: mesh.unlit,
                    alpha_mode: mesh.mesh.alpha_mode,
                    normal_candidate: !mesh.unlit && !matches!(mesh.normal, NormalMapState::Absent),
                    surface_candidate: mesh.surface.authored,
                    before: DrawPosition(usize::MAX, 0),
                    uniform_offset: None,
                    lighting_offset: None,
                });
            }
            for (source, emitter) in particles
                .iter()
                .enumerate()
                .filter(|(_, emitter)| layers.intersects(emitter.layers) && emitter.image.is_some())
            {
                let order = PainterOrder {
                    layer: emitter.settings.layer,
                    z: emitter.z,
                    sort_key: 0,
                    sort_y: 0.0,
                };
                if canvas
                    .as_mut()
                    .is_some_and(|canvas| !canvas.candidate(emitter.entity, order))
                {
                    continue;
                }
                let presented_origin = if emitter.settings.local_space {
                    self.parallax
                        .world_placement(world, emitter.entity, mapping)
                        .map(|pose| pose.presented)
                } else {
                    None
                };
                let Some(uniform) =
                    ParticleViewUniform::project(emitter, mapping, presented_origin)
                else {
                    continue;
                };
                if let Some(canvas) = &mut canvas {
                    canvas.draw(emitter.entity);
                }
                hierarchy.capture(world, emitter.entity);
                queued.draws.push(QueuedGeometry {
                    geometry: Geometry::Particles { source, uniform },
                    order,
                    entity: emitter.entity,
                    unlit: true,
                    alpha_mode: emitter.settings.alpha_mode,
                    normal_candidate: false,
                    surface_candidate: false,
                    before: DrawPosition(usize::MAX, 0),
                    uniform_offset: None,
                    lighting_offset: None,
                });
            }
            queued.draws.sort_by(|left, right| {
                left.order.compare(&right.order).then_with(|| {
                    hierarchy
                        .order(left.entity)
                        .cmp(hierarchy.order(right.entity))
                })
            });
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
                    |items| painter_order(&items[instance]),
                );
                while let Some(mesh) = meshes.get_mut(*cursor) {
                    let mut compare = mesh.order.compare(&order);
                    if compare.is_eq()
                        && let Some(entity) = entity
                    {
                        hierarchy.capture(world, entity);
                        compare = hierarchy.order(mesh.entity).cmp(hierarchy.order(entity));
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

    pub(super) fn pack_uniforms(
        &mut self,
        bytes: &mut Vec<u8>,
        alignment: usize,
    ) -> Result<(), WgpuRenderError> {
        for draw in self.views.iter_mut().flat_map(|view| &mut view.draws) {
            let uniform = match &draw.geometry {
                Geometry::Mesh { source, .. } => {
                    let mesh = &self.mesh_sources[*source];
                    let Some(material) = mesh.material.as_ref() else {
                        continue;
                    };
                    material.binding().uniform_bytes()
                }
                Geometry::MultiMesh { uniform, .. } => bytemuck::bytes_of(uniform),
                Geometry::Particles { uniform, .. } => bytemuck::bytes_of(uniform),
            };
            let offset = append_uniform(bytes, alignment, uniform)?;
            draw.uniform_offset = Some(u32::try_from(offset).map_err(|_| {
                WgpuRenderError::Capacity("2D geometry uniform offset exceeds WGPU limits")
            })?);
        }
        Ok(())
    }

    pub(super) fn prepare_transforms(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
    ) -> Result<Option<wgpu::Buffer>, WgpuRenderError> {
        self.transforms.clear();
        self.transforms.extend(
            self.views
                .iter()
                .flat_map(|view| &view.draws)
                .filter_map(|draw| match draw.geometry {
                    Geometry::Mesh { transform, .. } => Some(transform),
                    Geometry::MultiMesh { .. } | Geometry::Particles { .. } => None,
                }),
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

    pub(super) fn pack_lighting(
        &mut self,
        index: usize,
        lighting: &ViewLighting,
        query: &ReceiverQuery,
        mut pack: impl FnMut(LightingDraw2d) -> Result<u32, WgpuRenderError>,
    ) -> Result<(), WgpuRenderError> {
        let Some(view) = self.views.get_mut(index) else {
            return Ok(());
        };
        for draw in &mut view.draws {
            if !lighting.forward() && !(lighting.snapshot.is_some() && draw.normal_candidate) {
                continue;
            }
            let surface = match draw.geometry {
                Geometry::Mesh { source, .. } => &self.mesh_sources[source].surface,
                Geometry::MultiMesh { source, .. } => &self.multi_mesh_sources[source].surface,
                Geometry::Particles { .. } => continue,
            };
            let record = query.record(surface, Some(draw.entity), draw.order.z, draw.unlit);
            draw.lighting_offset = Some(pack(record)?);
        }
        Ok(())
    }

    pub(super) fn prepare_draw(
        &self,
        native: &mut NativeScene,
        ctx: &mut RenderPassContext<'_>,
        (index, draw): (usize, &QueuedGeometry),
        (transforms, uniforms, view_offset): (
            Option<&wgpu::Buffer>,
            Option<&wgpu::Buffer>,
            Option<u64>,
        ),
        mesh_instance: &mut u32,
        lighting: &ViewLighting,
    ) -> Result<Draw, WgpuRenderError> {
        match draw.geometry {
            Geometry::Mesh { source, .. } => {
                let transforms =
                    transforms.ok_or(WgpuRenderError::Capacity("missing mesh transforms"))?;
                let draw = native.prepare_mesh(
                    ctx,
                    &self.mesh_sources[source],
                    (transforms, uniforms.zip(draw.uniform_offset), view_offset),
                    *mesh_instance,
                    (index, draw.lighting_offset),
                    lighting,
                )?;
                *mesh_instance += 1;
                Ok(draw)
            }
            Geometry::MultiMesh { source, .. } => {
                let uniform =
                    uniforms
                        .zip(draw.uniform_offset)
                        .ok_or(WgpuRenderError::Capacity(
                            "missing MultiMesh2d view uniforms",
                        ))?;
                native.prepare_multi_mesh(
                    ctx,
                    &self.multi_mesh_sources[source],
                    lighting,
                    uniform,
                    index,
                    draw.lighting_offset,
                )
            }
            Geometry::Particles { source, .. } => {
                let uniform =
                    uniforms
                        .zip(draw.uniform_offset)
                        .ok_or(WgpuRenderError::Capacity(
                            "missing GPU particle view uniforms",
                        ))?;
                native.prepare_particles(ctx, &self.particles[source], lighting, uniform, index)
            }
        }
    }
}

#[derive(Default)]
pub(super) struct HierarchyOrders {
    siblings: SiblingIndices,
    indices: HashMap<Entity, usize>,
    paths: Vec<(u32, Vec<usize>)>,
}

impl HierarchyOrders {
    pub(super) fn clear(&mut self) {
        self.indices.clear();
        self.siblings.clear();
    }

    pub(super) fn capture(&mut self, world: &World, entity: Entity) {
        let index = self.indices.len();
        if let std::collections::hash_map::Entry::Vacant(entry) = self.indices.entry(entity) {
            if index == self.paths.len() {
                self.paths.push((0, Vec::new()));
            }
            let (root, path) = &mut self.paths[index];
            *root = self.siblings.root(world, entity, path);
            entry.insert(index);
        }
    }

    pub(super) fn order(&self, entity: Entity) -> &(u32, Vec<usize>) {
        &self.paths[self.indices[&entity]]
    }
}

fn mesh_order(mesh: &ExtractedMesh2d) -> PainterOrder {
    PainterOrder {
        layer: mesh.instance.layer,
        z: mesh.z,
        sort_key: 0,
        sort_y: 0.0,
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
    world_axes: [f32; 4],
    normal_scale: f32,
    normal_encoding: u32,
}

impl MeshInstance {
    pub(super) const VERTEX_ATTRIBUTES: [wgpu::VertexAttribute; 7] = wgpu::vertex_attr_array![
        3 => Float32x2, 4 => Float32x2, 5 => Float32x2, 6 => Float32x4,
        10 => Float32x4, 11 => Float32, 12 => Uint32
    ];

    fn project(mapping: ViewMapping2d, affine: Affine2, mesh: &ExtractedMesh2d) -> Option<Self> {
        let x = mapping.world_vector_to_clip(affine.matrix2.x_axis);
        let y = mapping.world_vector_to_clip(affine.matrix2.y_axis);
        let origin = mapping.world_to_clip(affine.translation);
        if !x.is_finite() || !y.is_finite() || !origin.is_finite() {
            return None;
        }
        let mut min = mesh.geometry.bounds_min().as_dvec2();
        let mut max = mesh.geometry.bounds_max().as_dvec2();
        if let Some(palette) = &mesh.palette {
            let mut deformed_min = Vec2::splat(f32::INFINITY).as_dvec2();
            let mut deformed_max = -deformed_min;
            let max_abs_pos = min.abs().max(max.abs());
            let mut magnitude = Vec2::ZERO.as_dvec2();
            for &joint in mesh.geometry.required_joints() {
                let pose = palette[usize::from(joint)].as_daffine2();
                let x = pose.matrix2.x_axis;
                let y = pose.matrix2.y_axis;
                magnitude = magnitude.max(
                    x.abs() * max_abs_pos.x + y.abs() * max_abs_pos.y + pose.translation.abs(),
                );
                deformed_min = deformed_min.min(
                    (x * min.x).min(x * max.x) + (y * min.y).min(y * max.y) + pose.translation,
                );
                deformed_max = deformed_max.max(
                    (x * min.x).max(x * max.x) + (y * min.y).max(y * max.y) + pose.translation,
                );
            }
            // Exact positive blends stay in the union. Bound f32 error before cancellation:
            // three weight sums, division, four weighted row accumulations and the affine dot.
            let error = magnitude * (16.0 * f64::from(f32::EPSILON));
            min = deformed_min - error;
            max = deformed_max + error;
        }
        if let Some(Mesh2dMaterialExtension::VertexDisplacement { max_offset }) =
            mesh.material.as_ref().map(|material| material.extension())
        {
            min -= max_offset.as_dvec2();
            max += max_offset.as_dvec2();
        }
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
            world_axes: affine.matrix2.to_cols_array(),
            normal_scale: sanitize_normal_scale(mesh.normal_scale),
            normal_encoding: normal_encoding(&mesh.normal),
        })
    }
}

#[test]
fn skinned_bounds_include_f32_cancellation_before_projection() {
    use crate::mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dVertex, SkinWeight2d};
    use nara_render_core::ViewportRect;
    let viewport = ViewportRect::new(0, 0, 128, 128).unwrap();
    let mapping = ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 4.0, viewport).unwrap();
    let x = 100_000_000.0_f32;
    let scale = 1.0 + f32::EPSILON;
    let translation = -(x + 8.0);
    // Separate f32 multiply/add places the left edge on screen. Exact arithmetic
    // puts the entire triangle to the right of the viewport.
    assert_eq!(x * scale + translation, 0.0);
    assert!(f64::from(x) * f64::from(scale) + f64::from(translation) > 2.0);
    let vertices = [
        Vec2::new(x, -1.0),
        Vec2::new(x + 8.0, 0.0),
        Vec2::new(x, 1.0),
    ]
    .map(|position| Mesh2dVertex {
        position,
        uv: Vec2::ZERO,
        color: [1.0; 4],
    });
    let geometry = Mesh2dAsset::new_skinned(
        vertices.to_vec(),
        vec![0, 1, 2],
        vec![SkinWeight2d::rigid(0); 3],
    )
    .unwrap();
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    let pose =
        Affine2::from_scale_angle_translation(Vec2::new(scale, 1.0), 0.0, Vec2::X * translation);
    let mesh = ExtractedMesh2d {
        entity: Entity::PLACEHOLDER,
        instance: Mesh2d::new(handle),
        material: None,
        capture: None,
        geometry,
        revision: nara_asset::Assets::default().slot_revision(handle),
        image: None,
        affine: Affine2::IDENTITY,
        z: 0.0,
        layers: RenderLayers::DEFAULT,
        unlit: true,
        pickable: false,
        palette: Some(vec![pose].into()),
        normal: NormalMapState::Absent,
        normal_scale: 1.0,
        surface: Default::default(),
    };
    assert!(MeshInstance::project(mapping, mesh.affine, &mesh).is_some());
    assert!(
        MeshInstance::project(mapping, Affine2::from_translation(Vec2::X * 1000.0), &mesh)
            .is_none()
    );
}
