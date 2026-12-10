use nara_render_core::{
    Extent2d, ExtractedView, ViewLoadOp,
    gpu::{PooledTextureDescriptor, SceneColorMips, ViewGraph, WgpuRenderError},
    graph::{PassId, ResourceId},
};

use crate::{MsaaSamples, Outline3d, Render3dShared, RenderFeature3d, RenderFeature3dStage};

use super::{
    DrawPass, Gpu3dPass, gtao, ibl, local_shadows, motion, msaa,
    pipeline::{DEPTH_FORMAT, OUTLINE_FORMAT},
    reflectance,
    scene::ViewSettings,
    shadows, validate_viewport,
};

pub(super) const CLEAR: u8 = 0;
pub(super) const CSM: u8 = 1;
pub(super) const ATLAS: u8 = 2;
pub(super) const DEPTH: u8 = 3;
pub(super) const OPAQUE: u8 = 4;
pub(super) const TRANSPARENT: u8 = 5;
pub(super) const MSAA_SEED: u8 = 6;
pub(super) const DEPTH_RESOLVE: u8 = 7;
pub(super) const IBL_BAKE: u8 = 8;
pub(super) const GTAO: u8 = 9;
pub(super) const GTAO_BLUR: u8 = 10;
pub(super) const DECALS: u8 = 11;
pub(super) const OUTLINE_FIRST: u8 = 12;
pub(super) const OUTLINE_NEXT: u8 = 13;
pub(super) const OUTLINE_CLEAR: u8 = 14;
pub(super) const DEPTH_LOAD: u8 = 15;
pub(super) const DEPTH_RESOLVE_LOAD: u8 = 16;
pub(super) const NORMAL: u8 = 17;
pub(super) const NORMAL_LOAD: u8 = 18;
pub(super) const AFTER_TRANSPARENT: u8 = 19;
pub(super) const DECAL_EXCLUSIONS: u8 = 20;
pub(super) const SCENE_COLOR_COPY: u8 = 21;
pub(super) const SCENE_COLOR_OPAQUE: u8 = 22;
pub(super) const CULL_MAIN: u8 = 23;
pub(super) const HIZ_PASS_ONE: u8 = 24;
pub(super) const CULL_RECOVER: u8 = 25;
pub(super) const DEPTH_RECOVER: u8 = 26;
pub(super) const HIZ_HISTORY: u8 = 27;
pub(super) const CLEAR_VIEWPORT: u8 = 28;
pub(super) const DEPTH_COPY: u8 = 29;
pub(super) const BEFORE_TRANSPARENT: u8 = 30;
pub(super) const FEATURE_SCRATCH: u8 = 31;
pub(super) const SHARED_RESERVE: u8 = 32;
pub(super) const SHARED_PREPARE: u8 = 33;
pub(super) const AUTO_EXPOSURE: u8 = 34;
pub(super) const MOTION_BACKGROUND: u8 = 35;
pub(super) const MOTION: u8 = 36;
pub(super) const MOTION_LOAD: u8 = 37;
pub(super) const MOTION_RESOLVE: u8 = 38;
pub(super) const REFLECTANCE: u8 = 39;
pub(super) const SSR_RESOLVE: u8 = 40;
pub(super) const OPAQUE_COMPOSITE: u8 = 41;
pub(super) const PROBE_CAPTURE: u8 = 43;
const COMPOSITE_STAGE: usize = RenderFeature3dStage::OpaqueComposite as usize;

#[derive(Clone, Default)]
pub(super) struct SharedPlan {
    outputs: Vec<(&'static str, PooledTextureDescriptor, bool)>,
    pub(super) fog_range: [f32; 4],
    pub(super) order: Vec<(usize, usize)>,
}

impl SharedPlan {
    pub(super) fn new(
        stages: [&[Box<dyn RenderFeature3d>]; 4],
        view: &ExtractedView,
        has_csm: bool,
    ) -> Result<Self, WgpuRenderError> {
        let mut plan = Self::default();
        let mut pending = Vec::new();
        for (stage, features) in stages.iter().enumerate() {
            for (index, feature) in features.iter().enumerate() {
                if !feature_active(feature.as_ref(), view, has_csm) {
                    continue;
                }
                let outputs = feature.shared_texture_outputs(view);
                let late = stage == COMPOSITE_STAGE;
                if outputs.is_empty() && feature.shared_texture_inputs().is_empty() {
                    continue;
                }
                for &(label, descriptor) in &outputs {
                    if plan.outputs.iter().any(|entry| entry.0 == label) {
                        return Err(WgpuRenderError::InvalidTarget(
                            "duplicate 3D shared texture producer",
                        ));
                    }
                    if label == crate::CLOUD_SHADOW_LABEL
                        && (descriptor.dimension != wgpu::TextureDimension::D2
                            || descriptor.size.depth_or_array_layers != 1
                            || descriptor.sample_count != 1
                            || descriptor.view_dimension.is_some_and(|dimension| {
                                dimension != wgpu::TextureViewDimension::D2
                            })
                            || !descriptor
                                .usage
                                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
                            || !matches!(
                                descriptor.format.sample_type(None, None),
                                Some(wgpu::TextureSampleType::Float { filterable: true })
                            ))
                    {
                        return Err(WgpuRenderError::InvalidTarget(
                            "cloud shadow requires a filterable 2D texture",
                        ));
                    }
                    if label == Render3dShared::FROXEL_FOG_LABEL {
                        if !late
                            || descriptor.dimension != wgpu::TextureDimension::D3
                            || descriptor.format != wgpu::TextureFormat::Rgba16Float
                            || descriptor.sample_count != 1
                            || !descriptor
                                .usage
                                .contains(wgpu::TextureUsages::STORAGE_BINDING)
                        {
                            return Err(WgpuRenderError::InvalidTarget(
                                "invalid 3D froxel fog LUT",
                            ));
                        }
                        plan.fog_range = feature.froxel_fog_range(view).ok_or(
                            WgpuRenderError::InvalidTarget("missing 3D froxel fog range"),
                        )?;
                    }
                    plan.outputs.push((label, descriptor, late));
                }
                pending.push(((stage, index), feature.shared_texture_inputs(), outputs));
            }
        }
        let mut ready = Vec::new();
        // Composite-stage producers run in registration order after all early producers.
        let (late, mut early): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .partition(|((stage, _), _, _)| *stage == COMPOSITE_STAGE);
        while !early.is_empty() {
            let index = early
                .iter()
                .position(|(_, inputs, _)| {
                    inputs.iter().all(|label| {
                        ready.contains(label) || !plan.outputs.iter().any(|entry| entry.0 == *label)
                    })
                })
                .ok_or(WgpuRenderError::InvalidTarget(
                    "unavailable early 3D shared texture dependency",
                ))?;
            let (feature, _, outputs) = early.remove(index);
            ready.extend(outputs.into_iter().map(|entry| entry.0));
            plan.order.push(feature);
        }
        for (_, inputs, outputs) in late {
            if inputs.iter().any(|label| {
                !ready.contains(label) && plan.outputs.iter().any(|entry| entry.0 == *label)
            }) {
                return Err(WgpuRenderError::InvalidTarget(
                    "unavailable 3D composite texture dependency",
                ));
            }
            ready.extend(outputs.into_iter().map(|entry| entry.0));
        }
        Ok(plan)
    }

