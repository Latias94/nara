use crate::gpu::{GpuResult, Required};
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

mod draw;
mod prepare;
mod visibility;
use draw::{ShadowSource, record_indirect_shadow_groups, record_spans};
#[cfg(test)]
use prepare::HostCommands;
pub(super) use visibility::distance_lod;
use visibility::*;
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
    meshes: [Option<std::sync::Weak<nara_asset::model::MeshAsset>>; 5],
    offsets: (u32, i32),
    command: u32,
    lod_count: usize,
    lod_commands: [u32; 5],
    lod_submeshes: [u32; 5],
    lod_slot_bases: [u32; 5],
    instance_count: u32,
    is_static: bool,
    is_replacement: bool,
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

use super::raster::FeatureOperation;

impl FeatureOperation<'_, '_, '_> {
    fn cascade(
        &mut self,
        context: &mut RenderPassContext<'_>,
        cascade: &RenderFeature3dShadowCasterView<'_>,
        depth: &wgpu::TextureView,
        features: &[crate::ShadowStability],
        pass_static: Option<bool>,
        draw: impl FnOnce(&mut wgpu::RenderPass<'_>) -> GpuResult,
    ) -> GpuResult {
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
        let mut pass = begin_depth_pass_with_load(context, label, depth, load);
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
        Some(true) => ("3d.csm.cascade.static", wgpu::LoadOp::Clear(0.)),
        Some(false) => ("3d.csm.cascade.dynamic", wgpu::LoadOp::Load),
        None => ("3d.csm.cascade", wgpu::LoadOp::Clear(0.)),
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

/// Copies must stay ordered with the draws on the same command encoder.
fn record_cascade_steps<'a, C>(
    context: &mut C,
    steps: impl Iterator<Item = CascadeStep<'a>>,
    layer: usize,
    side: u32,
    encoder: impl Fn(&mut C) -> &mut wgpu::CommandEncoder,
    mut draw: impl FnMut(&mut C, &wgpu::TextureView, Option<u32>, Option<bool>) -> GpuResult,
) -> GpuResult {
    for step in steps {
        match step {
            CascadeStep::Copy(src, dst) => {
                shadows::copy_cascade_layer(encoder(context), src, dst, layer as u32, side)
            }
            CascadeStep::Draw(depth, compact, filter) => draw(context, depth, compact, filter)?,
        }
    }
    Ok(())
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
        (history, budget): (
            &mut super::history::Producer<shadows::Cache>,
            nara_render_core::gpu::RenderMemoryBudget,
        ),
    ) -> GpuResult {
        let view = record.view;
        let cascades = record.data.cascades(view.id);
        let config = record.scene.shadow_config;
        let side = record
            .batches
            .shadows
            .cascades
            .as_ref()
            .map_or(0, |c| c.resolution);
        let (target, layout, cameras) = if graph.has_write(texture::ATLAS) {
            let (layout, cameras) = record
                .data
                .local_atlas(view.id)
                .required("missing shadow tiles")?;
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
        let mut cache = layout
            .is_none()
            .then(|| {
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
                shadows::Cache::prepare(
                    context,
                    history,
                    record,
                    temporal,
                    driven.config,
                    stability,
                    budget,
                )
            })
            .transpose()?;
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
        views.prepare(self.commands.iter().flat_map(|c| c.views()), |key| {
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
         -> GpuResult<_> {
            let mut count = 0;
            let offset = cameras[i].offset;
            let commands = &self.commands;
            let groups = &self.indirect_shadow_groups;
            pass.set_bind_group(1, record.data.geometry.as_ref(), &[]);
            if let (Some(args), Some(compact_idx)) = (indirect, compact) {
                let layer = (compact_idx, lod(i) as usize, layout.is_none() && i == 2);
                count += record_indirect_shadow_groups(
                    &mut state,
                    pass,
                    (commands, groups),
                    (&views, offset),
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
        let mut operation = FeatureOperation {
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
            let mut pass = begin_depth_pass(context, "nara_3d_local_shadow_atlas", depth);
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
                                |id, lod, hold| {
                                    self.commands[id as usize].effective_lod(lod, i, hold)
                                },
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
                                (lod < command.lod_count() || (lod == 4 && command.has_proxy()))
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

                            record_cascade_steps(
                                encoder,
                                steps(i),
                                i,
                                side,
                                |encoder| encoder.encoder(),
                                |encoder, depth, compact, filter| {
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
                                    Ok(())
                                },
                            )?;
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
                        record_cascade_steps(
                            context,
                            steps(i),
                            i,
                            side,
                            |context| context.encoder,
                            |context, depth, compact, filter| {
                                operation.cascade(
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
                                )
                            },
                        )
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
            history.record(context, view, temporal, cache)?;
        }
        context.record_draw_calls(draws);
        self.commands.clear();
        self.shadow_commands.clear();
        Ok(())
    }
}
/// A lightweight span into the pass's shared draw command array.
pub(super) struct ShadowCommand {
    command: u32,
    visible_in: u64,
    base_lod: u8,
    slots: Range<u32>,
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/shadow_pass_tests.rs"]
mod tests;
