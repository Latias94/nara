use crate::SortedTransparency3d;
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
    color_load,
    custom_bindings::SceneColorViews,
    frame::{PbrLightingBindings, PbrViewGroups},
    ibl::IblBindings,
    pipeline::{OpaqueMrt, PbrViewLayoutKey, Pipelines},
    reflections::{ProbeBinding, ProbeInputs},
    scene::Background,
    schedule::{self, texture},
    set_viewport,
};

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/raster_tests.rs"]
mod tests;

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
    ) -> Result<(), WgpuRenderError> {
        let has_mtoon_outline = record.plan.steps.has_mtoon_outline;
        let post_snapshot = record.plan.steps.scene_color_opaque;
        let load = match record.view.load {
            ViewLoadOp::ClearViewport(_) | ViewLoadOp::Load => {
                if record.plan.color.seed_prior {
                    wgpu::LoadOp::Load
                } else {
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                }
            }
            other => color_load(other),
        };
        let mut attachments = ColorAttachments::new(
            graph,
            graph.has_write(texture::RESOLVE_COLOR),
            load,
            record.plan.steps.after_opaque,
            record.plan.mrt,
        )?;
        attachments.preserve_color =
            record.plan.color.preserve_decal_color || record.plan.steps.needs_decals;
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
            let probes = self.probe_buffer.upload(
                context,
                &mut self.ibl,
                ProbeInputs {
                    environments,
                    view_order: &record.scene.view_order,
                    irradiance_probes: &record.scene.irradiance_probes,
                    ambient_cubes: &record.scene.ambient_cubes,
                    grids: &record.data.irradiance_grids,
                },
                |id| record.scene.camera_environment(id),
            )?;
            let ibl = self
                .ibl
                .bindings(context, record.scene.camera_environment(record.view.id))?;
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
                &self.pipelines.atmospheric_sky_layout,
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
        *record.recording.color.borrow_mut() = (has_mtoon_outline
            || post_snapshot
            || record.plan.first_transparent.is_some()
            || feature_lighting
            || record.plan.color.surface_replay)
            .then_some(bindings);
        Ok(())
    }

    pub(super) fn record_mtoon_outline(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let mut bindings = record
            .recording
            .color
            .take()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D MToon outline pass requires its opaque bindings",
            ))?;
        let post_snapshot = record.plan.steps.scene_color_opaque;
        let later_color = post_snapshot || record.plan.color.after_ssr;
        let resolves = graph.has_write(texture::RESOLVE_COLOR);
        let mut attachments =
            ColorAttachments::new(graph, resolves, wgpu::LoadOp::Load, true, OpaqueMrt::COLOR)?;
        attachments.preserve_color = later_color;
        self.record_color(
            context,
            record,
            attachments,
            &mut bindings,
            ColorLayer::MToonOutline,
            None,
        )?;
        *record.recording.color.borrow_mut() = (post_snapshot
            || record.plan.first_transparent.is_some()
            || record.batches.shadows.feature_lighting
            || record.plan.color.surface_replay)
            .then_some(bindings);
        Ok(())
    }

    pub(super) fn record_transparent_z_write(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        later_transparent: bool,
    ) -> Result<(), WgpuRenderError> {
        let mut bindings = Self::transparent_bindings(record, graph)?;
        let resolves = graph.has_write(texture::RESOLVE_COLOR);
        let mut attachments =
            ColorAttachments::new(graph, resolves, wgpu::LoadOp::Load, true, OpaqueMrt::COLOR)?;
        attachments.preserve_color = later_transparent || record.plan.steps.after_transparent;
        self.record_color(
            context,
            record,
            attachments,
            &mut bindings,
            ColorLayer::TransparentWithZWrite,
            None,
        )?;
        *record.recording.color.borrow_mut() = (later_transparent
            || record.batches.shadows.feature_lighting
            || record.plan.color.surface_replay)
            .then_some(bindings);
        Ok(())
    }

    pub(super) fn record_transparent_pre_oit(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let mut bindings = Self::transparent_bindings(record, graph)?;
        let mut attachments =
            ColorAttachments::new(graph, false, wgpu::LoadOp::Load, false, OpaqueMrt::COLOR)?;
        attachments.preserve_color = true;
        let snapshot = opaque_scene_color(graph, record.batches.uses_scene_color)?;
        self.record_color(
            context,
            record,
            attachments,
            &mut bindings,
            ColorLayer::Transparent {
                batches: record.batches.pre_oit_transparent(),
                vfx: None,
                until: f32::NEG_INFINITY,
                scene_color: (snapshot, None),
            },
            None,
        )?;
        *record.recording.color.borrow_mut() = Some(bindings);
        Ok(())
    }

    fn mesh_lighting(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        (ibl, probes): (IblBindings, ProbeBinding),
        cloud_shadow: Option<GraphTexture<'_>>,
    ) -> Result<PbrLightingBindings, WgpuRenderError> {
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
        let fallback = self.screen_fallbacks.get_or_insert_with(|| {
            crate::ScreenLightingFallbacks::new(context.device, context.queue)
        });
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

    pub(super) fn record_scene_color_opaque(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let mut bindings = record
            .recording
            .color
            .take()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D scene-color opaque pass requires its opaque bindings",
            ))?;
        let later_after_scene_color_opaque = record.plan.color.after_ssr;
        let resolves = graph.has_write(texture::RESOLVE_COLOR);
        let mut attachments =
            ColorAttachments::new(graph, resolves, wgpu::LoadOp::Load, true, record.plan.mrt)?;
        attachments.preserve_color = later_after_scene_color_opaque;
        let scene_color = (Some(graph.read(texture::OPAQUE_COLOR)?), None);
        self.record_color(
            context,
            record,
            attachments,
            &mut bindings,
            ColorLayer::SceneColorOpaque(scene_color),
            None,
        )?;
        *record.recording.color.borrow_mut() = (record.plan.first_transparent.is_some()
            || record.batches.shadows.feature_lighting
            || record.plan.color.surface_replay)
            .then_some(bindings);
        Ok(())
    }

    fn transparent_bindings(
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
    ) -> Result<ColorBindings, WgpuRenderError> {
        let mut bindings = record
            .recording
            .color
            .take()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D transparent pass requires its opaque pass bindings",
            ))?;
        if !graph.has_read(AtmosphereLut::TEXTURE) {
            return Ok(bindings);
        }
        let fog = graph.read(AtmosphereLut::TEXTURE)?;
        bindings.set_fog(fog);
        Ok(bindings)
    }

    pub(super) fn record_oit_accum(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let mut bindings = Self::transparent_bindings(record, graph)?;
        let attachments = ColorAttachments {
            surfaces: Default::default(),
            color: graph.write(texture::OIT_ACCUM)?.target,
            resolve: None,
            depth: graph.read(texture::DEPTH)?.target.view,
            depth_write: false,
            preserve_color: true,
            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        };
        self.record_color(
            context,
            record,
            attachments,
            &mut bindings,
            ColorLayer::Oit(graph.write(texture::OIT_REVEAL)?.target.view),
            None,
        )?;
        *record.recording.color.borrow_mut() = Some(bindings);
        Ok(())
    }

    pub(super) fn record_transparent(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        vfx: Option<&mut (dyn SortedTransparency3d + 'static)>,
    ) -> Result<(), WgpuRenderError> {
        let mut scratch = std::mem::take(&mut self.transmission);
        let result = self.record_transparent_with(context, record, graph, vfx, &mut scratch);
        self.transmission = scratch;
        result
    }

    fn record_transparent_with(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        mut vfx: Option<&mut (dyn SortedTransparency3d + 'static)>,
        scratch: &mut super::batch::TransmissionScratch,
    ) -> Result<(), WgpuRenderError> {
        let mut bindings = Self::transparent_bindings(record, graph)?;
        vfx = vfx.filter(|v| v.instance_count() != 0);
        let multisampled = record.samples == MsaaSamples::X4;
        let resolves = record.plan.sorted_resolves();
        let writes_depth = record.plan.steps.transmission_depth;
        let mut attachments = ColorAttachments::new(
            graph,
            resolves,
            wgpu::LoadOp::Load,
            writes_depth,
            if writes_depth {
                record.plan.mrt
            } else {
                OpaqueMrt::COLOR
            },
        )?;
        let glass_surfaces = attachments.surfaces;
        attachments.surfaces = Default::default();
        attachments.depth_write = false;
        let snapshot = opaque_scene_color(graph, record.batches.uses_scene_color)?;
        let mut batches = record.batches.sorted_transparent();
        let ordered = &mut scratch.ordered;
        ordered.clear();
        let sort_key = |batch: &DrawBatch| {
            let draw = &record.scene.instances.draws[batch.draw];
            let queue = record
                .scene
                .instances
                .materials
                .get(draw.material)
                .render_queue_offset();
            (
                queue,
                record.batches.camera.distance(draw.center),
                draw.order,
            )
        };
        if writes_depth {
            let transmission = record.batches.transmission_opaque();
            // Both partitions are still needed for opaque replays. Merge them only for color.
            ordered
                .try_reserve(transmission.len() + batches.len())
                .map_err(|_| WgpuRenderError::Capacity("3D transmission order"))?;
            ordered.extend_from_slice(transmission);
            ordered.extend_from_slice(batches);
            ordered.sort_unstable_by(|first, second| {
                let (first_queue, first_depth, first_order) = sort_key(first);
                let (second_queue, second_depth, second_order) = sort_key(second);
                first_queue
                    .cmp(&second_queue)
                    .then_with(|| second_depth.total_cmp(&first_depth))
                    .then_with(|| first_order.cmp(&second_order))
            });
            batches = ordered;
        }
        let mut finished = false;
        if record.batches.stock_transmission {
            let source = graph.write(if multisampled {
                texture::TRANSMISSION_RESOLVE
            } else {
                texture::COLOR
            })?;
            let mips = graph.write(texture::SCENE_COLOR_MIPS)?;
            let intermediate = ColorAttachments {
                resolve: None,
                ..attachments
            };
            let before_glass = ColorAttachments {
                resolve: multisampled.then_some(source.target.view),
                preserve_color: true,
                ..intermediate
            };
            let clip = context.view_frame_context_3d(record.view.id).map_or_else(
                || record.batches.camera.mapping.world_to_clip_matrix(),
                |v| v.view_proj,
            );
            let clustered_decals = record.batches.decals.borrow().has_clustered_decals();
            let max_level = mips
                .texture
                .ok_or(WgpuRenderError::DeviceLost)?
                .mip_level_count()
                - 1;
            while let Some(index) = batches.iter().position(|batch| {
                record.scene.instances.draws[batch.draw]
                    .route
                    .stock_transmission
            }) {
                let (before, remaining) = batches.split_at(index);
                let table = &record.scene.instances;
                let first = table.materials.get(table.draws[remaining[0].draw].material);
                let depth_write = first.alpha.blend().is_none();
                // Unknown custom sampling and interleaved VFX require their original layer boundaries.
                let isolated = first.custom.is_some() || vfx.is_some();
                let (count, last_level) = transmission_layer(
                    &mut scratch.footprints,
                    remaining
                        .iter()
                        .take(if isolated { 1 } else { remaining.len() })
                        .map_while(|batch| {
                            let draw = &table.draws[batch.draw];
                            let material = table.materials.get(draw.material);
                            if !draw.route.stock_transmission
                                || material.alpha.blend().is_none() != depth_write
                                || material.custom.is_some() != first.custom.is_some()
                            {
                                return None;
                            }
                            let viewport = record.view.viewport;
                            let indices = &record.draw_indices
                                [batch.instances.start as usize..batch.instances.end as usize];
                            let level = transmission_mip_level(
                                max_level,
                                table.materials.surfaces[draw.material].transmission_lod_fraction(),
                                material.custom.is_some(),
                                clustered_decals
                                    && indices
                                        .iter()
                                        .any(|&i| !table.draws[i as usize].no_decal_receiver),
                            );
                            let rect = super::batch::refraction_footprint(
                                clip,
                                viewport,
                                indices.iter().map(|&i| {
                                    let instance = &table.draws[i as usize];
                                    (instance.bounds, &instance.transform)
                                }),
                                level,
                                material.source.as_ref().map(|asset| asset.descriptor()),
                            );
                            Some((rect, level))
                        }),
                );
                let (glass, after) = remaining.split_at(count);
                finished = record
                    .plan
                    .glass_finishes_sorted(after.is_empty(), vfx.is_some());
                if !before.is_empty() || vfx.is_some() || multisampled {
                    self.record_color(
                        context,
                        record,
                        before_glass,
                        &mut bindings,
                        ColorLayer::Transparent {
                            batches: before,
                            vfx: vfx.as_deref_mut(),
                            until: sort_key(&glass[0]).1,
                            scene_color: (snapshot, None),
                        },
                        None,
                    )?;
                }
                self.pipelines.scene_color_mips.record_through(
                    context,
                    source,
                    mips,
                    record.view.viewport,
                    last_level,
                )?;
                let mips = Some(mips);
                let scene_color = if first.custom.is_some() {
                    (mips, None)
                } else {
                    (snapshot, mips)
                };
                self.record_color(
                    context,
                    record,
                    ColorAttachments {
                        depth_write,
                        surfaces: if depth_write {
                            glass_surfaces
                        } else {
                            Default::default()
                        },
                        ..if finished { attachments } else { intermediate }
                    },
                    &mut bindings,
                    ColorLayer::Transparent {
                        batches: glass,
                        vfx: None,
                        until: f32::NEG_INFINITY,
                        scene_color,
                    },
                    None,
                )?;
                batches = after;
            }
        }
        if !finished {
            self.record_color(
                context,
                record,
                attachments,
                &mut bindings,
                ColorLayer::Transparent {
                    batches,
                    vfx: vfx.as_deref_mut(),
                    until: f32::NEG_INFINITY,
                    scene_color: (snapshot, None),
                },
                None,
            )?;
        }
        if let Some(vfx) = vfx {
            context.record_world_instances(vfx.instance_count());
        }
        *record.recording.color.borrow_mut() = (record.batches.shadows.feature_lighting
            || record.plan.color.surface_replay)
            .then_some(bindings);
        Ok(())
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
    ) -> Result<(), WgpuRenderError> {
        let (batches, label, scene_color) = match &layer {
            ColorLayer::Opaque { .. } => {
                (record.batches.opaque(), "nara_3d_opaque_sky", (None, None))
            }
            ColorLayer::MToonOutline => (
                record.batches.mtoon_outlines.as_slice(),
                "nara_3d_mtoon_outline",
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
        let wireframe = record.batches.shading == CameraShading3d::Wireframe;
        let draw_pass = if matches!(layer, ColorLayer::Oit(_)) {
            DrawPass::Oit
        } else if matches!(layer, ColorLayer::MToonOutline) {
            DrawPass::MToonOutline(
                attachments.color.format,
                record.samples,
                super::batch::DrawLayer::Opaque,
            )
        } else if wireframe {
            DrawPass::Wireframe(attachments.color.format, record.samples)
        } else {
            DrawPass::Scene(
                attachments.color.format,
                record.samples,
                attachments.surfaces.mrt(),
            )
        };
        let transparent_outlines = if !super::batch::draws_mtoon_outlines(record.batches.shading) {
            None
        } else {
            match &layer {
                ColorLayer::TransparentWithZWrite => Some(DrawPass::MToonOutline(
                    attachments.color.format,
                    record.samples,
                    super::batch::DrawLayer::TransparentWithZWrite,
                )),
                ColorLayer::Transparent { .. } => Some(DrawPass::MToonOutline(
                    attachments.color.format,
                    record.samples,
                    super::batch::DrawLayer::Transparent,
                )),
                ColorLayer::Oit(_) => Some(DrawPass::MToonOutline(
                    super::oit::ACCUM_FORMAT,
                    MsaaSamples::Off,
                    super::batch::DrawLayer::Oit,
                )),
                _ => None,
            }
        };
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
            self.commands.iter().map(|command| command.view),
        )?;
        if let Some((features, view, graph, metadata)) = &mut features {
            let layout = view
                .scene_lighting_group
                .is_some()
                .then(|| self.pipelines.view_layout(PbrViewLayoutKey::LIT));
            prepare_features(context, view, features, *graph, metadata, layout)?;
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
                context.encoder,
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
        } else {
            attachments.begin(context.encoder, label)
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
        } else if matches!(layer, ColorLayer::TransparentWithZWrite) {
            pass.insert_debug_marker("3d.transparent_z_write.draw");
        } else if matches!(layer, ColorLayer::Oit(_)) {
            pass.insert_debug_marker("3d.oit_accum.draw");
        } else if transparent {
            pass.insert_debug_marker("3d.transparent.draw");
        }
        let mut previous_mask = None;
        pass.set_bind_group(1, &record.data.geometry, &[]);
        let mut state = crate::gpu::draw::DrawState::default();
        let mut bound_view = None;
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
                    draws += vfx.draw_before(&mut pass, cursor);
                    // External encoders may change bindings even when they emit no draws.
                    pass.set_bind_group(1, &record.data.geometry, &[]);
                    bound_view = None;
                    state = Default::default();
                }
            }
            if bound_view != Some(command.view) {
                pass.set_bind_group(0, bindings.groups.get(command.view)?, &[]);
                bound_view = Some(command.view);
            }
            draws += command.draw_batch(&mut state, &mut pass, record, batch, false);
        }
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
                drop(pass);
                attachments.load = wgpu::LoadOp::Load;
                pass = attachments
                    .color_only()
                    .begin(context.encoder, "nara_3d_after_opaque");
            }
            draw_features(&mut pass, &view, features, graph, metadata)?;
        }
        drop(pass);
        context.record_draw_calls(draws);
        self.commands.clear();
        context.record_world_instances(batches.iter().map(|batch| batch.instances.len()).sum());
        Ok(())
    }
}

