use std::{ops::Range, sync::Arc};

use nara_core::{Aabb3d, Affine3A};
use nara_pbr_shader::PsoAlphaMode;
use nara_render_core::gpu::{
    RenderPassContext, ViewPassResources, WgpuRenderError, mesh_asset::index_ranges,
};

use crate::{
    FeatureHook, RenderFeature3dPrepare, RenderFeature3dShadowCasterView,
    render_feature::RenderFeature3dLocalShadowView,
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
    command: u32,
    lod_count: usize,
    lod_commands: [u32; 3],
    lod_submeshes: [u32; 3],
    lod_slot_bases: [u32; 3],
    instance_count: u32,
}

impl DeviceData {
    pub(super) fn record_cascades(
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
    ) -> Result<(), WgpuRenderError> {
        let attachment = graph.write(texture::CSM)?;
        let texture = attachment.texture.ok_or(WgpuRenderError::DeviceLost)?;
        let id = attachment
            .allocation_id
            .ok_or(WgpuRenderError::DeviceLost)?;
        self.shadow_layers.retain(|(id, _), _| id.is_live());
        let cameras = record.data.cascades(record.view.id);
        let cascade_res = texture.width() as f32;
        let cascade_bias = record.scene.shadow_config.cascade_lod_bias;
        let resolutions = |_: usize| [cascade_res, cascade_res];
        let lod_biases = |layer: usize| if cascade_bias { layer.min(2) as u32 } else { 0 };
        self.prepare_shadow_commands(context, record, driven, cameras, resolutions, lod_biases)?;
        let views = self.shadow_view_groups(context.device, record)?;
        let indirect_shadows = if !driven.shadow_scratch.is_empty() {
            Some(driven.cull_shadows(
                context,
                record.view.id,
                ShadowTarget::Csm,
                record.batches.shadows.eye(),
                record.scene.shadow_config.lod_distance_scale,
            )?)
        } else {
            None
        };
        let mut draws = 0;
        let casts = |feature: &dyn crate::RenderFeature3d| {
            feature
                .descriptor()
                .flags
                .contains(crate::FeatureFlags::CAST_SHADOWS)
                && feature.is_active_for_view(record.view)
        };
        for (layer, camera) in cameras.iter().enumerate() {
            #[cfg(feature = "debug-draw")]
            context.record_shadow_frustum(
                camera.projection.relative_to(nara_core::Vec3::ZERO),
                nara_core::Color::rgb(1.0, 0.52, 0.14),
            );
            let depth = self
                .shadow_layers
                .entry((id, layer as u32))
                .or_insert_with(|| {
                    texture.create_view(&wgpu::TextureViewDescriptor {
                        label: Some("nara_3d_shadow_layer"),
                        dimension: Some(wgpu::TextureViewDimension::D2),
                        aspect: wgpu::TextureAspect::DepthOnly,
                        base_array_layer: layer as u32,
                        array_layer_count: Some(1),
                        ..Default::default()
                    })
                });
            let mut feature_view = feature_base.build(context.target.format, None, None, None);
            feature_view.sample_count = 1;
            let cascade = RenderFeature3dShadowCasterView {
                camera: feature_view,
                cascade_index: layer,
                projection: camera.projection,
                resolution: texture.width(),
                tile: None,
            };
            let mut gpu = RenderFeature3dPrepare {
                context,
                scratch: None,
                scene_lighting_layout: None,
            };
            for (index, feature) in features
                .iter_mut()
                .flat_map(|stage| stage.iter_mut().enumerate())
                .filter(|(_, f)| casts(f.as_ref()))
            {
                let mut board = crate::ViewBlackboard::new(
                    metadata,
                    graph,
                    &cascade.camera,
                    feature.as_ref(),
                    index,
                    FeatureHook::ShadowPrepare,
                );
                feature.prepare_shadow_cascade(&cascade, &mut gpu, &mut board)?;
            }
            let mut pass = begin_depth_pass(context.encoder, "nara_3d_shadow_cascade", depth);
            pass.set_bind_group(1, &record.data.geometry, &[]);
            if let Some(indirect) = indirect_shadows {
                draws += record_indirect_shadow_groups(
                    &mut pass,
                    &self.commands,
                    &self.indirect_shadow_groups,
                    &views,
                    camera.offset,
                    indirect,
                    (layer as u32, lod_biases(layer) as usize),
                )?;
            }
            draws += record_spans(
                &mut pass,
                record.scene,
                &self.commands,
                &self.shadow_commands,
                &views,
                camera.offset,
                (layer, cascade_bias),
            )?;
            for (index, feature) in features
                .iter_mut()
                .flat_map(|stage| stage.iter_mut().enumerate())
                .filter(|(_, f)| casts(f.as_ref()))
            {
                let size = cascade.resolution;
                pass.set_viewport(0.0, 0.0, size as f32, size as f32, 0.0, 1.0);
                pass.set_scissor_rect(0, 0, size, size);
                let mut board = crate::ViewBlackboard::new(
                    metadata,
                    graph,
                    &cascade.camera,
                    feature.as_ref(),
                    index,
                    FeatureHook::ShadowDraw,
                );
                feature.shadow_cascade(&cascade, &mut pass, &mut board)?;
            }
        }
        context.record_draw_calls(draws);
        self.commands.clear();
        self.shadow_commands.clear();
        self.indirect_shadow_groups.clear();
        Ok(())
    }

