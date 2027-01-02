//! Build direct spans and compact indirect shadow commands.

use super::*;

impl shadows::CascadeStats {
    fn count_candidates(
        &mut self,
        mut layers: u64,
        mask: StaticCascadeMask,
        count: u32,
        proxy: bool,
        new_span: bool,
    ) {
        while layers != 0 {
            let i = layers.trailing_zeros() as usize;
            layers &= layers - 1;
            self.direct_spans[i] += u32::from(new_span);
            if mask.contains(i) {
                self.static_candidates[i] += count;
                if mask == StaticCascadeMask::FAR {
                    self.wind_frozen_candidates[i] += count;
                }
            } else {
                self.dynamic_candidates[i] += count;
            }
            if i == 2 && proxy {
                self.proxy_candidates[i] += count;
            }
        }
    }
}

impl DeviceData {
    pub(super) fn prepare_shadow_commands(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        driven: &mut GpuDriven,
        (cameras, mode, policy, roster, mut stats): (
            &[ShadowCamera],
            ShadowPassMode,
            &AnchoredPolicy,
            &mut ShadowRosterCache,
            Option<&mut shadows::CascadeStats>,
        ),
        resolution_for: impl Fn(usize) -> [f32; 2],
        lod_bias_for: impl Fn(usize) -> u32,
    ) -> GpuResult<PreparedShadowLayers> {
        self.commands.clear();
        self.shadow_commands.clear();
        self.indirect_shadow_map.clear();
        // Keep the previous layout until admission supplies the new group sequence.
        roster.scratch.layers.clear();
        roster.scratch.slots_per_layer = 0;
        roster.scratch.capacity_layers = 0;

        let mut prepared_layers = PreparedShadowLayers::default();
        let (csm, combined_dirty, static_dirty, dynamic_dirty, split_anchors) = match mode {
            ShadowPassMode::Combined { dirty, csm } => (csm, dirty, 0, 0, None),
            ShadowPassMode::SplitCsm {
                static_dirty,
                dynamic_dirty,
                anchor_eyes,
            } => {
                if static_dirty == 0 && dynamic_dirty == 0 {
                    return Ok(prepared_layers);
                }
                (
                    true,
                    static_dirty | dynamic_dirty,
                    static_dirty,
                    dynamic_dirty,
                    Some(anchor_eyes),
                )
            }
        };
        let split_csm = split_anchors.is_some();

        let min_texels = driven.config.resolved_shadow_min_texels();
        let limits = driven.shadow_limits().filter(|_| !cameras.is_empty());
        // Keep admission constant when a layer is reused. Only the dispatched
        // stream shrinks, so overflow cannot promote more instances on warm frames.
        let layers = (cameras.len() * if split_csm { 2 } else { 1 }).max(1) as u64;
        roster.scratch.capacity_layers = u32::try_from(layers).unwrap_or(u32::MAX);
        let [
            mut remaining_slots,
            mut remaining_templates,
            mut remaining_bounds,
            mut remaining_groups,
        ] = capacities(context, driven, layers);
        let mut host = HostCommands::default();
        // Split pages retain their templates across cadence ticks. Combined passes
        // omit proxy commands entirely when they only refresh the near layers.
        let far = csm && (split_csm || combined_dirty & 4 != 0);
        let mut indirect_host = HostCommands::default();
        let mesh_ctx = crate::gpu::draw::MeshDrawContext::new(
            record.scene,
            driven.cull_limits().map(|_| &driven.pool),
            record.frame,
            Some(record.view.id),
        );

        let instances = &record.scene.instances;
        if combined_dirty == 0 {
            return Ok(prepared_layers);
        }
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut bindless = DefaultHasher::new();
        for index in 0..instances.materials.entries.len() {
            record.scene.bindless.contains(index).hash(&mut bindless);
        }
        let replacements_digest = record
            .batches
            .replacements
            .iter()
            .fold(0, |digest, entity| {
                let mut h = DefaultHasher::new();
                entity.hash(&mut h);
                digest ^ h.finish()
            });
        // Cadence changes the compact layer map, not necessarily the admitted classes.
        let admitted = [
            StaticCascadeMask(0),
            StaticCascadeMask::FAR,
            StaticCascadeMask::ALL,
        ]
        .map(|mask| !split_csm || mask.active(static_dirty, dynamic_dirty) != 0);
        let mut key = RosterKey {
            world_id: instances.world(),
            static_caster_revision: instances.static_caster_revision,
            caster_topology_revision: instances.caster_topology_revision,
            visibility: record.batches.visibility.clone(),
            shadow_config_key: (record.scene.shadow_config, driven.config, layers),
            anchored_masks_digest: policy.digest,
            has_shadow_fades: instances.has_shadow_fades(record.view.id),
            bindless_revision: bindless.finish(),
            mesh_pool_epoch: driven.pool.rt_handle().revision(),
            replacements_digest,
            admitted,
        };
        let scratch = &mut roster.scratch;
        let hit = !key.has_shadow_fades && scratch.key.as_ref() == Some(&key);
        let direct = if hit {
            std::mem::take(&mut scratch.direct_slots)
        } else {
            scratch.direct_slots.clear();
            Vec::new()
        };
        if hit {
            if scratch.cached_caster_revision != instances.caster_revision {
                for row in &mut scratch.bounds[scratch.dynamic_start..] {
                    let bounds = instances.draws[row.draw_slot as usize]
                        .bounds
                        .ok_or(SHADOW_CAPACITY)?;
                    *row = ShadowInstanceBounds::new(bounds, row.draw_slot, row.group_index);
                }
            }
        } else {
            roster.pending.clear();
            scratch.bounds.clear();
        }
        // Admit reserved anchored hosts first, in the same order used during policy planning.
        let reserved = instances.anchored_caster_hosts.iter().filter_map(|&index| {
            let draw = &instances.draws[index];
            (split_csm && policy.frozen.contains(&AnchoredPolicy::host(draw))).then(|| {
                if draw.multi.is_some() {
                    instances.multi_slots(draw)
                } else {
                    std::slice::from_ref(&instances.order[draw.order])
                }
            })
        });
        let others = instances.host_spans().filter_map(|(draw, slots)| {
            (!split_csm || !policy.frozen.contains(&AnchoredPolicy::host(draw))).then_some(slots)
        });
        let rebuild = (!hit)
            .then_some(reserved.chain(others))
            .into_iter()
            .flatten();
        let replay = direct.iter().map(std::slice::from_ref);
        for base in rebuild.chain(replay) {
            let slots = record
                .scene
                .instances
                .view_slots(record.view.id, base, true);
            let draw = &record.scene.instances.draws[slots[0]];
            if !record.batches.visibility.sees(draw.entity, draw.layers)
                || !shadows::casts_shadow(record.scene, draw)
            {
                continue;
            }
            let static_cascade_mask = if !split_csm {
                StaticCascadeMask(0)
            } else {
                match instances.shadow_mobility_class(draw) {
                    super::super::instances::ShadowMobilityClass::Dynamic => StaticCascadeMask(0),
                    super::super::instances::ShadowMobilityClass::Static => StaticCascadeMask::ALL,
                    super::super::instances::ShadowMobilityClass::Anchored(_) => policy.mask(draw),
                }
            };
            let active_dirty = if split_csm {
                static_cascade_mask.active(static_dirty, dynamic_dirty)
            } else {
                combined_dirty
            };
            if active_dirty == 0 {
                continue;
            }
            let material = record.scene.instances.materials.get(draw.material);
            let mesh = &draw.mesh.0;
            let alpha = shadows::coverage_alpha(material.alpha, draw.route.stock_transmission);
            let eligible_indirect = !hit && eligible(record.scene, draw, limits);
            let proxy = draw
                .multi
                .filter(|_| csm)
                .and_then(|_| record.scene.instances.shadow_proxy(draw.entity));
            let lod_count = 1 + draw.multi.map_or(0, |m| m.lod_count) + u32::from(proxy.is_some());
            let padding = proxy
                .filter(|_| csm && active_dirty & 4 != 0)
                .map_or(0.0, |proxy| proxy.padding);
            let template_cost = || {
                index_ranges(mesh).count() as u32
                    + draw.multi.map_or(0, |m| m.lod_arguments as u32)
                    + proxy.map_or(0, |p| p.arguments)
            };
            // A dense MultiMesh host has one winding variant and complete bounds.
            // Keep scalar admission for any host that might split at a capacity limit.
            if eligible_indirect
                && slots.len() <= remaining_bounds as usize
                && slots.len() <= (remaining_slots / lod_count) as usize
                && remaining_groups > 0
                && let Some(rows) = record.scene.instances.dense_bounds(draw)
                && rows.len() == slots.len()
                && template_cost() <= remaining_templates
            {
                let group = roster.pending.len() as u32;
                let count = rows.len() as u32;
                roster.pending.push(PendingIndirectGroup {
                    sample_draw: slots[0],
                    instance_count: count,
                    static_cascade_mask,
                });
                roster
                    .scratch
                    .bounds
                    .extend(rows.iter().map(|row| row.shadow(group)));
                remaining_groups -= 1;
                remaining_templates -= template_cost();
                remaining_bounds -= count;
                remaining_slots -= count * lod_count;
                continue;
            }
            for &index in slots {
                let draw = &record.scene.instances.draws[index];
                if eligible_indirect && let Some(bounds) = draw.bounds {
                    let key = IndirectShadowKey {
                        entity: (draw.multi.is_some() || material.custom.is_some())
                            .then_some(draw.entity),
                        mesh: Arc::as_ptr(mesh) as usize,
                        binding: (alpha == PsoAlphaMode::Mask).then(|| {
                            material.binding_key(
                                draw.material,
                                record.scene.bindless.contains(draw.material),
                            )
                        }),
                        alpha,
                        dithered: draw.dithered,
                        reflected: draw.reflected,
                        double_sided: draw.double_sided,
                        has_aux: mesh.aux().is_some(),
                        static_cascade_mask,
                    };
                    let cached = draw.multi.map(|_| {
                        indirect_host.slot(draw.entity, draw.reflected, draw.double_sided)
                    });
                    let existing = match &cached {
                        Some(slot) => slot.map(|i| i as usize),
                        None => self.indirect_shadow_map.get(&key).copied(),
                    };
                    let template_cost = if existing.is_none() {
                        template_cost()
                    } else {
                        0
                    };
                    let fits = remaining_bounds > 0
                        && remaining_slots >= lod_count
                        && (existing.is_some()
                            || (remaining_groups > 0 && remaining_templates >= template_cost));
                    if fits {
                        let group_index = match existing {
                            Some(group_index) => group_index,
                            None => {
                                let group_index = roster.pending.len();
                                roster.pending.push(PendingIndirectGroup {
                                    sample_draw: index,
                                    instance_count: 0,
                                    static_cascade_mask,
                                });
                                if let Some(slot) = cached {
                                    *slot = Some(group_index as u32);
                                } else {
                                    self.indirect_shadow_map.insert(key, group_index);
                                }
                                remaining_groups -= 1;
                                remaining_templates -= template_cost;
                                group_index
                            }
                        };
                        roster.pending[group_index].instance_count += 1;
                        remaining_bounds -= 1;
                        remaining_slots -= lod_count;
                        roster.scratch.bounds.push(ShadowInstanceBounds::new(
                            bounds,
                            index as u32,
                            group_index as u32,
                        ));
                        continue;
                    }
                }

                if !hit {
                    roster.scratch.direct_slots.push(index);
                }
                let visible_in = shadow_mask(
                    cameras,
                    active_dirty,
                    draw.bounds,
                    padding,
                    &resolution_for,
                    min_texels,
                );
                let Some(base_lod) = record.batches.shadow_lod(record.scene, draw) else {
                    continue;
                };
                if visible_in != 0 {
                    let slot = u32::try_from(index)
                        .ok()
                        .and_then(|slot| slot.checked_add(1).map(|end| slot..end))
                        .ok_or(SHADOW_CAPACITY)?;
                    let cached = draw
                        .multi
                        .map(|_| host.slot(draw.entity, draw.reflected, draw.double_sided));
                    let command = if let Some(&mut Some(command)) = cached {
                        command
                    } else {
                        let command =
                            u32::try_from(self.commands.len()).map_err(|_| SHADOW_CAPACITY)?;
                        self.commands.try_reserve(1).map_err(|_| SHADOW_CAPACITY)?;
                        let mut prepared = self.command(
                            context,
                            mesh_ctx,
                            index,
                            DrawPass::Shadow,
                            (None, None),
                            false,
                        )?;
                        if far {
                            prepared.prepare_proxy(context, record.scene)?;
                        }
                        prepared.truncate_shadow_lods(record.batches.lod_limit(draw));
                        self.commands.push(prepared);
                        if let Some(cached) = cached {
                            *cached = Some(command);
                        }
                        command
                    };
                    let (lod_masks, bucket_count) = if static_cascade_mask == StaticCascadeMask::ALL
                        && let Some(anchors) = split_anchors
                    {
                        // Match `shadow_cull.wesl`: compute static MultiMesh LOD per cascade
                        // using each layer's own frozen camera anchor, and coalesce only
                        // layers whose computed base LOD agrees.
                        let mut thresholds = [f32::INFINITY; 3];
                        let mut threshold_count = 0usize;
                        if draw.multi.is_some() {
                            for (dst, lod) in thresholds
                                .iter_mut()
                                .zip(record.scene.instances.multi_lods(draw.entity))
                            {
                                *dst = lod.transition[0];
                                threshold_count += 1;
                            }
                        }
                        let scale = record.scene.shadow_config.lod_distance_scale;
                        split_static_lod_masks(visible_in, |layer| {
                            distance_lod(
                                draw.bounds,
                                anchors[layer.min(shadows::CASCADE_COUNT - 1)],
                                scale,
                                thresholds[..threshold_count].iter().copied(),
                            )
                        })
                    } else {
                        ([(visible_in, base_lod), (0, 0), (0, 0), (0, 0)], 1)
                    };
                    let is_replacement = record.batches.replacements.contains(&draw.entity);
                    for &(layer_mask, base_lod) in &lod_masks[..bucket_count] {
                        let hold_replacement = is_replacement
                            && draw
                                .multi
                                .is_some_and(|m| usize::from(base_lod) < m.lod_count as usize);
                        let packed_lod = pack_span_lod_with_hold(
                            base_lod,
                            static_cascade_mask,
                            hold_replacement,
                        );
                        let tail_start = self.shadow_commands.len().saturating_sub(bucket_count);
                        let previous =
                            self.shadow_commands[tail_start..]
                                .iter_mut()
                                .rev()
                                .find(|previous| {
                                    previous.command == command
                                        && previous.visible_in == layer_mask
                                        && previous.base_lod == packed_lod
                                        && previous.slots.end == slot.start
                                });
                        if let Some(stats) = stats.as_deref_mut() {
                            stats.count_candidates(
                                layer_mask,
                                static_cascade_mask,
                                1,
                                self.commands[command as usize].has_proxy(),
                                previous.is_none(),
                            );
                        }
                        if let Some(previous) = previous {
                            previous.slots.end = slot.end;
                        } else {
                            self.shadow_commands
                                .try_reserve(1)
                                .map_err(|_| SHADOW_CAPACITY)?;
                            self.shadow_commands.push(ShadowCommand {
                                command,
                                visible_in: layer_mask,
                                base_lod: packed_lod,
                                slots: slot.clone(),
                            });
                        }
                    }
                }
            }
        }

        let shared = driven.shared_first_instance;
        let scratch = &mut roster.scratch;
        scratch.runs.clear();
        if hit {
            scratch.direct_slots = direct;
        }
        let group_count = roster.pending.len();
        if !hit && group_count > 1 {
            let remap = scratch
                .order
                .sort(
                    &mut roster.pending,
                    record.scene,
                    mesh_ctx.pool,
                    |id, custom| self.pipelines.frame_material(id, custom),
                    |group| {
                        (
                            group.sample_draw,
                            crate::gpu::batch::DrawLayer::Opaque,
                            Some(group.static_cascade_mask),
                        )
                    },
                )
                .map_err(WgpuRenderError::Capacity)?;
            for bounds in &mut scratch.bounds {
                bounds.group_index = remap[bounds.group_index as usize] as u32;
            }
        }
        let mut layout_changed = !hit;
        if !hit {
            // Group order is independent of AABB order. Keep wind rows in the immutable
            // prefix even when the current layer renders those hosts dynamically.
            let mut prefix = 0;
            for i in 0..scratch.bounds.len() {
                let slot = scratch.bounds[i].draw_slot as usize;
                if instances.is_static_shadow_caster(&instances.draws[slot]) {
                    scratch.bounds.swap(prefix, i);
                    prefix += 1;
                }
            }
            scratch.dynamic_start = prefix;
        }
        roster
            .groups
            .truncate(group_count.min(scratch.groups.len()));
        scratch.groups.truncate(roster.groups.len());
        let previous_templates = roster
            .groups
            .last()
            .map_or(0, IndirectShadowGroup::template_end);
        scratch.templates.truncate(previous_templates);
        if group_count > 0 {
            let mut slot_cursor = 0u32;
            let additional = group_count - roster.groups.len();
            roster
                .groups
                .try_reserve(additional)
                .map_err(|_| SHADOW_CAPACITY)?;
            scratch
                .groups
                .try_reserve(additional)
                .map_err(|_| SHADOW_CAPACITY)?;
            for pending_index in 0..group_count {
                let sample_draw = roster.pending[pending_index].sample_draw;
                let instance_count = roster.pending[pending_index].instance_count;
                let static_cascade_mask = roster.pending[pending_index].static_cascade_mask;
                let command_index =
                    u32::try_from(self.commands.len()).map_err(|_| SHADOW_CAPACITY)?;
                self.commands.try_reserve(1).map_err(|_| SHADOW_CAPACITY)?;
                // CSM and atlas passes can precede the first main-view cull upload.
                let draw = &record.scene.instances.draws[sample_draw];
                if !crate::gpu::gpu_driven::standalone_indirect(record.scene, draw) {
                    driven
                        .pool
                        .ensure_uploaded(context, &draw.mesh, &mut self.vertex_scratch)?;
                }
                let mut prepared = self.command(
                    context,
                    crate::gpu::draw::MeshDrawContext::new(
                        record.scene,
                        Some(&driven.pool),
                        record.frame,
                        Some(record.view.id),
                    ),
                    sample_draw,
                    DrawPass::Shadow,
                    (None, None),
                    true,
                )?;
                let proxy_padding = if far {
                    prepared.prepare_proxy(context, record.scene)?
                } else {
                    0.0
                };
                let lod_count = prepared.lod_count().min(1 + record.batches.lod_limit(draw));
                let mut thresholds = [f32::INFINITY; 3];
                if draw.multi.is_some() {
                    for (slot, level) in thresholds
                        .iter_mut()
                        .zip(record.scene.instances.multi_lods(draw.entity))
                    {
                        *slot = level.transition[0];
                    }
                }
                let levels = (0..lod_count).chain(prepared.has_proxy().then_some(4));
                let (_, first, base) = prepared.lod_mesh_offsets(record.scene, 0);
                let is_replacement = record.batches.replacements.contains(&draw.entity);
                let freeze_bit = if static_cascade_mask == StaticCascadeMask::FAR {
                    SHADOW_GROUP_ANCHORED_FREEZE_BIT
                } else {
                    0
                };
                let packed_lod_meta = ((lod_count - 1) as u32)
                    | freeze_bit
                    | (u32::from(is_replacement) << 9)
                    | (u32::from(static_cascade_mask.0) << 10);
                // Admission already accounts for masks, limits and material changes.
                // Reuse only the identical prefix: all slot and argument bases depend on it.
                if let Some(old) = roster.groups.get_mut(pending_index) {
                    if old.instance_count == instance_count
                        && old.lod_count == lod_count
                        && old.static_cascade_mask == static_cascade_mask
                        && old.meshes[4].is_some() == prepared.has_proxy()
                        && old.offsets == (first, base)
                        && levels.clone().all(|level| {
                            let (mesh, _, _) = prepared.lod_mesh_offsets(record.scene, level);
                            old.meshes[level]
                                .as_ref()
                                .is_some_and(|cached| cached.as_ptr() == Arc::as_ptr(mesh))
                        })
                    {
                        old.command = command_index;
                        old.is_replacement = is_replacement;
                        let group = &mut scratch.groups[pending_index];
                        layout_changed |= group.max_lod_flags != packed_lod_meta
                            || group.max_distance != record.batches.max_distance(draw)
                            || group.lod_thresholds != thresholds
                            || group.proxy_padding != proxy_padding;
                        group.max_lod_flags = packed_lod_meta;
                        group.max_distance = record.batches.max_distance(draw);
                        for level in levels.clone() {
                            let start = old.lod_commands[level] as usize;
                            for template in &mut scratch.templates
                                [start..start + old.lod_submeshes[level] as usize]
                            {
                                let surface = prepared.shadow_surface_override(level);
                                layout_changed |= template.surface_index_override != surface;
                                template.surface_index_override = surface;
                            }
                        }
                        group.lod_thresholds = thresholds;
                        group.proxy_padding = proxy_padding;
                        slot_cursor += instance_count * levels.count() as u32;
                        self.commands.push(prepared);
                        continue;
                    }
                    scratch.templates.truncate(old.lod_commands[0] as usize);
                    scratch.groups.truncate(pending_index);
                    roster.groups.truncate(pending_index);
                }
                layout_changed = true;
                let mut meshes = [const { None }; 5];
                let mut lod_commands = [0u32; 5];
                let mut lod_submeshes = [0u32; 5];
                let mut lod_slot_bases = [0u32; 5];
                for level in levels {
                    let (mesh, first_index_base, base_vertex) =
                        prepared.lod_mesh_offsets(record.scene, level);
                    meshes[level] = Some(Arc::downgrade(mesh));
                    let submeshes = index_ranges(mesh).count() as u32;
                    lod_commands[level] = scratch.templates.len() as u32;
                    lod_submeshes[level] = submeshes;
                    lod_slot_bases[level] = slot_cursor;
                    slot_cursor += instance_count;
                    for (submesh_idx, range) in index_ranges(mesh).enumerate() {
                        scratch.templates.push(ShadowDrawTemplate {
                            index_count: range.end - range.start,
                            first_index: first_index_base + range.start,
                            base_vertex,
                            slot_base: lod_slot_bases[level],
                            surface_index_override: prepared.shadow_surface_override(level),
                            submesh_count: if submesh_idx == 0 { submeshes } else { 0 },
                        });
                    }
                }
                scratch.groups.push(ShadowHostGroup {
                    lod_commands: std::array::from_fn(|i| lod_commands[i]),
                    lod_slot_bases: std::array::from_fn(|i| lod_slot_bases[i]),
                    lod_thresholds: thresholds,
                    max_lod_flags: packed_lod_meta,
                    proxy_command: lod_commands[4],
                    proxy_slot_base: lod_slot_bases[4],
                    max_distance: record.batches.max_distance(draw),
                    proxy_padding,
                });
                self.commands.push(prepared);
                roster.groups.push(IndirectShadowGroup {
                    meshes,
                    offsets: (first, base),
                    command: command_index,
                    lod_count,
                    lod_commands,
                    lod_submeshes,
                    lod_slot_bases,
                    instance_count,
                    static_cascade_mask,
                    is_replacement,
                });
            }
            let mut previous = None;
            for (index, group) in roster.groups.iter().enumerate() {
                if let Some(stats) = stats.as_deref_mut() {
                    let mask = group.static_cascade_mask;
                    let layers = if split_csm {
                        mask.active(static_dirty, dynamic_dirty)
                    } else {
                        combined_dirty
                    };
                    stats.count_candidates(
                        layers,
                        mask,
                        group.instance_count,
                        group.meshes[4].is_some(),
                        false,
                    );
                }
                let draw = &self.commands[group.command as usize];
                let sample = &record.scene.instances.draws[roster.pending[index].sample_draw];
                let eligible = shared
                    && !(sample.multi.is_some()
                        && record.scene.instances.shadow_proxy(sample.entity).is_some());
                let merge = eligible
                    && previous.is_some_and(|(prev_mask, command)| {
                        prev_mask == group.static_cascade_mask && draw.shares_state(command)
                    });
                previous = eligible.then_some((group.static_cascade_mask, draw));
                for (level, &count) in group.lod_submeshes.iter().enumerate() {
                    if count != 0 {
                        let start = group.lod_commands[level];
                        crate::gpu::gpu_driven::MegaIndirectRun::append(
                            &mut scratch.runs,
                            index,
                            level,
                            start..start + count,
                            group.lod_slot_bases[level],
                            merge,
                        );
                    }
                }
            }
            scratch.slots_per_layer = slot_cursor;
            let mut emit = |dirty: u64, flags, mut compact: Option<&mut [Option<u32>]>| {
                for (index, camera) in cameras.iter().enumerate() {
                    if dirty & (1 << index) == 0 {
                        continue;
                    }
                    if let Some(map) = compact.as_mut() {
                        map[index] = Some(scratch.layers.len() as u32);
                    }
                    if let Some(stats) = stats.as_deref_mut() {
                        stats.prepared_layers[index] += 1;
                    }
                    scratch.layers.push(ShadowLayerCamera::new(
                        index as u32,
                        camera.relative_clip,
                        camera.origin,
                        resolution_for(index),
                        min_texels,
                        lod_bias_for(index) | flags,
                    ));
                }
            };
            if split_csm {
                emit(
                    static_dirty,
                    SHADOW_LAYER_FILTER_STATIC | SHADOW_LAYER_FREEZE_LOD | SHADOW_LAYER_FREEZE_WIND,
                    Some(&mut prepared_layers.static_compact),
                );
                emit(
                    dynamic_dirty,
                    SHADOW_LAYER_FILTER_DYNAMIC,
                    Some(&mut prepared_layers.dynamic_compact),
                );
            } else {
                emit(combined_dirty, 0, None);
            }
        }
        if layout_changed {
            use std::sync::atomic::{AtomicU64, Ordering};
            static GENERATION: AtomicU64 = AtomicU64::new(1);
            scratch.generation = GENERATION.fetch_add(1, Ordering::Relaxed);
        }
        key.mesh_pool_epoch = driven.pool.rt_handle().revision();
        scratch.key = Some(key);
        scratch.cached_caster_revision = instances.caster_revision;
        Ok(prepared_layers)
    }
}

