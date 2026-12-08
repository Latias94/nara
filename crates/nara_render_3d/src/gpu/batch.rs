use std::{cell::OnceCell, collections::HashMap, ops::Range, sync::Arc};

use nara_asset::Handle;
use nara_ecs::Entity;
use nara_render_core::{
    RenderFramePacket, RenderImage2d, RenderTarget, RenderViewId, gpu::WgpuRenderError,
};

use nara_render_data::RenderLayers;
use nara_scene::spatial::Frustum;

use crate::{CameraShading3d, Material3d};

use super::{
    gpu_driven::CullLimits,
    local_shadows::LocalShadows,
    material::Alpha,
    mesh::index_ranges,
    mesh_pool::MeshPool,
    pipeline::FrameMaterial,
    scene::{Camera, Scene},
    shadows::{Cascades, casts_shadow},
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum DrawLayer {
    Opaque,
    SceneColorOpaque,
    Transparent,
}

impl DrawLayer {
    pub(super) fn new(alpha: Alpha, scene_color: bool, wireframe: bool) -> Self {
        match alpha {
            Alpha::Blend => Self::Transparent,
            _ if scene_color && !wireframe => Self::SceneColorOpaque,
            _ => Self::Opaque,
        }
    }
}

pub(super) struct CullAdmission<'a> {
    pub(super) limits: CullLimits,
    pub(super) pool: &'a mut MeshPool,
    pub(super) frame: u64,
}

#[derive(Default)]
pub(super) struct ViewDraws {
    views: HashMap<RenderViewId, usize>,
    batches: Vec<ViewBatches>,
    scratch: BatchScratch,
    pub(super) instances: Vec<u32>,
    capacity_error: Option<&'static str>,
    shared_atlas: OnceCell<Option<RenderViewId>>,
}

impl ViewDraws {
    pub(super) fn prepare(
        &mut self,
        scene: &Scene,
        frame: &RenderFramePacket,
        culling: Option<CullAdmission<'_>>,
    ) {
        self.views.clear();
        self.shared_atlas.take();
        self.instances.clear();
        self.capacity_error = self.capture(scene, frame, culling).err();
    }