    pub(super) fn record_atlas(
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
    ) -> Result<(), WgpuRenderError> {
        let (layout, cameras) =
            record
                .data
                .local_atlas(record.view.id)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "3D shadow atlas requires a tile layout",
                ))?;
        let depth = graph.write(texture::ATLAS)?.target;
        let resolutions = |index: usize| {
            let vp = layout.tile(index as u32);
            [vp.physical_width as f32, vp.physical_height as f32]
        };
        let lod_biases = |_: usize| 0u32;
        self.prepare_shadow_commands(context, record, driven, cameras, resolutions, lod_biases)?;
        let views = self.shadow_view_groups(context.device, record)?;
        let indirect_shadows = if !driven.shadow_scratch.is_empty() {
            Some(driven.cull_shadows(
                context,
                record.view.id,
                ShadowTarget::Atlas,
                record.batches.shadows.eye(),
                record.scene.shadow_config.lod_distance_scale,
            )?)
        } else {
            None
        };
        let make_tile = |index: usize, camera: &ShadowCamera, format| {
            let viewport = layout.tile(index as u32);
            let mut view = feature_base.build(format, None, None, None);
            view.sample_count = 1;
            RenderFeature3dLocalShadowView {
                camera: view,
                cascade_index: index,
                projection: camera.projection,
                resolution: viewport.physical_width,
                tile: Some(viewport),
            }
        };
        let has_csm = !record.data.cascades(record.view.id).is_empty();
        let active = |feature: &dyn crate::RenderFeature3d| {
            feature
                .descriptor()
                .flags
                .contains(crate::FeatureFlags::CAST_LOCAL_SHADOWS)
                && super::schedule::feature_active(feature, record.view, has_csm)
        };
        let format = context.target.format;
        for (index, camera) in cameras.iter().enumerate() {
            for stage in features.iter_mut() {
                for (feature_index, feature) in stage
                    .iter_mut()
                    .enumerate()
                    .filter(|(_, f)| active(f.as_ref()))
                {
                    let tile = make_tile(index, camera, format);
                    let mut board = crate::ViewBlackboard::new(
                        metadata,
                        graph,
                        &tile.camera,
                        feature.as_ref(),
                        feature_index,
                        FeatureHook::LocalShadow,
                    );
                    let mut gpu = RenderFeature3dPrepare {
                        context,
                        scratch: None,
                        scene_lighting_layout: None,
                    };
                    feature.prepare_local_shadow(&tile, &mut gpu, &mut board)?;
                }
            }
        }
        #[cfg(feature = "debug-draw")]
        for camera in cameras {
            context.record_shadow_frustum(
                camera.projection.relative_to(nara_core::Vec3::ZERO),
                nara_core::Color::rgb(0.28, 0.75, 1.0),
            );
        }
        let mut pass = begin_depth_pass(context.encoder, "nara_3d_local_shadow_atlas", depth.view);
        let mut draws = 0;
        for (index, camera) in cameras.iter().enumerate() {
            let viewport = layout.tile(index as u32);
            set_viewport(&mut pass, viewport);
            pass.set_bind_group(1, &record.data.geometry, &[]);
            if let Some(indirect) = indirect_shadows {
                draws += record_indirect_shadow_groups(
                    &mut pass,
                    &self.commands,
                    &self.indirect_shadow_groups,
                    &views,
                    camera.offset,
                    indirect,
                    (index as u32, 0),
                )?;
            }
            draws += record_spans(
                &mut pass,
                record.scene,
                &self.commands,
                &self.shadow_commands,
                &views,
                camera.offset,
                (index, false),
            )?;
            for stage in features.iter_mut() {
                for (feature_index, feature) in stage
                    .iter_mut()
                    .enumerate()
                    .filter(|(_, f)| active(f.as_ref()))
                {
                    set_viewport(&mut pass, viewport);
                    let tile = make_tile(index, camera, format);
                    let mut board = crate::ViewBlackboard::new(
                        metadata,
                        graph,
                        &tile.camera,
                        feature.as_ref(),
                        feature_index,
                        FeatureHook::LocalShadow,
                    );
                    feature.local_shadow(&tile, &mut pass, &mut board)?;
                }
            }
        }
        drop(pass);
        context.record_draw_calls(draws);
        self.commands.clear();
        self.shadow_commands.clear();
        self.indirect_shadow_groups.clear();
        Ok(())
    }

    fn shadow_view_groups(
        &self,
        device: &wgpu::Device,
        record: ViewRecord<'_>,
    ) -> Result<PbrViewGroups, WgpuRenderError> {
        let mut views = PbrViewGroups::default();
        views.prepare(self.commands.iter().map(|command| command.view), |key| {
            record
                .data
                .camera_view(device, &self.pipelines, record.view.id, key)
        })?;
        Ok(views)
    }

    fn prepare_shadow_commands(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        driven: &mut GpuDriven,
        cameras: &[ShadowCamera],
        resolution_for: impl Fn(usize) -> [f32; 2],
        lod_bias_for: impl Fn(usize) -> u32,
    ) -> Result<(), WgpuRenderError> {
        self.commands.clear();
        self.shadow_commands.clear();
        self.indirect_shadow_groups.clear();
        self.indirect_shadow_map.clear();
        self.pending_shadow_groups.clear();
        driven.shadow_scratch.clear();

        let min_texels = driven.config.resolved_shadow_min_texels();
        let limits = driven.shadow_limits().filter(|_| !cameras.is_empty());
        let layer_count = cameras.len() as u64;
        let max_slots_per_layer = limits.map_or(0u32, |limits| {
            let max_total = limits.max_storage_bytes / INDIRECT_INSTANCE_STRIDE;
            (max_total / layer_count.max(1)).min(u64::from(u32::MAX / 2)) as u32
        });
        let max_templates = limits.map_or(0u32, |limits| {
            let arg_stride = std::mem::size_of::<wgpu::util::DrawIndexedIndirectArgs>() as u64;
            let max_flat = limits.max_storage_bytes / (2 * arg_stride);
            (max_flat / layer_count.max(1)).min(u64::from(u32::MAX / 4)) as u32
        });
        let max_bounds = limits.map_or(0u32, |limits| {
            (limits.max_storage_bytes / std::mem::size_of::<ShadowInstanceBounds>() as u64)
                .min(u64::from(u32::MAX / 2)) as u32
        });
        let max_groups = limits.map_or(0u32, |limits| {
            (limits.max_storage_bytes / std::mem::size_of::<ShadowHostGroup>() as u64)
                .min(u64::from(u32::MAX / 2)) as u32
        });

        let mut remaining_slots = max_slots_per_layer;
        let mut remaining_templates = max_templates;
        let mut remaining_bounds = max_bounds;
        let mut remaining_groups = max_groups;
        let mut host = HostCommands::default();
        let mesh_ctx = (
            record.scene,
            driven.cull_limits().map(|_| &driven.pool),
            record.frame,
            false,
            false,
        );

        for &index in &record.scene.instances.order {
            let draw = &record.scene.instances.draws[index];
            if !record.batches.visibility.includes(draw)
                || !shadows::casts_shadow(record.scene, draw)
            {
                continue;
            }
            let material = record.scene.instances.materials.get(draw.material);
            let mesh = &draw.mesh.0;
            let alpha = shadows::coverage_alpha(material.alpha, draw.route.stock_transmission);
            let eligible_indirect = limits.is_some_and(|limits| {
                draw.bounds.is_some()
                    && mesh.attributes().skin.is_none()
                    && mesh.morph_targets().is_empty()
                    && !mesh.indices().is_empty()
                    && material.images.targets().next().is_none()
                    && material.custom.as_ref().is_none_or(|custom| {
                        custom.textures().all(|image| image.target().is_none())
                    })
                    && limits.standalone(mesh.aux().is_some(), material.custom.is_some())
            });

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
                let (lod_count, template_cost) = if draw.multi.is_some() {
                    let mut count = 1u32;
                    let mut submeshes = index_ranges(mesh).count() as u32;
                    for lod in record.scene.instances.multi_lods(draw.entity).take(2) {
                        count += 1;
                        submeshes += index_ranges(&lod.mesh.0).count() as u32;
                    }
                    (count, submeshes)
                } else {
                    (1u32, index_ranges(mesh).count() as u32)
                };
                let existing = self.indirect_shadow_map.get(&key).copied();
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
                            self.indirect_shadow_map.insert(key, group_index);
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

            let visible_in = shadow_mask(cameras, draw.bounds, &resolution_for, min_texels);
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
                    let prepared = self.command(
                        context,
                        mesh_ctx,
                        index,
                        DrawPass::Shadow,
                        (None, None),
                        false,
                    )?;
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

        if !self.pending_shadow_groups.is_empty() {
            let mut slot_cursor = 0u32;
            let group_count = self.pending_shadow_groups.len();
            self.indirect_shadow_groups
                .try_reserve(group_count)
                .map_err(|_| SHADOW_CAPACITY)?;
            driven
                .shadow_scratch
                .groups
                .try_reserve(group_count)
                .map_err(|_| SHADOW_CAPACITY)?;
            for pending_index in 0..group_count {
                let sample_draw = self.pending_shadow_groups[pending_index].sample_draw;
                let instance_count = self.pending_shadow_groups[pending_index].instance_count;
                let command_index =
                    u32::try_from(self.commands.len()).map_err(|_| SHADOW_CAPACITY)?;
                self.commands.try_reserve(1).map_err(|_| SHADOW_CAPACITY)?;
                let prepared = self.command(
                    context,
                    mesh_ctx,
                    sample_draw,
                    DrawPass::Shadow,
                    (None, None),
                    true,
                )?;
                let lod_count = prepared.lod_count();
                let mut lod_commands = [0u32; 3];
                let mut lod_submeshes = [0u32; 3];
                let mut lod_slot_bases = [0u32; 3];
                for level in 0..lod_count {
                    let (mesh, first_index_base, base_vertex) =
                        prepared.lod_mesh_offsets(record.scene, level);
                    let submeshes = index_ranges(mesh).count() as u32;
                    lod_commands[level] = driven.shadow_scratch.templates.len() as u32;
                    lod_submeshes[level] = submeshes;
                    lod_slot_bases[level] = slot_cursor;
                    slot_cursor += instance_count;
                    for (submesh_idx, range) in index_ranges(mesh).enumerate() {
                        driven.shadow_scratch.templates.push(ShadowDrawTemplate {
                            index_count: range.end - range.start,
                            first_index: first_index_base + range.start,
                            base_vertex,
                            submesh_count: if submesh_idx == 0 { submeshes } else { 0 },
                        });
                    }
                }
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
                driven.shadow_scratch.groups.push(ShadowHostGroup {
                    lod_commands: [
                        lod_commands[0],
                        lod_commands[1],
                        lod_commands[2],
                        (lod_count - 1) as u32,
                    ],
                    lod_slot_bases: [lod_slot_bases[0], lod_slot_bases[1], lod_slot_bases[2], 0],
                    lod_thresholds: thresholds,
                    _pad: [0; 2],
                });
                self.commands.push(prepared);
                self.indirect_shadow_groups.push(IndirectShadowGroup {
                    command: command_index,
                    lod_count,
                    lod_commands,
                    lod_submeshes,
                    lod_slot_bases,
                    instance_count,
                });
            }
            driven.shadow_scratch.slots_per_layer = slot_cursor;
            for (index, camera) in cameras.iter().enumerate() {
                driven.shadow_scratch.layers.push(ShadowLayerCamera::new(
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
    (layer, min_lod_bias): (u32, usize),
) -> Result<usize, WgpuRenderError> {
    let mut bound_view = None;
    let mut draws = 0;
    for group in groups {
        let draw = &commands[group.command as usize];
        if bound_view != Some(draw.view) {
            pass.set_bind_group(0, views.get(draw.view)?, &[offset]);
            bound_view = Some(draw.view);
        }
        let first_lod = min_lod_bias.min(group.lod_count - 1);
        for level in first_lod..group.lod_count {
            if !draw.bind_shadow_indirect(pass, level, indirect.clear_custom_group) {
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
    let mut bound_view = None;
    let mut bound = None;
    let mut draws = 0;
    for (command, lod, slots) in layer_spans(spans, layer, bias, |id, lod| {
        commands[id as usize].effective_lod(lod)
    }) {
        let draw = &commands[command as usize];
        if bound != Some((command, lod)) {
            if bound_view != Some(draw.view) {
                pass.set_bind_group(0, views.get(draw.view)?, &[offset]);
                bound_view = Some(draw.view);
            }
            if !draw.bind_shadow_lod(pass, lod) {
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
    bounds: Option<Aabb3d>,
    resolution_for: &impl Fn(usize) -> [f32; 2],
    min_texels: f32,
) -> u64 {
    const _: () = assert!(local_shadows::MAX_TILES <= u64::BITS);
    cameras.iter().enumerate().fold(0, |mask, (index, camera)| {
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
mod tests {
    use super::*;
    use nara_core::Vec3;
    #[test]
    fn host_variants_share_commands_across_gaps_and_merge_only_visible_adjacent_slots() {
        let mut host = HostCommands::default();
        let mut count = 0;
        let mut spans = Vec::new();
        for (start, visible_in, base_lod) in [(0, 5, 0), (1, 6, 1), (2, 7, 2), (5, 4, 1)] {
            let command = *host
                .slot(nara_ecs::Entity::PLACEHOLDER, false, false)
                .get_or_insert_with(|| {
                    count += 1;
                    count - 1
                });
            spans.push(ShadowCommand {
                command,
                visible_in,
                base_lod,
                slots: start..start + 1,
            });
        }
        assert_eq!(count, 1);
        assert!(
            host.slot(nara_ecs::Entity::PLACEHOLDER, true, false)
                .is_none()
        );
        assert_eq!(
            layer_spans(&spans, 2, true, |_, l| l).collect::<Vec<_>>(),
            [(0, 2, 0..3), (0, 2, 5..6)]
        );
        assert_eq!(layer_spans(&spans, 2, false, |_, l| l).count(), 4);
        assert_eq!(
            layer_spans(&spans, 0, false, |_, _| 0).collect::<Vec<_>>(),
            [(0, 0, 0..1), (0, 0, 2..3)]
        );
    }
    #[test]
    fn shadow_distance_and_cascade_bias() {
        let level = |x: f32, scale| {
            distance_lod(
                Aabb3d::new(Vec3::X * (x - 1.0), Vec3::X * (x + 1.0)),
                Vec3::ZERO,
                scale,
                [10., 20.].into_iter(),
            )
        };
        for (x, base) in [(1., 0), (10., 0), (11., 1), (21., 2)] {
            assert_eq!(level(x, 1.), base);
            assert_eq!(cascade_lod(base, 0, true), usize::from(base));
            assert_eq!(cascade_lod(base, 1, true), usize::from(base.max(1)));
            assert_eq!(cascade_lod(base, 2, true), 2);
            assert_eq!(cascade_lod(level(x, 0.), 2, false), 0);
        }
        assert_eq!(level(11., 2.), 2);
        assert_eq!(
            crate::ShadowConfig3d {
                lod_distance_scale: f32::NAN,
                ..Default::default()
            }
            .resolved()
            .lod_distance_scale,
            1.
        );
    }
}
