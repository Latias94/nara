use nara_render_core::{
    ViewLoadOp,
    gpu::{
        GraphPass, RenderPassContext, RenderTargetView, WgpuRenderError, begin_raster_pass,
        color_attachment, depth_attachment,
    },
};

use crate::{
    CameraShading3d, MsaaSamples, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView,
};

use super::{
    DeviceData, DrawPass, FeatureSlice, FeatureViewBase, ViewRecord,
    batch::DrawBatch,
    color_load,
    custom_bindings::SceneColorViews,
    frame::{PbrLightingBindings, PbrViewGroups},
    ibl::IblBindings,
    material::Alpha,
    msaa::MsaaPipelines,
    pipeline::{DEPTH_FORMAT, PbrViewLayoutKey, Pipelines},
    reflections::ProbeBinding,
    scene::Background,
    schedule, set_viewport,
    vfx::VfxDraws,
};

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/raster_tests.rs"]
mod tests;

mod depth;
pub(super) use depth::DepthPhase;

impl DeviceData {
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
        let mesh_lighting = !wireframe && record.batches.has_pbr;
        let feature_lighting = record.batches.feature_lighting;
        let froxel_lut = crate::render_feature::shared_texture(
            feature_base.shared,
            crate::Render3dShared::FROXEL_FOG_LABEL,
        )
        .map_or(&self.empty_froxel_lut, |(view, _)| view)
        .clone();
        let mut lighting = None;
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
            if mesh_lighting || feature_lighting {
                let cloud_shadow = crate::render_feature::shared_texture(
                    feature_base.shared,
                    crate::CLOUD_SHADOW_LABEL,
                )
                .map(|(view, _)| view.clone());
                lighting = Some(self.mesh_lighting(
                    context,
                    record,
                    graph,
                    (ibl, probes),
                    cloud_shadow,
                )?);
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
        let mut bindings = ColorBindings {
            groups: PbrViewGroups::default(),
            fog: froxel_lut,
            lighting,
        };
        if feature_lighting {
            bindings.prepare(context, &self.pipelines, record, [PbrViewLayoutKey::LIT])?;
        }
        let feature_shadow_map = record
            .after_opaque_needs_cascades
            .then(|| graph.read(1).map(|read| read.target.view))
            .transpose()?;
        let cookie_atlas = feature_uses_directional_cookies(
            features,
            record.view,
            feature_base.active_cascades.is_some(),
        )
        .then(|| self.lightmaps.view(context, true).clone());
        let feature_view = if record.after_opaque {
            let mut view =
                feature_base.build(attachments.color.format, None, None, feature_shadow_map);
            view.light_cookies = cookie_atlas
                .as_ref()
                .map(|atlas| record.data.feature_light_cookies(record.view.id, atlas))
                .transpose()?;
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
            &mut bindings,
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
            (post_snapshot || record.transparent || feature_lighting || record.surface_replay)
                .then_some(bindings);
        Ok(())
    }

    fn mesh_lighting(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
        (ibl, probes): (IblBindings, ProbeBinding),
        cloud_shadow: Option<wgpu::TextureView>,
    ) -> Result<PbrLightingBindings, WgpuRenderError> {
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
        Ok(PbrLightingBindings {
            ibl,
            probes,
            shadows: maps.map(wgpu::TextureView::clone),
            lightmaps: self.lightmaps.view(context, lit).clone(),
            ambient_visibility,
            cloud_shadow,
        })
    }

    pub(super) fn record_scene_color_opaque(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let mut bindings = self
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
        let scene_color = (Some(graph.read(1)?.target.view), None);
        self.record_color(
            context,
            record,
            attachments,
            &mut bindings,
            ColorLayer::SceneColorOpaque(scene_color),
            None,
        )?;
        self.color_bindings =
            (record.transparent || record.batches.feature_lighting || record.surface_replay)
                .then_some(bindings);
        Ok(())
    }

    pub(super) fn record_transparent(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
        mut vfx: Option<VfxDraws<'_>>,
    ) -> Result<(), WgpuRenderError> {
        let mut bindings = self
            .color_bindings
            .take()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D transparent pass requires its opaque pass bindings",
            ))?;
        let multisampled = record.samples == MsaaSamples::X4;
        let resolves = multisampled && !record.after_transparent;
        let writes_depth = record.batches.transmission_writes_depth();
        let mut attachments =
            ColorAttachments::new(graph, resolves, wgpu::LoadOp::Load, writes_depth)?;
        attachments.depth_write = false;
        let snapshot = record
            .batches
            .uses_scene_color
            .then(|| graph.read(1).map(|read| read.target.view))
            .transpose()?;
        let mut batches = record.batches.transparent();
        let mut ordered = Vec::new();
        let sort_depth = |batch: &DrawBatch| {
            let draw = &record.scene.instances.draws[batch.draw];
            (record.batches.camera.distance(draw.center), draw.order)
        };
        if writes_depth {
            // Both partitions are still needed for opaque replays. Merge them only for color.
            ordered
                .try_reserve(batches.len())
                .map_err(|_| WgpuRenderError::Capacity("3D transmission order"))?;
            ordered.extend_from_slice(batches);
            ordered.sort_unstable_by(|first, second| {
                let (first_depth, first_order) = sort_depth(first);
                let (second_depth, second_order) = sort_depth(second);
                second_depth
                    .total_cmp(&first_depth)
                    .then(first_order.cmp(&second_order))
            });
            batches = &ordered;
        }
        if record.batches.stock_transmission {
            let scratch = 1 + usize::from(resolves) + usize::from(writes_depth);
            let source = graph.write(if multisampled { scratch } else { 0 })?;
            let mip_index = scratch + usize::from(multisampled);
            let mips = graph.write(mip_index)?;
            let residency = graph.write_residency(mip_index);
            let intermediate = ColorAttachments {
                resolve: None,
                ..attachments
            };
            let before_glass = ColorAttachments {
                resolve: multisampled.then_some(source.target.view),
                preserve_color: true,
                ..intermediate
            };
            while let Some(index) = batches.iter().position(|batch| {
                record.scene.instances.draws[batch.draw]
                    .route
                    .stock_transmission
            }) {
                let (before, remaining) = batches.split_at(index);
                let (glass, after) = remaining.split_at(1);
                if !before.is_empty() || vfx.is_some() || multisampled {
                    self.record_color(
                        context,
                        record,
                        before_glass,
                        &mut bindings,
                        ColorLayer::Transparent {
                            batches: before,
                            vfx: vfx.as_mut(),
                            until: sort_depth(&glass[0]).0,
                            scene_color: (snapshot, None),
                        },
                        None,
                    )?;
                }
                self.pipelines.scene_color_mips.record_from(
                    context,
                    source,
                    (mips, residency.clone()),
                    record.view.viewport,
                )?;
                let draw = &record.scene.instances.draws[glass[0].draw];
                let depth_write =
                    record.scene.instances.materials.get(draw.material).alpha != Alpha::Blend;
                self.record_color(
                    context,
                    record,
                    ColorAttachments {
                        depth_write,
                        ..intermediate
                    },
                    &mut bindings,
                    ColorLayer::Transparent {
                        batches: glass,
                        vfx: None,
                        until: f32::NEG_INFINITY,
                        scene_color: (snapshot, Some(mips.target.view)),
                    },
                    None,
                )?;
                batches = after;
            }
        }
        self.record_color(
            context,
            record,
            attachments,
            &mut bindings,
            ColorLayer::Transparent {
                batches,
                vfx: vfx.as_mut(),
                until: f32::NEG_INFINITY,
                scene_color: (snapshot, None),
            },
            None,
        )?;
        if let Some(vfx) = vfx {
            context.record_world_instances(vfx.instance_count());
        }
        self.color_bindings =
            (record.batches.feature_lighting || record.surface_replay).then_some(bindings);
        Ok(())
    }

    fn record_color(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        attachments: ColorAttachments<'_>,
        bindings: &mut ColorBindings,
        mut layer: ColorLayer<'_, '_>,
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
            ColorLayer::Transparent {
                batches,
                scene_color,
                ..
            } => (*batches, "nara_3d_transparent", *scene_color),
        };
        let wireframe = record.batches.shading == CameraShading3d::Wireframe;
        let draw_pass = if wireframe {
            DrawPass::Wireframe(attachments.color.format, record.samples)
        } else {
            DrawPass::Scene(attachments.color.format, record.samples)
        };
        self.prepare_commands(context, record, batches, draw_pass, scene_color, false)?;
        bindings.prepare(
            context,
            &self.pipelines,
            record,
            self.commands.iter().map(|command| command.view),
        )?;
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
            if let ColorLayer::Transparent { vfx: Some(vfx), .. } = &mut layer {
                let effect_draws =
                    vfx.draw_before(&mut pass, record.batches.camera.distance(draw.center));
                if effect_draws != 0 {
                    draws += effect_draws;
                    pass.set_bind_group(1, &record.data.geometry, &[]);
                    bound_view = None;
                }
            }
            if bound_view != Some(command.view) {
                pass.set_bind_group(0, bindings.groups.get(command.view)?, &[]);
                bound_view = Some(command.view);
            }
            draws += command.draw_batch(&mut pass, record, batch, false);
        }
        if let ColorLayer::Transparent {
            vfx: Some(vfx),
            until,
            ..
        } = &mut layer
        {
            draws += vfx.draw_before(&mut pass, *until);
        }
        if let Some((features, view, _)) = features {
            record_features(&mut pass, &view, features)?;
        }
        drop(pass);
        context.record_draw_calls(draws);
        self.commands.clear();
        context.record_world_instances(batches.iter().map(|batch| batch.instances.len()).sum());
        Ok(())
    }
}

