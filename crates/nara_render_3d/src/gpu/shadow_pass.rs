use std::{ops::Range, sync::Arc};

use nara_core::{Aabb3d, Affine3A};
use nara_pbr_shader::PsoAlphaMode;
use nara_render_core::gpu::{
    RenderPassContext, ViewPassResources, WgpuRenderError, mesh_asset::index_ranges,
};

use crate::{
    FeatureHook, RenderFeature3dShadowCasterView, render_feature::RenderFeature3dLocalShadowView,
};

use super::{
    DeviceData, DrawCommand, DrawPass, FeatureSlice, FeatureViewBase, ViewRecord,
    batch::too_small_projected,
    begin_depth_pass,
    frame::{PbrViewGroups, ShadowCamera},
    gpu_driven::{
        GpuDriven, INDIRECT_INSTANCE_STRIDE, ShadowDrawTemplate, ShadowHostGroup,
        ShadowIndirectView, ShadowInstanceBounds, ShadowLayerCamera, ShadowTarget,
    },
    local_shadows,
    schedule::texture,
    set_viewport, shadows,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct IndirectShadowKey {
    entity: Option<nara_ecs::Entity>,
    mesh: usize,
    material: Option<usize>,
    alpha: PsoAlphaMode,
    dithered: bool,
    reflected: bool,
    double_sided: bool,
    has_aux: bool,
}

pub(super) struct PendingIndirectGroup {
    sample_draw: usize,
    instance_count: u32,
}

pub(super) struct IndirectShadowGroup {
    meshes: [Option<std::sync::Weak<nara_asset::model::MeshAsset>>; 4],
    offsets: (u32, i32),
    command: u32,
    lod_count: usize,
    lod_commands: [u32; 4],
    lod_submeshes: [u32; 4],
    lod_slot_bases: [u32; 4],
    instance_count: u32,
}

impl IndirectShadowGroup {
    fn template_end(&self) -> usize {
        (self.lod_commands[0] + self.lod_submeshes.iter().sum::<u32>()) as usize
    }
}

fn shadow_features<'a>(
    features: &'a mut [FeatureSlice<'_>],
    active: impl Fn(&dyn crate::RenderFeature3d) -> bool + 'a,
) -> impl Iterator<Item = (usize, &'a mut dyn crate::RenderFeature3d)> {
    features
        .iter_mut()
        .flat_map(|stage| stage.iter_mut().enumerate())
        .filter(move |(_, f)| active(f.as_ref()))
        .map(|(i, f)| (i, f.as_mut() as &mut dyn crate::RenderFeature3d))
}

fn dirty_mask(redrawn: [u8; shadows::CASCADE_COUNT]) -> u64 {
    redrawn
        .into_iter()
        .enumerate()
        .fold(0, |mask, (i, draw)| mask | (u64::from(draw != 0) << i))
}

fn compact_layer(dirty: u64, layer: usize) -> u32 {
    (dirty & ((1u64 << layer) - 1)).count_ones()
}