    fn declare(&self, graph: &mut ViewGraph<'_>) -> Vec<ResourceId> {
        let mut shared: Vec<_> = self
            .outputs
            .iter()
            .map(|&(label, descriptor, _)| graph.transient(label, descriptor))
            .collect();
        if !shared.is_empty() {
            graph.add_pass(PassId("3d.shared_reserve"), SHARED_RESERVE, &[], &shared);
        }
        if !self.order.is_empty() {
            let mut written = Vec::new();
            let reserved = shared.clone();
            for (id, &(_, _, late)) in shared.iter_mut().zip(&self.outputs) {
                if !late {
                    *id = graph.next_version(*id);
                    written.push(*id);
                }
            }
            graph.add_pass(
                PassId("3d.shared_prepare"),
                SHARED_PREPARE,
                &reserved,
                &written,
            );
        }
        shared
    }

    fn write_composite(
        &self,
        graph: &mut ViewGraph<'_>,
        shared: &mut [ResourceId],
        writes: &mut Vec<ResourceId>,
    ) {
        for (id, &(_, _, late)) in shared.iter_mut().zip(&self.outputs) {
            if late {
                *id = graph.next_version(*id);
                writes.push(*id);
            }
        }
    }

    pub(super) fn textures<'a>(
        &self,
        graph: nara_render_core::gpu::GraphPass<'a>,
        scratch_count: usize,
    ) -> Result<Vec<crate::render_feature::SharedTexture<'a>>, WgpuRenderError> {
        if self.outputs.is_empty() {
            return Ok(Vec::new());
        }
        let count = (0..).take_while(|&index| graph.read(index).is_ok()).count();
        let start = count
            .checked_sub(self.outputs.len() + scratch_count)
            .ok_or(WgpuRenderError::InvalidTarget("missing 3D shared textures"))?;
        self.outputs
            .iter()
            .enumerate()
            .map(|(index, &(label, _, _))| {
                let index = start + index;
                let view = graph.read(index)?.target.view;
                let residency =
                    graph
                        .read_residency(index)
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "3D shared texture must be pooled",
                        ))?;
                Ok((label, view, residency))
            })
            .collect()
    }
}

pub(super) fn cloud_projection(
    stages: [&[Box<dyn RenderFeature3d>]; 4],
    view: &ExtractedView,
    has_csm: bool,
) -> Option<crate::CloudShadowProjection> {
    stages
        .into_iter()
        .flatten()
        .filter(|feature| feature_active(feature.as_ref(), view, has_csm))
        .find(|feature| {
            feature
                .shared_texture_outputs(view)
                .iter()
                .any(|entry| entry.0 == crate::CLOUD_SHADOW_LABEL)
        })
        .and_then(|feature| feature.cloud_shadow_projection(view))
}

pub(super) fn scratch_count(
    features: &[Box<dyn RenderFeature3d>],
    view: &ExtractedView,
    has_csm: bool,
) -> usize {
    features
        .iter()
        .filter(|feature| {
            feature_active(feature.as_ref(), view, has_csm)
                && feature.scratch_texture(view).is_some()
        })
        .count()
}

