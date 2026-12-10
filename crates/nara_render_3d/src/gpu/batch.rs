use std::{
    cell::OnceCell,
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use nara_asset::Handle;
use nara_ecs::Entity;
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderImage2d, RenderTarget, RenderViewId,
    gpu::WgpuRenderError,
};

use nara_render_data::RenderLayers;
use nara_scene::spatial::Frustum;

use crate::{CameraShading3d, Material3d, RenderFeature3d};

use super::{
    gpu_driven::CullLimits,
    instances::Draw,
    local_shadows::LocalShadows,
    material::Alpha,
    mesh::index_ranges,
    mesh_pool::MeshPool,
    pipeline::FrameMaterial,
    scene::{Camera, Scene},
    schedule::StageNeeds,
    shadows::{Cascades, casts_shadow},
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum DrawLayer {
    Opaque,
    SceneColorOpaque,
    TransmissionOpaque,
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

    fn for_view(alpha: Alpha, draw: &Draw, shading: CameraShading3d) -> Self {
        let layer = Self::new(
            alpha,
            draw.route.scene_color,
            shading == CameraShading3d::Wireframe,
        );
        if layer == Self::SceneColorOpaque
            && draw.route.stock_transmission
            && shading == CameraShading3d::Lit
        {
            Self::TransmissionOpaque
        } else {
            layer
        }
    }
}

pub(super) struct CullAdmission<'a> {
    pub(super) limits: CullLimits,
    pub(super) pool: &'a mut MeshPool,
    pub(super) frame: u64,
}

