use crate::SortedTransparency3d;
use crate::gpu::{GpuResult, Required};
use nara_render_core::{
    ViewLoadOp,
    gpu::{
        GpuAllocationId, GraphTexture, RenderPassContext, RenderTargetView, ViewPassResources,
        WgpuRenderError, begin_raster_pass, color_attachment, depth_attachment,
    },
};

use crate::{
    AtmosphereLut, CameraShading3d, FeatureHook, MsaaSamples, ProjectedLightMask, RenderFeature3d,
    RenderFeature3dPrepare, RenderFeature3dView, ViewBlackboard, ViewMetadata,
};

use super::{
    DeviceData, DrawPass, FeatureSlice, FeatureViewBase, MsaaPipelines, ShadowFallback, ViewRecord,
    batch::DrawBatch,
    custom_bindings::SceneColorViews,
    frame::{PbrLightingBindings, PbrViewGroups},
    ibl::{IblBindings, ProbeBinding, ProbeInputs},
    pipeline::{OpaqueMrt, PbrViewLayoutKey, Pipelines},
    scene::Background,
    schedule::{self, texture},
    set_viewport,
};

mod attachments;
mod features;
mod transparent;
use attachments::ColorAttachments;
#[cfg(test)]
pub(super) use attachments::color_depth_store;
pub(super) use attachments::{physical_depth_store, resolve_store};
pub(super) use features::{
    FeatureOperation, FeatureStageRecord, feature_uses_directional_cookies,
    record_feature_stage_filtered,
};
use features::{draw_features_filtered, prepare_features_filtered};
pub(super) use transparent::transparent_vfx_cursor;
#[cfg(test)]
use transparent::{transmission_layer, transmission_mip_level};
mod depth;
pub(super) use depth::DepthPhase;

impl DeviceData {
    pub(super) fn raster_msaa(&mut self, device: &wgpu::Device) -> &mut MsaaPipelines {
        let cache = self.pipeline_cache.as_ref();
        self.msaa
            .get_or_insert_with(|| MsaaPipelines::new(device, cache))
    }