pub(super) fn plan(
    renderer: &Gpu3dPass,
    graph: &mut ViewGraph<'_>,
    view: &ExtractedView,
) -> Result<(), WgpuRenderError> {
    let extent = graph.extent();
    validate_viewport(view.viewport, extent)?;
    let batches = renderer.draws.view(view.id)?;
    let settings = renderer.scene.views.get(&view.id);
    let motion = settings.is_some_and(|settings| settings.motion_vectors);
    let background = settings.and_then(|settings| settings.background.as_ref());
    let preserves_outside = view.load.preserves_outside();
    let seed_prior = matches!(view.load, ViewLoadOp::Load)
        || (matches!(view.load, ViewLoadOp::ClearViewport(_)) && graph.view_index() > 0);
    let publish_csm = graph.has_shared_transient_consumer(Render3dShared::CSM_LABEL);
    let csm_consumer = publish_csm || renderer.feature_csm_requested(view);
    let resolution = shadows::resolution(renderer.scene.shadow_config, graph.device());
    let has_csm = batches
        .cascades_for(&renderer.scene, resolution, csm_consumer)
        .is_some();
    let directional_cookies = renderer
        .feature_stages()
        .into_iter()
        .any(|features| super::raster::feature_uses_directional_cookies(features, view, has_csm));
    renderer.plan_lightmaps(batches, directional_cookies);
    let [opaque, before, composite, after] = renderer
        .feature_stages()
        .map(|features| StageNeeds::new(features, view, has_csm));
    let needs_gtao = needs_gtao(
        batches,
        settings,
        [opaque, before, composite, after]
            .iter()
            .any(|stage| stage.depth_prepass),
    );
    let needs_decals = has_decals(renderer, batches, opaque.active);
    let needs_vfx = renderer.vfx_scene.has_layers(batches.layers);
    let transparent = !batches.transparent().is_empty() || needs_vfx;
    let after_opaque = opaque.active;
    let before_transparent = before.active || composite.active;
    let after_transparent = after.active;
    let feature_needs_scene_color = before.scene_color || after.scene_color;
    let feature_needs_opaque_depth = before.opaque_depth || after.opaque_depth;
    let wants_scene_color = batches.uses_scene_color || feature_needs_scene_color;
    let scene_color_opaque = !batches.scene_color_opaque().is_empty();
    let transmission_depth = batches.transmission_writes_depth();
    let continues_color =
        scene_color_opaque || before_transparent || transparent || after_transparent;
    let keep_depth = graph.has_view_overlays();
    let publish_depth = graph.has_shared_transient_consumer(Render3dShared::DEPTH_LABEL);
    let publish_normal = graph.has_shared_transient_consumer(Render3dShared::NORMAL_LABEL);
    let reflectance = graph.has_shared_transient_consumer(Render3dShared::SSR_SURFACE_LABEL)
        && settings.is_some_and(|settings| settings.ssr)
        && !batches.all_opaque().is_empty();
    let needs_final_depth = keep_depth || publish_depth || publish_normal;
    let prior_scene = graph.scene_color();
    let baked = renderer
        .gpu
        .as_ref()
        .filter(|gpu| gpu.device == *graph.device());
    let environments = renderer
        .scene
        .environments(graph.device(), baked.map(|gpu| &gpu.ibl));
    if environments.capacity_exceeded {
        return Err(WgpuRenderError::Capacity(
            "3D camera environment cube array",
        ));
    }
    if environments.bake_view == Some(view.id)
        && environments
            .sources(&renderer.scene)
            .any(|source| baked.is_none_or(|gpu| gpu.ibl.needs_bake(source)))
    {
        let scratch = graph.transient("3d.ibl_radiance", ibl::radiance_descriptor());
        graph.add_pass(PassId("3d.ibl_bake"), IBL_BAKE, &[], &[scratch]);
    }
    renderer.plan_probe_capture(graph, view.id, PROBE_CAPTURE)?;
    if batches.is_empty()
        && background.is_none()
        && !needs_vfx
        && !after_opaque
        && !before_transparent
        && !after_transparent
    {
        match view.load {
            ViewLoadOp::Clear(_) => {
                let scene = graph.next_version(prior_scene);
                graph.add_pass(PassId("3d.clear"), CLEAR, &[], &[scene]);
                graph.set_scene_color(scene);
            }
            ViewLoadOp::ClearViewport(_) => {
                let scene = graph.next_version(prior_scene);
                let reads = seed_prior.then_some(prior_scene);
                graph.add_pass(
                    PassId("3d.clear_viewport"),
                    CLEAR_VIEWPORT,
                    reads.as_slice(),
                    &[scene],
                );
                graph.set_scene_color(scene);
            }
            ViewLoadOp::Load => {}
        }
        if needs_final_depth {
            let depth = plan_depth(
                graph,
                MsaaSamples::Off,
                publish_depth || publish_normal,
                publish_depth,
                preserves_outside,
            )?;
            if publish_normal {
                plan_normals(graph, depth, preserves_outside)?;
            }
            if keep_depth {
                graph.set_view_depth(depth);
            }
        }
        if motion
            && !(matches!(view.load, ViewLoadOp::Load)
                && graph.has_shared_transient_producer(Render3dShared::VELOCITY_LABEL))
        {
            plan_motion(graph, None, None, preserves_outside)?;
        }
        return Ok(());
    }

    let mut csm = None;
    let mut atlas = None;
    if has_csm {
        let (map, _) = plan_attachment(
            graph,
            Render3dShared::CSM_LABEL,
            shadows::descriptor(resolution),
            publish_csm,
            false,
        )?;
        graph.add_pass(PassId("3d.csm"), CSM, &[], &[map]);
        csm = Some(map);
    }
    if batches.needs_lighting() {
        let max_dimension = graph.device().limits().max_texture_dimension_2d;
        if let Some(plan) = batches.local_shadows(&renderer.scene, view.id, max_dimension) {
            let descriptor = local_shadows::descriptor(plan.layout);
            let (map, first) = if renderer
                .draws
                .shared_atlas_owner(&renderer.scene, max_dimension)
                .is_some()
            {
                graph.shared_transient("3d.local_shadow_atlas", descriptor)?
            } else {
                (graph.transient("3d.local_shadow_atlas", descriptor), true)
            };
            if first {
                graph.add_pass(PassId("3d.shadow_atlas"), ATLAS, &[], &[map]);
            }
            atlas = Some(map);
        }
    }

    let samples = settings.map_or(MsaaSamples::Off, |settings| settings.samples);
    if let Some(prewarm) = &renderer.startup_prewarm {
        prewarm.plan(graph.format(), samples);
    }
    let multisampled = samples == MsaaSamples::X4;
    let resolve_final = multisampled
        && needs_final_depth
        && (after_opaque
            || scene_color_opaque
            || before_transparent
            || transmission_depth
            || after_transparent);
    let resolve_early = multisampled && (needs_gtao || needs_final_depth && !resolve_final);
    let indirect = batches.indirect_arguments != 0;
    if indirect {
        graph.add_pass(PassId("3d.cull_main"), CULL_MAIN, &[], &[]);
    }
    let mut depth = plan_depth(
        graph,
        samples,
        indirect
            || resolve_early
            || resolve_final
            || needs_gtao
            || needs_decals
            || needs_vfx
            || feature_needs_opaque_depth
            || composite.active
            || publish_depth
            || publish_normal
            || motion,
        !multisampled && publish_depth,
        preserves_outside,
    )?;
    if indirect {
        graph.add_pass(PassId("3d.hiz_pass_one"), HIZ_PASS_ONE, &[depth], &[]);
        graph.add_pass(PassId("3d.cull_recover"), CULL_RECOVER, &[], &[]);
        let recovered = graph.next_version(depth);
        graph.add_pass(
            PassId("3d.depth_recover"),
            DEPTH_RECOVER,
            &[depth],
            &[recovered],
        );
        depth = recovered;
        graph.add_pass(PassId("3d.hiz_history"), HIZ_HISTORY, &[depth], &[]);
    }
    let resolved_depth = if resolve_early {
        plan_depth_resolve(
            graph,
            depth,
            needs_gtao || !resolve_final && (publish_depth || publish_normal),
            publish_depth && !resolve_final,
            preserves_outside,
        )?
    } else {
        depth
    };
    let ao = needs_gtao.then(|| {
        let raw = graph.transient("3d.gtao_raw", gtao::descriptor(extent));
        let filtered = graph.transient("3d.gtao_filtered", gtao::descriptor(extent));
        graph.add_pass(PassId("3d.gtao"), GTAO, &[resolved_depth], &[raw]);
        graph.add_pass(
            PassId("3d.gtao_blur"),
            GTAO_BLUR,
            &[resolved_depth, raw],
            &[filtered],
        );
        filtered
    });

    let (opaque_color, color_input) = if multisampled {
        let mut descriptor = msaa::color_descriptor(extent, graph.format());
        if reflectance && graph.format() == reflectance::FORMAT {
            // The replay can reuse the MSAA color allocation after its final resolve.
            descriptor.usage |= wgpu::TextureUsages::TEXTURE_BINDING;
        }
        let color = graph.transient("3d.msaa_color", descriptor);
        if seed_prior {
            graph.add_pass(PassId("3d.msaa_seed"), MSAA_SEED, &[prior_scene], &[color]);
            (graph.next_version(color), Some(color))
        } else {
            (color, None)
        }
    } else {
        (
            graph.next_version(prior_scene),
            seed_prior.then_some(prior_scene),
        )
    };

    let scene_color_copy = (wants_scene_color && continues_color).then(|| {
        graph.transient(
            "3d.scene_color_copy",
            PooledTextureDescriptor::target(extent, graph.format()),
        )
    });
    let snapshot_resolve = scene_color_copy.filter(|_| multisampled);
    let mut reads = [depth; 6];
    let mut color_index = 1;
    for map in [csm, atlas, ao].into_iter().flatten() {
        reads[color_index] = map;
        color_index += 1;
    }
    let mut read_count = color_index;
    if let Some(input) = color_input {
        reads[color_index] = input;
        read_count += 1;
    }
    let opaque_resolves_final = multisampled && !continues_color && !needs_decals;
    let snapshot_from_opaque = snapshot_resolve.is_some() && !needs_decals;
    let mut scene_color = if opaque_resolves_final {
        graph.next_version(prior_scene)
    } else {
        opaque_color
    };
    let mut raster_depth = depth;
    if after_opaque {
        raster_depth = graph.next_version(depth);
    }
    let opaque_resolve = if snapshot_from_opaque {
        snapshot_resolve
    } else {
        opaque_resolves_final.then_some(scene_color)
    };
    let opaque_writes = [
        opaque_color,
        opaque_resolve.unwrap_or(raster_depth),
        raster_depth,
    ];
    let shared_plan = SharedPlan::new(renderer.feature_stages(), view, has_csm)?;
    let mut shared = shared_plan.declare(graph);
    renderer
        .shared_plans
        .borrow_mut()
        .insert(view.id, shared_plan.clone());
    let mut opaque_inputs = reads[..read_count].to_vec();
    opaque_inputs.extend_from_slice(&shared);
    let opaque_reads =
        with_feature_scratch(graph, view, &renderer.after_opaque, has_csm, &opaque_inputs);
    graph.add_pass(
        PassId("3d.opaque_sky"),
        OPAQUE,
        &opaque_reads,
        &opaque_writes[..1 + usize::from(opaque_resolve.is_some()) + usize::from(after_opaque)],
    );
    let mut mesh_color = opaque_color;
    if needs_decals {
        let excluded = batches.has_decal_exclusions.then(|| {
            let mask = graph.transient(
                "3d.decal_exclusions",
                depth_descriptor(extent, samples, true),
            );
            graph.add_pass(
                PassId("3d.decal_exclusions"),
                DECAL_EXCLUSIONS,
                &[],
                &[mask],
            );
            mask
        });
        mesh_color = graph.next_version(opaque_color);
        let decal_resolves_final = multisampled && !continues_color;
        scene_color = if decal_resolves_final {
            graph.next_version(prior_scene)
        } else {
            mesh_color
        };
        let decal_resolve = decal_resolves_final
            .then_some(scene_color)
            .or(snapshot_resolve);
        graph.add_pass(
            PassId("3d.decals"),
            DECALS,
            &[raster_depth, opaque_color, excluded.unwrap_or(raster_depth)]
                [..2 + usize::from(excluded.is_some())],
            &[mesh_color, decal_resolve.unwrap_or(mesh_color)]
                [..1 + usize::from(decal_resolve.is_some())],
        );
    }
    if !multisampled && let Some(copy) = scene_color_copy {
        graph.add_pass(
            PassId("3d.scene_color_copy"),
            SCENE_COLOR_COPY,
            &[mesh_color],
            &[copy],
        );
    }
    let mut feature_scene_color = scene_color_copy;
    if scene_color_opaque {
        let copy = scene_color_copy.ok_or(WgpuRenderError::InvalidTarget(
            "3D scene-color opaque pass requires a color snapshot",
        ))?;
        let color = graph.next_version(mesh_color);
        let next_depth = graph.next_version(raster_depth);
        let later_after_scene_color_opaque = before_transparent || transparent || after_transparent;
        let resolves_final = multisampled && !later_after_scene_color_opaque;
        let post_opaque_copy =
            (later_after_scene_color_opaque && feature_needs_scene_color).then(|| {
                graph.transient(
                    "3d.post_opaque_scene_color_copy",
                    PooledTextureDescriptor::target(extent, graph.format()),
                )
            });
        let resolves_snapshot = multisampled && post_opaque_copy.is_some();
        let resolves = resolves_final || resolves_snapshot;
        scene_color = if resolves_final {
            graph.next_version(prior_scene)
        } else {
            color
        };
        let resolve_target = if resolves_final {
            scene_color
        } else {
            post_opaque_copy.unwrap_or(next_depth)
        };
        let writes = [
            color,
            if resolves { resolve_target } else { next_depth },
            next_depth,
        ];
        let mut late_reads = reads;
        late_reads[0] = raster_depth;
        late_reads[1] = copy;
        late_reads[2..color_index + 1].copy_from_slice(&reads[1..color_index]);
        late_reads[color_index + 1] = mesh_color;
        let mut inputs = late_reads[..color_index + 2].to_vec();
        inputs.extend_from_slice(&shared);
        graph.add_pass(
            PassId("3d.scene_color_opaque"),
            SCENE_COLOR_OPAQUE,
            &inputs,
            &writes[..2 + usize::from(resolves)],
        );
        mesh_color = color;
        raster_depth = next_depth;
        if let Some(post_copy) = post_opaque_copy {
            if !multisampled {
                graph.add_pass(
                    PassId("3d.post_opaque_scene_color_copy"),
                    SCENE_COLOR_COPY,
                    &[mesh_color],
                    &[post_copy],
                );
            }
            feature_scene_color = Some(post_copy);
        }
    }
    let outlines = |graph: &mut ViewGraph<'_>, raster_depth| {
        if !graph.has_shared_transient_consumer(Outline3d::MASK_LABEL) {
            return Ok(());
        }
        let has_draws = !batches.outlines.is_empty();
        let replace = preserves_outside
            && background.is_some_and(super::Background::is_opaque)
            && graph.has_shared_transient_producer(Outline3d::MASK_LABEL);
        if has_draws || replace {
            plan_outline(
                graph,
                raster_depth,
                scene_color_copy,
                multisampled,
                has_draws,
                replace,
            )
        } else {
            Ok(())
        }
    };
    if !transmission_depth {
        outlines(graph, raster_depth)?;
    }
    if before.active {
        let feature_depth = before.opaque_depth.then(|| {
            let snapshot = graph.transient(
                "3d.before_transparent_opaque_depth",
                depth_descriptor(extent, MsaaSamples::Off, true),
            );
            if multisampled {
                graph.add_pass(
                    PassId("3d.before_transparent_depth_resolve"),
                    DEPTH_RESOLVE,
                    &[raster_depth],
                    &[snapshot],
                );
            } else {
                graph.add_pass(
                    PassId("3d.before_transparent_depth_copy"),
                    DEPTH_COPY,
                    &[raster_depth],
                    &[snapshot],
                );
            }
            snapshot
        });
        let color = graph.next_version(mesh_color);
        let resolves = multisampled && !composite.active && !transparent && !after_transparent;
        scene_color = if resolves {
            graph.next_version(prior_scene)
        } else {
            color
        };
        let next_depth = graph.next_version(raster_depth);
        let writes = [
            color,
            if resolves { scene_color } else { next_depth },
            next_depth,
        ];
        let mut stage_inputs = vec![raster_depth, mesh_color];
        stage_inputs.extend(feature_scene_color.filter(|_| before.scene_color));
        stage_inputs.extend(feature_depth);
        stage_inputs.extend(csm.filter(|_| before.cascades || before.scene_lighting));
        if before.scene_lighting {
            stage_inputs.extend([atlas, ao].into_iter().flatten());
        }
        stage_inputs.extend_from_slice(&shared);
        let stage_reads = with_feature_scratch(
            graph,
            view,
            &renderer.before_transparent,
            has_csm,
            &stage_inputs,
        );
        graph.add_pass(
            PassId("3d.before_transparent"),
            BEFORE_TRANSPARENT,
            &stage_reads,
            &writes[..2 + usize::from(resolves)],
        );
        mesh_color = color;
        raster_depth = next_depth;
    }
    if composite.active {
        let color = graph.next_version(mesh_color);
        let resolves = multisampled && !transparent && !after_transparent;
        scene_color = if resolves {
            graph.next_version(prior_scene)
        } else {
            color
        };
        let mut writes = vec![color];
        writes.extend(resolves.then_some(scene_color));
        let mut inputs = vec![raster_depth, mesh_color];
        inputs.extend(csm.filter(|_| composite.cascades || composite.scene_lighting));
        if composite.scene_lighting {
            inputs.extend([atlas, ao].into_iter().flatten());
        }
        inputs.extend_from_slice(&shared);
        let reads = with_feature_scratch(graph, view, &renderer.opaque_composite, has_csm, &inputs);
        shared_plan.write_composite(graph, &mut shared, &mut writes);
        graph.add_pass(
            PassId("3d.opaque_composite"),
            OPAQUE_COMPOSITE,
            &reads,
            &writes,
        );
        mesh_color = color;
    }
    if transparent {
        let color = graph.next_version(mesh_color);
        let resolves = multisampled && !after_transparent;
        scene_color = if resolves {
            graph.next_version(prior_scene)
        } else {
            color
        };
        reads[0] = raster_depth;
        // Keep all opaque bindings alive and place the snapshot at a fixed recording index.
        if let Some(copy) = scene_color_copy {
            reads.copy_within(1..color_index, 2);
            reads[1] = copy;
            color_index += 1;
        }
        reads[color_index] = mesh_color;
        let mut inputs = reads[..color_index + 1].to_vec();
        inputs.extend_from_slice(&shared);
        let mut outputs = vec![color];
        outputs.extend(resolves.then_some(scene_color));
        if transmission_depth {
            raster_depth = graph.next_version(raster_depth);
            outputs.push(raster_depth);
        }
        let label = if batches.stock_transmission {
            // One pair of scratch textures is reused between all ordered refraction layers.
            if multisampled {
                outputs.push(graph.transient(
                    "3d.transmission_resolve",
                    PooledTextureDescriptor::target(extent, graph.format()),
                ));
            }
            outputs.push(graph.transient(
                "3d.scene_color_mips",
                SceneColorMips::descriptor(view.viewport, graph.format()),
            ));
            "3d.scene_color_mips"
        } else {
            "3d.transparent"
        };
        graph.add_pass(PassId(label), TRANSPARENT, &inputs, &outputs);
        mesh_color = color;
    }
    if transmission_depth {
        outlines(graph, raster_depth)?;
    }
    if after_transparent {
        // VFX reads the attached depth as a texture. Close that read-only pass before
        // granting writable depth to features.
        let feature_depth = after.opaque_depth.then(|| {
            let snapshot = graph.transient(
                "3d.feature_opaque_depth",
                depth_descriptor(extent, MsaaSamples::Off, true),
            );
            if multisampled {
                graph.add_pass(
                    PassId("3d.feature_depth_resolve"),
                    DEPTH_RESOLVE,
                    &[raster_depth],
                    &[snapshot],
                );
            } else {
                graph.add_pass(
                    PassId("3d.feature_depth_copy"),
                    DEPTH_COPY,
                    &[raster_depth],
                    &[snapshot],
                );
            }
            snapshot
        });
        let color = graph.next_version(mesh_color);
        scene_color = if multisampled {
            graph.next_version(prior_scene)
        } else {
            color
        };
        let next_depth = graph.next_version(raster_depth);
        let writes = [
            color,
            if multisampled {
                scene_color
            } else {
                next_depth
            },
            next_depth,
        ];
        let mut after_inputs = vec![raster_depth, mesh_color];
        after_inputs.extend(feature_scene_color.filter(|_| after.scene_color));
        after_inputs.extend(feature_depth);
        after_inputs.extend(csm.filter(|_| after.cascades || after.scene_lighting));
        if after.scene_lighting {
            after_inputs.extend([atlas, ao].into_iter().flatten());
        }
        after_inputs.extend_from_slice(&shared);
        let after_reads = with_feature_scratch(
            graph,
            view,
            &renderer.after_transparent,
            has_csm,
            &after_inputs,
        );
        graph.add_pass(
            PassId("3d.after_transparent"),
            AFTER_TRANSPARENT,
            &after_reads,
            &writes[..2 + usize::from(multisampled)],
        );
        raster_depth = next_depth;
    }
    graph.set_scene_color(scene_color);

    let final_depth = if resolve_final {
        plan_depth_resolve(
            graph,
            raster_depth,
            publish_depth || publish_normal,
            publish_depth,
            preserves_outside,
        )?
    } else if multisampled {
        resolved_depth
    } else {
        raster_depth
    };
    if keep_depth {
        graph.set_view_depth(final_depth);
    }
    let mut materials = renderer.material_requests.borrow_mut();
    let opaque_snapshot = scene_color_copy.filter(|_| scene_color_opaque);
    if reflectance {
        plan_reflectance(
            graph,
            raster_depth,
            samples,
            std::iter::once(raster_depth)
                .chain(opaque_snapshot)
                .chain([csm, atlas, ao].into_iter().flatten())
                .chain(shared.iter().copied()),
        )?;
        materials.capture_opaque_replay(
            &renderer.scene,
            batches,
            DrawPass::Reflectance(samples),
            &renderer.draws.instances,
        );
    }
    if publish_normal {
        plan_normals(graph, final_depth, preserves_outside)?;
    }
    if motion {
        // Features and scene-color opaque draws can advance the raster depth after the prepass.
        plan_motion(
            graph,
            Some((raster_depth, samples)),
            opaque_snapshot,
            preserves_outside,
        )?;
        materials.capture_opaque_replay(
            &renderer.scene,
            batches,
            DrawPass::Motion(
                samples,
                batches.shading == crate::CameraShading3d::Wireframe,
            ),
            &renderer.draws.instances,
        );
    }
    materials.capture(
        &renderer.scene,
        batches,
        (graph.format(), samples),
        (
            csm.is_some() || atlas.is_some(),
            graph.has_shared_transient_consumer(Outline3d::MASK_LABEL),
        ),
        &renderer.draws.instances,
    );
    Ok(())
}

