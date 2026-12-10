use nara_render_core::{
    ViewLoadOp,
    gpu::{GraphPass, RenderPassContext, RenderTargetView, WgpuRenderError},
};

use crate::{
    CameraShading3d, MaterialLayoutTier, MsaaSamples, RenderFeature3d, RenderFeature3dPrepare,
    RenderFeature3dView,
};

use super::{
    DeviceData, DrawPass, FeatureSlice, FeatureViewBase, ViewRecord, begin_depth_pass_with_load,
    color_load, custom_bindings::SceneColorViews, ibl::IblBindings, msaa::MsaaPipelines,
    pipeline::DEPTH_FORMAT, scene::Background, schedule, set_viewport, vfx::VfxDraws,
};

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/raster_tests.rs"]
mod tests;

pub(super) enum DepthPhase<'a> {
    Main(Option<&'a wgpu::RenderPipeline>),
    Recovery,
    DecalExclusions,
}

impl DeviceData {
    pub(super) fn record_depth(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
        phase: DepthPhase<'_>,
        features: Option<(FeatureViewBase<'_>, &mut [FeatureSlice<'_>])>,
    ) -> Result<(), WgpuRenderError> {
        let batches = record.batches.opaque();
        let recovery = matches!(phase, DepthPhase::Recovery);
        let exclusions_only = matches!(phase, DepthPhase::DecalExclusions);
        let clear = match phase {
            DepthPhase::Main(clear) => clear,
            _ => None,
        };
        let depth = graph.write(0)?.target;
        let view = record.data.uniform_view(
            context.device,
            &self.pipelines.depth_view_layout,
            record.view.id,
        )?;
        self.prepare_commands(
            context,
            record,
            batches,
            DrawPass::Depth(
                record.samples,
                record.batches.shading == CameraShading3d::Wireframe,
            ),
            None,
            recovery,
        )?;
        let mut features = features.map(|(base, features)| {
            let view = base.build(context.target.format, None, None, None);
            (base.active_cascades.is_some(), view, features)
        });
        if let Some((has_csm, view, features)) = &mut features {
            let mut gpu = RenderFeature3dPrepare {
                context,
                scratch: None,
                shared: view.shared,
                scene_lighting_layout: None,
            };
            for feature in features
                .iter_mut()
                .flat_map(|stage| stage.iter_mut())
                .filter(|f| {
                    f.participates_in_depth_prepass()
                        && schedule::feature_active(f.as_ref(), view.view, *has_csm)
                })
            {
                feature.prepare_depth_prepass(view, &mut gpu)?;
            }
        }
        let load = if clear.is_some() || recovery {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(0.0)
        };
        let label = if recovery {
            "nara_3d_depth_recover"
        } else {
            "nara_3d_depth_prepass"
        };
        let mut pass = begin_depth_pass_with_load(context.encoder, label, depth.view, load);
        set_viewport(&mut pass, record.view.viewport);
        let mut draws = 0;
        if let Some(pipeline) = clear {
            pass.set_pipeline(pipeline);
            pass.draw(0..3, 0..1);
            draws += 1;
        }
        pass.set_bind_group(0, &view, &[]);
        pass.set_bind_group(1, &record.data.geometry, &[]);
        let recorded = batches
            .iter()
            .filter(|batch| !recovery || batch.indirect.is_some());
        for (command, batch) in self.commands.iter().zip(recorded) {
            if exclusions_only {
                let slots = &record.draw_indices
                    [batch.instances.start as usize..batch.instances.end as usize];
                let excludes =
                    |slot: u32| record.scene.instances.draws[slot as usize].no_decal_receiver;
                let mut start = batch.instances.start;
                for run in slots.chunk_by(|&a, &b| excludes(a) == excludes(b)) {
                    let end = start + run.len() as u32;
                    if excludes(run[0]) {
                        draws += command.draw(&mut pass, record.scene, start..end);
                    }
                    start = end;
                }
            } else {
                draws += command.draw_batch(&mut pass, record, batch, recovery);
            }
        }
        if let Some((has_csm, view, features)) = features {
            for feature in features
                .iter_mut()
                .flat_map(|stage| stage.iter_mut())
                .filter(|f| {
                    f.participates_in_depth_prepass()
                        && schedule::feature_active(f.as_ref(), view.view, has_csm)
                })
            {
                set_viewport(&mut pass, view.viewport);
                feature.record_depth_prepass(&view, &mut pass)?;
            }
        }
        drop(pass);
        context.record_draw_calls(draws);
        self.commands.clear();
        Ok(())
    }

    pub(super) fn record_outline(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
        first: bool,
    ) -> Result<(), WgpuRenderError> {
        let batches = &record.batches.outlines;
        let view = record.data.uniform_view(
            context.device,
            &self.pipelines.depth_view_layout,
            record.view.id,
        )?;
        let load = if first {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        } else {
            wgpu::LoadOp::Load
        };
        let attachments =
            ColorAttachments::new(graph, record.samples == MsaaSamples::X4, load, false)?;
        let scene_color = graph
            .read(1 + usize::from(!first))
            .ok()
            .map(|resource| resource.target.view);
        self.prepare_commands(
            context,
            record,
            batches,
            DrawPass::Outline(record.samples),
            scene_color,
            false,
        )?;
        let mut pass = attachments.begin(context.encoder, "nara_3d_outline_mask");
        set_viewport(&mut pass, record.view.viewport);
        pass.set_bind_group(0, &view, &[]);
        pass.set_bind_group(1, &record.data.geometry, &[]);
        let mut draws = 0;
        for (command, batch) in self.commands.iter().zip(batches) {
            draws += command.draw(&mut pass, record.scene, batch.instances.clone());
        }
        drop(pass);
        context.record_draw_calls(draws);
        self.commands.clear();
        Ok(())
    }

    pub(super) fn record_opaque<'a>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'a>,
        graph: GraphPass<'_>,
        feature_base: FeatureViewBase<'a>,
        features: &mut [Box<dyn RenderFeature3d>],
    ) -> Result<(), WgpuRenderError> {
        let post_snapshot = !record.batches.scene_color_opaque().is_empty();
        let later_color = post_snapshot
            || record.before_transparent
            || record.transparent
            || record.after_transparent;
        let wants_scene_color = record.batches.uses_scene_color || record.feature_needs_scene_color;
        let load = match record.view.load {
            ViewLoadOp::ClearViewport(_) => {
                if record.seed_prior {
                    wgpu::LoadOp::Load
                } else {
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                }
            }
            other => color_load(other),
        };
        let mut attachments = ColorAttachments::new(
            graph,
            record.samples == MsaaSamples::X4
                && (!later_color || wants_scene_color)
                && !record.decals,
            load,
            record.after_opaque,
        )?;
        attachments.preserve_color = later_color;
        let viewport_clear = match record.view.load {
            ViewLoadOp::ClearViewport(color) => Some(
                self.msaa
                    .get_or_insert_with(|| MsaaPipelines::new(context.device))
                    .prepare_clear_color(
                        context,
                        attachments.color.format,
                        record.samples,
                        true,
                        color,
                        record.frame,
                    )?,
            ),
            _ => None,
        };
        let wireframe = record.batches.shading == CameraShading3d::Wireframe;
        let mut sky = None;
        let mut bindings = ColorBindings {
            mesh: None,
            transmission: None,
            lean: None,
            unlit: None,
        };
        let mesh_lighting = !wireframe && record.batches.has_pbr;
        let feature_lighting = record.batches.feature_lighting;
        let froxel_lut = crate::render_feature::shared_texture(
            feature_base.shared,
            crate::Render3dShared::FROXEL_FOG_LABEL,
        )
        .map_or(&self.empty_froxel_lut, |(view, _)| view)
        .clone();
        if mesh_lighting
            || feature_lighting
            || matches!(record.background, Some(Background::Skybox { .. }))
        {
            let probes = self
                .probe_buffer
                .upload(context, &mut self.ibl, record.scene)?;
            let ibl = self
                .ibl
                .bindings(context, record.background.and_then(Background::ibl_source))?;
            if mesh_lighting {
                let cloud_shadow = feature_base
                    .shared
                    .iter()
                    .find(|entry| entry.0 == crate::CLOUD_SHADOW_LABEL)
                    .map(|entry| entry.1);
                let fallback;
                let cloud_shadow = if let Some(view) = cloud_shadow {
                    view
                } else {
                    fallback = context.white_image()?;
                    &fallback
                };
                let (view, transmission) = self.mesh_view(
                    context,
                    record,
                    graph,
                    &ibl,
                    (&probes, Some(cloud_shadow), &froxel_lut),
                )?;
                bindings.mesh = Some(view);
                bindings.transmission = transmission;
            }
            if mesh_lighting || feature_lighting {
                bindings.lean = Some(
                    self.mesh_view(context, record, graph, &ibl, (&probes, None, &froxel_lut))?
                        .0,
                );
            }
            if let Some(Background::Skybox { image, .. }) = record.background {
                let pipeline = self.pipelines.sky(
                    attachments.color.format,
                    record.samples,
                    false,
                    record.frame,
                )?;
                let binding = record.data.sky_view(
                    context,
                    &self.pipelines,
                    &mut self.images,
                    (record.view.id, image.as_ref()),
                    &ibl,
                    &probes,
                )?;
                sky = Some((pipeline, binding));
            }
        }
        if matches!(record.background, Some(Background::Atmosphere(_))) {
            let pipeline =
                self.pipelines
                    .sky(attachments.color.format, record.samples, true, record.frame)?;
            let binding = record.data.atmospheric_sky_view(
                context.device,
                &self.pipelines.atmospheric_sky_layout,
                record.view.id,
            )?;
            sky = Some((pipeline, binding));
        }
        if wireframe {
            bindings.mesh = Some(record.data.uniform_view(
                context.device,
                &self.pipelines.depth_view_layout,
                record.view.id,
            )?);
        } else if record.batches.has_unlit {
            bindings.unlit = Some(record.data.unlit_view(
                context.device,
                &self.pipelines.unlit_view_layout,
                record.view.id,
                &froxel_lut,
            )?);
        }
        let feature_shadow_map = record
            .after_opaque_needs_cascades
            .then(|| graph.read(1).map(|read| read.target.view))
            .transpose()?;
        let feature_view = if record.after_opaque {
            let mut view =
                feature_base.build(attachments.color.format, None, None, feature_shadow_map);
            if feature_shadow_map.is_some() {
                view.shadow_cascades_residency = graph.read_residency(1);
            }
            if record.gtao {
                let has_csm = feature_base.active_cascades.is_some();
                let has_atlas = record.batches.needs_lighting()
                    && record.data.local_atlas(record.view.id).is_some();
                view.ambient_visibility = Some(
                    graph
                        .read(1 + usize::from(has_csm) + usize::from(has_atlas))?
                        .target
                        .view,
                );
            }
            Some(view)
        } else {
            None
        };
        self.record_color(
            context,
            record,
            attachments,
            &bindings,
            ColorLayer::Opaque {
                viewport_clear: viewport_clear
                    .as_ref()
                    .map(|(pipeline, binding)| (pipeline, binding)),
                sky: sky
                    .as_ref()
                    .map(|(pipeline, bindings)| (pipeline, bindings)),
            },
            feature_view.map(|view| (features, view, graph)),
        )?;
        self.color_bindings =
            (post_snapshot || record.transparent || feature_lighting || record.ssr)
                .then_some(bindings);
        Ok(())
    }

    fn mesh_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
        ibl: &IblBindings,
        (probes, cloud_shadow, froxel_lut): (
            &super::reflections::ProbeBinding,
            Option<&wgpu::TextureView>,
            &wgpu::TextureView,
        ),
    ) -> Result<(wgpu::BindGroup, Option<wgpu::BindGroup>), WgpuRenderError> {
        let lit = record.batches.needs_lighting();
        let has_csm = !record.data.cascades(record.view.id).is_empty();
        let has_atlas = lit && record.data.local_atlas(record.view.id).is_some();
        let has_gtao = record.gtao;
        let csm = has_csm.then(|| graph.read(1)).transpose()?;
        let atlas = has_atlas
            .then(|| graph.read(1 + usize::from(has_csm)))
            .transpose()?;
        let maps = match (csm, atlas) {
            (Some(csm), Some(atlas)) => [csm.target.view, atlas.target.view],
            (csm, atlas) => {
                let fallback = self
                    .shadow_fallback
                    .get_or_insert_with(|| ShadowFallback::new(context));
                [
                    csm.map_or(&fallback.cascades, |texture| texture.target.view),
                    atlas.map_or(&fallback.atlas, |texture| texture.target.view),
                ]
            }
        };
        let ambient_visibility = if has_gtao {
            graph
                .read(1 + usize::from(has_csm) + usize::from(has_atlas))?
                .target
                .view
                .clone()
        } else {
            context.white_image()?
        };
        let lightmaps = self.lightmaps.view(context, lit);
        let view = |ambient_visibility| {
            record.data.view(
                context.device,
                &self.pipelines,
                record.view.id,
                [maps[0], maps[1], froxel_lut],
                (ibl, ambient_visibility, lightmaps, probes, cloud_shadow),
            )
        };
        Ok((
            view(Some(&ambient_visibility))?,
            (cloud_shadow.is_some() && record.batches.stock_transmission)
                .then(|| view(None))
                .transpose()?,
        ))
    }

    pub(super) fn record_scene_color_opaque(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let bindings = self
            .color_bindings
            .take()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D scene-color opaque pass requires its opaque bindings",
            ))?;
        let later_after_scene_color_opaque =
            record.before_transparent || record.transparent || record.after_transparent;
        let resolves = record.samples == MsaaSamples::X4
            && (!later_after_scene_color_opaque || record.feature_needs_scene_color);
        let mut attachments = ColorAttachments::new(graph, resolves, wgpu::LoadOp::Load, true)?;
        attachments.preserve_color = later_after_scene_color_opaque;
        let scene_color = scene_color_views(record, graph, true)?;
        self.record_color(
            context,
            record,
            attachments,
            &bindings,
            ColorLayer::SceneColorOpaque(scene_color),
            None,
        )?;
        self.color_bindings = (record.transparent || record.batches.feature_lighting || record.ssr)
            .then_some(bindings);
        Ok(())
    }

    pub(super) fn record_transparent(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
        vfx: Option<VfxDraws<'_>>,
    ) -> Result<(), WgpuRenderError> {
        let bindings = self
            .color_bindings
            .take()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D transparent pass requires its opaque pass bindings",
            ))?;
        let attachments = ColorAttachments::new(
            graph,
            record.samples == MsaaSamples::X4 && !record.after_transparent,
            wgpu::LoadOp::Load,
            false,
        )?;
        let scene_color = scene_color_views(record, graph, record.batches.uses_scene_color)?;
        self.record_color(
            context,
            record,
            attachments,
            &bindings,
            ColorLayer::Transparent(vfx, scene_color),
            None,
        )?;
        self.color_bindings = (record.batches.feature_lighting || record.ssr).then_some(bindings);
        Ok(())
    }

    fn record_color(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        attachments: ColorAttachments<'_>,
        bindings: &ColorBindings,
        mut layer: ColorLayer<'_>,
        mut features: Option<(FeatureSlice<'_>, RenderFeature3dView<'_>, GraphPass<'_>)>,
    ) -> Result<(), WgpuRenderError> {
        let (batches, label, scene_color) = match &layer {
            ColorLayer::Opaque { .. } => {
                (record.batches.opaque(), "nara_3d_opaque_sky", (None, None))
            }
            ColorLayer::SceneColorOpaque(scene_color) => (
                record.batches.scene_color_opaque(),
                "nara_3d_scene_color_opaque",
                *scene_color,
            ),
            ColorLayer::Transparent(_, scene_color) => (
                record.batches.transparent(),
                "nara_3d_transparent",
                *scene_color,
            ),
        };
        let wireframe = record.batches.shading == CameraShading3d::Wireframe;
        let draw_pass = if wireframe {
            DrawPass::Wireframe(attachments.color.format, record.samples)
        } else {
            DrawPass::Scene(attachments.color.format, record.samples)
        };
        self.prepare_color_commands(context, record, batches, draw_pass, scene_color, false)?;
        if let Some((features, view, graph)) = &mut features {
            prepare_features(context, view, features, *graph, None)?;
        }
        let mut pass = attachments.begin(context.encoder, label);
        set_viewport(&mut pass, record.view.viewport);
        let mut draws = 0;
        if let ColorLayer::Opaque {
            viewport_clear,
            sky,
        } = &layer
        {
            if let Some((clear_pipeline, clear_binding)) = viewport_clear {
                pass.set_pipeline(clear_pipeline);
                pass.set_bind_group(0, *clear_binding, &[]);
                pass.draw(0..3, 0..1);
                draws += 1;
            }
            if let Some((sky, bindings)) = sky {
                pass.set_pipeline(sky);
                pass.set_bind_group(0, *bindings, &[]);
                pass.draw(0..3, 0..1);
                draws += 1;
            }
        }
        pass.set_bind_group(1, &record.data.geometry, &[]);
        let mut bound_view = None;
        for (command, batch) in self.commands.iter().zip(batches) {
            let draw = &record.scene.instances.draws[batch.draw];
            if let ColorLayer::Transparent(Some(vfx), _) = &mut layer {
                let effect_draws =
                    vfx.draw_before(&mut pass, record.batches.camera.distance(draw.center));
                if effect_draws != 0 {
                    draws += effect_draws;
                    pass.set_bind_group(1, &record.data.geometry, &[]);
                    bound_view = None;
                }
            }
            let view_key = (command.view_tier, command.transmission);
            if bound_view != Some(view_key) {
                let tier = if wireframe {
                    MaterialLayoutTier::FullPbr
                } else {
                    command.view_tier
                };
                let view = if command.transmission {
                    bindings
                        .transmission
                        .as_ref()
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "missing 3D transmissive view bindings",
                        ))?
                } else {
                    bindings.material_view(tier)?
                };
                pass.set_bind_group(0, view, &[]);
                bound_view = Some(view_key);
            }
            draws += command.draw_batch(&mut pass, record, batch, false);
        }
        let vfx_instances = if let ColorLayer::Transparent(Some(vfx), _) = &mut layer {
            draws += vfx.draw_before(&mut pass, f32::NEG_INFINITY);
            vfx.instance_count()
        } else {
            0
        };
        if let Some((features, view, _)) = features {
            record_features(&mut pass, &view, features)?;
        }
        drop(pass);
        context.record_draw_calls(draws);
        self.commands.clear();
        context.record_world_instances(
            vfx_instances
                + batches
                    .iter()
                    .map(|batch| batch.instances.len())
                    .sum::<usize>(),
        );
        Ok(())
    }
}