impl DeviceData {
    pub(super) fn record_shadows(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        driven: &mut GpuDriven,
        graph: ViewPassResources<'_>,
        (feature_base, features, metadata): (
            FeatureViewBase<'_>,
            &mut [FeatureSlice<'_>],
            &mut crate::ViewMetadata,
        ),
        history: &mut nara_render_core::gpu::ViewHistory<shadows::Cache>,
    ) -> Result<(), WgpuRenderError> {
        let view = record.view;
        let cascades = record.data.cascades(view.id);
        let config = record.scene.shadow_config;
        let side = shadows::resolution(config, context.device);
        let (target, layout, cameras) = if graph.has_write(texture::ATLAS) {
            let (layout, cameras) = record
                .data
                .local_atlas(view.id)
                .ok_or(WgpuRenderError::InvalidTarget("missing shadow tiles"))?;
            (ShadowTarget::Atlas, Some(layout), cameras)
        } else {
            (ShadowTarget::Csm, None, cascades)
        };
        let bias = layout.is_none() && config.cascade_lod_bias;
        let resolution = |i: usize| {
            layout.map_or([side as f32; 2], |atlas| {
                let tile = atlas.tile(i as u32);
                [tile.physical_width as f32, tile.physical_height as f32]
            })
        };
        let lod = |i: usize| if bias { i.min(2) as u32 } else { 0 };
        let mut camera = feature_base.build(context.target.format, None, None, None);
        camera.sample_count = 1;
        let active = |feature: &dyn crate::RenderFeature3d| {
            use crate::FeatureFlags as F;
            let flags = feature.descriptor().flags;
            if layout.is_some() {
                flags.contains(F::CAST_LOCAL_SHADOWS)
                    && super::schedule::feature_active(feature, view, !cascades.is_empty())
            } else {
                flags.contains(F::CAST_SHADOWS) && feature.is_active_for_view(view)
            }
        };
        let cascade = |i: usize| RenderFeature3dShadowCasterView {
            camera: camera.clone(),
            cascade_index: i,
            projection: cameras[i].projection,
            resolution: side,
            tile: None,
        };
        let temporal = feature_base.frame_context.temporal;
        let mut cache = layout.is_none().then(|| {
            let stability = std::array::from_fn(|i| {
                let layer = cascade(i);
                features
                    .iter()
                    .flat_map(|stage| stage.iter())
                    .map(|feature| {
                        if active(feature.as_ref()) {
                            feature.shadow_stability(&layer)
                        } else {
                            crate::ShadowStability::Inactive
                        }
                    })
                    .collect()
            });
            shadows::Cache::prepare(context, history, record, temporal, driven.config, stability)
        });
        let dirty = cache
            .as_ref()
            .map_or(u64::MAX, |cache| dirty_mask(cache.stats.redrawn_cascades));
        self.prepare_shadow_commands(
            context,
            record,
            driven,
            (cameras, dirty, layout.is_none()),
            resolution,
            lod,
        )?;
        if let Some(cache) = &mut cache {
            for layer in &driven.shadow_scratch.layers {
                cache.stats.prepared_layers[layer.source_layer as usize] += 1;
            }
        }
        let mut views = PbrViewGroups::default();
        views.prepare(self.commands.iter().map(|c| c.view), |key| {
            record
                .data
                .camera_view(context.device, &self.pipelines, view.id, key)
        })?;

        let indirect = (!driven.shadow_scratch.is_empty())
            .then(|| {
                driven.cull_shadows(
                    context,
                    view.id,
                    target,
                    record.batches.shadows.eye(),
                    config.lod_distance_scale,
                )
            })
            .transpose()?;
        if let Some(cache) = &mut cache
            && let Some(args) = indirect
        {
            cache.stats.cull_work = args.cascade_work;
        }
        let scene = record.scene;
        let mut draws = 0;
        let mut draw_layer =
            |pass: &mut wgpu::RenderPass<'_>, i: usize| -> Result<(), WgpuRenderError> {
                let offset = cameras[i].offset;
                let commands = &self.commands;
                let groups = &self.indirect_shadow_groups;
                pass.set_bind_group(1, &record.data.geometry, &[]);
                if let Some(args) = indirect {
                    let layer = (
                        compact_layer(dirty, i),
                        lod(i) as usize,
                        layout.is_none() && i == 2,
                    );
                    draws += record_indirect_shadow_groups(
                        pass, commands, groups, &views, offset, args, layer,
                    )?;
                }
                let spans = &self.shadow_commands;
                draws += record_spans(pass, scene, commands, spans, &views, offset, (i, bias))?;
                Ok(())
            };
        #[cfg(feature = "debug-draw")]
        for camera in cameras {
            let color = if layout.is_some() {
                nara_core::Color::rgb(0.28, 0.75, 1.)
            } else {
                nara_core::Color::rgb(1., 0.52, 0.14)
            };
            context
                .record_shadow_frustum(camera.projection.relative_to(nara_core::Vec3::ZERO), color);
        }
        if let Some(layout) = layout {
            let tile = |i: usize| RenderFeature3dLocalShadowView {
                camera: camera.clone(),
                cascade_index: i,
                projection: cameras[i].projection,
                resolution: layout.tile(i as u32).physical_width,
                tile: Some(layout.tile(i as u32)),
            };
            let hook = FeatureHook::LocalShadow;
            let mut gpu = super::record::feature_prepare(context);
            for i in 0..cameras.len() {
                let tile = tile(i);
                for (index, f) in shadow_features(features, active) {
                    let mut board =
                        crate::ViewBlackboard::new(metadata, graph, &camera, f, index, hook);
                    f.prepare_local_shadow(&tile, &mut gpu, &mut board)?;
                }
            }
            let depth = graph.write(texture::ATLAS)?.target.view;
            context.insert_debug_marker("3d.shadow_atlas");
            let mut pass = begin_depth_pass(context.encoder, "nara_3d_local_shadow_atlas", depth);
            for i in 0..cameras.len() {
                let tile = tile(i);
                let viewport = layout.tile(i as u32);
                set_viewport(&mut pass, viewport);
                draw_layer(&mut pass, i)?;
                for (index, f) in shadow_features(features, active) {
                    set_viewport(&mut pass, viewport);
                    let mut board =
                        crate::ViewBlackboard::new(metadata, graph, &camera, f, index, hook);
                    f.local_shadow(&tile, &mut pass, &mut board)?;
                }
            }
        } else {
            let cache = cache.expect("directional shadow history");
            for i in 0..cameras.len() {
                if dirty & (1 << i) == 0 {
                    continue;
                }
                const CASCADE_LABELS: [&str; 4] = [
                    "3d.csm.cascade_0",
                    "3d.csm.cascade_1",
                    "3d.csm.cascade_2",
                    "3d.csm.cascade_3",
                ];
                context.insert_debug_marker(CASCADE_LABELS[i]);
                let cascade = cascade(i);
                let enabled =
                    |slot: usize| cache.features[i][slot] != crate::ShadowStability::Inactive;
                let mut gpu = super::record::feature_prepare(context);
                for (slot, (index, f)) in shadow_features(features, |_| true).enumerate() {
                    if !enabled(slot) {
                        continue;
                    }
                    let hook = FeatureHook::ShadowPrepare;
                    let mut board =
                        crate::ViewBlackboard::new(metadata, graph, &camera, f, index, hook);
                    f.prepare_shadow_cascade(&cascade, &mut gpu, &mut board)?;
                }
                let depth = &cache.depth.layers[i];
                let mut pass = begin_depth_pass(context.encoder, "nara_3d_shadow_cascade", depth);
                draw_layer(&mut pass, i)?;
                for (slot, (index, f)) in shadow_features(features, |_| true).enumerate() {
                    if !enabled(slot) {
                        continue;
                    }
                    pass.set_viewport(0., 0., side as f32, side as f32, 0., 1.);
                    pass.set_scissor_rect(0, 0, side, side);
                    let hook = FeatureHook::ShadowDraw;
                    let mut board =
                        crate::ViewBlackboard::new(metadata, graph, &camera, f, index, hook);
                    f.shadow_cascade(&cascade, &mut pass, &mut board)?;
                }
            }
            if graph.has_write(texture::CSM) {
                let texture = cache.depth.view.texture();
                let output = graph
                    .write(texture::CSM)?
                    .texture
                    .ok_or(WgpuRenderError::DeviceLost)?;
                context.encoder.copy_texture_to_texture(
                    texture.as_image_copy(),
                    output.as_image_copy(),
                    texture.size(),
                );
            }
            history.stage(context.frame, view, temporal, cache);
        }
        context.record_draw_calls(draws);
        self.commands.clear();
        self.shadow_commands.clear();
        Ok(())
    }