    fn capture(
        &mut self,
        scene: &Scene,
        frame: &RenderFramePacket,
        mut culling: Option<CullAdmission<'_>>,
    ) -> Result<(), &'static str> {
        if let Some(error) = scene.instances.capacity_error {
            return Err(error);
        }
        for (index, view) in frame.views().iter().enumerate() {
            let Some(camera) = view.mapping_3d().and_then(Camera::new) else {
                continue;
            };
            let Some(frustum) = Frustum::from_clip_matrix(camera.mapping.world_to_clip_matrix())
            else {
                continue;
            };
            let slot = self.views.len();
            let settings = scene.views.get(&view.id);
            let shading = settings.map_or(CameraShading3d::Lit, |view| view.shading);
            let layers = settings.map_or(RenderLayers::DEFAULT, |view| view.layers);
            if self.batches.len() == slot {
                self.batches
                    .try_reserve(1)
                    .map_err(|_| "3D view draw lists")?;
                self.batches.push(ViewBatches {
                    camera,
                    frustum,
                    shading,
                    layers,
                    batches: Vec::new(),
                    outlines: Vec::new(),
                    scene_color_opaque: 0,
                    transparent: 0,
                    indirect_arguments: 0,
                    uses_scene_color: false,
                    has_pbr: false,
                    has_visible_pbr: false,
                    has_unlit: false,
                    cascades: OnceCell::new(),
                    local_shadows: OnceCell::new(),
                    shadow_casters: false,
                    has_decal_exclusions: false,
                });
            }
            let batches = &mut self.batches[slot];
            batches.camera = camera;
            batches.frustum = frustum;
            batches.shading = shading;
            batches.layers = layers;
            batches.cascades.take();
            batches.local_shadows.take();
            (batches.shadow_casters, batches.has_decal_exclusions) = self.scratch.append_view(
                scene,
                (
                    frame.target().logical_id(),
                    view.id,
                    camera,
                    frustum,
                    layers,
                    culling.as_mut(),
                ),
                shading == CameraShading3d::Wireframe,
                &mut self.instances,
                &mut batches.batches,
            )?;
            batches.outlines.clear();
            if scene.has_outlines && index >= scene.first_outline_view {
                outline_batches(
                    scene,
                    &frustum,
                    &batches.batches,
                    &self.instances,
                    &mut batches.outlines,
                )?;
            }
            batches.partition_layers(scene);
            batches.uses_scene_color = false;
            batches.has_pbr = false;
            batches.has_unlit = false;
            batches.has_visible_pbr = false;
            for &(index, _, _, _, in_frustum) in &self.scratch.visible {
                let route = scene.instances.draws[index].route;
                batches.uses_scene_color |= route.scene_color;
                batches.has_unlit |= route.unlit;
                batches.has_pbr |= route.pbr;
                batches.has_visible_pbr |= route.pbr && in_frustum;
            }
            self.views
                .try_reserve(1)
                .map_err(|_| "3D view draw lists")?;
            self.views.insert(view.id, slot);
        }
        Ok(())
    }

    /// Regroups the captured visible draws. Their layers and graph inputs come from planning.
    pub(super) fn select_materials(
        &mut self,
        scene: &Scene,
        select: impl Fn(Entity, &Material3d) -> FrameMaterial,
    ) {
        if self.capacity_error.is_none() {
            self.capacity_error = self.rebatch_materials(scene, select).err();
        }
    }

    fn rebatch_materials(
        &mut self,
        scene: &Scene,
        select: impl Fn(Entity, &Material3d) -> FrameMaterial,
    ) -> Result<(), &'static str> {
        for view in &mut self.batches[..self.views.len()] {
            let Some((first, last)) = view.batches.first().zip(view.batches.last()) else {
                continue;
            };
            let start = first.instances.start;
            let indices = &self.instances[start as usize..last.instances.end as usize];
            if !indices.iter().any(|&index| {
                let draw = &scene.instances.draws[index as usize];
                scene
                    .instances
                    .materials
                    .get(draw.material)
                    .custom
                    .as_ref()
                    .is_some_and(|material| {
                        select(draw.entity, material)
                            != FrameMaterial::Custom(material.material_gen())
                    })
            }) {
                continue;
            }
            let wireframe = view.shading == CameraShading3d::Wireframe;
            self.scratch.visible.clear();
            self.scratch
                .visible
                .try_reserve(indices.len())
                .map_err(|_| "3D visible draws")?;
            for batch in &view.batches {
                let slots =
                    &self.instances[batch.instances.start as usize..batch.instances.end as usize];
                self.scratch.visible.extend(slots.iter().map(|&index| {
                    let index = index as usize;
                    let draw = &scene.instances.draws[index];
                    let material = scene.instances.materials.get(draw.material);
                    let layer = DrawLayer::new(material.alpha, draw.route.scene_color, wireframe);
                    (
                        index,
                        layer,
                        view.camera.distance(draw.center),
                        batch.indirect.is_some(),
                        draw.bounds
                            .is_none_or(|bounds| view.frustum.intersects_aabb(bounds)),
                    )
                }));
            }
            self.scratch.append_visible(
                scene,
                &select,
                start,
                &mut self.instances,
                &mut view.batches,
            )?;
            if !view.outlines.is_empty() {
                view.outlines.clear();
                outline_batches(
                    scene,
                    &view.frustum,
                    &view.batches,
                    &self.instances,
                    &mut view.outlines,
                )?;
            }
            view.partition_layers(scene);
        }
        Ok(())
    }

    pub(super) fn view(&self, id: RenderViewId) -> Result<&ViewBatches, WgpuRenderError> {
        if let Some(error) = self.capacity_error {
            return Err(WgpuRenderError::Capacity(error));
        }
        self.views
            .get(&id)
            .map(|&slot| &self.batches[slot])
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D pass requires a valid 3D projection and frustum",
            ))
    }

    pub(super) fn needs_lighting(&self) -> bool {
        self.views
            .values()
            .any(|&slot| self.batches[slot].needs_lighting())
    }

    pub(super) fn uses_scene_color(&self) -> bool {
        self.views
            .values()
            .any(|&slot| self.batches[slot].uses_scene_color)
    }

    /// Views can reuse the atlas when both their casters and admitted lights match.
    pub(super) fn shared_atlas_owner(
        &self,
        scene: &Scene,
        max_dimension: u32,
    ) -> Option<RenderViewId> {
        *self.shared_atlas.get_or_init(|| {
            let mut plans = scene.view_order.iter().filter_map(|&id| {
                let view = self.view(id).ok()?;
                let plan = view.local_shadows(scene, id, max_dimension)?;
                Some((id, view.layers, &plan.light_tiles))
            });
            let (first, layers, lights) = plans.next()?;
            plans
                .all(|(_, other_layers, other_lights)| {
                    layers == other_layers && lights == other_lights
                })
                .then_some(first)
        })
    }
}