pub(super) struct FeatureStageRecord<'a> {
    pub(super) label: &'static str,
    pub(super) resolves: bool,
    pub(super) needs: schedule::StageNeeds,
    pub(super) read_only_depth: bool,
    pub(super) scene_lighting: Option<(&'a wgpu::BindGroupLayout, &'a wgpu::BindGroup)>,
}

pub(super) fn record_feature_stage(
    context: &mut RenderPassContext<'_>,
    graph: GraphPass<'_>,
    stage: FeatureStageRecord<'_>,
    feature_base: FeatureViewBase<'_>,
    features: &mut [Box<dyn RenderFeature3d>],
) -> Result<(), WgpuRenderError> {
    let attachments = ColorAttachments::new(
        graph,
        stage.resolves,
        wgpu::LoadOp::Load,
        !stage.read_only_depth,
    )?;
    let mut index = 2;
    let mut read = |needed: bool| -> Result<_, WgpuRenderError> {
        if !needed {
            return Ok((None, None));
        }
        let view = graph.read(index)?.target.view;
        let residency = graph.read_residency(index);
        index += 1;
        Ok((Some(view), residency))
    };
    let (opaque_scene_color, color_residency) =
        read(!stage.read_only_depth && stage.needs.scene_color)?;
    let (opaque_depth, depth_residency) = read(!stage.read_only_depth && stage.needs.opaque_depth)?;
    let (shadow_map, shadow_residency) = read(stage.needs.cascades)?;
    let mut view = feature_base.build(
        attachments.color.format,
        opaque_scene_color,
        opaque_depth,
        shadow_map,
    );
    if stage.read_only_depth {
        view.raster_depth = Some(attachments.depth);
        view.raster_depth_residency = graph.read_residency(0);
    }
    view.opaque_scene_color_residency = color_residency;
    view.opaque_depth_residency = depth_residency;
    view.shadow_cascades_residency = shadow_residency;
    view.scene_lighting_group = stage.scene_lighting.map(|(_, group)| group);
    prepare_features(
        context,
        &view,
        features,
        graph,
        stage.scene_lighting.map(|(layout, _)| layout),
    )?;
    let mut pass = attachments.begin(context.encoder, stage.label);
    record_features(&mut pass, &view, features)
}