fn plan_motion(
    graph: &mut ViewGraph<'_>,
    depth: Option<(ResourceId, MsaaSamples)>,
    scene_color: Option<ResourceId>,
    preserves_outside: bool,
) -> Result<(), WgpuRenderError> {
    let descriptor = PooledTextureDescriptor::target(graph.extent(), motion::FORMAT);
    let (velocity, prior) = plan_attachment(
        graph,
        Render3dShared::VELOCITY_LABEL,
        descriptor,
        true,
        preserves_outside,
    )?;
    let Some((depth, samples)) = depth else {
        graph.add_pass(
            PassId(Render3dShared::VELOCITY_LABEL),
            MOTION_BACKGROUND,
            prior.as_slice(),
            &[velocity],
        );
        return Ok(());
    };
    let mut reads = vec![depth];
    reads.extend(scene_color);
    if samples == MsaaSamples::X4 {
        let multisampled = graph.transient(
            "3d.velocity_samples",
            PooledTextureDescriptor {
                sample_count: samples.count(),
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                ..descriptor
            },
        );
        graph.add_pass(
            PassId("3d.velocity_samples"),
            MOTION,
            &reads,
            &[multisampled],
        );
        let reads = [multisampled, depth, prior.unwrap_or(depth)];
        graph.add_pass(
            PassId(Render3dShared::VELOCITY_LABEL),
            MOTION_RESOLVE,
            &reads[..2 + usize::from(prior.is_some())],
            &[velocity],
        );
    } else {
        reads.extend(prior);
        graph.add_pass(
            PassId(Render3dShared::VELOCITY_LABEL),
            if prior.is_some() { MOTION_LOAD } else { MOTION },
            &reads,
            &[velocity],
        );
    }
    Ok(())
}