pub(super) struct FeatureStageRecord<'a> {
    pub(super) label: &'static str,
    pub(super) resolves: bool,
    pub(super) needs: schedule::StageNeeds,
    pub(super) read_only_depth: bool,
    pub(super) scene_lighting: Option<(&'a wgpu::BindGroupLayout, &'a wgpu::BindGroup)>,
    pub(super) light_cookies: Option<crate::RenderFeature3dLightCookies<'a>>,
}

pub(super) fn feature_uses_directional_cookies(
    features: &[Box<dyn RenderFeature3d>],
    view: &nara_render_core::ExtractedView,
    has_csm: bool,
) -> bool {
    features.iter().any(|feature| {
        feature.needs_directional_light_cookies()
            && schedule::feature_active(feature.as_ref(), view, has_csm)
    })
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
    view.light_cookies = stage.light_cookies;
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

enum ColorLayer<'a, 'vfx> {
    Opaque {
        viewport_clear: Option<(&'a wgpu::RenderPipeline, &'a wgpu::BindGroup)>,
        sky: Option<(&'a wgpu::RenderPipeline, &'a wgpu::BindGroup)>,
    },
    SceneColorOpaque(SceneColorViews<'a>),
    Transparent {
        batches: &'a [DrawBatch],
        vfx: Option<&'a mut VfxDraws<'vfx>>,
        until: f32,
        scene_color: SceneColorViews<'a>,
    },
}

pub(super) struct ColorBindings {
    pub(super) groups: PbrViewGroups,
    lighting: Option<PbrLightingBindings>,
    fog: wgpu::TextureView,
}

impl ColorBindings {
    pub(super) fn prepare(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pipelines: &Pipelines,
        record: ViewRecord<'_>,
        keys: impl IntoIterator<Item = PbrViewLayoutKey>,
    ) -> Result<(), WgpuRenderError> {
        self.groups.prepare(keys, |key| {
            record.data.material_view(
                context,
                pipelines,
                record.view.id,
                key,
                &self.fog,
                self.lighting.as_ref(),
            )
        })
    }
}

#[derive(Clone, Copy)]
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
        let store = if self.preserve_color {
            wgpu::StoreOp::Store
        } else {
            wgpu::StoreOp::Discard
        };
        begin_raster_pass(
            encoder,
            label,
            &[color_attachment(
                self.color.view,
                self.load,
                self.resolve.map(|view| (view, store)),
            )],
            Some(depth_attachment(
                self.depth,
                self.depth_write.then_some(wgpu::LoadOp::Load),
                wgpu::StoreOp::Store,
            )),
        )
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