fn prepare_features(
    context: &mut RenderPassContext<'_>,
    view: &RenderFeature3dView<'_>,
    features: &mut [Box<dyn RenderFeature3d>],
    graph: GraphPass<'_>,
    scene_lighting_layout: Option<&wgpu::BindGroupLayout>,
) -> Result<(), WgpuRenderError> {
    let scratch_count = features
        .iter()
        .filter(|f| schedule::feature_active(f.as_ref(), view.view, view.shadow_cascades.is_some()))
        .filter(|f| f.scratch_texture(view.view).is_some())
        .count();
    let reads = (0..).take_while(|&index| graph.read(index).is_ok()).count();
    let mut scratch_index =
        reads
            .checked_sub(scratch_count)
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing 3D feature scratch attachments",
            ))?;
    for feature in features
        .iter_mut()
        .filter(|f| schedule::feature_active(f.as_ref(), view.view, view.shadow_cascades.is_some()))
    {
        let scratch = if feature.scratch_texture(view.view).is_some() {
            let scratch = graph.read(scratch_index)?.target.view;
            let residency =
                graph
                    .read_residency(scratch_index)
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "3D feature scratch must be pooled",
                    ))?;
            scratch_index += 1;
            Some((scratch, residency))
        } else {
            None
        };
        feature.prepare(
            view,
            &mut RenderFeature3dPrepare {
                context,
                scratch,
                shared: view.shared,
                scene_lighting_layout,
            },
        )?;
    }
    Ok(())
}