pub(super) fn transparent_vfx_cursor(queue: i8, distance: f32, flushed: &mut bool) -> Option<f32> {
    if queue < 0 {
        None
    } else if queue == 0 {
        Some(distance)
    } else if !*flushed {
        *flushed = true;
        Some(f32::NEG_INFINITY)
    } else {
        None
    }
}

pub(super) fn opaque_scene_color(
    graph: ViewPassResources<'_>,
    required: bool,
) -> Result<Option<nara_render_core::gpu::GraphTexture<'_>>, WgpuRenderError> {
    required
        .then(|| graph.read(texture::OPAQUE_COLOR))
        .transpose()
}

pub(super) struct FeatureStageRecord<'a> {
    pub(super) csm: Option<&'a super::shadows::Depth>,
    pub(super) label: &'static str,
    pub(super) resolves: bool,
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
        feature
            .descriptor()
            .flags
            .contains(crate::FeatureFlags::DIRECTIONAL_COOKIES)
            && schedule::feature_active(feature.as_ref(), view, has_csm)
    })
}

pub(super) fn record_feature_stage(
    context: &mut RenderPassContext<'_>,
    graph: ViewPassResources<'_>,
    stage: FeatureStageRecord<'_>,
    feature_base: FeatureViewBase<'_>,
    features: &mut [Box<dyn RenderFeature3d>],
    metadata: &mut ViewMetadata,
) -> Result<(), WgpuRenderError> {
    let attachments = ColorAttachments::new(
        graph,
        stage.resolves,
        wgpu::LoadOp::Load,
        !stage.read_only_depth,
        OpaqueMrt::COLOR,
    )?;
    let snapshot = |key| graph.has_read(key).then(|| graph.read(key)).transpose();
    let color = snapshot(texture::OPAQUE_COLOR)?;
    let depth = snapshot(texture::DEPTH_SNAPSHOT)?;
    let shadow = stage.csm;
    let mut view = feature_base.build(
        attachments.color.format,
        color.map(|texture| texture.target.view),
        depth.map(|texture| texture.target.view),
        shadow.map(|d| &d.view),
    );
    if stage.read_only_depth {
        view.raster_depth = Some(attachments.depth);
        view.raster_depth_residency = graph.read(texture::DEPTH)?.allocation_id;
    }
    view.opaque_scene_color_residency = color.and_then(|texture| texture.allocation_id);
    view.opaque_depth_residency = depth.and_then(|texture| texture.allocation_id);
    view.shadow_cascades_residency = shadow.map(|d| d.id.id());
    super::screen_lighting::feature_inputs(&mut view, graph)?;
    view.scene_lighting_group = stage.scene_lighting.map(|(_, group)| group);
    view.light_cookies = stage.light_cookies;
    prepare_features(
        context,
        &view,
        features,
        graph,
        metadata,
        stage.scene_lighting.map(|(layout, _)| layout),
    )?;
    let mut pass = attachments.begin(context.encoder, stage.label);
    draw_features(&mut pass, &view, features, graph, metadata)
}