pub(super) const SHADOW_CAPACITY: WgpuRenderError =
    WgpuRenderError::Capacity("3D shadow draw commands");

// Extraction emits each host in ordinal order, even after dense slot compaction.
#[derive(Default)]
pub(super) struct HostCommands {
    entity: Option<nara_ecs::Entity>,
    variants: [Option<u32>; 4],
}
impl HostCommands {
    pub(super) fn slot(
        &mut self,
        entity: nara_ecs::Entity,
        reflected: bool,
        double_sided: bool,
    ) -> &mut Option<u32> {
        if self.entity != Some(entity) {
            self.entity = Some(entity);
            self.variants = [None; 4];
        }
        &mut self.variants[usize::from(reflected) + 2 * usize::from(double_sided)]
    }
}

fn capacities(context: &RenderPassContext<'_>, driven: &GpuDriven, layers: u64) -> [u32; 4] {
    let limits = driven.shadow_limits();
    let bytes = limits.map_or(0, |l| l.max_storage_bytes);
    let capacity = |stride: u64, cap: u32| (bytes / stride).min(u64::from(cap)) as u32;
    // The shader indexes the flattened argument buffer in u32 words.
    let command_bytes = driven.shadow_command_bytes() * layers;
    let remaining_slots = capacity(INDIRECT_INSTANCE_STRIDE * layers, u32::MAX / 2);
    let mut remaining_templates = capacity(
        command_bytes.max(size_of::<ShadowDrawTemplate>() as u64),
        (u64::from(u32::MAX) * 4 / command_bytes) as u32,
    );
    // In the worst case every command starts a separate compaction workgroup.
    if driven.command_layout() == crate::gpu::gpu_driven::CommandLayout::RunCounts {
        let grid = u64::from(context.device.limits().max_compute_workgroups_per_dimension).pow(2);
        remaining_templates = u64::from(remaining_templates).min(grid / layers) as u32;
    }
    let remaining_bounds = capacity(size_of::<ShadowInstanceBounds>() as u64, u32::MAX / 2);
    let remaining_groups = capacity(size_of::<ShadowHostGroup>() as u64, u32::MAX / 2);
    [
        remaining_slots,
        remaining_templates,
        remaining_bounds,
        remaining_groups,
    ]
}