fn record_features(
    pass: &mut wgpu::RenderPass<'_>,
    view: &RenderFeature3dView<'_>,
    features: &mut [Box<dyn RenderFeature3d>],
) -> Result<(), WgpuRenderError> {
    for feature in features
        .iter_mut()
        .filter(|f| schedule::feature_active(f.as_ref(), view.view, view.shadow_cascades.is_some()))
    {
        set_viewport(pass, view.viewport);
        feature.record(view, pass)?;
    }
    Ok(())
}

fn scene_color_views<'a>(
    record: ViewRecord<'_>,
    graph: GraphPass<'a>,
    snapshot: bool,
) -> Result<SceneColorViews<'a>, WgpuRenderError> {
    let sample = |index, needed: bool| -> Result<_, WgpuRenderError> {
        Ok(needed
            .then(|| graph.read(index))
            .transpose()?
            .map(|entry| entry.target.view))
    };
    Ok((
        sample(1, snapshot)?,
        sample(2, record.batches.stock_transmission)?,
    ))
}

enum ColorLayer<'a> {
    Opaque {
        viewport_clear: Option<(&'a wgpu::RenderPipeline, &'a wgpu::BindGroup)>,
        sky: Option<(&'a wgpu::RenderPipeline, &'a wgpu::BindGroup)>,
    },
    SceneColorOpaque(SceneColorViews<'a>),
    Transparent(Option<VfxDraws<'a>>, SceneColorViews<'a>),
}