pub(super) fn feature_active(
    feature: &dyn RenderFeature3d,
    view: &ExtractedView,
    has_csm: bool,
) -> bool {
    feature.is_active_for_view(view) && (has_csm || !feature.requires_shadow_cascades())
}

#[derive(Clone, Copy, Default)]
pub(super) struct StageNeeds {
    pub active: bool,
    pub scene_color: bool,
    pub opaque_depth: bool,
    pub scene_lighting: bool,
    pub cascades: bool,
    pub depth_prepass: bool,
}

impl StageNeeds {
    pub(super) fn new(
        features: &[Box<dyn RenderFeature3d>],
        view: &ExtractedView,
        has_csm: bool,
    ) -> Self {
        let mut needs = Self::default();
        for feature in features
            .iter()
            .filter(|f| feature_active(f.as_ref(), view, has_csm))
        {
            needs.active = true;
            needs.scene_color |= feature.needs_scene_color();
            needs.opaque_depth |= feature.needs_opaque_depth();
            needs.scene_lighting |= feature.needs_scene_lighting();
            needs.cascades |=
                has_csm && (feature.needs_shadow_cascades() || feature.requires_shadow_cascades());
            needs.depth_prepass |= feature.participates_in_depth_prepass();
        }
        needs
    }
}

fn with_feature_scratch(
    graph: &mut ViewGraph<'_>,
    view: &ExtractedView,
    features: &[Box<dyn RenderFeature3d>],
    has_csm: bool,
    inputs: &[ResourceId],
) -> Vec<ResourceId> {
    let mut reads = inputs.to_vec();
    reads.extend(
        features
            .iter()
            .filter(|feature| feature_active(feature.as_ref(), view, has_csm))
            .filter_map(|feature| feature.scratch_texture(view))
            .map(|descriptor| graph.transient("3d.feature_scratch", descriptor)),
    );
    let scratch = &reads[inputs.len()..];
    if !scratch.is_empty() {
        // Reserve these allocations. Their contents stay private to the feature's
        // preparation and draw, both recorded inside the consuming graph node.
        graph.add_pass(PassId("3d.feature_scratch"), FEATURE_SCRATCH, &[], scratch);
    }
    reads
}