pub(super) struct ViewBatches {
    pub(super) camera: Camera,
    pub(super) frustum: Frustum,
    pub(super) shading: CameraShading3d,
    pub(super) layers: RenderLayers,
    pub(super) has_decal_exclusions: bool,
    pub(super) uses_scene_color: bool,
    pub(super) has_pbr: bool,
    has_visible_pbr: bool,
    pub(super) has_unlit: bool,
    batches: Vec<DrawBatch>,
    pub(super) outlines: Vec<DrawBatch>,
    scene_color_opaque: usize,
    transparent: usize,
    pub(super) indirect_arguments: u32,
    cascades: OnceCell<Option<Cascades>>,
    local_shadows: OnceCell<Option<LocalShadows>>,
    shadow_casters: bool,
}

impl ViewBatches {
    fn partition_layers(&mut self, scene: &Scene) {
        self.scene_color_opaque = self
            .batches
            .partition_point(|batch| batch.layer == DrawLayer::Opaque);
        self.transparent = self
            .batches
            .partition_point(|batch| batch.layer != DrawLayer::Transparent);
        self.indirect_arguments = 0;
        let mut instances = 0;
        for batch in &mut self.batches[..self.scene_color_opaque] {
            if let Some(indirect) = &mut batch.indirect {
                *indirect = IndirectBatch {
                    argument: self.indirect_arguments,
                    instance_base: instances,
                };
                let mesh = &scene.instances.draws[batch.draw].mesh.0;
                self.indirect_arguments += index_ranges(mesh).count() as u32;
                instances += batch.instances.end - batch.instances.start;
            }
        }
    }