pub(super) struct ColorBindings {
    mesh: Option<wgpu::BindGroup>,
    transmission: Option<wgpu::BindGroup>,
    pub(super) lean: Option<wgpu::BindGroup>,
    unlit: Option<wgpu::BindGroup>,
}

impl ColorBindings {
    pub(super) fn material_view(
        &self,
        tier: MaterialLayoutTier,
    ) -> Result<&wgpu::BindGroup, WgpuRenderError> {
        match tier {
            MaterialLayoutTier::UnlitCustom => &self.unlit,
            MaterialLayoutTier::LeanPbr => &self.lean,
            MaterialLayoutTier::FullPbr => &self.mesh,
        }
        .as_ref()
        .ok_or(WgpuRenderError::InvalidTarget(
            "missing 3D color view bindings",
        ))
    }
}

struct ColorAttachments<'a> {
    color: RenderTargetView<'a>,
    resolve: Option<&'a wgpu::TextureView>,
    depth: &'a wgpu::TextureView,
    depth_write: bool,
    preserve_color: bool,
    load: wgpu::LoadOp<wgpu::Color>,
}

impl<'a> ColorAttachments<'a> {
    fn new(
        graph: GraphPass<'a>,
        resolve: bool,
        load: wgpu::LoadOp<wgpu::Color>,
        depth_write: bool,
    ) -> Result<Self, WgpuRenderError> {
        Ok(Self {
            color: graph.write(0)?.target,
            resolve: resolve
                .then(|| graph.write(1))
                .transpose()?
                .map(|texture| texture.target.view),
            depth: if depth_write {
                graph.write(1 + usize::from(resolve))?
            } else {
                graph.read(0)?
            }
            .target
            .view,
            depth_write,
            preserve_color: false,
            load,
        })
    }

    fn begin<'encoder>(
        self,
        encoder: &'encoder mut wgpu::CommandEncoder,
        label: &str,
    ) -> wgpu::RenderPass<'encoder> {
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: self.color.view,
                depth_slice: None,
                resolve_target: self.resolve,
                ops: wgpu::Operations {
                    load: self.load,
                    store: if self.resolve.is_some() && !self.preserve_color {
                        wgpu::StoreOp::Discard
                    } else {
                        wgpu::StoreOp::Store
                    },
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: self.depth,
                depth_ops: self.depth_write.then_some(wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        })
    }
}

pub(super) struct ShadowFallback {
    pub(super) cascades: wgpu::TextureView,
    pub(super) atlas: wgpu::TextureView,
}

impl ShadowFallback {
    pub(super) fn new(context: &mut RenderPassContext<'_>) -> Self {
        let depth = context.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_3d_shadow_fallback"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        Self {
            cascades: depth.create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2Array),
                ..Default::default()
            }),
            atlas: depth.create_view(&wgpu::TextureViewDescriptor::default()),
        }
    }
}