fn prepare_features(
    context: &mut RenderPassContext<'_>,
    view: &RenderFeature3dView<'_>,
    features: &mut [Box<dyn RenderFeature3d>],
    graph: ViewPassResources<'_>,
    metadata: &mut ViewMetadata,
    scene_lighting_layout: Option<&wgpu::BindGroupLayout>,
) -> Result<(), WgpuRenderError> {
    for (index, feature) in features.iter_mut().enumerate() {
        if !schedule::raster_feature_active(
            feature.as_ref(),
            view.view,
            view.shadow_cascades.is_some(),
        ) {
            continue;
        }
        let key = texture::FEATURE_SCRATCH.indexed(index);
        let scratch = graph
            .has_read(key)
            .then(|| graph.read(key))
            .transpose()?
            .and_then(|texture| Some((texture.target.view, texture.allocation_id?)));
        let mut board = ViewBlackboard::new(
            metadata,
            graph,
            view,
            feature.as_ref(),
            index,
            FeatureHook::Prepare,
        );
        feature.prepare(
            &mut RenderFeature3dPrepare {
                context,
                scratch,
                scene_lighting_layout,
            },
            &mut board,
        )?;
    }
    Ok(())
}

fn draw_features(
    pass: &mut wgpu::RenderPass<'_>,
    view: &RenderFeature3dView<'_>,
    features: &mut [Box<dyn RenderFeature3d>],
    graph: ViewPassResources<'_>,
    metadata: &mut ViewMetadata,
) -> Result<(), WgpuRenderError> {
    for (index, feature) in features.iter_mut().enumerate().filter(|(_, f)| {
        schedule::raster_feature_active(f.as_ref(), view.view, view.shadow_cascades.is_some())
    }) {
        set_viewport(pass, view.viewport);
        let mut board = ViewBlackboard::new(
            metadata,
            graph,
            view,
            feature.as_ref(),
            index,
            FeatureHook::Draw,
        );
        feature.draw(pass, &mut board)?;
    }
    Ok(())
}