fn plan_depth(
    graph: &mut ViewGraph<'_>,
    samples: MsaaSamples,
    sampled: bool,
    shared: bool,
    load: bool,
) -> Result<ResourceId, WgpuRenderError> {
    let (depth, prior) = plan_attachment(
        graph,
        Render3dShared::DEPTH_LABEL,
        depth_descriptor(graph.extent(), samples, sampled),
        shared,
        load,
    )?;
    graph.add_pass(
        PassId("3d.depth_prepass"),
        if prior.is_some() { DEPTH_LOAD } else { DEPTH },
        prior.as_slice(),
        &[depth],
    );
    Ok(depth)
}

fn plan_depth_resolve(
    graph: &mut ViewGraph<'_>,
    depth: ResourceId,
    sampled: bool,
    shared: bool,
    load: bool,
) -> Result<ResourceId, WgpuRenderError> {
    let (resolved, prior) = plan_attachment(
        graph,
        if shared {
            Render3dShared::DEPTH_LABEL
        } else {
            "3d.view_depth"
        },
        depth_descriptor(graph.extent(), MsaaSamples::Off, sampled),
        shared,
        load,
    )?;
    let reads = [depth, prior.unwrap_or(depth)];
    graph.add_pass(
        PassId("3d.depth_resolve"),
        if prior.is_some() {
            DEPTH_RESOLVE_LOAD
        } else {
            DEPTH_RESOLVE
        },
        &reads[..1 + usize::from(prior.is_some())],
        &[resolved],
    );
    Ok(resolved)
}

