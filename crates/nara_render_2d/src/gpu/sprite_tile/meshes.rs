use bytemuck::{Pod, Zeroable};
use nara_asset::Handle;
use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, World};
use nara_render_core::{
    RenderFramePacket, RenderImage2d, ViewMapping2d,
    gpu::{RenderPassContext, WgpuRenderError},
};

use crate::{
    mesh2d::{
        Mesh2dMaterialExtension,
        extract::{ExtractedMesh2d, ExtractedMeshes2d},
    },
    sprite::{PainterOrder, sanitize_normal_scale},
    sprite_render::{
        NormalMapState, PreparedTexture2d,
        batching::SpriteBatches,
        presentation::PickMesh2d,
        scene::{ExtractedScene2d, source_order},
        subtrees::{ExtractedMultiMesh2d, ExtractedSubtrees},
        surface::LightingDraw2d,
    },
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
pub(super) mod dynamic;
use crate::mesh2d::dynamic::DynamicScene;
pub(super) use buffers::{Indices, MeshBuffers2d, VERTEX_BUFFERS, Vertex};
use nara_render_data::DynamicBlend2d;

#[derive(Clone, Copy)]
enum Geometry {
    Dynamic {
        source: usize,
        blend: DynamicBlend2d,
    },
    Mesh {
        source: usize,
        transform: MeshInstance,
        snapshot: bool,
        streamed: bool,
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
    capture_index: u32,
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
    placed: usize,
}

/// Retains the per-view queues, ordering scratch and packed instance data across targets.
#[derive(Default)]
pub(super) struct GeometryQueue {
    views: Vec<MeshView>,
    mesh_sources: Vec<ExtractedMesh2d>,
    multi_mesh_sources: Vec<ExtractedMultiMesh2d>,
    pub(super) particles: Vec<ExtractedEmitter>,
    transforms: Vec<MeshInstance>,
    dynamic: dynamic::DynamicBatch,
}

impl QueuedGeometry {
    pub(super) fn samples_snapshot(&self) -> bool {
        matches!(self.geometry, Geometry::Mesh { snapshot: true, .. })
    }

    pub(super) fn destination_dependent(&self) -> bool {
        matches!(
            self.geometry,
            Geometry::Dynamic {
                blend: DynamicBlend2d::Multiply | DynamicBlend2d::Screen,
                ..
            }
        )
    }
}
pub(super) struct GeometryBuffers {
    transforms: Option<wgpu::Buffer>,
    dynamic: Option<dynamic::DynamicBuffers>,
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

    pub(super) fn has_frame_images(world: &World) -> bool {
        let (meshes, multi_meshes) = Self::extracted(world);
        meshes
            .iter()
            .flat_map(ExtractedMesh2d::textures)
            .chain(
                world
                    .get_resource::<DynamicScene>()
                    .into_iter()
                    .flat_map(|scene| {
                        scene
                            .draws
                            .iter()
                            .flat_map(|draw| std::iter::once(&draw.texture).chain(draw.mask.iter()))
                    }),
            )
            .chain(multi_meshes.iter().filter_map(|mesh| mesh.texture.as_ref()))
            .any(|texture| texture.target().is_some())
    }

    pub(super) fn read_frame_images(
        &self,
        produced: impl Fn(Handle<RenderImage2d>) -> bool,
        read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) {
        for mesh in &self.mesh_sources {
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
        self.dynamic
            .sources
            .iter()
            .flat_map(|source| {
                source.resources.texture.target().into_iter().chain(
                    source
                        .resources
                        .mask
                        .as_ref()
                        .and_then(PreparedTexture2d::target),
                )
            })
            .for_each(&mut *read);
        self.multi_mesh_sources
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
        self.transforms.clear();
        self.dynamic.clear();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.views.iter().all(|view| view.draws.is_empty())
    }

    pub(super) fn for_view(&self, index: usize) -> &[QueuedGeometry] {
        self.views.get(index).map_or(&[], |view| &view.draws)
    }

    pub(super) fn for_each_view_texture(
        &self,
        frame: &RenderFramePacket,
        mut visit: impl FnMut(
            &nara_render_core::image::PreparedImageResource,
            crate::material::SamplerDescriptor,
            f32,
        ),
    ) {
        use crate::material::SamplerDescriptor;

        for (view, view_draws) in frame.views().iter().zip(&self.views) {
            let vp_w = view.viewport.physical_width as f32 * 0.5;
            let vp_h = view.viewport.physical_height as f32 * 0.5;
            let viewport_px = (vp_w * 2.0).max(vp_h * 2.0).max(1.0);
            for draw in &view_draws.draws {
                match draw.geometry {
                    Geometry::Dynamic { source, .. } => {
                        let draw = &self.dynamic.sources[source].resources;
                        let sampler = SamplerDescriptor::LINEAR_CLAMP;
                        if let Some(image) = draw.texture.resource() {
                            visit(image, sampler, viewport_px);
                        }
                        if let Some(image) =
                            draw.mask.as_ref().and_then(PreparedTexture2d::resource)
                        {
                            visit(image, sampler, viewport_px);
                        }
                        if let NormalMapState::Ready(image) = &draw.normal {
                            visit(image, sampler, viewport_px);
                        }
                        for image in draw
                            .surface
                            .specular_map
                            .iter()
                            .chain(draw.surface.mask_map.iter())
                        {
                            visit(image, sampler, viewport_px);
                        }
                    }
                    Geometry::Mesh {
                        source, transform, ..
                    } => {
                        let mesh = &self.mesh_sources[source];
                        let size = mesh.geometry.bounds_max() - mesh.geometry.bounds_min();
                        let sx =
                            (transform.x[0] * size.x * vp_w).hypot(transform.x[1] * size.x * vp_h);
                        let sy =
                            (transform.y[0] * size.y * vp_w).hypot(transform.y[1] * size.y * vp_h);
                        let raw_px = sx.max(sy);
                        let screen_px = if raw_px.is_finite() && raw_px > 0.0 {
                            raw_px
                        } else {
                            viewport_px
                        };
                        let sampler = SamplerDescriptor::LINEAR_CLAMP;
                        if let Some(image) =
                            mesh.image.as_ref().and_then(PreparedTexture2d::resource)
                        {
                            visit(image, sampler, screen_px);
                        }
                        if let NormalMapState::Ready(normal) = &mesh.normal {
                            visit(normal, sampler, screen_px);
                        }
                        if let Some(capture) = &mesh.capture {
                            for (_, tex) in &capture.textures {
                                if let Some(image) = tex.resource() {
                                    visit(image, sampler, screen_px);
                                }
                            }
                        }
                        if let Some(NormalMapState::Ready(normal)) = &mesh.surface.normal {
                            visit(normal, sampler, screen_px);
                        }
                        if let Some(spec) = &mesh.surface.specular_map {
                            visit(spec, sampler, screen_px);
                        }
                        if let Some(mask) = &mesh.surface.mask_map {
                            visit(mask, sampler, screen_px);
                        }
                    }
                    Geometry::MultiMesh { source, .. } => {
                        let multi = &self.multi_mesh_sources[source];
                        let sampler = SamplerDescriptor::LINEAR_CLAMP;
                        if let Some(image) =
                            multi.texture.as_ref().and_then(PreparedTexture2d::resource)
                        {
                            visit(image, sampler, viewport_px);
                        }
                        if let NormalMapState::Ready(normal) = &multi.normal {
                            visit(normal, sampler, viewport_px);
                        }
                        if let Some(NormalMapState::Ready(normal)) = &multi.surface.normal {
                            visit(normal, sampler, viewport_px);
                        }
                        if let Some(spec) = &multi.surface.specular_map {
                            visit(spec, sampler, viewport_px);
                        }
                        if let Some(mask) = &multi.surface.mask_map {
                            visit(mask, sampler, viewport_px);
                        }
                    }
                    Geometry::Particles { source, .. } => {
                        let emitter = &self.particles[source];
                        if let Some(Some(image)) = &emitter.image {
                            visit(image, SamplerDescriptor::LINEAR_CLAMP, viewport_px);
                        }
                    }
                }
            }
        }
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
        scene: &ExtractedScene2d,
        frame: &RenderFramePacket,
        sprites: &SpriteBatches,
        canvas: &mut CanvasViews,
        device: &super::ParticleDevice,
    ) -> Result<(), WgpuRenderError> {
        self.clear();
        if let Some(prepared) = device.prepared() {
            if let Some(error) = &prepared.error {
                return Err(error.clone());
            }
            self.particles.extend_from_slice(&prepared.emitters);
        }
        let particles = &self.particles;
        let (meshes, multi_meshes) = Self::extracted(world);
        let dynamic = world.get_resource::<DynamicScene>();
        if dynamic.is_none_or(|s| s.meshes.is_empty())
            && meshes.is_empty()
            && multi_meshes.is_empty()
            && particles.is_empty()
        {
            return Ok(());
        }
        let budget = world
            .get_resource::<nara_render_core::gpu::RenderMemoryBudget>()
            .copied()
            .unwrap_or_else(nara_render_core::gpu::RenderMemoryBudget::for_target);
        let source_order = |entity| source_order(scene.source_orders.as_deref(), entity);
        if self.views.len() < frame.views().len() {
            self.views
                .resize_with(frame.views().len(), MeshView::default);
        }
        for (index, view) in frame.views().iter().enumerate() {
            let Some(mapping) = view.mapping_2d() else {
                continue;
            };
            let layers = RenderLayers::from(view.view_layers);
            let parallax = !scene.view(view).disable_parallax;
            let queued = &mut self.views[index];
            let mut canvas = canvas.view_capture(scene, index, view);
            for mesh in meshes.iter().filter(|mesh| layers.intersects(mesh.layers)) {
                let mut affine = mesh.affine;
                let origin = parallax
                    .then(|| scene.placement(mesh.entity, mapping))
                    .flatten();
                if let Some(pose) = origin {
                    affine.translation = pose.presented;
                }
                let Some(order) = mesh
                    .order
                    .for_view(mesh.sort_offset, origin.map(|pose| pose.presented))
                else {
                    continue;
                };
                if canvas
                    .as_mut()
                    .is_some_and(|canvas| !canvas.candidate(mesh.entity, order))
                {
                    continue;
                }
                let Some(transform) = MeshInstance::project(mapping, affine, mesh) else {
                    continue;
                };
                if let Some(canvas) = &mut canvas {
                    canvas.draw(mesh.entity);
                }
                let source = self.mesh_sources.len();
                let mut presented = ExtractedMesh2d {
                    affine,
                    ..mesh.clone()
                };
                let water = world.get::<crate::WaterSurface2d>(mesh.entity);
                if let Some(surface) = water
                    && let Some(material) = &mut presented.material
                    && material.is_water()
                {
                    surface
                        .project(material, mapping, affine)
                        .map_err(|e| WgpuRenderError::Validation(e.to_string()))?;
                }
                self.mesh_sources.push(presented);
                let capture_index = u32::try_from(queued.draws.len()).unwrap_or(u32::MAX);
                queued.draws.push(QueuedGeometry {
                    geometry: Geometry::Mesh {
                        source,
                        transform,
                        snapshot: false,
                        streamed: water.is_some(),
                    },
                    entity: mesh.entity,
                    order,
                    capture_index,
                    unlit: mesh.unlit,
                    alpha_mode: mesh.instance.alpha_mode,
                    normal_candidate: !mesh.unlit && !matches!(mesh.normal, NormalMapState::Absent),
                    surface_candidate: mesh.surface.authored,
                    before: DrawPosition(usize::MAX, 0),
                    uniform_offset: None,
                    lighting_offset: None,
                });
            }
            if let Some(scene_draws) = dynamic {
                for (id, mesh) in scene_draws
                    .meshes
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| layers.intersects(m.layers))
                {
                    let mut affine = mesh.affine;
                    let origin = parallax
                        .then(|| scene.placement(mesh.entity, mapping))
                        .flatten();
                    if let Some(pose) = origin {
                        affine.translation = pose.presented;
                    }
                    let Some(order) = mesh
                        .order
                        .for_view(mesh.sort_offset, origin.map(|p| p.presented))
                    else {
                        continue;
                    };
                    if canvas
                        .as_mut()
                        .is_some_and(|c| !c.candidate(mesh.entity, order))
                    {
                        continue;
                    }
                    let Some(bounds) = mesh.geometry.bounds else {
                        continue;
                    };
                    if !visible(
                        mapping.world_vector_to_clip(affine.matrix2.x_axis),
                        mapping.world_vector_to_clip(affine.matrix2.y_axis),
                        mapping.world_to_clip(affine.translation),
                        bounds.min.as_dvec2().to_array(),
                        bounds.max.as_dvec2().to_array(),
                    ) {
                        continue;
                    }
                    let base = self
                        .dynamic
                        .stage(id, &mesh.geometry, mesh.draws.len(), &budget)?;
                    queued
                        .draws
                        .try_reserve(mesh.draws.len())
                        .map_err(|_| WgpuRenderError::Capacity("dynamic 2D draw queue"))?;
                    if let Some(canvas) = &mut canvas {
                        canvas.draw(mesh.entity);
                    }
                    // Append in ordinal order. The final tie-breaker is the capture index,
                    // including when two draws use different textures or blend operations.
                    for resources in &scene_draws.draws[mesh.draws.clone()] {
                        let source =
                            self.dynamic
                                .push(base, &mesh.geometry, resources, mapping, affine);
                        let blend = mesh.geometry.draws[resources.ordinal].blend;
                        queued.draws.push(QueuedGeometry {
                            geometry: Geometry::Dynamic { source, blend },
                            entity: mesh.entity,
                            order,
                            capture_index: queued.draws.len() as u32,
                            unlit: resources.unlit,
                            alpha_mode: dynamic::alpha(blend),
                            normal_candidate: !resources.unlit
                                && !matches!(resources.normal, NormalMapState::Absent),
                            surface_candidate: resources.surface.authored,
                            before: DrawPosition(usize::MAX, 0),
                            uniform_offset: None,
                            lighting_offset: None,
                        });
                    }
                }
            }
            for mesh in multi_meshes
                .iter()
                .filter(|mesh| layers.intersects(mesh.layers))
            {
                let mut affine = mesh.affine;
                let origin = parallax
                    .then(|| scene.placement(mesh.entity, mapping))
                    .flatten();
                if let Some(pose) = origin {
                    affine.translation = pose.presented;
                }
                let Some(order) = mesh
                    .order
                    .for_view(mesh.sort_offset, origin.map(|pose| pose.presented))
                else {
                    continue;
                };
                if canvas
                    .as_mut()
                    .is_some_and(|canvas| !canvas.candidate(mesh.entity, order))
                {
                    continue;
                }
                let Some(uniform) = MultiMeshUniform::project(mesh, affine, mapping) else {
                    continue;
                };
                if let Some(canvas) = &mut canvas {
                    canvas.draw(mesh.entity);
                }
                let source = self.multi_mesh_sources.len();
                self.multi_mesh_sources.push(mesh.clone());
                let capture_index = u32::try_from(queued.draws.len()).unwrap_or(u32::MAX);
                queued.draws.push(QueuedGeometry {
                    geometry: Geometry::MultiMesh { source, uniform },
                    entity: mesh.entity,
                    order,
                    capture_index,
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
                let presented_origin = if parallax && emitter.settings.local_space {
                    scene
                        .placement(emitter.entity, mapping)
                        .map(|pose| pose.presented)
                } else {
                    None
                };
                let Some(order) = emitter
                    .order
                    .for_view(emitter.sort_offset, presented_origin)
                else {
                    continue;
                };
                if canvas
                    .as_mut()
                    .is_some_and(|canvas| !canvas.candidate(emitter.entity, order))
                {
                    continue;
                }
                let Some(uniform) =
                    ParticleViewUniform::project(emitter, mapping, presented_origin)
                else {
                    continue;
                };
                if let Some(canvas) = &mut canvas {
                    canvas.draw(emitter.entity);
                }
                let capture_index = u32::try_from(queued.draws.len()).unwrap_or(u32::MAX);
                queued.draws.push(QueuedGeometry {
                    geometry: Geometry::Particles { source, uniform },
                    order,
                    entity: emitter.entity,
                    capture_index,
                    unlit: true,
                    alpha_mode: emitter.settings.alpha_mode,
                    normal_candidate: false,
                    surface_candidate: false,
                    before: DrawPosition(usize::MAX, 0),
                    uniform_offset: None,
                    lighting_offset: None,
                });
            }
            // Only now are the outermost group anchors final, including offscreen children.
            // Drop the replaced image before dependency discovery and mip admission.
            queued.draws.retain_mut(|draw| {
                let Geometry::Mesh {
                    source, snapshot, ..
                } = &mut draw.geometry
                else {
                    return true;
                };
                let mesh = &mut self.mesh_sources[*source];
                *snapshot = canvas
                    .as_ref()
                    .is_some_and(|c| c.samples_snapshot(draw.entity, draw.order));
                if *snapshot {
                    mesh.image = None;
                }
                *snapshot || mesh.instance.texture.is_none() || mesh.image.is_some()
            });
            queued.draws.sort_unstable_by(|left, right| {
                left.order
                    .compare(&right.order)
                    .then_with(|| source_order(left.entity).cmp(&source_order(right.entity)))
                    .then_with(|| left.capture_index.cmp(&right.capture_index))
            });
        }
        if self.is_empty() {
            return Ok(());
        }
        let owners = sprites.owners.as_deref();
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
            let orders = sprites.painter_orders.get(range);
            let fallback = batch.painter_order();
            for instance in 0..count {
                let order = orders.map_or(fallback, |orders| orders[instance]);
                let entity = entities.map(|entities| entities[instance]);
                while let Some(mesh) = meshes.get_mut(*cursor) {
                    let mut compare = mesh.order.compare(&order);
                    if compare.is_eq()
                        && let Some(entity) = entity
                    {
                        compare = source_order(mesh.entity).cmp(&source_order(entity));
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
        Ok(())
    }

    pub(super) fn pack_uniforms(
        &mut self,
        bytes: &mut Vec<u8>,
        alignment: usize,
    ) -> Result<(), WgpuRenderError> {
        for draw in self.views.iter_mut().flat_map(|view| &mut view.draws) {
            let uniform = match &draw.geometry {
                Geometry::Dynamic { .. } => continue,
                Geometry::Mesh { source, .. } => {
                    let mesh = &self.mesh_sources[*source];
                    let Some(material) = mesh.material.as_ref() else {
                        continue;
                    };
                    material.gpu_uniform()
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
    ) -> Result<GeometryBuffers, WgpuRenderError> {
        self.transforms.clear();
        self.transforms.extend(
            self.views
                .iter()
                .flat_map(|view| &view.draws)
                .filter_map(|draw| match draw.geometry {
                    Geometry::Mesh { transform, .. } => Some(transform),
                    Geometry::Dynamic { .. }
                    | Geometry::MultiMesh { .. }
                    | Geometry::Particles { .. } => None,
                }),
        );
        let transforms = (!self.transforms.is_empty())
            .then(|| {
                ctx.upload_buffer(
                    "nara_mesh2d_instances",
                    wgpu::BufferUsages::VERTEX,
                    bytemuck::cast_slice(&self.transforms),
                )
            })
            .transpose()?;
        Ok(GeometryBuffers {
            transforms,
            dynamic: self.dynamic.upload(ctx)?,
        })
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
                Geometry::Dynamic { source, .. } => &self.dynamic.sources[source].resources.surface,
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
        (buffers, uniforms, view_offset): (
            &GeometryBuffers,
            Option<&super::pipeline::UniformBuffer>,
            Option<u64>,
        ),
        mesh_instance: &mut u32,
        lighting: &ViewLighting,
    ) -> Result<Draw, WgpuRenderError> {
        match draw.geometry {
            Geometry::Dynamic { source, blend } => self.dynamic.prepare(
                native,
                ctx,
                buffers.dynamic.as_ref(),
                (source, blend),
                (index, draw),
                lighting,
            ),
            Geometry::Mesh { source, .. } => {
                let transforms = buffers
                    .transforms
                    .as_ref()
                    .ok_or(WgpuRenderError::Capacity("missing mesh transforms"))?;
                let draw = native.prepare_mesh(
                    ctx,
                    &self.mesh_sources[source],
                    (transforms, uniforms.zip(draw.uniform_offset), view_offset),
                    *mesh_instance,
                    (index, draw),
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
        if !visible(x, y, origin, min.to_array(), max.to_array()) {
            return None;
        }
        Some(Self {
            x: x.to_array(),
            y: y.to_array(),
            origin: origin.to_array(),
            tint: mesh.instance.tint_channels(),
            world_axes: affine.matrix2.to_cols_array(),
            normal_scale: sanitize_normal_scale(mesh.normal_scale),
            normal_encoding: normal_encoding(&mesh.normal),
        })
    }
}

fn visible(x: Vec2, y: Vec2, origin: Vec2, min: [f64; 2], max: [f64; 2]) -> bool {
    let x = x.as_dvec2();
    let y = y.as_dvec2();
    let origin = origin.as_dvec2();
    let x0 = x * min[0];
    let x1 = x * max[0];
    let y0 = y * min[1];
    let y1 = y * max[1];
    let low = origin + x0.min(x1) + y0.min(y1);
    let high = origin + x0.max(x1) + y0.max(y1);
    let margin =
        (origin.abs() + x0.abs().max(x1.abs()) + y0.abs().max(y1.abs()) + Vec2::ONE.as_dvec2())
            * (8.0 * f64::from(f32::EPSILON));
    (low.cmple(Vec2::ONE.as_dvec2() + margin) & high.cmpge(-Vec2::ONE.as_dvec2() - margin)).all()
}
#[cfg(test)]
#[path = "../../../tests/unit/gpu/sprite_tile/mesh_bounds.rs"]
mod bounds_tests;
