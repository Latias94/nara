use crate::gpu::{
    gpu_driven::standalone_indirect, instances::MaterialBindingKey, shadows::casts_shadow,
};
use std::sync::Arc;

use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct BatchKey {
    pub(super) mesh: usize,
    pub(super) host: Option<Entity>,
    pub(super) binding: MaterialBindingKey,
    pub(super) alpha: PsoAlphaMode,
    pub(super) uses_tier2: bool,
    pub(super) material: FrameMaterial,
    pub(super) layer: DrawLayer,
    pub(super) double_sided: bool,
    pub(super) reflected: bool,
    pub(super) dithered: bool,
    pub(super) indirect: bool,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Bucket {
    layer: DrawLayer,
    is_static: bool,
    masked: bool,
    double_sided: bool,
    reflected: bool,
    dithered: bool,
    topology: u8,
    aux: bool,
    tier2: bool,
    tier: u8,
    bindful: bool,
    binding: (u8, usize),
    frame_material: usize,
    page: usize,
    draw: usize,
}

/// Reuse sort storage across views. Resource keys can contain Arc addresses, so only
/// compare them for equality and order their equivalence classes by first occurrence.
#[derive(Default)]
pub(in crate::gpu) struct IndirectOrder {
    bindings: HashMap<MaterialBindingKey, usize>,
    materials: HashMap<FrameMaterial, usize>,
    keys: Vec<(Bucket, usize)>,
    remap: Vec<usize>,
}

impl IndirectOrder {
    pub(in crate::gpu) fn sort<T>(
        &mut self,
        items: &mut [T],
        scene: &Scene,
        pool: Option<&MeshPool>,
        select: impl Fn(crate::gpu::instances::MaterialId, &ShaderMaterial3d) -> FrameMaterial,
        sample: impl Fn(&T) -> (usize, DrawLayer, Option<bool>),
    ) -> Result<&[usize], &'static str> {
        self.keys.clear();
        self.remap.clear();
        self.bindings.clear();
        self.materials.clear();
        self.keys
            .try_reserve(items.len())
            .map_err(|_| "3D indirect buckets")?;
        self.remap
            .try_reserve(items.len())
            .map_err(|_| "3D indirect remap")?;
        for (old, item) in items.iter().enumerate() {
            let (index, layer, shadow_static) = sample(item);
            let draw = &scene.instances.draws[index];
            let material = scene.instances.materials.get(draw.material);
            let shadow = shadow_static.is_some();
            let alpha = if shadow {
                crate::gpu::shadows::coverage_alpha(material.alpha, draw.route.stock_transmission)
            } else {
                material.alpha
            };
            let masked = alpha == PsoAlphaMode::Mask;
            let bindless = scene.bindless.contains(draw.material);
            let binding = if shadow && !masked {
                (0, 0)
            } else {
                let key = material.binding_key(draw.material, bindless);
                let kind = match key {
                    MaterialBindingKey::BindlessLean => 0,
                    MaterialBindingKey::StockSolid(_) => 1,
                    MaterialBindingKey::Textured { .. } => 2,
                    MaterialBindingKey::MToon(_) => 3,
                };
                (kind, *self.bindings.entry(key).or_insert(old))
            };
            let frame_material = material.custom.as_ref().map_or(0, |custom| {
                *self
                    .materials
                    .entry(select(draw.material_id, custom))
                    .or_insert(old + 1)
            });
            let page = pool
                .filter(|_| !standalone_indirect(scene, draw))
                .and_then(|pool| pool.resident_page_id(&draw.mesh))
                .unwrap_or(usize::MAX);
            let dithered = draw.dithered
                || (!shadow
                    && draw.multi.is_some_and(|m| m.lod_count > 0)
                    && scene.instances.multi_lod_params(draw.entity).1 > 0.0);
            self.keys.push((
                Bucket {
                    layer,
                    is_static: shadow_static.unwrap_or(false),
                    masked,
                    double_sided: draw.double_sided,
                    reflected: draw.reflected,
                    dithered,
                    topology: draw.mesh.0.topology() as u8,
                    aux: draw.mesh.0.aux().is_some(),
                    tier2: material.uses_tier2,
                    tier: material.tier() as u8,
                    bindful: !bindless,
                    binding,
                    frame_material,
                    page,
                    draw: index,
                },
                old,
            ));
        }
        self.keys.sort_unstable();
        self.remap.resize(items.len(), 0);
        for (new, &(_, old)) in self.keys.iter().enumerate() {
            self.remap[old] = new;
        }
        // Follow each permutation cycle once, retaining old -> new for instance references.
        for start in 0..items.len() {
            let mut current = start;
            loop {
                let source = std::mem::replace(&mut self.keys[current].1, current);
                if source == start {
                    break;
                }
                items.swap(current, source);
                current = source;
            }
        }
        Ok(&self.remap)
    }
}