fn plan_normals(
    graph: &mut ViewGraph<'_>,
    depth: ResourceId,
    load: bool,
) -> Result<(), WgpuRenderError> {
    let (normals, prior) = plan_attachment(
        graph,
        Render3dShared::NORMAL_LABEL,
        gtao::normal_descriptor(graph.extent()),
        true,
        load,
    )?;
    let reads: Vec<_> = std::iter::once(depth).chain(prior).collect();
    let step = if prior.is_some() { NORMAL_LOAD } else { NORMAL };
    graph.add_pass(
        PassId(Render3dShared::NORMAL_LABEL),
        step,
        &reads,
        &[normals],
    );
    Ok(())
}

fn plan_reflectance(
    graph: &mut ViewGraph<'_>,
    depth: ResourceId,
    samples: MsaaSamples,
    reads: impl Iterator<Item = ResourceId>,
) -> Result<(), WgpuRenderError> {
    let labels = [
        Render3dShared::SSR_SURFACE_LABEL,
        Render3dShared::SSR_F0_LABEL,
        Render3dShared::SSR_ENVIRONMENT_LABEL,
    ];
    let reads: Vec<_> = reads.collect();
    let extent = graph.extent();
    let targets = labels
        .into_iter()
        .map(|label| {
            plan_attachment(
                graph,
                label,
                PooledTextureDescriptor::target(extent, reflectance::FORMAT),
                true,
                false,
            )
            .map(|(target, _)| target)
        })
        .collect::<Result<Vec<_>, _>>()?;
    if samples == MsaaSamples::X4 {
        let mut descriptor = msaa::color_descriptor(extent, reflectance::FORMAT);
        descriptor.usage |= wgpu::TextureUsages::TEXTURE_BINDING;
        let multisampled = labels.map(|label| graph.transient(label, descriptor));
        graph.add_pass(PassId("3d.reflectance"), REFLECTANCE, &reads, &multisampled);
        let [surface, f0, environment] = multisampled;
        graph.add_pass(
            PassId("3d.reflectance_resolve"),
            SSR_RESOLVE,
            &[depth, surface, f0, environment],
            &targets,
        );
    } else {
        graph.add_pass(PassId("3d.reflectance"), REFLECTANCE, &reads, &targets);
    }
    Ok(())
}