    pub(super) fn record_opaque<'a>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'a>,
        graph: ViewPassResources<'_>,
        feature_base: FeatureViewBase<'a>,
        features: &mut [Box<dyn RenderFeature3d>],
        extensions: &mut ViewMetadata,
    ) -> GpuResult {
        let has_mtoon_outline = record.plan.steps.has_mtoon_outline;
        let post_snapshot = record.plan.steps.scene_color_opaque;
        let load = record.plan.color.opaque_load(record.view.load);
        let mut attachments = ColorAttachments::new(
            graph,
            graph.has_write(texture::RESOLVE_COLOR),
            load,
            record.plan.steps.after_opaque,
            record.plan.mrt,
        )?;
        debug_assert_eq!(
            attachments
                .color
                .view
                .texture()
                .usage()
                .contains(wgpu::TextureUsages::TRANSIENT_ATTACHMENT),
            graph.attachment_eligible_for_memoryless(texture::COLOR),
        );
        attachments.resolve_store = record.plan.opaque_resolve_store();
        let viewport_clear = match record.view.load {
            ViewLoadOp::ClearViewport(color) if record.plan.mrt.count() > 1 => {
                Some(self.pipelines.mrt_clear(
                    context,
                    attachments.color.format,
                    record.plan.mrt,
                    color,
                    record.frame,
                )?)
            }
            ViewLoadOp::ClearViewport(color) => {
                Some(self.raster_msaa(context.device).prepare_clear_color(
                    context,
                    attachments.color.format,
                    record.samples.count(),
                    true,
                    color,
                    record.frame,
                )?)
            }
            _ => None,
        };
        let wireframe = record.batches.shading == CameraShading3d::Wireframe;
        let mut sky = None;
        let mesh_lighting = !wireframe && record.batches.has_pbr;
        let feature_lighting = record.batches.shadows.feature_lighting;
        let mut lighting = None;
        if mesh_lighting
            || feature_lighting
            || matches!(record.background, Some(Background::Skybox { .. }))
        {
            let environments = record.scene.environments(context.device, Some(&self.ibl));
            let (ibl, probes) = self.ibl.view_bindings(
                context,
                record.view.id,
                ProbeInputs {
                    environments,
                    view_order: &record.scene.view_order,
                    irradiance_probes: &record.scene.irradiance_probes,
                    ambient_cubes: &record.scene.ambient_cubes,
                    grids: &record.data.irradiance_grids,
                    origins: &record.data.raster_origins,
                },
                !record.scene.disable_ibl,
                |id| record.scene.camera_environment(id),
            )?;
            if let Some(Background::Skybox { image, .. }) = record.background {
                let pipeline = self.pipelines.sky(
                    attachments.color.format,
                    record.samples,
                    false,
                    record.plan.mrt,
                    record.frame,
                )?;
                let binding = record.data.sky_view(
                    &mut self.sky_groups,
                    context,
                    &self.pipelines,
                    &mut self.images,
                    (record.view.id, image.as_ref()),
                    (&ibl, &probes),
                )?;
                sky = Some((pipeline, binding));
            }
            if mesh_lighting || feature_lighting {
                let cloud_shadow = extensions
                    .get::<ProjectedLightMask>()
                    .map(|mask| graph.read(mask.texture))
                    .transpose()?;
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
            let pipeline = self.pipelines.sky(
                attachments.color.format,
                record.samples,
                true,
                record.plan.mrt,
                record.frame,
            )?;
            let binding = record.data.atmospheric_sky_view(
                &mut self.sky_groups,
                context.device,
                self.pipelines.sky_layout(true),
                record.view.id,
            )?;
            sky = Some((pipeline, binding));
        }
        let mut bindings = ColorBindings {
            groups: PbrViewGroups::default(),
            motion: record
                .recording
                .motion
                .borrow()
                .as_ref()
                .filter(|_| attachments.surfaces.velocity.is_some())
                .cloned(),
            fog: (self.empty_froxel_lut.clone(), None),
            lighting,
        };
        if feature_lighting {
            bindings.prepare(context, &self.pipelines, record, [PbrViewLayoutKey::LIT])?;
        }
        let feature_group = feature_lighting
            .then(|| bindings.groups.get(PbrViewLayoutKey::LIT).cloned())
            .transpose()?;
        let feature_shadow_map = record.csm.filter(|_| record.after_opaque_needs_cascades);
        let cookie_atlas = feature_uses_directional_cookies(
            features,
            record.view,
            feature_base.active_cascades.is_some(),
        )
        .then(|| {
            let (atlas, id) = self.lightmaps.view(context, true);
            (atlas.clone(), id)
        });
        let feature_view = if record.plan.steps.after_opaque {
            let mut view = feature_base.build(
                attachments.color.format,
                None,
                None,
                feature_shadow_map.map(|d| &d.view),
            );
            view.scene_lighting_group = feature_group.as_ref();
            view.light_cookies = cookie_atlas
                .as_ref()
                .map(|(atlas, id)| {
                    record
                        .data
                        .feature_light_cookies(record.view.id, (atlas, *id))
                })
                .transpose()?;
            view.shadow_cascades_residency = feature_shadow_map.map(|d| d.id.id());
            super::screen_lighting::feature_inputs(&mut view, graph)?;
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
            feature_view.map(|view| (features, view, graph, extensions)),
        )?;
        bindings.retain_for_replay(
            record,
            has_mtoon_outline
                || record.plan.steps.has_xray_silhouette
                || record.plan.steps.opaque_project
                || post_snapshot
                || record.plan.first_transparent.is_some(),
        );
        Ok(())
    }

    pub(super) fn record_color_step(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        step: nara_render_core::gpu::ViewStepId,
    ) -> GpuResult {
        use schedule::{
            MTOON_OUTLINE, OIT_ACCUM, SCENE_COLOR_OPAQUE, TRANSPARENT_PRE_OIT, TRANSPARENT_Z_WRITE,
            XRAY_SILHOUETTE,
        };
        let plan = record.plan;
        let opaque = matches!(step, MTOON_OUTLINE | SCENE_COLOR_OPAQUE | XRAY_SILHOUETTE);
        let mut bindings = if opaque {
            Self::take_color(record)?
        } else {
            Self::transparent_bindings(record, graph)?
        };
        let keep;
        let mut attachments = if step == OIT_ACCUM {
            ColorAttachments {
                surfaces: Default::default(),
                color: graph.write(texture::OIT_ACCUM)?.target,
                resolve: None,
                depth: graph.read(texture::DEPTH)?.target.view,
                depth_write: false,
                depth_store: wgpu::StoreOp::Store,
                resolve_store: wgpu::StoreOp::Store,
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            }
        } else if step == XRAY_SILHOUETTE {
            ColorAttachments {
                surfaces: Default::default(),
                color: graph.write(texture::XRAY_COLOR)?.target,
                resolve: None,
                depth: graph.write(texture::XRAY_DEPTH)?.target.view,
                depth_write: true,
                depth_store: wgpu::StoreOp::Store,
                resolve_store: wgpu::StoreOp::Store,
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            }
        } else {
            let mrt = if step == SCENE_COLOR_OPAQUE {
                plan.mrt
            } else {
                OpaqueMrt::COLOR
            };
            let resolves = graph.has_write(texture::RESOLVE_COLOR);
            ColorAttachments::new(
                graph,
                resolves,
                wgpu::LoadOp::Load,
                step != TRANSPARENT_PRE_OIT,
                mrt,
            )?
        };
        let layer = match step {
            MTOON_OUTLINE | SCENE_COLOR_OPAQUE => {
                let snapshot = step == MTOON_OUTLINE && plan.steps.scene_color_opaque;
                keep =
                    snapshot || plan.steps.has_xray_silhouette || plan.first_transparent.is_some();
                attachments.resolve_store = resolve_store(
                    snapshot || plan.steps.has_xray_silhouette || plan.color.continues_after_opaque,
                );
                if step == MTOON_OUTLINE {
                    ColorLayer::MToonOutline
                } else {
                    ColorLayer::SceneColorOpaque((Some(graph.read(texture::OPAQUE_COLOR)?), None))
                }
            }
            XRAY_SILHOUETTE => {
                keep = plan.first_transparent.is_some();
                ColorLayer::XRaySilhouette
            }
            TRANSPARENT_Z_WRITE => {
                keep = plan.later_transparent;
                attachments.resolve_store =
                    resolve_store(plan.later_transparent || plan.steps.after_transparent);
                ColorLayer::TransparentWithZWrite
            }
            TRANSPARENT_PRE_OIT => {
                keep = true;
                attachments.resolve_store = wgpu::StoreOp::Store;
                ColorLayer::Transparent {
                    batches: record.batches.pre_oit_transparent(),
                    vfx: None,
                    until: f32::NEG_INFINITY,
                    scene_color: (
                        opaque_scene_color(graph, record.batches.uses_scene_color)?,
                        None,
                    ),
                }
            }
            OIT_ACCUM => {
                keep = true;
                ColorLayer::Oit(graph.write(texture::OIT_REVEAL)?.target.view)
            }
            _ => return Err(WgpuRenderError::InvalidTarget("unknown 3D color step")),
        };
        self.record_color(context, record, attachments, &mut bindings, layer, None)?;
        bindings.retain_for_replay(record, keep);
        Ok(())
    }

    fn mesh_lighting(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        (ibl, probes): (IblBindings, ProbeBinding),
        cloud_shadow: Option<GraphTexture<'_>>,
    ) -> GpuResult<PbrLightingBindings> {
        let lit = record.batches.needs_lighting();
        let has_atlas = lit && record.data.local_atlas(record.view.id).is_some();
        let csm = record.csm;
        let atlas = has_atlas.then(|| graph.read(texture::ATLAS)).transpose()?;
        let maps = match (csm, atlas) {
            (Some(csm), Some(atlas)) => [&csm.view, atlas.target.view],
            (csm, atlas) => {
                let fallback = self
                    .shadow_fallback
                    .get_or_insert_with(|| ShadowFallback::new(context));
                [
                    csm.map_or(&fallback.cascades, |d| &d.view),
                    atlas.map_or(&fallback.atlas, |texture| texture.target.view),
                ]
            }
        };
        super::screen_lighting::check(context.gpu_context())?;
        let fallback = self
            .screen_fallbacks
            .get_or_insert_with(|| crate::ScreenLightingFallbacks::for_pass(context));
        let screen_indirect_ao = super::screen_lighting::indirect_key(graph)
            .map(|key| graph.read(key))
            .transpose()?;
        let contact_shadows = graph
            .has_read(crate::Render3dShared::CONTACT_SHADOWS)
            .then(|| graph.read(crate::Render3dShared::CONTACT_SHADOWS))
            .transpose()?;
        let (lightmaps, lightmap_id) = self.lightmaps.view(context, lit);
        Ok(PbrLightingBindings {
            ibl,
            probes,
            shadows: maps.map(wgpu::TextureView::clone),
            lightmaps: lightmaps.clone(),
            screen_indirect_ao: screen_indirect_ao
                .map_or(&fallback.indirect, |read| read.target.view)
                .clone(),
            contact_shadows: contact_shadows
                .map_or(&fallback.contact_shadows, |read| read.target.view)
                .clone(),
            cloud_shadow: cloud_shadow.map(|read| read.target.view.clone()),
            residency: [
                csm.map(|d| d.id.id()),
                atlas.and_then(|read| read.allocation_id),
                screen_indirect_ao.and_then(|read| read.allocation_id),
                contact_shadows.and_then(|read| read.allocation_id),
                cloud_shadow.and_then(|read| read.allocation_id),
                Some(lightmap_id),
            ],
        })
    }

    fn take_color(record: ViewRecord<'_>) -> GpuResult<ColorBindings> {
        record
            .recording
            .color
            .take()
            .required("3D color pass requires its opaque bindings")
    }

    fn record_color(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        mut attachments: ColorAttachments<'_>,
        bindings: &mut ColorBindings,
        mut layer: ColorLayer<'_>,
        mut features: Option<(
            FeatureSlice<'_>,
            RenderFeature3dView<'_>,
            ViewPassResources<'_>,
            &mut ViewMetadata,
        )>,
    ) -> GpuResult {
        let (batches, label, scene_color) = match &layer {
            ColorLayer::Opaque { .. } => {
                (record.batches.opaque(), "nara_3d_opaque_sky", (None, None))
            }
            ColorLayer::MToonOutline => (
                record.batches.mtoon_outlines.as_slice(),
                "nara_3d_mtoon_outline",
                (None, None),
            ),
            ColorLayer::XRaySilhouette => (
                record.batches.xray_silhouettes.as_slice(),
                "nara_3d_xray_silhouette",
                (None, None),
            ),
            ColorLayer::SceneColorOpaque(scene_color) => (
                record.batches.scene_color_opaque(),
                "nara_3d_scene_color_opaque",
                *scene_color,
            ),
            ColorLayer::TransparentWithZWrite => (
                record.batches.transparent_z_write(),
                "nara_3d_transparent_z_write",
                (None, None),
            ),
            ColorLayer::Oit(_) => (record.batches.oit(), "3d.oit_accum", (None, None)),
            ColorLayer::Transparent {
                batches,
                scene_color,
                ..
            } => (*batches, "nara_3d_transparent", *scene_color),
        };
        use super::batch::DrawLayer;
        let format = attachments.color.format;
        let samples = record.samples;
        let outline = |layer| DrawPass::outline(format, samples, layer);
        let draw_pass = match layer {
            ColorLayer::Oit(_) => DrawPass::Oit,
            ColorLayer::MToonOutline => outline(DrawLayer::Opaque),
            ColorLayer::XRaySilhouette => DrawPass::XRaySilhouette(format, samples),
            _ if record.batches.shading == CameraShading3d::Wireframe => {
                DrawPass::Wireframe(format, samples)
            }
            _ => DrawPass::Scene(format, samples, attachments.surfaces.mrt()),
        };
        let transparent_outlines = match layer {
            ColorLayer::TransparentWithZWrite => Some(DrawLayer::TransparentWithZWrite),
            ColorLayer::Transparent { .. } => Some(DrawLayer::Transparent),
            ColorLayer::Oit(_) => Some(DrawLayer::Oit),
            _ => None,
        }
        .filter(|_| super::batch::draws_mtoon_outlines(record.batches.shading))
        .map(outline);
        self.prepare_color_commands(
            context,
            record,
            batches,
            draw_pass,
            scene_color,
            transparent_outlines,
        )?;
        bindings.prepare(
            context,
            &self.pipelines,
            record,
            self.commands.iter().flat_map(|command| command.views()),
        )?;
        if let Some((features, view, graph, metadata)) = &mut features {
            let layout = view
                .scene_lighting_group
                .is_some()
                .then(|| self.pipelines.view_layout(PbrViewLayoutKey::LIT));
            prepare_features_filtered(
                context,
                view,
                features,
                *graph,
                metadata,
                layout,
                Some(false),
            )?;
        }
        // Only third-party features still require a color-only pass.
        let fused = attachments.surfaces.mrt() != OpaqueMrt::COLOR;
        let mut pass = if let ColorLayer::Oit(reveal) = &layer {
            let clear = wgpu::Color {
                r: 1.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            };
            begin_raster_pass(
                context,
                label,
                &[
                    color_attachment(attachments.color.view, attachments.load, None),
                    color_attachment(reveal, wgpu::LoadOp::Clear(clear), None),
                ],
                Some(depth_attachment(
                    attachments.depth,
                    None,
                    wgpu::StoreOp::Store,
                )),
            )
        } else if matches!(layer, ColorLayer::XRaySilhouette) {
            begin_raster_pass(
                context,
                label,
                &[color_attachment(
                    attachments.color.view,
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    None,
                )],
                Some(depth_attachment(
                    attachments.depth,
                    Some(wgpu::LoadOp::Clear(0.0)),
                    wgpu::StoreOp::Store,
                )),
            )
        } else {
            let first = ColorAttachments {
                depth_store: physical_depth_store(
                    attachments.depth_store,
                    !(fused && features.is_some()),
                ),
                ..attachments
            };
            first.begin(context, label)
        };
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
        let transparent = matches!(
            layer,
            ColorLayer::TransparentWithZWrite | ColorLayer::Transparent { .. } | ColorLayer::Oit(_)
        );
        if matches!(layer, ColorLayer::MToonOutline) {
            pass.insert_debug_marker("3d.mtoon_outline.draw");
        } else if matches!(layer, ColorLayer::XRaySilhouette) {
            pass.insert_debug_marker("3d.xray_silhouette.draw");
        } else if matches!(layer, ColorLayer::TransparentWithZWrite) {
            pass.insert_debug_marker("3d.transparent_z_write.draw");
        } else if matches!(layer, ColorLayer::Oit(_)) {
            pass.insert_debug_marker("3d.oit_accum.draw");
        } else if transparent {
            pass.insert_debug_marker("3d.transparent.draw");
        }
        let mut previous_mask = None;
        pass.set_bind_group(1, record.data.geometry.as_ref(), &[]);
        let mut state = crate::gpu::draw::DrawState::resume(record);
        let mut last_batch = None;
        let mut vfx_flushed = false;
        for command in &self.commands {
            let batch = &batches[command.batch];
            let draw = &record.scene.instances.draws[batch.draw];
            let new_batch = last_batch != Some(command.batch);
            last_batch = Some(command.batch);
            if !transparent {
                let masked = record.scene.instances.materials.get(draw.material).alpha
                    == nara_pbr_shader::PsoAlphaMode::Mask;
                if previous_mask != Some(masked) {
                    pass.insert_debug_marker(if masked {
                        "3d.masked.draw"
                    } else {
                        "3d.opaque.draw"
                    });
                    previous_mask = Some(masked);
                }
            }
            if new_batch && let ColorLayer::Transparent { vfx: Some(vfx), .. } = &mut layer {
                let queue = record
                    .scene
                    .instances
                    .materials
                    .get(draw.material)
                    .render_queue_offset();
                if let Some(cursor) = transparent_vfx_cursor(
                    queue,
                    record.batches.camera.distance(draw.center),
                    &mut vfx_flushed,
                ) {
                    state.reset_bindings(&mut pass);
                    draws += vfx.draw_before(&mut pass, cursor);
                    // External encoders may change bindings even when they emit no draws.
                    pass.set_bind_group(1, record.data.geometry.as_ref(), &[]);
                }
            }
            if let Some(view_key) = command.view(0) {
                state.bind_view(&mut pass, &bindings.groups, view_key)?;
            }
            draws += command.draw_batch(
                &mut state,
                &mut pass,
                record,
                batch,
                false,
                &bindings.groups,
            )?;
        }
        state.finish(&mut pass, record);
        if !vfx_flushed
            && let ColorLayer::Transparent {
                vfx: Some(vfx),
                until,
                ..
            } = &mut layer
        {
            draws += vfx.draw_before(&mut pass, *until);
        }
        if let Some((features, view, graph, metadata)) = features {
            if fused {
                debug_assert!(
                    !attachments
                        .color
                        .view
                        .texture()
                        .usage()
                        .contains(wgpu::TextureUsages::TRANSIENT_ATTACHMENT)
                );
                drop(pass);
                attachments.load = wgpu::LoadOp::Load;
                pass = attachments
                    .color_only()
                    .begin(context, "nara_3d_after_opaque");
            }
            draw_features_filtered(&mut pass, &view, features, graph, metadata, Some(false))?;
        }
        drop(pass);
        context.record_draw_calls(draws);
        self.commands.clear();
        context.record_world_instances(batches.iter().map(|batch| batch.instances.len()).sum());
        Ok(())
    }
}