enum ColorLayer<'a> {
    Opaque {
        viewport_clear: Option<(&'a wgpu::RenderPipeline, &'a wgpu::BindGroup)>,
        sky: Option<(&'a wgpu::RenderPipeline, &'a wgpu::BindGroup)>,
    },
    MToonOutline,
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
    fog: (wgpu::TextureView, Option<GpuAllocationId>),
}

impl ColorBindings {
    pub(super) fn set_fog(&mut self, fog: nara_render_core::gpu::GraphTexture<'_>) {
        if self.fog.0 != *fog.target.view || self.fog.1 != fog.allocation_id {
            self.fog = (fog.target.view.clone(), fog.allocation_id);
            self.groups = PbrViewGroups::default();
        }
    }
    pub(super) fn ensure_lit(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pipelines: &Pipelines,
        data: &super::frame::FrameData,
        id: nara_render_core::RenderViewId,
    ) -> Result<(), WgpuRenderError> {
        self.groups.prepare([PbrViewLayoutKey::LIT], |key| {
            data.material_view(
                context,
                pipelines,
                id,
                key,
                (&self.fog.0, self.fog.1),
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
    ) -> Result<(), WgpuRenderError> {
        self.groups.prepare(keys, |key| {
            record.data.material_view(
                context,
                pipelines,
                record.view.id,
                key,
                (&self.fog.0, self.fog.1),
                (self.lighting.as_ref(), self.motion.as_ref()),
            )
        })
    }
}

#[derive(Clone, Copy)]
struct ColorAttachments<'a> {
    surfaces: SurfaceAttachments<'a>,
    color: RenderTargetView<'a>,
    resolve: Option<&'a wgpu::TextureView>,
    depth: &'a wgpu::TextureView,
    depth_write: bool,
    preserve_color: bool,
    load: wgpu::LoadOp<wgpu::Color>,
}

impl<'a> ColorAttachments<'a> {
    fn new(
        graph: ViewPassResources<'a>,
        resolve: bool,
        load: wgpu::LoadOp<wgpu::Color>,
        depth_write: bool,
        mrt: OpaqueMrt,
    ) -> Result<Self, WgpuRenderError> {
        let attachment = |enabled: bool, key| {
            if !enabled {
                return Ok(None);
            }
            if !graph.has_write(key) {
                return Err(WgpuRenderError::InvalidTarget(
                    "missing planned opaque MRT attachment",
                ));
            }
            Ok(Some(graph.write(key)?.target.view))
        };
        Ok(Self {
            surfaces: SurfaceAttachments {
                normal: attachment(mrt.normal, texture::NORMAL)?,
                velocity: attachment(mrt.velocity, texture::VELOCITY)?,
                load_normal: graph.has_read(texture::NORMAL),
            },
            color: graph.write(texture::COLOR)?.target,
            resolve: resolve
                .then(|| graph.write(texture::RESOLVE_COLOR))
                .transpose()?
                .map(|texture| texture.target.view),
            depth: if depth_write {
                graph.write(texture::DEPTH)?
            } else {
                graph.read(texture::DEPTH)?
            }
            .target
            .view,
            depth_write,
            preserve_color: false,
            load,
        })
    }

    fn color_only(mut self) -> Self {
        self.surfaces = Default::default();
        self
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
        let color = color_attachment(
            self.color.view,
            self.load,
            self.resolve.map(|view| (view, store)),
        );
        let mut targets = [color, None, None];
        let surfaces = self.surfaces;
        if let Some(view) = surfaces.normal {
            let load = if surfaces.load_normal {
                wgpu::LoadOp::Load
            } else {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            };
            targets[1] = color_attachment(view, load, None);
        }
        let count = surfaces.mrt().count();
        if let Some(view) = surfaces.velocity {
            targets[count - 1] = color_attachment(view, wgpu::LoadOp::Load, None);
        }
        begin_raster_pass(
            encoder,
            label,
            &targets[..count],
            Some(depth_attachment(
                self.depth,
                self.depth_write.then_some(wgpu::LoadOp::Load),
                wgpu::StoreOp::Store,
            )),
        )
    }
}

#[derive(Clone, Copy, Default)]
struct SurfaceAttachments<'a> {
    normal: Option<&'a wgpu::TextureView>,
    velocity: Option<&'a wgpu::TextureView>,
    load_normal: bool,
}

impl SurfaceAttachments<'_> {
    fn mrt(self) -> OpaqueMrt {
        OpaqueMrt {
            normal: self.normal.is_some(),
            velocity: self.velocity.is_some(),
        }
    }
}

fn transmission_mip_level(max: u32, fraction: f32, custom: bool, clustered_decals: bool) -> u32 {
    if custom || clustered_decals {
        max
    } else {
        (fraction * max as f32).ceil() as u32
    }
}

fn transmission_layer(
    rects: &mut super::batch::FootprintGrid,
    batches: impl Iterator<Item = (nara_render_core::ViewportRect, u32)>,
) -> (usize, u32) {
    rects.clear();
    let mut last_level = 0;
    for (rect, level) in batches {
        if !rects.insert_disjoint(rect) {
            break;
        }
        last_level = last_level.max(level);
    }
    (rects.len(), last_level)
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/transmission_tests.rs"]
mod transmission_tests;