fn plan_attachment(
    graph: &mut ViewGraph<'_>,
    label: &'static str,
    descriptor: PooledTextureDescriptor,
    shared: bool,
    load: bool,
) -> Result<(ResourceId, Option<ResourceId>), WgpuRenderError> {
    if !shared {
        return Ok((graph.transient(label, descriptor), None));
    }
    let (prior, first) = graph.shared_transient(label, descriptor)?;
    if first {
        Ok((prior, None))
    } else {
        Ok((graph.next_version(prior), load.then_some(prior)))
    }
}

fn plan_outline(
    graph: &mut ViewGraph<'_>,
    depth: ResourceId,
    scene_color: Option<ResourceId>,
    multisampled: bool,
    has_draws: bool,
    replace: bool,
) -> Result<(), WgpuRenderError> {
    let extent = graph.extent();
    let (mut prior, first) = graph.shared_transient(
        Outline3d::MASK_LABEL,
        PooledTextureDescriptor::target(extent, OUTLINE_FORMAT),
    )?;
    if replace {
        let cleared = graph.next_version(prior);
        graph.add_pass(
            PassId("3d.outline_clear"),
            OUTLINE_CLEAR,
            &[prior],
            &[cleared],
        );
        prior = cleared;
    }
    if !has_draws {
        return Ok(());
    }
    let mask = if first {
        prior
    } else {
        graph.next_version(prior)
    };
    let (color, loaded) = if multisampled {
        let scratch = graph.transient(
            "3d.outline_msaa",
            msaa::color_descriptor(extent, OUTLINE_FORMAT),
        );
        if first {
            (scratch, scratch)
        } else {
            // Hardware resolve covers the attachment. Seed from the preceding mask so a
            // scissored view retains coverage recorded outside its viewport.
            graph.add_pass(
                PassId("3d.outline_msaa_seed"),
                MSAA_SEED,
                &[prior],
                &[scratch],
            );
            (graph.next_version(scratch), scratch)
        }
    } else {
        (mask, prior)
    };
    let mut reads = [depth, loaded, loaded];
    let mut read_count = 1 + usize::from(!first);
    if let Some(scene_color) = scene_color {
        reads[read_count] = scene_color;
        read_count += 1;
    }
    graph.add_pass(
        PassId(Outline3d::MASK_LABEL),
        if first { OUTLINE_FIRST } else { OUTLINE_NEXT },
        &reads[..read_count],
        &[color, mask][..1 + usize::from(multisampled)],
    );
    Ok(())
}

pub(super) fn has_decals(
    renderer: &Gpu3dPass,
    batches: &super::ViewBatches,
    after_opaque: bool,
) -> bool {
    batches.has_decal_receivers(after_opaque)
        && renderer
            .decal_scene
            .has_for_view(batches.layers, &batches.frustum)
}

pub(super) fn needs_gtao(
    batches: &super::ViewBatches,
    settings: Option<&ViewSettings>,
    feature_depth: bool,
) -> bool {
    (!batches.opaque().is_empty() || feature_depth)
        && settings.is_some_and(|view| view.gtao.is_some())
}

const fn depth_descriptor(
    extent: Extent2d,
    samples: MsaaSamples,
    sampled: bool,
) -> PooledTextureDescriptor {
    let mut usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
    if sampled {
        usage = usage.union(wgpu::TextureUsages::TEXTURE_BINDING);
        if matches!(samples, MsaaSamples::Off) {
            usage = usage
                .union(wgpu::TextureUsages::COPY_SRC)
                .union(wgpu::TextureUsages::COPY_DST);
        }
    }
    PooledTextureDescriptor {
        usage,
        sample_count: samples.count(),
        ..PooledTextureDescriptor::target(extent, DEPTH_FORMAT)
    }
}