    pub(super) fn direct_draws(&self, scene: &Scene) -> usize {
        self.batches
            .iter()
            .filter(|batch| batch.indirect.is_none())
            .map(|batch| {
                let mesh = &scene.instances.draws[batch.draw].mesh.0;
                if mesh.indices().is_empty() {
                    0
                } else if self.shading == CameraShading3d::Wireframe
                    && mesh.topology() == nara_asset::model::MeshTopology::TriangleList
                {
                    1
                } else {
                    index_ranges(mesh).count()
                }
            })
            .sum()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    pub(super) fn needs_lighting(&self) -> bool {
        self.shading == CameraShading3d::Lit && self.has_visible_pbr
    }

    pub(super) fn has_decal_receivers(&self, after_opaque: bool) -> bool {
        self.shading == CameraShading3d::Lit && (!self.opaque().is_empty() || after_opaque)
    }

    #[cfg(feature = "interaction")]
    pub(super) fn mesh_slots<'a>(
        &'a self,
        instances: &'a [u32],
    ) -> impl Iterator<Item = usize> + 'a {
        self.batches.iter().flat_map(|batch| {
            instances[batch.instances.start as usize..batch.instances.end as usize]
                .iter()
                .map(|&index| index as usize)
        })
    }

    pub(super) fn opaque(&self) -> &[DrawBatch] {
        &self.batches[..self.scene_color_opaque]
    }

    pub(super) fn scene_color_opaque(&self) -> &[DrawBatch] {
        &self.batches[self.scene_color_opaque..self.transparent]
    }

    pub(super) fn all(&self) -> &[DrawBatch] {
        &self.batches
    }

    pub(super) fn transparent(&self) -> &[DrawBatch] {
        &self.batches[self.transparent..]
    }

    pub(super) fn cascades(&self, scene: &Scene, resolution: u32) -> Option<&Cascades> {
        self.cascades_for(scene, resolution, false)
    }

    pub(super) fn cascades_for(
        &self,
        scene: &Scene,
        resolution: u32,
        include_unlit_consumers: bool,
    ) -> Option<&Cascades> {
        if (!self.needs_lighting() && !include_unlit_consumers) || !self.shadow_casters {
            return None;
        }
        self.cascades
            .get_or_init(|| Cascades::new(scene, self.camera, self.layers, resolution))
            .as_ref()
    }

    pub(super) fn local_shadows(
        &self,
        scene: &Scene,
        id: RenderViewId,
        max_dimension: u32,
    ) -> Option<&LocalShadows> {
        if !self.needs_lighting() || !self.shadow_casters {
            return None;
        }
        self.local_shadows
            .get_or_init(|| {
                LocalShadows::new(
                    scene.lighting(self.layers),
                    self.camera.position(scene.views.get(&id)),
                    scene.shadow_config,
                    max_dimension,
                )
            })
            .as_ref()
    }
}

pub(super) struct DrawBatch {
    pub(super) draw: usize,
    pub(super) instances: Range<u32>,
    /// Offsets of this batch’s submesh commands and compacted instance stream.
    pub(super) indirect: Option<IndirectBatch>,
    layer: DrawLayer,
}

#[derive(Clone, Copy, Default)]
pub(super) struct IndirectBatch {
    pub(super) argument: u32,
    pub(super) instance_base: u32,
}

fn outline_batches(
    scene: &Scene,
    frustum: &Frustum,
    batches: &[DrawBatch],
    instances: &[u32],
    outlines: &mut Vec<DrawBatch>,
) -> Result<(), &'static str> {
    for batch in batches {
        let mut start = batch.instances.start;
        let indices = &instances[start as usize..batch.instances.end as usize];
        let outlined = |index: u32| {
            let draw = &scene.instances.draws[index as usize];
            scene.outline(index as usize).filter(|_| {
                draw.bounds
                    .is_none_or(|bounds| frustum.intersects_aabb(bounds))
            })
        };
        for run in indices.chunk_by(|&first, &second| outlined(first) == outlined(second)) {
            let end = start + run.len() as u32;
            if outlined(run[0]).is_some() {
                outlines.try_reserve(1).map_err(|_| "3D outline batches")?;
                outlines.push(DrawBatch {
                    draw: run[0] as usize,
                    instances: start..end,
                    indirect: None,
                    layer: batch.layer,
                });
            }
            start = end;
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq, Hash)]
struct BatchKey {
    mesh: usize,
    surface: (Option<usize>, Option<Handle<RenderImage2d>>),
    material: FrameMaterial,
    layer: DrawLayer,
    double_sided: bool,
    reflected: bool,
    dithered: bool,
    indirect: bool,
}

#[derive(Default)]
struct BatchScratch {
    visible: Vec<(usize, DrawLayer, f32, bool, bool)>,
    groups: HashMap<BatchKey, usize>,
    members: Vec<(usize, u32)>,
}