    fn prepare_shadow_commands(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        driven: &mut GpuDriven,
        (cameras, dirty, csm): (&[ShadowCamera], u64, bool),
        resolution_for: impl Fn(usize) -> [f32; 2],
        lod_bias_for: impl Fn(usize) -> u32,
    ) -> Result<(), WgpuRenderError> {
        self.commands.clear();
        self.shadow_commands.clear();
        self.indirect_shadow_map.clear();
        self.pending_shadow_groups.clear();
        // Keep the previous layout until admission supplies the new group sequence.
        driven.shadow_scratch.layers.clear();
        driven.shadow_scratch.bounds.clear();
        driven.shadow_scratch.slots_per_layer = 0;

        let min_texels = driven.config.resolved_shadow_min_texels();
        let limits = driven.shadow_limits().filter(|_| !cameras.is_empty());
        // Keep admission constant when a layer is reused. Only the dispatched
        // stream shrinks, so overflow cannot promote more instances on warm frames.
        let layers = cameras.len().max(1) as u64;
        let bytes = limits.map_or(0, |l| l.max_storage_bytes);
        let capacity = |stride: u64, cap: u32| (bytes / stride).min(u64::from(cap)) as u32;
        let args = size_of::<wgpu::util::DrawIndexedIndirectArgs>() as u64;
        let mut remaining_slots = capacity(INDIRECT_INSTANCE_STRIDE * layers, u32::MAX / 2);
        let mut remaining_templates = capacity(2 * args * layers, u32::MAX / 4);
        let mut remaining_bounds = capacity(size_of::<ShadowInstanceBounds>() as u64, u32::MAX / 2);
        let mut remaining_groups = capacity(size_of::<ShadowHostGroup>() as u64, u32::MAX / 2);
        let mut host = HostCommands::default();
        let far = csm && dirty & 4 != 0;
        let mut indirect_host = HostCommands::default();
        let mesh_ctx = super::draw::MeshDrawContext::new(
            record.scene,
            driven.cull_limits().map(|_| &driven.pool),
            record.frame,
        );

        for (_, base) in record.scene.instances.host_spans() {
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
            let material = record.scene.instances.materials.get(draw.material);
            let mesh = &draw.mesh.0;
            let alpha = shadows::coverage_alpha(material.alpha, draw.route.stock_transmission);
            // Custom displacement, live render targets and deforming meshes
            // can change without an ECS transform edit.
            let live_targets = material.images.targets().next().is_some();
            let eligible_indirect = limits.is_some_and(|limits| {
                mesh.attributes().skin.is_none()
                    && mesh.morph_targets().is_empty()
                    && !mesh.indices().is_empty()
                    && !live_targets
                    && material.custom.as_ref().is_none_or(|custom| {
                        custom.textures().all(|image| image.target().is_none())
                    })
                    && limits.standalone(mesh.aux().is_some(), material.custom.is_some())
            });

            let proxy = draw
                .multi
                .filter(|_| csm)
                .and_then(|_| record.scene.instances.shadow_proxy(draw.entity));
            let lod_count = 1 + draw.multi.map_or(0, |m| m.lod_count) + u32::from(proxy.is_some());
            let padding = proxy.filter(|_| far).map_or(0.0, |proxy| proxy.padding);
            let template_cost = || {
                index_ranges(mesh).count() as u32
                    + draw.multi.map_or(0, |m| m.lod_arguments as u32)
                    + proxy.map_or(0, |p| p.arguments)
            };
            // A dense host has a unique entity, one winding variant and complete bounds.
            // Keep scalar admission for any host that might split at a capacity limit.
            if eligible_indirect
                && slots.len() <= remaining_bounds as usize
                && slots.len() <= (remaining_slots / lod_count) as usize
                && remaining_groups > 0
                && let Some(rows) = record.scene.instances.dense_bounds(draw)
                && rows.len() == slots.len()
                && template_cost() <= remaining_templates
            {
                let group = self.pending_shadow_groups.len() as u32;
                let count = rows.len() as u32;
                self.pending_shadow_groups.push(PendingIndirectGroup {
                    sample_draw: slots[0],
                    instance_count: count,
                });
                driven
                    .shadow_scratch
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
                        material: (alpha == PsoAlphaMode::Mask || material.custom.is_some())
                            .then_some(draw.material),
                        alpha,
                        dithered: draw.dithered,
                        reflected: draw.reflected,
                        double_sided: draw.double_sided,
                        has_aux: mesh.aux().is_some(),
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
                                let group_index = self.pending_shadow_groups.len();
                                self.pending_shadow_groups.push(PendingIndirectGroup {
                                    sample_draw: index,
                                    instance_count: 0,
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
                        self.pending_shadow_groups[group_index].instance_count += 1;
                        remaining_bounds -= 1;
                        remaining_slots -= lod_count;
                        driven.shadow_scratch.bounds.push(ShadowInstanceBounds::new(
                            bounds,
                            index as u32,
                            group_index as u32,
                        ));
                        continue;
                    }
                }

                let visible_in = shadow_mask(
                    cameras,
                    dirty,
                    draw.bounds,
                    padding,
                    &resolution_for,
                    min_texels,
                );
                if visible_in != 0 {
                    let base_lod = record.batches.shadows.lod(record.scene, draw);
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
                        self.commands.push(prepared);
                        if let Some(cached) = cached {
                            *cached = Some(command);
                        }
                        command
                    };
                    if let Some(previous) = self.shadow_commands.last_mut()
                        && previous.command == command
                        && previous.visible_in == visible_in
                        && previous.base_lod == base_lod
                        && previous.slots.end == slot.start
                    {
                        previous.slots.end = slot.end;
                    } else {
                        self.shadow_commands
                            .try_reserve(1)
                            .map_err(|_| SHADOW_CAPACITY)?;
                        self.shadow_commands.push(ShadowCommand {
                            command,
                            visible_in,
                            base_lod,
                            slots: slot,
                        });
                    }
                }
            }
        }