const CULL_PAR_THRESHOLD: usize = 512;
const CULL_CHUNK_SIZE: usize = 256;

#[derive(Clone, Copy, Default)]
struct PrecomputedCull {
    too_small: bool,
    in_frustum: bool,
    has_bounds: bool,
}

#[allow(clippy::too_many_arguments)]
fn eval_cull_chunk(
    draws: &[Draw],
    indices: &[usize],
    clip: nara_core::Mat4,
    camera_forward: nara_core::Vec3,
    viewport: [f32; 2],
    minimum: f32,
    frustum: &Frustum,
    out: &mut [PrecomputedCull],
) {
    for (&draw_index, slot) in indices.iter().zip(out.iter_mut()) {
        let draw = &draws[draw_index];
        let bounds = draw.effective_bounds(clip, camera_forward);
        let too_small = minimum > 0.0
            && bounds.is_some_and(|bounds| too_small_projected(bounds, clip, viewport, minimum));
        let in_frustum = bounds.is_none_or(|bounds| frustum.intersects_aabb(bounds));
        *slot = PrecomputedCull {
            too_small,
            in_frustum,
            has_bounds: bounds.is_some(),
        };
    }
}

#[allow(clippy::too_many_arguments)]
fn precompute_cull_candidates(
    draws: &[Draw],
    indices: &[usize],
    clip: nara_core::Mat4,
    camera_forward: nara_core::Vec3,
    viewport: [f32; 2],
    minimum: f32,
    frustum: &Frustum,
    out: &mut Vec<PrecomputedCull>,
    allow_parallel: bool,
) {
    out.clear();
    out.resize(indices.len(), PrecomputedCull::default());
    #[cfg(not(target_arch = "wasm32"))]
    if allow_parallel && indices.len() >= CULL_PAR_THRESHOLD {
        nara_app::tasks::compute_pool().scope(|scope| {
            for (idx_chunk, out_chunk) in indices
                .chunks(CULL_CHUNK_SIZE)
                .zip(out.chunks_mut(CULL_CHUNK_SIZE))
            {
                scope.spawn(async move {
                    eval_cull_chunk(
                        draws,
                        idx_chunk,
                        clip,
                        camera_forward,
                        viewport,
                        minimum,
                        frustum,
                        out_chunk,
                    );
                });
            }
        });
        return;
    }
    #[cfg(target_arch = "wasm32")]
    let _ = allow_parallel;
    for (idx_chunk, out_chunk) in indices
        .chunks(CULL_CHUNK_SIZE)
        .zip(out.chunks_mut(CULL_CHUNK_SIZE))
    {
        eval_cull_chunk(
            draws,
            idx_chunk,
            clip,
            camera_forward,
            viewport,
            minimum,
            frustum,
            out_chunk,
        );
    }
}

#[derive(Default)]
pub(in crate::gpu) struct BatchScratch {
    #[cfg(test)]
    pub(super) projected_checks: usize,
    #[cfg(test)]
    pub(super) host_admissions: usize,
    #[cfg(test)]
    pub(super) force_sequential: bool,
    pub(super) visible: Vec<(usize, DrawLayer, f32, bool, bool, usize)>,
    pub(super) groups: HashMap<BatchKey, usize>,
    pub(super) members: Vec<(usize, Range<u32>)>,
    order: IndirectOrder,
    cull_candidates: Vec<usize>,
    cull_host_offsets: Vec<usize>,
    cull_results: Vec<PrecomputedCull>,
}