impl BatchScratch {
    fn append_view(
        &mut self,
        scene: &Scene,
        (target, view, camera, frustum, layers, culling): (
            RenderTarget,
            RenderViewId,
            Camera,
            Frustum,
            RenderLayers,
            Option<&mut CullAdmission<'_>>,
        ),
        wireframe: bool,
        draw_indices: &mut Vec<u32>,
        batches: &mut Vec<DrawBatch>,
    ) -> Result<(bool, bool), &'static str> {
        self.visible.clear();
        let mut shadow_casters = false;
        let mut decal_exclusions = false;
        let mut culling = culling;
        let mut remaining = culling
            .as_ref()
            .map_or(0, |admission| admission.limits.arguments);
        for (index, draw) in scene.instances.draws.iter().enumerate() {
            if !layers.intersects(draw.layers) {
                continue;
            }
            shadow_casters |= !shadow_casters && casts_shadow(scene, draw);
            if !scene.instances.shows(target, view, draw) {
                continue;
            }
            let material = scene.instances.materials.get(draw.material);
            let layer = DrawLayer::new(material.alpha, draw.route.scene_color, wireframe);
            let mesh = &draw.mesh.0;
            let indirect = remaining != 0
                && !wireframe
                && layer == DrawLayer::Opaque
                && material.custom.is_none()
                // Frame-image reads must be proven visible while planning target dependencies.
                && material.images.render_image.is_none()
                && draw.bounds.is_some()
                && index_ranges(mesh).count() <= remaining;
            let indirect = if indirect && let Some(admission) = &mut culling {
                admission
                    .pool
                    .admit(&draw.mesh, admission.limits.pool, admission.frame)?
            } else {
                false
            };
            let in_frustum = draw
                .bounds
                .is_none_or(|bounds| frustum.intersects_aabb(bounds));
            if indirect {
                remaining -= index_ranges(mesh).count();
            } else if !in_frustum {
                continue;
            }
            self.visible
                .try_reserve(1)
                .map_err(|_| "3D visible draws")?;
            decal_exclusions |= in_frustum && layer == DrawLayer::Opaque && draw.no_decal_receiver;
            self.visible.push((
                index,
                layer,
                camera.distance(draw.center),
                indirect,
                in_frustum,
            ));
        }
        let start = u32::try_from(draw_indices.len()).map_err(|_| "3D draw instances")?;
        self.append_visible(
            scene,
            |_, material| FrameMaterial::Custom(material.material_gen()),
            start,
            draw_indices,
            batches,
        )?;
        Ok((shadow_casters, decal_exclusions))
    }

    fn append_visible(
        &mut self,
        scene: &Scene,
        select: impl Fn(Entity, &Material3d) -> FrameMaterial,
        start: u32,
        draw_indices: &mut Vec<u32>,
        batches: &mut Vec<DrawBatch>,
    ) -> Result<(), &'static str> {
        self.visible.sort_unstable_by(
            |&(first, first_layer, first_distance, _, first_visible),
             &(second, second_layer, second_distance, _, second_visible)| {
                first_layer
                    .cmp(&second_layer)
                    .then_with(|| second_visible.cmp(&first_visible))
                    .then_with(|| {
                        if first_layer == DrawLayer::Transparent {
                            second_distance.total_cmp(&first_distance)
                        } else {
                            first_distance.total_cmp(&second_distance)
                        }
                    })
                    .then_with(|| {
                        scene.instances.draws[first]
                            .order
                            .cmp(&scene.instances.draws[second].order)
                    })
            },
        );
        append_batches(
            self.visible.iter().map(|&(index, layer, _, indirect, _)| {
                let draw = &scene.instances.draws[index];
                let material = scene.instances.materials.get(draw.material);
                let key = (layer != DrawLayer::Transparent
                    && draw.mesh.0.attributes().skin.is_none())
                .then(|| BatchKey {
                    mesh: Arc::as_ptr(&draw.mesh.0) as usize,
                    surface: material.surface_binding(),
                    material: material
                        .custom
                        .as_ref()
                        .map_or(FrameMaterial::Stock, |custom| select(draw.entity, custom)),
                    layer,
                    double_sided: draw.double_sided,
                    reflected: draw.reflected,
                    dithered: draw.dithered,
                    indirect,
                });
                (index, layer, key)
            }),
            start,
            draw_indices,
            batches,
            &mut self.groups,
            &mut self.members,
        )
    }
}