pub(super) fn opaque_scene_color(
    graph: ViewPassResources<'_>,
    required: bool,
) -> GpuResult<Option<nara_render_core::gpu::GraphTexture<'_>>> {
    required
        .then(|| graph.read(texture::OPAQUE_COLOR))
        .transpose()
}

enum ColorLayer<'a> {
    Opaque {
        viewport_clear: Option<(&'a wgpu::RenderPipeline, &'a wgpu::BindGroup)>,
        sky: Option<(&'a wgpu::RenderPipeline, &'a wgpu::BindGroup)>,
    },
    MToonOutline,
    XRaySilhouette,
    SceneColorOpaque(SceneColorViews<'a>),
    TransparentWithZWrite,
    Oit(&'a wgpu::TextureView),
    Transparent {
        batches: &'a [DrawBatch],
        vfx: Option<&'a mut (dyn SortedTransparency3d + 'static)>,
        until: f32,
        scene_color: SceneColorViews<'a>,
    },
}

pub(super) struct ColorBindings {
    pub(super) groups: PbrViewGroups,
    lighting: Option<PbrLightingBindings>,
    motion: Option<super::motion::MotionGeometry>,
    fog: (Option<wgpu::TextureView>, Option<GpuAllocationId>),
}

impl ColorBindings {
    fn retain_for_replay(self, record: ViewRecord<'_>, more_meshes: bool) {
        let needed = more_meshes
            || record.plan.color.surface_replay
            || record.batches.shadows.feature_lighting;
        record.recording.color.replace(needed.then_some(self));
    }

