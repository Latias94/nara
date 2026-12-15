use crate::gpu::{gpu_driven::standalone_indirect, shadows::casts_shadow};
use std::{collections::HashSet, sync::Arc};

use super::*;

#[derive(PartialEq, Eq, Hash)]
pub(super) struct BatchKey {
    pub(super) mesh: usize,
    pub(super) surface: Option<usize>,
    pub(super) material: FrameMaterial,
    pub(super) layer: DrawLayer,
    pub(super) double_sided: bool,
    pub(super) reflected: bool,
    pub(super) dithered: bool,
    pub(super) indirect: bool,
}

#[derive(Default)]
pub(in crate::gpu) struct BatchScratch {
    pub(super) visible: Vec<(usize, DrawLayer, f32, bool, bool)>,
    pub(super) groups: HashMap<BatchKey, usize>,
    pub(super) members: Vec<(usize, u32)>,
    admitted_multis: HashSet<(Entity, bool, bool)>,
}

impl BatchScratch {
    pub(in crate::gpu) fn append_probe(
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

    pub(super) fn append_view(
        &mut self,
        scene: &Scene,
        (target, view, camera, frustum, viewport, min_screen_pixels, visibility, culling): (
            RenderTarget,
            RenderViewId,
            Camera,
            Frustum,
            nara_render_core::ViewportRect,
            f32,
            &ViewVisibility,
            Option<&mut CullAdmission<'_>>,
        ),
        shading: CameraShading3d,
        accepts: impl Fn(&Draw, &super::super::instances::Material) -> bool,
        draw_indices: &mut Vec<u32>,
        batches: &mut Vec<DrawBatch>,
    ) -> Result<(bool, bool), &'static str> {
        self.visible.clear();
        self.admitted_multis.clear();
        let mut shadow_casters = false;
        let mut decal_exclusions = false;
        let mut has_visible_pbr = false;
        let mut culling = culling;
        let (mut arguments, mut instances) = culling.as_ref().map_or((0, 0), |admission| {
            (admission.limits.arguments, admission.limits.instances)
        });
        let clip = camera.mapping.world_to_clip_matrix();
        let viewport_size = [
            viewport.physical_width as f32,
            viewport.physical_height as f32,
        ];
        for (index, draw) in scene.instances.draws.iter().enumerate() {
            if !visibility.includes(draw) {
                continue;
            }
            shadow_casters |= !shadow_casters && casts_shadow(scene, draw);
            if !scene.instances.shows(target, view, draw) {
                continue;
            }
            if min_screen_pixels > 0.0
                && draw.bounds.is_some_and(|bounds| {
                    too_small_projected(bounds, clip, viewport_size, min_screen_pixels)
                })
            {
                continue;
            }
            let material = scene.instances.materials.get(draw.material);
            // Camera-only rejection must leave the shadow caster set intact.
            if !accepts(draw, material) {
                continue;
            }
            let layer = DrawLayer::for_view(material.alpha, draw, shading);
            let mesh = &draw.mesh.0;
            let multi = draw
                .multi
                .map(|_| (draw.entity, draw.double_sided, draw.reflected));
            let already_admitted = multi.is_some_and(|key| self.admitted_multis.contains(&key));
            let lods = scene.instances.multi_lods(draw.entity);
            let lod_args: usize = lods.map(|lod| index_ranges(&lod.mesh.0).count()).sum();
            let slot_cost = 1;
            let argument_cost = index_ranges(mesh).count() + lod_args;
            let standalone = standalone_indirect(scene, draw);
            let indirect = shading != CameraShading3d::Wireframe
                && layer == DrawLayer::Opaque
                && !draw.route.stock_transmission
                && instances >= slot_cost
                && material.images.targets().next().is_none()
                && draw.bounds.is_some()
                && (already_admitted || argument_cost <= arguments);
            let indirect = if indirect && let Some(admission) = &mut culling {
                if standalone {
                    multi.is_some()
                        && !draw.no_decal_receiver
                        && mesh.attributes().skin.is_none()
                        && mesh.morph_targets().is_empty()
                        && !mesh.indices().is_empty()
                        && admission
                            .limits
                            .standalone(mesh.aux().is_some(), material.custom.is_some())
                        && material.custom.as_ref().is_none_or(|material| {
                            material.textures().all(|image| image.target().is_none())
                        })
                } else {
                    already_admitted
                        || admission.pool.admit(
                            &draw.mesh,
                            admission.limits.pool,
                            admission.frame,
                        )?
                }
            } else {
                false
            };
            let needs_cpu_frustum =
                !indirect || draw.no_decal_receiver || (!has_visible_pbr && draw.route.pbr);
            let in_frustum = if needs_cpu_frustum {
                draw.bounds
                    .is_none_or(|bounds| frustum.intersects_aabb(bounds))
            } else {
                false
            };
            if indirect {
                instances -= slot_cost;
                if !already_admitted {
                    arguments -= argument_cost;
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
            has_visible_pbr |= draw.route.pbr && in_frustum;
            decal_exclusions |= in_frustum && layer == DrawLayer::Opaque && draw.no_decal_receiver;
            self.visible.push((
                index,
                layer,
                if indirect {
                    0.0
                } else {
                    camera.distance(draw.center)
                },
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

    pub(super) fn append_visible(
        &mut self,
        scene: &Scene,
        select: impl Fn(Entity, &Material3d) -> FrameMaterial,
        start: u32,
        draw_indices: &mut Vec<u32>,
        batches: &mut Vec<DrawBatch>,
    ) -> Result<(), &'static str> {
        let mut direct = 0;
        for index in 0..self.visible.len() {
            if self.visible[index].3 {
                self.visible.swap(index, direct);
                direct += 1;
            }
        }
        self.visible[direct..].sort_unstable_by(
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
                    material: if indirect && standalone_indirect(scene, draw) {
                        FrameMaterial::Parameters(draw.entity)
                    } else {
                        material
                            .custom
                            .as_ref()
                            .map_or(FrameMaterial::Stock, |custom| select(draw.entity, custom))
                    },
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

pub(super) fn append_batches(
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
