use crate::gpu::{gpu_driven::standalone_indirect, shadows::casts_shadow};
use std::sync::Arc;

use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct BatchKey {
    pub(super) mesh: usize,
    pub(super) host: Option<Entity>,
    pub(super) surface: Option<usize>,
    pub(super) detail: Option<usize>,
    pub(super) material: FrameMaterial,
    pub(super) layer: DrawLayer,
    pub(super) double_sided: bool,
    pub(super) reflected: bool,
    pub(super) dithered: bool,
    pub(super) indirect: bool,
}

#[derive(Default)]
pub(in crate::gpu) struct BatchScratch {
    #[cfg(test)]
    pub(super) projected_checks: usize,
    #[cfg(test)]
    pub(super) host_admissions: usize,
    pub(super) visible: Vec<(usize, DrawLayer, f32, bool, bool, usize)>,
    pub(super) groups: HashMap<BatchKey, usize>,
    pub(super) members: Vec<(usize, Range<u32>)>,
}

impl BatchScratch {
    fn too_small(
        &mut self,
        draw: &Draw,
        clip: nara_core::Mat4,
        camera_forward: nara_core::Vec3,
        viewport: [f32; 2],
        minimum: f32,
    ) -> bool {
        minimum > 0.0
            && draw
                .effective_bounds(clip, camera_forward)
                .is_some_and(|bounds| {
                    #[cfg(test)]
                    {
                        self.projected_checks += 1;
                    }
                    too_small_projected(bounds, clip, viewport, minimum)
                })
    }

