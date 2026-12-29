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
    begin_depth_pass, begin_depth_pass_with_load,
    draw::DrawState,
    frame::{PbrViewGroups, ShadowCamera},
    gpu_driven::{
        GpuDriven, INDIRECT_INSTANCE_STRIDE, ShadowDrawTemplate, ShadowHostGroup,
        ShadowIndirectView, ShadowInstanceBounds, ShadowLayerCamera, ShadowTarget,
    },
    local_shadows,
    schedule::texture,
    set_viewport,
    shadows::{self, CascadeAction},
};

// Packed mobility filter flags shared with `shaders/shadow_cull.wesl`.
const SHADOW_LAYER_FILTER_STATIC: u32 = 1 << 8;
const SHADOW_LAYER_FILTER_DYNAMIC: u32 = 2 << 8;
const SHADOW_LAYER_FREEZE_LOD: u32 = 1 << 10;
const SHADOW_GROUP_STATIC_BIT: u32 = 1 << 8;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct IndirectShadowKey {
    entity: Option<nara_ecs::Entity>,
    mesh: usize,
    binding: Option<super::instances::MaterialBindingKey>,
    alpha: PsoAlphaMode,
    dithered: bool,
    reflected: bool,
    double_sided: bool,
    has_aux: bool,
    is_static: bool,
}

pub(super) struct PendingIndirectGroup {
    sample_draw: usize,
    instance_count: u32,
    is_static: bool,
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
    is_static: bool,
}

#[derive(Clone, Copy)]
enum ShadowPassMode {
    Combined {
        dirty: u64,
        csm: bool,
    },
    SplitCsm {
        static_dirty: u64,
        dynamic_dirty: u64,
        anchor_eyes: [nara_core::Vec3; shadows::CASCADE_COUNT],
    },
}

#[derive(Default)]
struct PreparedShadowLayers {
    static_compact: [Option<u32>; shadows::CASCADE_COUNT],
    dynamic_compact: [Option<u32>; shadows::CASCADE_COUNT],
}

impl IndirectShadowGroup {
    fn template_end(&self) -> usize {
        (self.lod_commands[0] + self.lod_submeshes.iter().sum::<u32>()) as usize
    }
}

/// Feature slots are global for stability tracking, but blackboard indices are stage-local.
struct ShadowLayerOperation<'a, 'view, 'features> {
    features: &'a mut [FeatureSlice<'features>],
    metadata: &'a mut crate::ViewMetadata,
    graph: ViewPassResources<'view>,
    camera: &'a crate::RenderFeature3dView<'view>,
}