impl BatchScratch {
    #[allow(clippy::too_many_arguments)]
    fn check_too_small(
        &mut self,
        draw: &Draw,
        precomputed: Option<PrecomputedCull>,
        clip: nara_core::Mat4,
        camera_forward: nara_core::Vec3,
        viewport: [f32; 2],
        minimum: f32,
    ) -> bool {
        if minimum <= 0.0 {
            return false;
        }
        if let Some(cull) = precomputed {
            if cull.has_bounds {
                #[cfg(test)]
                {
                    self.projected_checks += 1;
                }
                return cull.too_small;
            }
            return false;
        }
        self.too_small(draw, clip, camera_forward, viewport, minimum)
    }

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
        select: impl Fn(crate::gpu::instances::MaterialId, &ShaderMaterial3d) -> FrameMaterial,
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
        self.append_visible(scene, None, select, start, draw_indices, batches)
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
        #[cfg(test)]
        let allow_parallel = !self.force_sequential;
        #[cfg(not(test))]
        let allow_parallel = true;

        self.cull_candidates.clear();
        self.cull_host_offsets.clear();
        self.cull_results.clear();
        let use_precomputed_cull = scene.instances.order.len() >= CULL_PAR_THRESHOLD;
        if use_precomputed_cull {
            self.cull_host_offsets.push(0);
            for (draw, slots) in scene.instances.host_spans() {
                if visibility.sees(draw.entity, draw.layers) {
                    let material = scene.instances.materials.get(draw.material);
                    let layer = DrawLayer::for_view(material, draw, shading, scene.transparency);
                    let cpu_size = draw.multi.is_none()
                        || !scene.cpu_visibility.is_empty()
                        || scene.has_outlines
                        || draw.no_decal_receiver
                        || draw.has_lightmap_request();
                    let slot_cost = 1 + draw.multi.map_or(0, |m| m.lod_count as usize);
                    let dense_indirect_candidate = culling.is_some()
                        && draw.multi.is_some()
                        && shading != CameraShading3d::Wireframe
                        && layer == DrawLayer::Opaque
                        && !draw.route.stock_transmission
                        && !draw.no_decal_receiver
                        && !cpu_size
                        && slots.len() > 1
                        && slots.len() <= instances
                        && slots.len() <= remaining_slots / slot_cost
                        && scene
                            .instances
                            .dense_bounds(draw)
                            .is_some_and(|b| b.len() > 1);
                    if !dense_indirect_candidate {
                        let visible_slots = scene.instances.view_slots(view.id, slots, false);
                        self.cull_candidates.extend_from_slice(visible_slots);
                    }
                }
                self.cull_host_offsets.push(self.cull_candidates.len());
            }
            if self.cull_candidates.len() >= CULL_PAR_THRESHOLD {
                precompute_cull_candidates(
                    &scene.instances.draws,
                    &self.cull_candidates,
                    clip,
                    camera.forward,
                    viewport_size,
                    min_screen_pixels,
                    &frustum,
                    &mut self.cull_results,
                    allow_parallel,
                );
            }
        }
        let has_precomputed = !self.cull_results.is_empty();