    pub(in crate::gpu) fn append_probe(
        &mut self,
        scene: &Scene,
        visible: impl Iterator<Item = (usize, f32)>,
        select: impl Fn(Entity, &ShaderMaterial3d) -> FrameMaterial,
        draw_indices: &mut Vec<u32>,
        batches: &mut Vec<DrawBatch>,
    ) -> Result<(), &'static str> {
        self.visible.clear();
        self.visible.extend(visible.map(|(index, depth)| {
            let draw = &scene.instances.draws[index];
            let material = scene.instances.materials.get(draw.material);
            (
                index,
                DrawLayer::for_material(
                    material.alpha,
                    false,
                    material.transparent_with_z_write(),
                    false,
                ),
                depth,
                false,
                true,
                1,
            )
        }));
        let start = u32::try_from(draw_indices.len()).map_err(|_| "3D probe draw instances")?;
        self.append_visible(scene, select, start, draw_indices, batches)
    }

    pub(super) fn append_view(
        &mut self,
        scene: &Scene,
        ViewInput {
            target,
            view,
            camera,
            frustum,
            min_screen_pixels,
            visibility,
            culling,
            samples,
            stock_shadows,
            sample_shadows,
            shadow_samples,
        }: ViewInput<'_, '_>,
        shading: CameraShading3d,
        accepts: impl Fn(&Draw, &super::super::instances::Material) -> bool,
        draw_indices: &mut Vec<u32>,
        batches: &mut Vec<DrawBatch>,
    ) -> Result<(bool, bool), &'static str> {
        self.visible.clear();
        let viewport = view.viewport;
        samples.clear();
        shadow_samples.clear();
        #[cfg(test)]
        {
            self.projected_checks = 0;
            self.host_admissions = 0;
        }
        let mut shadow_casters = false;
        let mut decal_exclusions = false;
        let mut has_visible_pbr = false;
        let mut culling = culling;
        let (mut arguments, mut instances) = culling.as_ref().map_or((0, 0), |admission| {
            (admission.limits.arguments, admission.limits.instances)
        });
        let mut remaining_slots = culling.as_ref().map_or(0, |admission| {
            // Main and recovery each need one slot per potential LOD.
            let bytes = 2 * crate::gpu::gpu_driven::INDIRECT_INSTANCE_STRIDE;
            (admission.limits.max_storage_bytes / bytes).min(u64::from(u32::MAX / 2)) as usize
        });
        let clip = camera.mapping.world_to_clip_matrix();
        let viewport_size = [
            viewport.physical_width as f32,
            viewport.physical_height as f32,
        ];
        for (draw, slots) in scene.instances.host_spans() {
            let mut shadow_sampled = if sample_shadows { 0u8 } else { u8::MAX };
            let mut admitted = 0u8;
            let mut rejected = 0u8;
            let mut sampled = 0u8;
            let slot_cost = 1 + draw.multi.map_or(0, |m| m.lod_count as usize);
            if !visibility.sees(draw.entity, draw.layers) {
                continue;
            }
            // Off-camera casters still need shadow pipelines. Sample each variant
            // before camera rejection so request capture never scans the instance list.
            let material = scene.instances.materials.get(draw.material);
            let layer = DrawLayer::for_view(material, draw, shading, scene.transparency);
            let mesh = &draw.mesh.0;
            let cpu_size = draw.multi.is_none()
                || !scene.cpu_visibility.is_empty()
                || scene.has_outlines
                || draw.no_decal_receiver
                || draw.has_lightmap_request();
            let visible_slots = scene.instances.view_slots(view.id, slots, false);
            let shadow_slots = scene.instances.view_slots(view.id, slots, true);
            for (&index, &shadow_index) in visible_slots.iter().zip(shadow_slots) {
                let draw = &scene.instances.draws[index];
                let variant = 1u8 << draw.winding_variant();
                if shadow_sampled & variant == 0 {
                    shadow_sampled |= variant;
                    let sample = stock_shadows || material.custom.is_some();
                    if (!shadow_casters || sample) && casts_shadow(scene, draw) {
                        shadow_casters = true;
                        if sample {
                            shadow_samples
                                .try_reserve(1)
                                .map_err(|_| "3D shadow materials")?;
                            shadow_samples.push(shadow_index);
                        }
                    }
                }
                if !scene.instances.shows(target, view.id, draw) {
                    continue;
                }
                // Camera-only rejection must leave the shadow caster set intact.
                if !accepts(draw, material) {
                    continue;
                }
                // Reject CPU consumers before reserving any mesh pool capacity.
                if cpu_size
                    && self.too_small(draw, clip, camera.forward, viewport_size, min_screen_pixels)
                {
                    continue;
                }
                let already_admitted = admitted & variant != 0;
                let mut argument_cost = 0;
                let indirect = if instances == 0
                    || slot_cost > remaining_slots
                    || rejected & variant != 0
                    || draw.bounds.is_none()
                {
                    false
                } else if already_admitted {
                    true
                } else if let Some(admission) = &mut culling
                    && shading != CameraShading3d::Wireframe
                    && layer == DrawLayer::Opaque
                    && !draw.route.stock_transmission
                    && material.images.targets().next().is_none()
                {
                    #[cfg(test)]
                    {
                        self.host_admissions += 1;
                    }
                    argument_cost =
                        index_ranges(mesh).count() + draw.multi.map_or(0, |m| m.lod_arguments);
                    let fits = argument_cost <= arguments
                        && if standalone_indirect(scene, draw) {
                            draw.multi.is_some()
                                && !draw.no_decal_receiver
                                && (mesh.attributes().skin.is_none()
                                    || draw.multi.is_some_and(|m| m.skinned))
                                && mesh.morph_targets().is_empty()
                                && !mesh.indices().is_empty()
                                && admission
                                    .limits
                                    .standalone(mesh.aux().is_some(), material.custom.is_some())
                                && material.custom.as_ref().is_none_or(|m| {
                                    m.textures().all(|image| image.target().is_none())
                                })
                        } else {
                            admission.pool.admit(
                                &draw.mesh,
                                admission.limits.pool,
                                admission.frame,
                            )?
                        };
                    if !fits {
                        rejected |= variant;
                    }
                    fits
                } else {
                    false
                };
                if !cpu_size
                    && !indirect
                    && self.too_small(draw, clip, camera.forward, viewport_size, min_screen_pixels)
                {
                    continue;
                }
                let needs_cpu_frustum =
                    !indirect || draw.no_decal_receiver || (!has_visible_pbr && draw.route.pbr);
                let in_frustum = if needs_cpu_frustum {
                    draw.effective_bounds(clip, camera.forward)
                        .is_none_or(|bounds| frustum.intersects_aabb(bounds))
                } else {
                    false
                };
                // A complete, uniform host needs one admission and one batch key. Keep
                // per-slot work whenever rejection or resource limits could split the run.
                let count = if indirect
                    && !draw.no_decal_receiver
                    && (!needs_cpu_frustum || in_frustum)
                    && scene.cpu_visibility.is_empty()
                    && (!cpu_size || min_screen_pixels == 0.0)
                    && slots.len() <= instances
                    && slots.len() <= remaining_slots / slot_cost
                {
                    scene.instances.dense_bounds(draw).map_or(1, <[_]>::len)
                } else {
                    1
                };
                if indirect {
                    instances -= count;
                    remaining_slots -= slot_cost * count;
                    arguments -= argument_cost;
                    admitted |= variant;
                } else if !in_frustum {
                    continue;
                }
                let sample_bit = if indirect { variant << 4 } else { variant };
                if sampled & sample_bit == 0
                    && let Some(custom) = &material.custom
                {
                    samples.try_reserve(1).map_err(|_| "3D material samples")?;
                    samples.push(MaterialSample {
                        index,
                        layer,
                        route: draw.route,
                        selected: FrameMaterial::requested(draw.entity, custom),
                        mesh: super::super::pipeline::MeshPipeline {
                            indirect,
                            ..super::super::pipeline::MeshPipeline::for_draw(draw, material.alpha)
                        },
                    });
                    sampled |= sample_bit;
                }
                self.visible
                    .try_reserve(1)
                    .map_err(|_| "3D visible draws")?;
                has_visible_pbr |= draw.route.pbr && in_frustum;
                decal_exclusions |=
                    in_frustum && layer == DrawLayer::Opaque && draw.no_decal_receiver;
                self.visible.push((
                    index,
                    layer,
                    // Weighted layers retain submission order regardless of camera depth.
                    if indirect || layer == DrawLayer::Oit {
                        0.0
                    } else {
                        camera.distance(draw.center)
                    },
                    indirect,
                    in_frustum,
                    count,
                ));
                if count > 1 {
                    break;
                }
            }
        }
        let start = u32::try_from(draw_indices.len()).map_err(|_| "3D draw instances")?;
        self.append_visible(
            scene,
            FrameMaterial::requested,
            start,
            draw_indices,
            batches,
        )?;
        Ok((shadow_casters, decal_exclusions))
    }

    pub(super) fn append_visible(
        &mut self,
        scene: &Scene,
        select: impl Fn(Entity, &ShaderMaterial3d) -> FrameMaterial,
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
            |&(first, first_layer, first_distance, _, first_visible, _),
             &(second, second_layer, second_distance, _, second_visible, _)| {
                first_layer
                    .cmp(&second_layer)
                    .then_with(|| second_visible.cmp(&first_visible))
                    .then_with(|| {
                        if first_layer >= DrawLayer::TransparentWithZWrite {
                            let first_queue = scene
                                .instances
                                .materials
                                .get(scene.instances.draws[first].material)
                                .render_queue_offset();
                            let second_queue = scene
                                .instances
                                .materials
                                .get(scene.instances.draws[second].material)
                                .render_queue_offset();
                            first_queue
                                .cmp(&second_queue)
                                .then_with(|| second_distance.total_cmp(&first_distance))
                        } else if first_layer >= DrawLayer::TransmissionOpaque {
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
            self.visible
                .iter()
                .map(|&(index, layer, _, indirect, _, count)| {
                    let draw = &scene.instances.draws[index];
                    let material = scene.instances.materials.get(draw.material);
                    let key = (layer < DrawLayer::TransmissionOpaque
                        && (draw.mesh.0.attributes().skin.is_none()
                            || draw.multi.is_some_and(|m| m.skinned)))
                    .then(|| BatchKey {
                        mesh: Arc::as_ptr(&draw.mesh.0) as usize,
                        surface: material.surface_binding(),
                        // One batch binds a single scalar atlas or MToon uniform buffer.
                        detail: (material.images.has_detail() || material.mtoon.is_some())
                            .then_some(draw.material),
                        host: (indirect && standalone_indirect(scene, draw)).then_some(draw.entity),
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
                    (index, layer, key, count)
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
    visible: impl ExactSizeIterator<Item = (usize, DrawLayer, Option<BatchKey>, usize)>,
    start: u32,
    draw_indices: &mut Vec<u32>,
    batches: &mut Vec<DrawBatch>,
    groups: &mut HashMap<BatchKey, usize>,
    members: &mut Vec<(usize, Range<u32>)>,
) -> Result<(), &'static str> {
    const CAPACITY: &str = "3D draw instances";
    groups.clear();
    batches.clear();
    members.clear();
    members.try_reserve(visible.len()).map_err(|_| CAPACITY)?;
    let mut end = start;
    let mut previous = None;
    for (draw, layer, key, count) in visible {
        let count = u32::try_from(count).map_err(|_| CAPACITY)?;
        end = end.checked_add(count).ok_or(CAPACITY)?;
        let indirect = key.as_ref().is_some_and(|key| key.indirect);
        let next = batches.len();
        let index = if let Some(key) = key {
            if let Some((prev, index)) = &previous
                && *prev == key
            {
                *index
            } else {
                groups.try_reserve(1).map_err(|_| CAPACITY)?;
                let index = *groups.entry(key).or_insert(next);
                previous = Some((key, index));
                index
            }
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
        batches[index].instances.end += count;
        let first = u32::try_from(draw).map_err(|_| CAPACITY)?;
        members.push((index, first..first.checked_add(count).ok_or(CAPACITY)?));
    }
    if end as usize > draw_indices.len() {
        draw_indices
            .try_reserve(end as usize - draw_indices.len())
            .map_err(|_| CAPACITY)?;
        draw_indices.resize(end as usize, 0);
    }

    let mut cursor = start;
    for batch in batches.iter_mut() {
        let count = batch.instances.end;
        batch.instances = cursor..cursor;
        cursor += count;
    }
    for (index, range) in members.iter() {
        let cursor = &mut batches[*index].instances.end;
        let start = *cursor as usize;
        *cursor += range.end - range.start;
        for (slot, draw) in draw_indices[start..*cursor as usize]
            .iter_mut()
            .zip(range.clone())
        {
            *slot = draw;
        }
    }
    Ok(())
}