    pub(super) fn set_fog(&mut self, fog: nara_render_core::gpu::GraphTexture<'_>) {
        if self.fog.0.as_ref() != Some(fog.target.view) || self.fog.1 != fog.allocation_id {
            self.fog = (Some(fog.target.view.clone()), fog.allocation_id);
            self.groups = PbrViewGroups::default();
        }
    }
    pub(super) fn ensure_lit(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pipelines: &Pipelines,
        data: &super::frame::FrameData,
        id: nara_render_core::RenderViewId,
    ) -> GpuResult {
        self.groups.prepare([PbrViewLayoutKey::LIT], |key| {
            data.material_view(
                context,
                pipelines,
                id,
                key,
                (self.fog.0.as_ref(), self.fog.1),
                (self.lighting.as_ref(), None),
            )
        })
    }

    pub(super) fn prepare(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pipelines: &Pipelines,
        record: ViewRecord<'_>,
        keys: impl IntoIterator<Item = PbrViewLayoutKey>,
    ) -> GpuResult {
        self.groups.prepare(keys, |key| {
            record.data.material_view(
                context,
                pipelines,
                record.view.id,
                key,
                (self.fog.0.as_ref(), self.fog.1),
                (self.lighting.as_ref(), self.motion.as_ref()),
            )
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/transmission_tests.rs"]
mod transmission_tests;