        for (host_idx, (draw, slots)) in scene.instances.host_spans().enumerate() {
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
            let precomputed_start = if has_precomputed {
                let start = self.cull_host_offsets[host_idx];
                let end = self.cull_host_offsets[host_idx + 1];
                (end - start == visible_slots.len()).then_some(start)
            } else {
                None
            };
            for (slot_i, (&index, &shadow_index)) in
                visible_slots.iter().zip(shadow_slots).enumerate()
            {
                let precomputed = precomputed_start.map(|base| self.cull_results[base + slot_i]);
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
                    && self.check_too_small(
                        draw,
                        precomputed,
                        clip,
                        camera.forward,
                        viewport_size,
                        min_screen_pixels,
                    )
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
                    && self.check_too_small(
                        draw,
                        precomputed,
                        clip,
                        camera.forward,
                        viewport_size,
                        min_screen_pixels,
                    )
                {
                    continue;
                }
                let needs_cpu_frustum =
                    !indirect || draw.no_decal_receiver || (!has_visible_pbr && draw.route.pbr);
                let in_frustum = if needs_cpu_frustum {
                    if let Some(cull) = precomputed {
                        cull.in_frustum
                    } else {
                        draw.effective_bounds(clip, camera.forward)
                            .is_none_or(|bounds| frustum.intersects_aabb(bounds))
                    }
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
                        selected: FrameMaterial::requested(draw.material_id, custom),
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
            culling.map(|admission| &*admission.pool),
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
        pool: Option<&MeshPool>,
        select: impl Fn(crate::gpu::instances::MaterialId, &ShaderMaterial3d) -> FrameMaterial,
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
                        binding: material
                            .binding_key(draw.material, scene.bindless.contains(draw.material)),
                        // Opaque and masked surfaces share the same draw layer.
                        alpha: material.alpha,
                        // Custom FullPbr layouts can select either pipeline specialization.
                        uses_tier2: material.uses_tier2,
                        host: (draw.multi.is_some_and(|m| {
                            m.lod_count > 0 || scene.instances.shadow_proxy(draw.entity).is_some()
                        }) || indirect && standalone_indirect(scene, draw))
                        .then_some(draw.entity),
                        material: material
                            .custom
                            .as_ref()
                            .map_or(FrameMaterial::Stock, |custom| {
                                select(draw.material_id, custom)
                            }),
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
            |batches, members| {
                let count = batches.partition_point(|b| b.indirect.is_some());
                if count > 1 {
                    let remap =
                        self.order
                            .sort(&mut batches[..count], scene, pool, &select, |b| {
                                (b.draw, b.layer, None)
                            })?;
                    for (index, _) in &mut members[..direct] {
                        *index = remap[*index];
                    }
                }
                Ok(())
            },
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
    order: impl FnOnce(&mut [DrawBatch], &mut [(usize, Range<u32>)]) -> Result<(), &'static str>,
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

    order(batches, members)?;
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

#[cfg(test)]
mod parity_tests {
    use super::*;
    use crate::{
        CameraProjection, Mesh3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances,
        StandardMaterial, geometry,
    };
    use nara_asset::model::{AlphaMode, Material3dAsset, Material3dDescriptor};
    use nara_core::{Affine3A, Color, Mat4, Vec2, Vec3};
    use nara_ecs::World;
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
    };
    use nara_scene::spatial::{GlobalTransform, Transform};

    fn test_frame(world: &mut World) -> RenderFramePacket {
        let extent = Extent2d::new(1280, 720).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: world.spawn_empty().id(),
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: CameraProjection::default()
                .view_mapping(Mat4::IDENTITY, viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            image,
        )
        .unwrap()
        .unwrap()
    }

    fn indirect_limits(instances: usize) -> CullLimits {
        let mut limits = CullLimits::new(
            &wgpu::Limits::default(),
            wgpu::DownlevelFlags::all(),
            wgpu::TextureUsages::all(),
            Default::default(),
        )
        .unwrap();
        limits.instances = instances;
        limits
    }

    #[test]
    fn batch_parallel_frustum_and_size_cull_matches_sequential_byte_for_byte() {
        let mut world = World::new();
        let mesh_a = geometry::quad(Vec2::splat(1.2)).unwrap();
        let mesh_b = geometry::cuboid(Vec3::splat(0.75)).unwrap();
        let transparent = Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color: Color::rgba(0.4, 0.7, 1.0, 0.5),
                alpha_mode: AlphaMode::Blend(BlendMode::Straight),
                ..Default::default()
            })
            .unwrap(),
        );

        // 2,048 individual draws: mix of visible, off-screen shadow casters, tiny distant, and transparent.
        for i in 0..2_048usize {
            let x = if i % 5 == 0 {
                250.0 + (i % 20) as f32 // off-screen shadow caster
            } else {
                ((i % 32) as f32 - 16.0) * 1.1
            };
            let y = (((i / 32) % 16) as f32 - 8.0) * 0.9;
            let z = if i % 7 == 0 {
                -1_500.0 // sub-pixel rejection candidate
            } else {
                -4.0 - ((i % 40) as f32) * 1.5
            };
            let scale = if i % 7 == 0 { 0.05 } else { 1.0 };
            let mesh = if i % 3 == 0 {
                Arc::clone(&mesh_b)
            } else {
                Arc::clone(&mesh_a)
            };
            let global = GlobalTransform::from_transform(
                Transform::from_xyz(x, y, z).with_scale(Vec3::splat(scale)),
            );
            if i % 11 == 0 {
                world.spawn((
                    Mesh3d::from_mesh(mesh),
                    StandardMaterial::from_asset(Arc::clone(&transparent)),
                    global,
                ));
            } else {
                world.spawn((Mesh3d::from_mesh(mesh), global));
            }
        }

        // Add a 600-instance MultiMesh3d host to test indirect dense & partial budget fallback.
        let records: Vec<_> = (0..600usize)
            .map(|i| MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(
                    ((i % 25) as f32 - 12.0) * 1.5,
                    (i / 25) as f32 * 0.5 - 6.0,
                    -12.0 - (i % 10) as f32,
                )),
                ..Default::default()
            })
            .collect();
        world.spawn((
            MultiMesh3d::from_mesh(
                Arc::clone(&mesh_a),
                MultiMesh3dInstances::new(records).unwrap(),
            ),
            GlobalTransform::IDENTITY,
        ));

        let frame = test_frame(&mut world);
        let mut state = crate::gpu::scene::SceneWorld::default();
        let mut target = crate::gpu::scene::CapturedScene::default();
        state.capture(
            &mut target,
            &world,
            &frame,
            false,
            &crate::gpu::LodViews::default(),
        );
        let scene = state.view(&target);
        let view_id = frame.views()[0].id;

        // Test 3 modes: direct-only, partial indirect budget (triggers admission order & budget cliff), and generous indirect.
        for (min_px, indirect_budget) in [(2.5f32, None), (2.5, Some(128usize)), (1.0, Some(4096))]
        {
            let mut seq = ViewDraws {
                stock_shadows: true,
                ..Default::default()
            };
            seq.scratch.force_sequential = true;
            let mut par = ViewDraws {
                stock_shadows: true,
                ..Default::default()
            };

            let mut pool_seq = MeshPool::default();
            let mut pool_par = MeshPool::default();
            let t0 = std::time::Instant::now();
            seq.prepare(
                &scene,
                &frame,
                indirect_budget.map(|n| CullAdmission {
                    limits: indirect_limits(n),
                    pool: &mut pool_seq,
                    frame: 1,
                }),
                min_px,
            );
            let seq_elapsed = t0.elapsed();
            let t1 = std::time::Instant::now();
            par.prepare(
                &scene,
                &frame,
                indirect_budget.map(|n| CullAdmission {
                    limits: indirect_limits(n),
                    pool: &mut pool_par,
                    frame: 1,
                }),
                min_px,
            );
            let par_elapsed = t1.elapsed();
            eprintln!(
                "batch_cull_parity(2648 draws, budget={indirect_budget:?}): seq={seq_elapsed:?} par={par_elapsed:?}"
            );

            assert_eq!(par.instances, seq.instances);
            assert_eq!(par.scratch.projected_checks, seq.scratch.projected_checks);
            assert_eq!(par.scratch.host_admissions, seq.scratch.host_admissions);
            assert_eq!(par.scratch.visible.len(), seq.scratch.visible.len());
            for (p, s) in par.scratch.visible.iter().zip(&seq.scratch.visible) {
                assert_eq!(p.0, s.0);
                assert!(p.1 == s.1);
                assert_eq!(p.2.to_bits(), s.2.to_bits());
                assert_eq!(p.3, s.3);
                assert_eq!(p.4, s.4);
                assert_eq!(p.5, s.5);
            }
            let par_view = par.view(view_id).unwrap();
            let seq_view = seq.view(view_id).unwrap();
            assert_eq!(par_view.shadow_materials, seq_view.shadow_materials);
            assert_eq!(par_view.has_decal_exclusions, seq_view.has_decal_exclusions);
            assert_eq!(par_view.indirect_arguments, seq_view.indirect_arguments);
            assert_eq!(par_view.all().len(), seq_view.all().len());
            for (pb, sb) in par_view.all().iter().zip(seq_view.all()) {
                assert_eq!(pb.draw, sb.draw);
                assert_eq!(pb.instances, sb.instances);
                assert!(pb.layer == sb.layer);
                assert_eq!(
                    pb.indirect.map(|i| (i.argument, i.instance_base)),
                    sb.indirect.map(|i| (i.argument, i.instance_base))
                );
            }
        }
    }
}