impl ShadowLayerOperation<'_, '_, '_> {
    fn visit(
        &mut self,
        hook: FeatureHook,
        enabled: impl Fn(usize, &dyn crate::RenderFeature3d) -> bool,
        mut call: impl FnMut(
            &mut dyn crate::RenderFeature3d,
            &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError>,
    ) -> Result<(), WgpuRenderError> {
        for (slot, (index, feature)) in self
            .features
            .iter_mut()
            .flat_map(|stage| stage.iter_mut().enumerate())
            .enumerate()
        {
            if enabled(slot, feature.as_ref()) {
                let mut board = crate::ViewBlackboard::new(
                    self.metadata,
                    self.graph,
                    self.camera,
                    feature.as_ref(),
                    index,
                    hook,
                );
                call(feature.as_mut(), &mut board)?;
            }
        }
        Ok(())
    }

    fn cascade(
        &mut self,
        context: &mut RenderPassContext<'_>,
        cascade: &RenderFeature3dShadowCasterView<'_>,
        depth: &wgpu::TextureView,
        features: &[crate::ShadowStability],
        pass_static: Option<bool>,
        draw: impl FnOnce(&mut wgpu::RenderPass<'_>) -> Result<(), WgpuRenderError>,
    ) -> Result<(), WgpuRenderError> {
        use crate::ShadowStability::{Dynamic, Inactive, Stable};
        let enabled = |slot: usize, _: &dyn crate::RenderFeature3d| match pass_static {
            Some(true) => matches!(features[slot], Stable { .. }),
            Some(false) => features[slot] == Dynamic,
            None => features[slot] != Inactive,
        };
        let (label, load) = cascade_attachment(pass_static);
        let mut gpu = super::record::feature_prepare(context);
        self.visit(FeatureHook::ShadowPrepare, enabled, |f, board| {
            f.prepare_shadow_cascade(cascade, &mut gpu, board)
        })?;
        let mut pass = begin_depth_pass_with_load(context.encoder, label, depth, load);
        draw(&mut pass)?;
        let side = cascade.resolution;
        self.visit(FeatureHook::ShadowDraw, enabled, |f, board| {
            pass.set_viewport(0., 0., side as f32, side as f32, 0., 1.);
            pass.set_scissor_rect(0, 0, side, side);
            f.shadow_cascade(cascade, &mut pass, board)
        })
    }
}

fn cascade_attachment(pass_static: Option<bool>) -> (&'static str, wgpu::LoadOp<f32>) {
    match pass_static {
        Some(true) => ("nara_3d_shadow_cascade_static", wgpu::LoadOp::Clear(0.)),
        Some(false) => ("nara_3d_shadow_cascade_dynamic", wgpu::LoadOp::Load),
        None => ("nara_3d_shadow_cascade", wgpu::LoadOp::Clear(0.)),
    }
}

enum CascadeStep<'a> {
    Draw(&'a wgpu::TextureView, Option<u32>, Option<bool>),
    Copy(&'a wgpu::Texture, &'a wgpu::Texture),
}

/// Keep static redraw, copy and dynamic overlay in the same layer encoder.
fn cascade_steps<'a>(
    cache: &'a shadows::Cache,
    prepared: &PreparedShadowLayers,
    dirty: u64,
    i: usize,
) -> impl Iterator<Item = CascadeStep<'a>> {
    use CascadeStep::*;
    let depth = &cache.depth.layers[i];
    let steps = if cache.static_mode {
        let action = cache.actions[i];
        let source = cache
            .static_depth
            .as_ref()
            .expect("static CSM depth texture");
        [
            action.needs_static_redraw().then_some(Draw(
                &source.layers[i],
                prepared.static_compact[i],
                Some(true),
            )),
            action
                .needs_copy()
                .then_some(Copy(source.view.texture(), cache.depth.view.texture())),
            action.needs_dynamic_overlay().then_some(Draw(
                depth,
                prepared.dynamic_compact[i],
                Some(false),
            )),
        ]
    } else {
        [
            Some(Draw(depth, Some(compact_layer(dirty, i)), None)),
            None,
            None,
        ]
    };
    steps.into_iter().flatten()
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
        let mode = match cache.as_ref() {
            Some(c) if c.static_mode => {
                let mut static_dirty = 0u64;
                let mut dynamic_dirty = 0u64;
                for (i, &action) in c.actions.iter().enumerate() {
                    if action.needs_static_redraw() {
                        static_dirty |= 1 << i;
                    }
                    if action.needs_dynamic_overlay() {
                        dynamic_dirty |= 1 << i;
                    }
                }
                ShadowPassMode::SplitCsm {
                    static_dirty,
                    dynamic_dirty,
                    anchor_eyes: c.anchor_eyes(record.batches.shadows.eye()),
                }
            }
            _ => ShadowPassMode::Combined {
                dirty,
                csm: layout.is_none(),
            },
        };
        let prepared_layers = self.prepare_shadow_commands(
            context,
            record,
            driven,
            (cameras, mode),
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
        let mut draws = 0;
        let draw_layer = |source: ShadowSource<'_>,
                          mut state,
                          pass: &mut wgpu::RenderPass<'_>,
                          i: usize,
                          compact: Option<u32>,
                          pass_static: Option<bool>|
         -> Result<_, WgpuRenderError> {
            let mut count = 0;
            let offset = cameras[i].offset;
            let commands = &self.commands;
            let groups = &self.indirect_shadow_groups;
            pass.set_bind_group(1, &record.data.geometry, &[]);
            if let (Some(args), Some(compact_idx)) = (indirect, compact) {
                let layer = (compact_idx, lod(i) as usize, layout.is_none() && i == 2);
                count += record_indirect_shadow_groups(
                    &mut state,
                    pass,
                    commands,
                    groups,
                    &views,
                    offset,
                    args,
                    layer,
                    pass_static,
                )?;
            }
            let spans = &self.shadow_commands;
            count += record_spans(
                pass,
                (&mut state, source),
                commands,
                spans,
                &views,
                offset,
                (i, bias, pass_static),
            )?;
            Ok((state, count))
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
        let mut operation = ShadowLayerOperation {
            features,
            metadata,
            graph,
            camera: &camera,
        };
        if let Some(layout) = layout {
            let enabled = |_: usize, f: &dyn crate::RenderFeature3d| active(f);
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
                operation.visit(hook, enabled, |f, board| {
                    f.prepare_local_shadow(&tile, &mut gpu, board)
                })?;
            }
            let depth = graph.write(texture::ATLAS)?.target.view;
            context.insert_debug_marker("3d.shadow_atlas");
            let mut pass = begin_depth_pass(context.encoder, "nara_3d_local_shadow_atlas", depth);
            let mut state = DrawState::resume(record);
            for i in 0..cameras.len() {
                let tile = tile(i);
                let viewport = layout.tile(i as u32);
                set_viewport(&mut pass, viewport);
                let (next, count) = draw_layer(
                    ShadowSource::Scene(record.scene),
                    state,
                    &mut pass,
                    i,
                    Some(compact_layer(dirty, i)),
                    None,
                )?;
                state = next;
                draws += count;
                operation.visit(hook, enabled, |f, board| {
                    state.reset_bindings(&mut pass);
                    set_viewport(&mut pass, viewport);
                    f.local_shadow(&tile, &mut pass, board)
                })?;
            }
            state.finish(&mut pass, record);
        } else {
            let cache = cache.expect("directional shadow history");
            const CASCADE_LABELS: [&str; 4] = [
                "3d.csm.cascade_0",
                "3d.csm.cascade_1",
                "3d.csm.cascade_2",
                "3d.csm.cascade_3",
            ];
            let dirty_layers = (0..cameras.len()).filter(|&i| {
                if cache.static_mode {
                    cache.actions[i] != CascadeAction::ReuseFinal
                } else {
                    dirty & (1 << i) != 0
                }
            });
            let steps = |i| cascade_steps(&cache, &prepared_layers, dirty, i);
            #[cfg(not(target_family = "wasm"))]
            let parallel = if graph.threading_mode()
                == nara_render_settings::RenderThreadingMode::SameFrameParallel
                && dirty_layers.clone().nth(1).is_some()
                && dirty_layers.clone().all(|i| {
                    cache.features[i]
                        .iter()
                        .all(|f| *f == crate::ShadowStability::Inactive)
                }) {
                let layers: Vec<_> = dirty_layers.clone().collect();
                let labels: Vec<_> = layers.iter().map(|&i| CASCADE_LABELS[i]).collect();
                let mut commands = 0;
                for &i in &layers {
                    for step in steps(i) {
                        if let CascadeStep::Draw(_, compact, filter) = step {
                            commands += layer_spans_filtered(
                                &self.shadow_commands,
                                i,
                                bias,
                                filter,
                                |id, lod| self.commands[id as usize].effective_lod(lod, i),
                            )
                            .count();
                            if let Some((args, _)) = indirect.zip(compact) {
                                commands += args
                                    .runs
                                    .iter()
                                    .filter(|run| {
                                        filter.is_none_or(|want| {
                                            self.indirect_shadow_groups[run.batch_range.start]
                                                .is_static
                                                == want
                                        })
                                    })
                                    .count();
                            }
                        }
                    }
                }
                let results = if graph.can_record_parallel(layers.len(), commands) {
                    // Freeze mesh references only. Scene also contains owner-only IBL state.
                    let meshes: Vec<_> = self
                        .commands
                        .iter()
                        .map(|command| {
                            std::array::from_fn(|lod| {
                                (lod < command.lod_count() || (lod == 3 && command.has_proxy()))
                                    .then(|| &**command.lod_mesh_offsets(record.scene, lod).0)
                            })
                        })
                        .collect();
                    graph.record_parallel(
                        context,
                        &labels,
                        commands,
                        super::record::dispatch_commands,
                        |index, encoder| {
                            let i = layers[index];
                            let mut stats = super::MaterialSubmissionStats::default();
                            let mut draws = 0;
                            for step in steps(i) {
                                match step {
                                    CascadeStep::Copy(src, dst) => shadows::copy_cascade_layer(
                                        encoder, src, dst, i as u32, side,
                                    ),
                                    CascadeStep::Draw(depth, compact, filter) => {
                                        let (label, load) = cascade_attachment(filter);
                                        let mut pass =
                                            begin_depth_pass_with_load(encoder, label, depth, load);
                                        let (mut state, count) = draw_layer(
                                            ShadowSource::Prepared(&meshes),
                                            DrawState::default(),
                                            &mut pass,
                                            i,
                                            compact,
                                            filter,
                                        )?;
                                        state.clear_indirect_slots(&mut pass);
                                        super::record::add_draw_stats(&mut stats, state.stats);
                                        draws += count;
                                    }
                                }
                            }
                            Ok((draws, stats))
                        },
                    )?
                } else {
                    None
                };
                if let Some(results) = results {
                    let mut total = record.recording.submission.get();
                    for (count, delta) in results {
                        draws += count;
                        super::record::add_draw_stats(&mut total, delta);
                    }
                    record.recording.submission.set(total);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            #[cfg(target_family = "wasm")]
            let parallel = false;
            if !parallel {
                for i in dirty_layers {
                    context.insert_debug_marker(CASCADE_LABELS[i]);
                    let cascade = cascade(i);
                    context.record_sampled_scope(CASCADE_LABELS[i], |context| {
                        for step in steps(i) {
                            match step {
                                CascadeStep::Copy(src, dst) => shadows::copy_cascade_layer(
                                    context.encoder,
                                    src,
                                    dst,
                                    i as u32,
                                    side,
                                ),
                                CascadeStep::Draw(depth, compact, filter) => operation.cascade(
                                    context,
                                    &cascade,
                                    depth,
                                    &cache.features[i],
                                    filter,
                                    |pass| {
                                        let (state, count) = draw_layer(
                                            ShadowSource::Scene(record.scene),
                                            DrawState::resume(record),
                                            pass,
                                            i,
                                            compact,
                                            filter,
                                        )?;
                                        draws += count;
                                        state.finish(pass, record);
                                        Ok(())
                                    },
                                )?,
                            }
                        }
                        Ok::<(), WgpuRenderError>(())
                    })?;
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
        (cameras, mode): (&[ShadowCamera], ShadowPassMode),
        resolution_for: impl Fn(usize) -> [f32; 2],
        lod_bias_for: impl Fn(usize) -> u32,
    ) -> Result<PreparedShadowLayers, WgpuRenderError> {
        self.commands.clear();
        self.shadow_commands.clear();
        self.indirect_shadow_map.clear();
        self.pending_shadow_groups.clear();
        // Keep the previous layout until admission supplies the new group sequence.
        driven.shadow_scratch.layers.clear();
        driven.shadow_scratch.bounds.clear();
        driven.shadow_scratch.slots_per_layer = 0;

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
        let bytes = limits.map_or(0, |l| l.max_storage_bytes);
        let capacity = |stride: u64, cap: u32| (bytes / stride).min(u64::from(cap)) as u32;
        // The shader indexes the flattened argument buffer in u32 words.
        let command_bytes = driven.shadow_command_bytes() * layers;
        let mut remaining_slots = capacity(INDIRECT_INSTANCE_STRIDE * layers, u32::MAX / 2);
        let mut remaining_templates = capacity(
            command_bytes,
            (u64::from(u32::MAX) * 4 / command_bytes) as u32,
        );
        // In the worst case every command starts a separate compaction workgroup.
        if driven.command_layout() == super::gpu_driven::CommandLayout::RunCounts {
            let grid =
                u64::from(context.device.limits().max_compute_workgroups_per_dimension).pow(2);
            remaining_templates = u64::from(remaining_templates).min(grid / layers) as u32;
        }
        let mut remaining_bounds = capacity(size_of::<ShadowInstanceBounds>() as u64, u32::MAX / 2);
        let mut remaining_groups = capacity(size_of::<ShadowHostGroup>() as u64, u32::MAX / 2);
        let mut host = HostCommands::default();
        let far = csm && combined_dirty & 4 != 0;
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
            let is_static = split_csm && shadows::is_static_shadow_caster(record.scene, draw);
            let active_dirty = if split_csm {
                if is_static {
                    if static_dirty == 0 {
                        continue;
                    }
                    static_dirty
                } else {
                    if dynamic_dirty == 0 {
                        continue;
                    }
                    dynamic_dirty
                }
            } else {
                combined_dirty
            };
            let material = record.scene.instances.materials.get(draw.material);
            let mesh = &draw.mesh.0;
            let alpha = shadows::coverage_alpha(material.alpha, draw.route.stock_transmission);
            // Custom displacement, live render targets and host-wide deforming meshes
            // can change without an ECS transform edit; SkinnedMultiMesh3d crowds use
            // per-instance palettes and qualify for GPU-driven indirect shadows.
            let live_targets = material.images.targets().next().is_some();
            let eligible_indirect = limits.is_some_and(|limits| {
                (mesh.attributes().skin.is_none() || draw.multi.is_some_and(|m| m.skinned))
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
            let padding = proxy
                .filter(|_| csm && active_dirty & 4 != 0)
                .map_or(0.0, |proxy| proxy.padding);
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
                    is_static,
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
                        is_static,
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
                                    is_static,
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
                    active_dirty,
                    draw.bounds,
                    padding,
                    &resolution_for,
                    min_texels,
                );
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
                        self.commands.push(prepared);
                        if let Some(cached) = cached {
                            *cached = Some(command);
                        }
                        command
                    };
                    let (lod_masks, bucket_count) =
                        if is_static && let Some(anchors) = split_anchors {
                            // Match `shadow_cull.wesl`: compute static MultiMesh LOD per cascade
                            // using each layer's own frozen camera anchor, and coalesce only
                            // layers whose computed base LOD agrees.
                            let mut thresholds = [f32::INFINITY; 2];
                            let mut threshold_count = 0usize;
                            if draw.multi.is_some() {
                                for (dst, lod) in thresholds
                                    .iter_mut()
                                    .zip(record.scene.instances.multi_lods(draw.entity).take(2))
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
                            let base_lod = record.batches.shadows.lod(record.scene, draw);
                            ([(visible_in, base_lod), (0, 0), (0, 0)], 1)
                        };
                    for &(layer_mask, base_lod) in &lod_masks[..bucket_count] {
                        let packed_lod = pack_span_lod(base_lod, is_static);
                        let tail_start = self.shadow_commands.len().saturating_sub(bucket_count);
                        if let Some(previous) = self.shadow_commands[tail_start..]
                            .iter_mut()
                            .rev()
                            .find(|previous| {
                                previous.command == command
                                    && previous.visible_in == layer_mask
                                    && previous.base_lod == packed_lod
                                    && previous.slots.end == slot.start
                            })
                        {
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
        let scratch = &mut driven.shadow_scratch;
        scratch.runs.clear();
        let group_count = self.pending_shadow_groups.len();
        if group_count > 1 {
            let remap = scratch
                .order
                .sort(
                    &mut self.pending_shadow_groups,
                    record.scene,
                    mesh_ctx.pool,
                    |id, custom| self.pipelines.frame_material(id, custom),
                    |group| {
                        (
                            group.sample_draw,
                            super::batch::DrawLayer::Opaque,
                            Some(group.is_static),
                        )
                    },
                )
                .map_err(WgpuRenderError::Capacity)?;
            for bounds in &mut scratch.bounds {
                bounds.group_index = remap[bounds.group_index as usize] as u32;
            }
        }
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
                let is_static = self.pending_shadow_groups[pending_index].is_static;
                let command_index =
                    u32::try_from(self.commands.len()).map_err(|_| SHADOW_CAPACITY)?;
                self.commands.try_reserve(1).map_err(|_| SHADOW_CAPACITY)?;
                // CSM and atlas passes can precede the first main-view cull upload.
                let draw = &record.scene.instances.draws[sample_draw];
                if !super::gpu_driven::standalone_indirect(record.scene, draw) {
                    driven
                        .pool
                        .ensure_uploaded(context, &draw.mesh, &mut self.vertex_scratch)?;
                }
                let mut prepared = self.command(
                    context,
                    super::draw::MeshDrawContext::new(
                        record.scene,
                        Some(&driven.pool),
                        record.frame,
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
                let lod_count = prepared.lod_count();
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
                let packed_lod_meta = ((lod_count - 1) as u32)
                    | if is_static {
                        SHADOW_GROUP_STATIC_BIT
                    } else {
                        0
                    };
                // Admission already accounts for masks, limits and material changes.
                // Reuse only the identical prefix: all slot and argument bases depend on it.
                if let Some(old) = self.indirect_shadow_groups.get_mut(pending_index) {
                    if old.instance_count == instance_count
                        && old.lod_count == lod_count
                        && old.is_static == is_static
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
                        group.lod_commands[3] = packed_lod_meta;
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
                            slot_base: lod_slot_bases[level],
                            submesh_count: if submesh_idx == 0 { submeshes } else { 0 },
                        });
                    }
                }
                scratch.groups.push(ShadowHostGroup {
                    lod_commands: [
                        lod_commands[0],
                        lod_commands[1],
                        lod_commands[2],
                        packed_lod_meta,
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
                    is_static,
                });
            }
            let mut previous = None;
            for (index, group) in self.indirect_shadow_groups.iter().enumerate() {
                let draw = &self.commands[group.command as usize];
                let sample =
                    &record.scene.instances.draws[self.pending_shadow_groups[index].sample_draw];
                let eligible = shared
                    && !(sample.multi.is_some()
                        && record.scene.instances.shadow_proxy(sample.entity).is_some());
                let merge = eligible
                    && previous.is_some_and(|(is_static, command)| {
                        is_static == group.is_static && draw.shares_state(command)
                    });
                previous = eligible.then_some((group.is_static, draw));
                for (level, &count) in group.lod_submeshes.iter().enumerate() {
                    if count != 0 {
                        let start = group.lod_commands[level];
                        super::gpu_driven::MegaIndirectRun::append(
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
            if split_csm {
                for (index, camera) in cameras.iter().enumerate() {
                    if static_dirty & (1 << index) != 0 {
                        prepared_layers.static_compact[index] = Some(scratch.layers.len() as u32);
                        scratch.layers.push(ShadowLayerCamera::new(
                            index as u32,
                            camera.relative_clip,
                            camera.origin,
                            resolution_for(index),
                            min_texels,
                            lod_bias_for(index)
                                | SHADOW_LAYER_FILTER_STATIC
                                | SHADOW_LAYER_FREEZE_LOD,
                        ));
                    }
                }
                for (index, camera) in cameras.iter().enumerate() {
                    if dynamic_dirty & (1 << index) != 0 {
                        prepared_layers.dynamic_compact[index] = Some(scratch.layers.len() as u32);
                        scratch.layers.push(ShadowLayerCamera::new(
                            index as u32,
                            camera.relative_clip,
                            camera.origin,
                            resolution_for(index),
                            min_texels,
                            lod_bias_for(index) | SHADOW_LAYER_FILTER_DYNAMIC,
                        ));
                    }
                }
            } else {
                for (index, camera) in cameras.iter().enumerate() {
                    if combined_dirty & (1 << index) == 0 {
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
        }
        Ok(prepared_layers)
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

const STATIC_SPAN_BIT: u8 = 0x80;

#[inline]
fn pack_span_lod(base_lod: u8, is_static: bool) -> u8 {
    (base_lod & 0x7f) | if is_static { STATIC_SPAN_BIT } else { 0 }
}

#[inline]
fn span_is_static(base_lod: u8) -> bool {
    (base_lod & STATIC_SPAN_BIT) != 0
}

#[inline]
fn unpack_span_lod(base_lod: u8) -> u8 {
    base_lod & 0x7f
}

/// A lightweight span into the pass's shared draw command array.
pub(super) struct ShadowCommand {
    command: u32,
    visible_in: u64,
    base_lod: u8,
    slots: Range<u32>,
}

#[allow(clippy::too_many_arguments)]
fn record_indirect_shadow_groups<'a>(
    state: &mut DrawState<'a>,
    pass: &mut wgpu::RenderPass<'_>,
    commands: &'a [DrawCommand],
    groups: &[IndirectShadowGroup],
    views: &PbrViewGroups,
    offset: u32,
    indirect: ShadowIndirectView<'a>,
    (layer, min_lod_bias, far): (u32, usize, bool),
    pass_static: Option<bool>,
) -> Result<usize, WgpuRenderError> {
    let mut bound_view = None;
    let mut draws = 0;
    for (index, run) in indirect.runs.iter().enumerate() {
        let group = &groups[run.batch_range.start];
        if pass_static.is_some_and(|want| group.is_static != want) {
            continue;
        }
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
        let level = run.level;
        if levels.contains(&level) {
            if !draw.bind_mesh_level(state, pass, level, Some(indirect.clear_custom_group)) {
                continue;
            }
            draws += indirect.draw_run(state, pass, layer, index, group.instance_count);
        }
        draw.unbind_aux(pass);
    }
    Ok(draws)
}

#[cfg(test)]
fn layer_spans(
    spans: &[ShadowCommand],
    layer: usize,
    bias: bool,
    effective: impl Fn(u32, usize) -> usize,
) -> impl Iterator<Item = (u32, usize, Range<u32>)> {
    layer_spans_filtered(spans, layer, bias, None, effective)
}

fn layer_spans_filtered(
    spans: &[ShadowCommand],
    layer: usize,
    bias: bool,
    pass_static: Option<bool>,
    effective: impl Fn(u32, usize) -> usize,
) -> impl Iterator<Item = (u32, usize, Range<u32>)> {
    let mut visible = spans
        .iter()
        .filter(move |span| {
            span.visible_in & (1 << layer) != 0
                && pass_static.is_none_or(|want| span_is_static(span.base_lod) == want)
        })
        .map(move |span| {
            (
                span.command,
                effective(
                    span.command,
                    cascade_lod(unpack_span_lod(span.base_lod), layer, bias),
                ),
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

enum ShadowSource<'a> {
    Scene(&'a super::Scene<'a>),
    #[cfg(not(target_family = "wasm"))]
    Prepared(&'a [[Option<&'a nara_asset::model::MeshAsset>; 4]]),
}

fn record_spans<'a>(
    pass: &mut wgpu::RenderPass<'_>,
    (state, source): (&mut DrawState<'a>, ShadowSource<'_>),
    commands: &'a [DrawCommand],
    spans: &[ShadowCommand],
    views: &PbrViewGroups,
    offset: u32,
    (layer, bias, pass_static): (usize, bool, Option<bool>),
) -> Result<usize, WgpuRenderError> {
    let mut bound_view = None;
    let mut bound = None;
    let mut draws = 0;
    for (command, lod, slots) in layer_spans_filtered(spans, layer, bias, pass_static, |id, lod| {
        commands[id as usize].effective_lod(lod, layer)
    }) {
        let draw = &commands[command as usize];
        if bound != Some((command, lod)) {
            if bound_view != Some(draw.view) {
                pass.set_bind_group(0, views.get(draw.view)?, &[offset]);
                bound_view = Some(draw.view);
            }
            if !draw.bind_mesh_level(state, pass, lod, None) {
                bound = None;
                continue;
            }
            bound = Some((command, lod));
        }
        match source {
            ShadowSource::Scene(scene) => {
                draws += draw.draw_bound_lod(state, pass, scene, slots, lod)
            }
            #[cfg(not(target_family = "wasm"))]
            ShadowSource::Prepared(meshes) => {
                state.clear_indirect_slots(pass);
                let mesh = meshes[command as usize][lod].expect("prepared shadow LOD");
                for range in index_ranges(mesh) {
                    state.stats.direct_draw_calls += 1;
                    pass.draw_indexed(range, 0, slots.clone());
                    draws += 1;
                }
            }
        }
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

/// Partitions set cascade bits in `visible_in` by each layer's computed `base_lod` (`0..=2`),
/// coalescing only layers whose base LOD matches.
fn split_static_lod_masks(
    visible_in: u64,
    mut lod_for_layer: impl FnMut(usize) -> u8,
) -> ([(u64, u8); 3], usize) {
    let mut masks = [0u64; 3];
    let mut bits = visible_in;
    while bits != 0 {
        let layer = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        let lod = lod_for_layer(layer).min(2);
        masks[lod as usize] |= 1u64 << layer;
    }
    let mut out = [(0u64, 0u8); 3];
    let mut len = 0;
    for (lod, &mask) in masks.iter().enumerate() {
        if mask != 0 {
            out[len] = (mask, lod as u8);
            len += 1;
        }
    }
    (out, len)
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