fn eligible(
    scene: &crate::gpu::Scene,
    draw: &crate::gpu::instances::Draw,
    limits: Option<crate::gpu::gpu_driven::CullLimits>,
) -> bool {
    let mesh = &draw.mesh.0;
    // Custom displacement, live render targets and host-wide deforming meshes
    // can change without an ECS transform edit; SkinnedMultiMesh3d crowds use
    // per-instance palettes and qualify for GPU-driven indirect shadows.
    let live_targets = scene.instances.draw_materials(draw).any(|(m, _)| {
        m.images.targets().next().is_some()
            || m.custom
                .as_ref()
                .is_some_and(|c| c.textures().any(|image| image.target().is_some()))
    });
    let any_custom = scene
        .instances
        .draw_materials(draw)
        .any(|(m, _)| m.custom.is_some());
    let any_aux = scene.instances.draw_has_aux(draw);
    limits.is_some_and(|limits| {
        (mesh.attributes().skin.is_none() || draw.multi.is_some_and(|m| m.skinned))
            && mesh.morph_targets().is_empty()
            && !mesh.indices().is_empty()
            && !live_targets
            && limits.standalone(any_aux, any_custom)
    })
}

impl AnchoredPolicy {
    pub(super) fn plan(
        context: &RenderPassContext<'_>,
        record: ViewRecord<'_>,
        driven: &GpuDriven,
    ) -> Self {
        use crate::gpu::instances::ShadowMobilityClass;
        use std::hash::{Hash, Hasher};
        let mut policy = Self::default();
        let instances = &record.scene.instances;
        let threshold = record
            .scene
            .shadow_config
            .anchored_displacement_freeze_texels;
        if threshold <= 0.
            || instances.anchored_caster_hosts.is_empty()
            || driven.shadow_limits().is_none()
        {
            return policy;
        }
        let mut capacity = capacities(context, driven, 6);
        let texel = record
            .batches
            .shadows
            .cascades
            .as_ref()
            .expect("planned CSM")
            .texel_sizes[2];
        let mut digest = std::collections::hash_map::DefaultHasher::new();
        for &index in &instances.anchored_caster_hosts {
            let draw = &instances.draws[index];
            let ShadowMobilityClass::Anchored(displacement) = instances.shadow_mobility_class(draw)
            else {
                continue;
            };
            if !record.batches.visibility.sees(draw.entity, draw.layers)
                || !StaticCascadeMask::anchored(displacement, texel, threshold).contains(2)
                || !eligible(record.scene, draw, driven.shadow_limits())
            {
                continue;
            }
            let slots = draw.multi.map_or(std::slice::from_ref(&index), |_| {
                instances.multi_slots(draw)
            });
            let dense = instances
                .dense_bounds(draw)
                .is_some_and(|rows| rows.len() == slots.len());
            if !dense && slots.iter().any(|&i| instances.draws[i].bounds.is_none()) {
                continue;
            }
            let proxy = draw.multi.and_then(|_| instances.shadow_proxy(draw.entity));
            let count = slots.len() as u32;
            let variants = if dense { 1 } else { count.min(4) };
            let levels = 1 + draw.multi.map_or(0, |m| m.lod_count) + u32::from(proxy.is_some());
            let templates = index_ranges(&draw.mesh.0).count() as u32
                + draw.multi.map_or(0, |m| m.lod_arguments as u32)
                + proxy.map_or(0, |p| p.arguments);
            let cost = [
                count.saturating_mul(levels),
                templates.saturating_mul(variants),
                count,
                variants,
            ];
            if cost.iter().zip(capacity).any(|(&n, cap)| n > cap) {
                continue;
            }
            for (cap, n) in capacity.iter_mut().zip(cost) {
                *cap -= n;
            }
            let host = Self::host(draw);
            policy.frozen.insert(host);
            host.hash(&mut digest);
        }
        policy.digest = digest.finish();
        policy
    }
}