        let scratch = &mut driven.shadow_scratch;
        let group_count = self.pending_shadow_groups.len();
        self.indirect_shadow_groups
            .truncate(group_count.min(scratch.groups.len()));
        scratch.groups.truncate(self.indirect_shadow_groups.len());
        let previous_templates = self
            .indirect_shadow_groups
            .last()
            .map_or(0, IndirectShadowGroup::template_end);
        scratch.templates.truncate(previous_templates);
        if group_count > 0 {
            let mut slot_cursor = 0u32;
            let additional = group_count - self.indirect_shadow_groups.len();
            self.indirect_shadow_groups
                .try_reserve(additional)
                .map_err(|_| SHADOW_CAPACITY)?;
            scratch
                .groups
                .try_reserve(additional)
                .map_err(|_| SHADOW_CAPACITY)?;
            for pending_index in 0..group_count {
                let sample_draw = self.pending_shadow_groups[pending_index].sample_draw;
                let instance_count = self.pending_shadow_groups[pending_index].instance_count;
                let command_index =
                    u32::try_from(self.commands.len()).map_err(|_| SHADOW_CAPACITY)?;
                self.commands.try_reserve(1).map_err(|_| SHADOW_CAPACITY)?;
                let mut prepared = self.command(
                    context,
                    mesh_ctx,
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
                let lod_count = prepared.lod_count();
                let draw = &record.scene.instances.draws[sample_draw];
                let mut thresholds = [f32::INFINITY; 2];
                if draw.multi.is_some() {
                    for (slot, level) in thresholds
                        .iter_mut()
                        .zip(record.scene.instances.multi_lods(draw.entity).take(2))
                    {
                        *slot = level.transition[0];
                    }
                }
                let levels = (0..lod_count).chain(prepared.has_proxy().then_some(3));
                let (_, first, base) = prepared.lod_mesh_offsets(record.scene, 0);
                // Admission already accounts for masks, limits and material changes.
                // Reuse only the identical prefix: all slot and argument bases depend on it.
                if let Some(old) = self.indirect_shadow_groups.get_mut(pending_index) {
                    if old.instance_count == instance_count
                        && old.lod_count == lod_count
                        && old.meshes[3].is_some() == prepared.has_proxy()
                        && old.offsets == (first, base)
                        && levels.clone().all(|level| {
                            let (mesh, _, _) = prepared.lod_mesh_offsets(record.scene, level);
                            old.meshes[level]
                                .as_ref()
                                .is_some_and(|cached| cached.as_ptr() == Arc::as_ptr(mesh))
                        })
                    {
                        old.command = command_index;
                        let group = &mut scratch.groups[pending_index];
                        group.lod_thresholds = thresholds;
                        group.proxy_padding = proxy_padding;
                        slot_cursor += instance_count * levels.count() as u32;
                        self.commands.push(prepared);
                        continue;
                    }
                    scratch.templates.truncate(old.lod_commands[0] as usize);
                    scratch.groups.truncate(pending_index);
                    self.indirect_shadow_groups.truncate(pending_index);
                }
                let mut meshes = [const { None }; 4];
                let mut lod_commands = [0u32; 4];
                let mut lod_submeshes = [0u32; 4];
                let mut lod_slot_bases = [0u32; 4];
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
                            submesh_count: if submesh_idx == 0 { submeshes } else { 0 },
                        });
                    }
                }
                scratch.groups.push(ShadowHostGroup {
                    lod_commands: [
                        lod_commands[0],
                        lod_commands[1],
                        lod_commands[2],
                        (lod_count - 1) as u32,
                    ],
                    lod_slot_bases,
                    lod_thresholds: thresholds,
                    proxy_command: lod_commands[3],
                    proxy_padding,
                });
                self.commands.push(prepared);
                self.indirect_shadow_groups.push(IndirectShadowGroup {
                    meshes,
                    offsets: (first, base),
                    command: command_index,
                    lod_count,
                    lod_commands,
                    lod_submeshes,
                    lod_slot_bases,
                    instance_count,
                });
            }
            scratch.slots_per_layer = slot_cursor;
            for (index, camera) in cameras.iter().enumerate() {
                if dirty & (1 << index) == 0 {
                    continue;
                }
                scratch.layers.push(ShadowLayerCamera::new(
                    index as u32,
                    camera.relative_clip,
                    camera.origin,
                    resolution_for(index),
                    min_texels,
                    lod_bias_for(index),
                ));
            }
        }
        Ok(())
    }
}