fn append_batches(
    visible: impl ExactSizeIterator<Item = (usize, DrawLayer, Option<BatchKey>)>,
    start: u32,
    draw_indices: &mut Vec<u32>,
    batches: &mut Vec<DrawBatch>,
    groups: &mut HashMap<BatchKey, usize>,
    members: &mut Vec<(usize, u32)>,
) -> Result<(), &'static str> {
    const CAPACITY: &str = "3D draw instances";
    let count = u32::try_from(visible.len()).map_err(|_| CAPACITY)?;
    let end = start.checked_add(count).ok_or(CAPACITY)?;
    groups.clear();
    batches.clear();
    members.clear();
    members.try_reserve(count as usize).map_err(|_| CAPACITY)?;
    if end as usize > draw_indices.len() {
        draw_indices
            .try_reserve(end as usize - draw_indices.len())
            .map_err(|_| CAPACITY)?;
        draw_indices.resize(end as usize, 0);
    }
    for (draw, layer, key) in visible {
        let indirect = key.as_ref().is_some_and(|key| key.indirect);
        let next = batches.len();
        let index = if let Some(key) = key {
            groups.try_reserve(1).map_err(|_| CAPACITY)?;
            *groups.entry(key).or_insert(next)
        } else {
            next
        };
        if index == next {
            batches.try_reserve(1).map_err(|_| CAPACITY)?;
            batches.push(DrawBatch {
                draw,
                instances: 0..0,
                indirect: indirect.then(IndirectBatch::default),
                layer,
            });
        }
        batches[index].instances.end += 1;
        members.push((index, u32::try_from(draw).map_err(|_| CAPACITY)?));
    }

    let mut cursor = start;
    for batch in batches.iter_mut() {
        let count = batch.instances.end;
        batch.instances = cursor..cursor;
        cursor += count;
    }
    for &(index, draw) in members.iter() {
        let cursor = &mut batches[index].instances.end;
        draw_indices[*cursor as usize] = draw;
        *cursor += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use nara_core::{Color, Mat4, Vec2, Vec3};
    use nara_ecs::World;
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
    };
    use nara_scene::spatial::{GlobalTransform3d, Transform3d};

    use crate::{Camera3d, Mesh3d, NotShadowCaster, Projection3d, ShadowConfig3d, geometry};

    use super::*;

    #[test]
    fn static_groups_batch_across_gaps_and_other_draws_keep_their_order() {
        let mut indices = vec![42];
        let mut batches = Vec::new();
        let mut scratch = BatchScratch::default();
        let key = |mesh| {
            Some(BatchKey {
                mesh,
                surface: (None, None),
                material: FrameMaterial::Stock,
                layer: DrawLayer::Opaque,
                double_sided: false,
                reflected: false,
                dithered: false,
                indirect: false,
            })
        };
        let mut allocation = None;
        for _ in 0..3 {
            indices.truncate(1);
            append_batches(
                [(7, key(1)), (9, key(2)), (3, key(1)), (6, None), (4, None)]
                    .into_iter()
                    .map(|(draw, key)| (draw, DrawLayer::Opaque, key)),
                1,
                &mut indices,
                &mut batches,
                &mut scratch.groups,
                &mut scratch.members,
            )
            .unwrap();
            let pointers = (batches.as_ptr(), scratch.members.as_ptr(), indices.as_ptr());
            assert_eq!(*allocation.get_or_insert(pointers), pointers);
            assert_eq!(indices, [42, 7, 3, 9, 6, 4]);
            let commands: Vec<_> = batches
                .iter()
                .map(|batch| (batch.draw, batch.instances.clone()))
                .collect();
            assert_eq!(commands, [(7, 1..3), (9, 3..4), (6, 4..5), (4, 5..6)]);
        }
    }

    #[test]
    fn steady_state_does_not_rebatch_for_a_frustum_culled_custom_material() {
        let mut world = World::new();
        let mesh = geometry::quad(Vec2::ONE).unwrap();
        let material = Material3d::from_wgsl(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
        )
        .unwrap();
        let visible = world
            .spawn((Mesh3d(Arc::clone(&mesh)), material.clone()))
            .id();
        world.spawn((
            Mesh3d(mesh),
            material,
            GlobalTransform3d::from_transform(Transform3d::from_translation(Vec3::X * 50.0)),
        ));
        let camera = world.spawn(Camera3d::default()).id();
        let extent = Extent2d::new(16, 16).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let mapping = Projection3d::Orthographic {
            viewport_height: 2.0,
            near: 0.1,
            far: 20.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
        .unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: mapping.into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let frame = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            image,
        )
        .unwrap()
        .unwrap();
        let mut scene = Scene::default();
        scene.capture(&world, &frame, false, &crate::gpu::LodViews::default());
        assert_eq!(scene.instances.draws.len(), 2);
        let mut draws = ViewDraws::default();
        for _ in 0..2 {
            draws.prepare(&scene, &frame, None);
            assert_eq!(draws.instances.len(), 1);
            let selections = Cell::new(0);
            draws.select_materials(&scene, |entity, material| {
                selections.set(selections.get() + 1);
                if entity == visible {
                    FrameMaterial::Custom(material.material_gen())
                } else {
                    FrameMaterial::Fallback(material.options().tier)
                }
            });
            assert_eq!(selections.get(), 1, "only the visible material is checked");
        }
    }

    #[test]
    fn camera_layers_filter_draws_and_shadow_casters_before_batching() {
        let mut world = World::new();
        let mesh = geometry::quad(Vec2::ONE).unwrap();
        let first = world.spawn(Mesh3d(Arc::clone(&mesh))).id();
        let second = world
            .spawn((Mesh3d(mesh), RenderLayers::layer(2), NotShadowCaster))
            .id();
        let mut views = ExtractedViews::default();
        let extent = Extent2d::new(16, 16).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let projection = Projection3d::Orthographic {
            viewport_height: 2.0,
            near: 0.1,
            far: 20.0,
        };
        let mapping = projection
            .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
            .unwrap();
        let sun = crate::DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        };
        world.spawn(sun);
        world.spawn((sun, RenderLayers::layer(2)));
        world.insert_resource(ShadowConfig3d {
            shadow_distance: 9.0,
            cascade_overlap: 0.25,
            ..Default::default()
        });
        let cases = [
            (None, vec![first]),
            (Some(RenderLayers::layer(2)), vec![second]),
            (Some(RenderLayers::ALL), vec![first, second]),
            (Some(RenderLayers::NONE), vec![]),
        ];
        let mut expected = Vec::new();
        for (order, (layers, entities)) in cases.into_iter().enumerate() {
            let mut camera = world.spawn(Camera3d::default());
            if let Some(layers) = layers {
                camera.insert(layers);
            }
            let id = RenderViewId::try_acquire().unwrap();
            expected.push((id, entities));
            views.push(ExtractedView {
                id,
                camera_entity: camera.id(),
                target: RenderTarget::Image(image.image()),
                viewport,
                mapping: mapping.into(),
                order: order as i32,
                load: ViewLoadOp::Clear(Color::BLACK),
            });
        }
        let frame = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            image,
        )
        .unwrap()
        .unwrap();
        let mut scene = Scene::default();
        scene.capture(&world, &frame, false, &crate::gpu::LodViews::default());
        let mut draws = ViewDraws::default();
        draws.prepare(&scene, &frame, None);
        for (id, entities) in expected {
            let view = draws.view(id).unwrap();
            let drawn: Vec<_> = view
                .opaque()
                .iter()
                .flat_map(|batch| batch.instances.clone())
                .map(|index| scene.instances.draws[draws.instances[index as usize] as usize].entity)
                .collect();
            assert_eq!(drawn, entities);
            let cascades = view.cascades(&scene, 128);
            assert_eq!(cascades.is_some(), entities.contains(&first));
            if let Some(cascades) = cascades {
                let extracted = views.as_slice().iter().find(|view| view.id == id).unwrap();
                let mut gpu = scene.view_data(extracted, view.camera);
                cascades.write_view(&mut gpu, view.camera);
                assert_eq!(gpu.shadow_splits, [3.0, 6.0, 9.0, 0.25]);
            }
        }
    }
}