fn visibility_clip(
    clip: nara_core::Mat4,
    viewport: nara_render_core::ViewportRect,
    jitter: Option<crate::TemporalJitter3d>,
) -> nara_core::Mat4 {
    let Some(jitter) = jitter.filter(|jitter| jitter.enabled) else {
        return clip;
    };
    // Halton samples are within half a pixel before scaling. Include both signs on each axis
    // so planning and capture are conservative before the submitted sample index is known.
    let margin = jitter.finite_scale().abs();
    let scale = |extent: u32| (1.0 + margin / extent as f32).recip();
    nara_core::Mat4::from_scale(nara_core::Vec3::new(
        scale(viewport.physical_width),
        scale(viewport.physical_height),
        1.0,
    )) * clip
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
            let settings = scene.views.get(&view.id);
            let jitter = settings.and_then(|view| view.jitter);
            let Some(frustum) = Frustum::from_clip_matrix(visibility_clip(
                camera.mapping.world_to_clip_matrix(),
                view.viewport,
                jitter,
            )) else {
                continue;
            };
            let slot = self.views.len();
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
                    transmission_opaque: 0,
                    transparent: 0,
                    indirect_arguments: 0,
                    uses_scene_color: false,
                    stock_transmission: false,
                    has_pbr: false,
                    has_visible_pbr: false,
                    has_unlit: false,
                    cascades: OnceCell::new(),
                    local_shadows: OnceCell::new(),
                    shadow_casters: false,
                    feature_casters: false,
                    feature_lighting: false,
                    feature_caster_bounds: Vec::new(),
                    has_decal_exclusions: false,
                });
            }
            let batches = &mut self.batches[slot];
            batches.camera = camera;
            batches.frustum = frustum;
            batches.shading = shading;
            batches.layers = layers;
            batches.cascades.take();
            batches.feature_casters = false;
            batches.feature_lighting = false;
            batches.feature_caster_bounds.clear();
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
                shading,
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
            batches.stock_transmission = false;
            batches.has_pbr = false;
            batches.has_unlit = false;
            batches.has_visible_pbr = false;
            for &(index, _, _, _, in_frustum) in &self.scratch.visible {
                let route = scene.instances.draws[index].route;
                let transmission = route.stock_transmission && shading == CameraShading3d::Lit;
                batches.uses_scene_color |= route.scene_color && !transmission;
                batches.stock_transmission |= transmission;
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

    pub(super) fn capture_features(
        &mut self,
        scene: &Scene,
        views: &[ExtractedView],
        stages: [&[Box<dyn RenderFeature3d>]; 4],
        (resolution, publish_csm): (u32, bool),
    ) -> bool {
        let mut active = false;
        self.shared_atlas.take();
        for view in views {
            let Some(&slot) = self.views.get(&view.id) else {
                continue;
            };
            let batches = &mut self.batches[slot];
            batches.cascades.take();
            batches.local_shadows.take();
            batches.feature_casters = false;
            batches.feature_lighting = false;
            batches.feature_caster_bounds.clear();
            for feature in stages
                .into_iter()
                .flatten()
                .filter(|f| f.casts_shadows() && f.is_active_for_view(view))
            {
                batches.feature_casters = true;
                feature.shadow_caster_bounds(view, &mut |bounds| {
                    batches.feature_caster_bounds.push(bounds)
                });
            }
            let csm_consumer = publish_csm || super::feature_csm_requested(stages, view);
            let has_csm = batches
                .cascades_for(scene, resolution, csm_consumer)
                .is_some();
            let [opaque, before, composite, after] =
                stages.map(|features| StageNeeds::new(features, view, has_csm));
            batches.feature_lighting =
                before.scene_lighting || composite.scene_lighting || after.scene_lighting;
            active |= opaque.active || before.active || composite.active || after.active;
        }
        active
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
                    let layer = DrawLayer::for_view(material.alpha, draw, view.shading);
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
        self.views.values().any(|&slot| {
            self.batches[slot].uses_scene_color || self.batches[slot].stock_transmission
        })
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
    pub(super) stock_transmission: bool,
    pub(super) has_pbr: bool,
    has_visible_pbr: bool,
    pub(super) has_unlit: bool,
    batches: Vec<DrawBatch>,
    pub(super) outlines: Vec<DrawBatch>,
    scene_color_opaque: usize,
    transmission_opaque: usize,
    transparent: usize,
    pub(super) indirect_arguments: u32,
    cascades: OnceCell<Option<Cascades>>,
    local_shadows: OnceCell<Option<LocalShadows>>,
    shadow_casters: bool,
    pub(super) feature_casters: bool,
    pub(super) feature_lighting: bool,
    feature_caster_bounds: Vec<nara_core::Aabb3d>,
}

impl ViewBatches {
    fn partition_layers(&mut self, scene: &Scene) {
        self.scene_color_opaque = self
            .batches
            .partition_point(|batch| batch.layer == DrawLayer::Opaque);
        self.transmission_opaque = self
            .batches
            .partition_point(|batch| batch.layer < DrawLayer::TransmissionOpaque);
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
        self.feature_lighting || (self.shading == CameraShading3d::Lit && self.has_visible_pbr)
    }

    pub(super) fn has_decal_receivers(&self, after_opaque: bool) -> bool {
        self.shading == CameraShading3d::Lit && (!self.opaque().is_empty() || after_opaque)
    }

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
        &self.batches[self.scene_color_opaque..self.transmission_opaque]
    }

    pub(super) fn transmission_writes_depth(&self) -> bool {
        self.transmission_opaque < self.transparent
    }

    pub(super) fn all_opaque(&self) -> &[DrawBatch] {
        &self.batches[..self.transparent]
    }

    pub(super) fn all(&self) -> &[DrawBatch] {
        &self.batches
    }

    pub(super) fn transparent(&self) -> &[DrawBatch] {
        &self.batches[self.transmission_opaque..]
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
        if (!self.needs_lighting() && !include_unlit_consumers && !self.feature_casters)
            || !(self.shadow_casters || self.feature_casters)
        {
            return None;
        }
        self.cascades
            .get_or_init(|| {
                Cascades::new(
                    scene,
                    self.camera,
                    self.layers,
                    resolution,
                    &self.feature_caster_bounds,
                )
            })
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

#[derive(Clone)]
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
pub(super) struct BatchScratch {
    visible: Vec<(usize, DrawLayer, f32, bool, bool)>,
    groups: HashMap<BatchKey, usize>,
    members: Vec<(usize, u32)>,
    admitted_multis: HashSet<(Entity, bool, bool)>,
}

impl BatchScratch {
    pub(super) fn append_probe(
        &mut self,
        scene: &Scene,
        visible: impl Iterator<Item = (usize, f32)>,
        select: impl Fn(Entity, &Material3d) -> FrameMaterial,
        draw_indices: &mut Vec<u32>,
        batches: &mut Vec<DrawBatch>,
    ) -> Result<(), &'static str> {
        self.visible.clear();
        self.visible.extend(visible.map(|(index, depth)| {
            let draw = &scene.instances.draws[index];
            let material = scene.instances.materials.get(draw.material);
            (
                index,
                DrawLayer::new(material.alpha, false, false),
                depth,
                false,
                true,
            )
        }));
        let start = u32::try_from(draw_indices.len()).map_err(|_| "3D probe draw instances")?;
        self.append_visible(scene, select, start, draw_indices, batches)
    }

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
        shading: CameraShading3d,
        draw_indices: &mut Vec<u32>,
        batches: &mut Vec<DrawBatch>,
    ) -> Result<(bool, bool), &'static str> {
        self.visible.clear();
        self.admitted_multis.clear();
        let mut shadow_casters = false;
        let mut decal_exclusions = false;
        let mut culling = culling;
        let (mut arguments, mut instances) = culling.as_ref().map_or((0, 0), |admission| {
            (admission.limits.arguments, admission.limits.instances)
        });
        for (index, draw) in scene.instances.draws.iter().enumerate() {
            if !layers.intersects(draw.layers) {
                continue;
            }
            shadow_casters |= !shadow_casters && casts_shadow(scene, draw);
            if !scene.instances.shows(target, view, draw) {
                continue;
            }
            let material = scene.instances.materials.get(draw.material);
            let layer = DrawLayer::for_view(material.alpha, draw, shading);
            let mesh = &draw.mesh.0;
            let multi = draw
                .multi
                .map(|_| (draw.entity, draw.double_sided, draw.reflected));
            let already_admitted = multi.is_some_and(|key| self.admitted_multis.contains(&key));
            let indirect = shading != CameraShading3d::Wireframe
                && instances != 0
                && layer == DrawLayer::Opaque
                && material.custom.is_none()
                // Frame-image reads must be proven visible while planning target dependencies.
                && material.images.render_image.is_none()
                && draw.bounds.is_some()
                && (already_admitted || index_ranges(mesh).count() <= arguments);
            let indirect = if already_admitted && indirect {
                true
            } else if indirect && let Some(admission) = &mut culling {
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
                instances -= 1;
                if !already_admitted {
                    arguments -= index_ranges(mesh).count();
                    if let Some(multi) = multi {
                        self.admitted_multis
                            .try_reserve(1)
                            .map_err(|_| "3D indirect multi-mesh batches")?;
                        self.admitted_multis.insert(multi);
                    }
                }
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
                        if first_layer >= DrawLayer::TransmissionOpaque {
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
                let key = (layer < DrawLayer::TransmissionOpaque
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
#[path = "../../tests/unit/gpu/batch/inline_tests.rs"]
mod tests;