const SHADOW_CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D shadow draw commands");

// Extraction emits each host in ordinal order, even after dense slot compaction.
#[derive(Default)]
struct HostCommands {
    entity: Option<nara_ecs::Entity>,
    variants: [Option<u32>; 4],
}
impl HostCommands {
    fn slot(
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

/// A lightweight span into the pass's shared draw command array.
pub(super) struct ShadowCommand {
    command: u32,
    visible_in: u64,
    base_lod: u8,
    slots: Range<u32>,
}

fn record_indirect_shadow_groups(
    pass: &mut wgpu::RenderPass<'_>,
    commands: &[DrawCommand],
    groups: &[IndirectShadowGroup],
    views: &PbrViewGroups,
    offset: u32,
    indirect: ShadowIndirectView<'_>,
    (layer, min_lod_bias, far): (u32, usize, bool),
) -> Result<usize, WgpuRenderError> {
    let mut state = crate::gpu::draw::DrawState::default();
    let mut bound_view = None;
    let mut draws = 0;
    for group in groups {
        let draw = &commands[group.command as usize];
        if bound_view != Some(draw.view) {
            pass.set_bind_group(0, views.get(draw.view)?, &[offset]);
            bound_view = Some(draw.view);
        }
        let first_lod = min_lod_bias.min(group.lod_count - 1);
        let levels = if far && draw.has_proxy() {
            3..4
        } else {
            first_lod..group.lod_count
        };
        for level in levels {
            if !draw.bind_shadow_mesh(&mut state, pass, level, Some(indirect.clear_custom_group)) {
                continue;
            }
            draws += indirect.draw(
                pass,
                layer,
                group.lod_commands[level],
                group.lod_submeshes[level],
                group.lod_slot_bases[level],
                group.instance_count,
            );
        }
        draw.unbind_aux(pass);
    }
    Ok(draws)
}

fn layer_spans(
    spans: &[ShadowCommand],
    layer: usize,
    bias: bool,
    effective: impl Fn(u32, usize) -> usize,
) -> impl Iterator<Item = (u32, usize, Range<u32>)> {
    let mut visible = spans
        .iter()
        .filter(move |span| span.visible_in & (1 << layer) != 0)
        .map(move |span| {
            (
                span.command,
                effective(span.command, cascade_lod(span.base_lod, layer, bias)),
                span.slots.clone(),
            )
        })
        .peekable();
    std::iter::from_fn(move || {
        let (command, lod, mut slots) = visible.next()?;
        while let Some((_, _, next)) = visible.next_if(|(id, level, range)| {
            *id == command && *level == lod && range.start == slots.end
        }) {
            slots.end = next.end;
        }
        Some((command, lod, slots))
    })
}

fn record_spans(
    pass: &mut wgpu::RenderPass<'_>,
    scene: &super::Scene,
    commands: &[DrawCommand],
    spans: &[ShadowCommand],
    views: &PbrViewGroups,
    offset: u32,
    (layer, bias): (usize, bool),
) -> Result<usize, WgpuRenderError> {
    let mut state = crate::gpu::draw::DrawState::default();
    let mut bound_view = None;
    let mut bound = None;
    let mut draws = 0;
    for (command, lod, slots) in layer_spans(spans, layer, bias, |id, lod| {
        commands[id as usize].effective_lod(lod, layer)
    }) {
        let draw = &commands[command as usize];
        if bound != Some((command, lod)) {
            if bound_view != Some(draw.view) {
                pass.set_bind_group(0, views.get(draw.view)?, &[offset]);
                bound_view = Some(draw.view);
            }
            if !draw.bind_shadow_mesh(&mut state, pass, lod, None) {
                bound = None;
                continue;
            }
            bound = Some((command, lod));
        }
        draws += draw.draw_bound_lod(pass, scene, slots, lod);
    }
    Ok(draws)
}

fn shadow_mask(
    cameras: &[ShadowCamera],
    dirty: u64,
    bounds: Option<Aabb3d>,
    proxy_padding: f32,
    resolution_for: &impl Fn(usize) -> [f32; 2],
    min_texels: f32,
) -> u64 {
    const _: () = assert!(local_shadows::MAX_TILES <= u64::BITS);
    cameras.iter().enumerate().fold(0, |mask, (index, camera)| {
        if dirty & (1 << index) == 0 {
            return mask;
        }
        let bounds = if index == 2 && proxy_padding > 0.0 {
            bounds.and_then(|b| super::instances::pad_vertex_bounds(b, proxy_padding))
        } else {
            bounds
        };
        let visible = bounds.is_none_or(|bounds| {
            if !camera.intersects(bounds) {
                return false;
            }
            if min_texels > 0.0
                && let Some(relative) =
                    bounds.transformed(Affine3A::from_translation(-camera.origin))
                && too_small_projected(
                    relative,
                    camera.relative_clip,
                    resolution_for(index),
                    min_texels,
                )
            {
                return false;
            }
            true
        });
        if visible { mask | (1 << index) } else { mask }
    })
}

pub(super) fn distance_lod(
    bounds: Option<Aabb3d>,
    eye: nara_core::Vec3,
    scale: f32,
    thresholds: impl Iterator<Item = f32>,
) -> u8 {
    let Some(bounds) = bounds.filter(|_| scale > 0.0) else {
        return 0;
    };
    let distance =
        (eye.distance(bounds.center()) - bounds.half_extents().length()).max(0.0) * scale;
    thresholds
        .take(2)
        .take_while(|min| distance >= *min)
        .count() as u8
}
fn cascade_lod(base: u8, layer: usize, bias: bool) -> usize {
    usize::from(base).max(if bias { layer.min(2) } else { 0 })
}
#[cfg(test)]
#[path = "../../tests/unit/gpu/shadow_pass_tests.rs"]
mod tests;
