use crate::gpu::{GpuResult, Required};
use nara_render_core::gpu::multisampled_color_descriptor;
use nara_render_core::{
    Extent2d, ExtractedView, ViewLoadOp,
    gpu::{
        GraphResourceKey, GraphTextureHandle, PooledTextureDescriptor, SceneColorMips,
        SubmissionGraph, ViewGraph, ViewStepId, WgpuRenderError,
    },
    graph::PassId,
};

use super::{
    DrawPass, Gpu3dPass, gtao, ibl, local_shadows, oit, raster,
    reflectance::{self, SurfaceReplay},
    scene::Background,
    shadows, validate_viewport,
};
use crate::{
    FeatureFlags, FeatureSurfaceOutputs, MsaaSamples, Outline3d, Render3dShared, RenderFeature3d,
    RenderFeature3dStage,
};

mod attachments;
pub(super) mod chains;
mod features;
mod resources;
pub(super) use chains::{PlannedView, RasterSteps};

pub(super) use resources::*;

pub(super) type SurfaceOutput = (FeatureSurfaceOutputs, &'static str, wgpu::TextureFormat);
const REACTIVE: SurfaceOutput = (
    FeatureSurfaceOutputs::ReactiveMask,
    Render3dShared::REACTIVE_MASK_LABEL,
    wgpu::TextureFormat::R8Unorm,
);
const BLOOM_MASK: SurfaceOutput = (
    FeatureSurfaceOutputs::BloomMask,
    Render3dShared::BLOOM_MASK_LABEL,
    wgpu::TextureFormat::R8Unorm,
);
pub(super) const SURFACES: [SurfaceOutput; 4] = [
    reflectance::FEATURE_NORMALS,
    super::motion::FEATURE_VELOCITY,
    REACTIVE,
    BLOOM_MASK,
];

impl FeatureSurfaceOutputs {
    pub(super) fn flag(self) -> FeatureFlags {
        match self {
            Self::Normals => FeatureFlags::WRITE_SURFACE_NORMALS,
            Self::Velocity => FeatureFlags::WRITE_SURFACE_VELOCITY,
            Self::ReactiveMask => FeatureFlags::WRITE_REACTIVE_MASK,
            Self::BloomMask => FeatureFlags::WRITE_BLOOM_MASK,
        }
    }
}

// Named post effects request an export independently of reconstruction.
pub(super) fn export_mask(renderer: &Gpu3dPass, graph: &mut ViewGraph<'_>) -> GpuResult {
    let (_, label, format) = REACTIVE;
    if graph.has_shared_transient_consumer(label) {
        let mask = graph.final_reactive_mask()?;
        let desc = PooledTextureDescriptor::target(mask.region.allocation, format);
        let (published, prior) =
            plan_attachment(graph, label, texture::COPY_DESTINATION, desc, true, true)?;
        let mut reads = vec![mask.texture.with_key(texture::COPY_SOURCE)];
        reads.extend(prior);
        renderer.plan_step(Auxiliary::Color(format, 1, None));
        graph.add_pass(
            PassId("3d.export_reactive"),
            EXPORT_REACTIVE,
            &reads,
            &[published],
        );
    }
    Ok(())
}

pub(super) fn reconstruction_surfaces(
    graph: &mut ViewGraph<'_>,
) -> GpuResult<(GraphTextureHandle, GraphTextureHandle)> {
    let extent = graph.render_region().allocation;
    let (depth, missing_depth) = graph.shared_transient(
        Render3dShared::DEPTH_LABEL,
        texture::DEPTH,
        depth_descriptor(extent, MsaaSamples::Off, true),
    )?;
    let (motion, missing_motion) = graph.shared_transient(
        Render3dShared::VELOCITY_LABEL,
        texture::VELOCITY,
        PooledTextureDescriptor::target(extent, super::motion::FORMAT),
    )?;
    if missing_depth || missing_motion {
        return Err(WgpuRenderError::InvalidTarget(
            "missing 3D reconstruction surfaces",
        ));
    }
    Ok((depth, motion))
}

fn surface_passes(
    writes: FeatureFlags,
    requested: [bool; 4],
) -> impl Iterator<Item = (PassId, SurfaceOutput)> {
    SURFACES
        .into_iter()
        .zip(requested)
        .filter_map(move |(surface, needed)| {
            let (output, label, _) = surface;
            if !needed || !writes.contains(output.flag()) {
                return None;
            }
            let id = match output {
                FeatureSurfaceOutputs::Normals => PassId("3d.feature_normals"),
                FeatureSurfaceOutputs::BloomMask => PassId("3d.feature_bloom_mask"),
                _ => PassId(label),
            };
            Some((id, surface))
        })
}

use attachments::{
    depth_descriptor, extend_surfaces, needs_gtao, plan_attachment, plan_bloom_mask, plan_depth,
    plan_depth_resolve, plan_gtao, plan_motion, plan_normals, plan_outline, plan_reflectance,
    plan_shading_normals,
};
pub(super) use features::{
    SharedPlan, StageNeeds, feature_active, feature_stage, raster_feature_active,
};
use features::{with_feature_scratch, with_feature_scratch_filtered};

/// Private depth cleared and discarded within each physical pass.
pub(super) fn scratch_depth(
    extent: Extent2d,
    transient_saves_memory: bool,
) -> PooledTextureDescriptor {
    depth_descriptor(extent, MsaaSamples::Off, false)
        .with_transient_attachment(transient_saves_memory)
}

pub(super) fn plan_pre_visibility(
    graph: &mut SubmissionGraph<'_>,
    features: &[Box<dyn RenderFeature3d>],
) -> GpuResult {
    for (index, feature) in features.iter().enumerate() {
        let descriptor = feature.descriptor();
        if !descriptor.shared_reads.is_empty()
            || !descriptor.shared_writes.is_empty()
            || !descriptor
                .flags
                .difference(crate::FeatureFlags::COMPUTE_ONLY)
                .is_empty()
        {
            return Err(WgpuRenderError::Validation(format!(
                "{} declares view hooks in PreVisibility",
                feature.name()
            )));
        }
        graph.add_pass(PassId(feature.name()), index, |pass| {
            feature.plan_pre_visibility(pass)
        })?;
    }
    Ok(())
}

pub(super) fn plan(
    renderer: &Gpu3dPass,
    graph: &mut ViewGraph<'_>,
    view: &ExtractedView,
) -> GpuResult {
    let admitted = *graph.resolved_view_plan();
    let temporal = super::scene::temporal_kernel(&admitted);
    nara_render_core::gpu::RegionUniform::try_from(graph.render_region())
        .map_err(|_| WgpuRenderError::InvalidTarget("invalid render region"))?;
    let raster = ExtractedView {
        viewport: admitted.resolution.render_rect,
        ..*view
    };
    let capacity = ExtractedView {
        viewport: nara_render_core::ViewportRect::from_extent(
            admitted.resolution.render_allocation,
        )
        .required("invalid raster allocation")?,
        ..*view
    };
    let view = &raster;
    let extent = admitted.resolution.render_allocation;
    validate_viewport(view.viewport, extent)?;
    let target = renderer.target_captures.active();
    let scene = renderer.scene.view(&target.scene);
    let batches = target.draws.view(view.id)?;
    // A fallback declaration starts a fresh pass over the same target. Keep prior-frame
    // material history, but never append the same view requests twice.
    if graph.pipeline_view_index() == 0 {
        let mut requests = target.material_requests.borrow_mut();
        requests.begin();
        requests.concrete = renderer.starting_pso().then(Default::default);
    }
    let settings = scene.views.get(&view.id);
    let motion = temporal || settings.is_some_and(|settings| settings.motion_vectors);
    let background = settings.and_then(|settings| settings.background.as_ref());
    let preserves_outside = view.load.preserves_outside();
    // HDR 3D cameras with inherited post processing render to an isolated layer.
    let isolated = target.camera_layers && graph.format() == reflectance::FORMAT;
    let seed_prior = chains::needs_prior_color(
        view.load,
        graph.view_index(),
        isolated,
        Some(view.viewport) == nara_render_core::ViewportRect::from_extent(extent),
    );
    let publish_csm = graph.has_shared_transient_consumer(Render3dShared::CSM_LABEL);
    let has_csm = batches.shadows.cascades.is_some();
    // Lightmap and decal requests are submission-wide. Their visibility inputs
    // are independent of the graph's fallback format and must only be counted once.
    let first_declaration = !target.plans.borrow().contains_key(&view.id);
    if first_declaration {
        let directional_cookies = renderer
            .feature_stages()
            .into_iter()
            .any(|features| raster::feature_uses_directional_cookies(features, view, has_csm));
        renderer.plan_lightmaps(
            batches,
            directional_cookies,
            view,
            graph.device().limits().max_storage_buffer_binding_size,
        );
    }
    let feature_stages = renderer.feature_stages();
    let mut metadata = crate::ViewMetadata::default();
    for feature in &renderer.pre_visibility {
        if feature.is_active_for_view(view) {
            feature.publish_view_metadata(view, &mut metadata);
        }
    }
    let mut shared_plan = SharedPlan::with_submission_textures(
        feature_stages,
        &capacity,
        has_csm,
        metadata,
        |key| graph.has_submission_texture(key),
    )?;
    for feature in feature_stages.into_iter().flatten() {
        if feature_active(feature.as_ref(), view, has_csm) {
            feature.declare_history(&capacity, graph);
        }
    }
    let [opaque, before, composite, after] = shared_plan.stages;
    let feature_depth = shared_plan.stages.iter().any(|stage| stage.depth_prepass);
    let needs_gtao = needs_gtao(batches, settings, feature_depth);
    let opaque_history = renderer.view_support.history_error.is_none()
        && batches.effective_shading().is_lit()
        && (shared_plan.opaque_history
            || needs_gtao && settings.is_some_and(|settings| settings.ssil.is_some()));
    let needs_screen_depth = needs_gtao || shared_plan.screen_depth;
    let needs_decals = renderer.has_decals(batches, opaque.active);
    let has_mtoon_outline = !batches.mtoon_outlines.is_empty();
    let has_xray_silhouette = !batches.xray_silhouettes.is_empty();
    let has_transparent_z_write = !batches.transparent_z_write().is_empty();
    let has_pre_oit_transparent = batches.has_pre_oit_transparent();
    let transparency_effects = renderer.has_transparency_effects(batches);
    let sorted = batches.has_sorted() || transparency_effects;
    let weighted = !batches.oit().is_empty();

    let after_opaque = opaque.opaque_depth_writers;
    let opaque_project = opaque.opaque_depth;
    let before_transparent = before.active || composite.active;
    let after_transparent = after.active;
    let feature_needs_scene_color = before.scene_color || after.scene_color;
    let feature_needs_opaque_depth =
        opaque.opaque_depth || before.opaque_depth || after.opaque_depth;
    let wants_scene_color = batches.uses_scene_color || feature_needs_scene_color;
    let scene_color_opaque = !batches.scene_color_opaque().is_empty();
    let transmission_depth = batches.transmission_writes_depth();
    let keep_depth = graph.has_view_overlays();
    let publish_depth =
        temporal || graph.has_shared_transient_consumer(Render3dShared::DEPTH_LABEL);
    let publish_normal = graph.has_shared_transient_consumer(Render3dShared::NORMAL_LABEL);
    let publish_bloom_mask = graph.has_shared_transient_consumer(Render3dShared::BLOOM_MASK_LABEL);
    let mesh_bloom_mask = publish_bloom_mask
        && batches.shading != crate::CameraShading3d::Wireframe
        && !batches.bloom_masks.is_empty();
    let reflectance = graph.format() == reflectance::FORMAT
        && graph.has_shared_transient_consumer(Render3dShared::SSR_SURFACE_LABEL)
        && settings.is_some_and(|settings| settings.produces_ssr(admitted.sample_count))
        && !batches.all_opaque().is_empty();

    let reflection_depth = graph.has_shared_transient_consumer(Render3dShared::SSR_DEPTH_LABEL);
    let shading_normals = publish_normal
        && batches.shading != crate::CameraShading3d::Wireframe
        && !batches.surface_batches(true).is_empty();
    let mut surface_passes = surface_passes(
        shared_plan.surface_writes,
        [
            publish_normal,
            motion,
            temporal || graph.has_shared_transient_consumer(REACTIVE.1),
            publish_bloom_mask,
        ],
    )
    .peekable();
    let reactive_materials = (temporal || graph.has_shared_transient_consumer(REACTIVE.1))
        && !batches.reactive_materials().is_empty();
    let surface_depth = publish_depth
        || reactive_materials
        || publish_normal
        || surface_passes.peek().is_some()
        || (reflection_depth && !reflectance);
    let needs_final_depth = keep_depth || surface_depth;
    let samples = match super::scene::admitted_samples(
        &admitted,
        settings.map_or(MsaaSamples::Off, |s| s.samples),
    ) {
        1 => MsaaSamples::Off,
        4 => MsaaSamples::X4,
        _ => {
            return Err(WgpuRenderError::InvalidTarget(
                "unsupported admitted sample count",
            ));
        }
    };
    let indirect = batches.indirect_arguments != 0;
    let empty = batches.is_empty()
        && !(has_csm && publish_csm)
        && background.is_none()
        && !transparency_effects
        && !after_opaque
        && !opaque_project
        && !before_transparent
        && !after_transparent
        && !opaque_history
        && shared_plan.order.is_empty();
    let mut topology = chains::ChainInputs {
        extent,
        format: graph.format(),
        samples,
        transient_saves_memory: renderer.view_support.transient_saves_memory,
        seed_prior,
        wants_scene_color,
        needs_screen_depth,
        needs_final_depth,
        prior_depth: publish_depth
            && preserves_outside
            && graph.has_shared_transient_producer(Render3dShared::DEPTH_LABEL),
        surface_depth,
        opaque_history,
        feature_needs_opaque_depth,
        fuse_surfaces: !has_transparent_z_write
            && samples == MsaaSamples::Off
            && batches.shading != crate::CameraShading3d::Wireframe
            && !batches.all_opaque().is_empty(),
        steps: RasterSteps {
            empty_step: empty.then_some(match view.load {
                ViewLoadOp::Clear(_) => CLEAR,
                ViewLoadOp::ClearViewport(_) => CLEAR_VIEWPORT,
                ViewLoadOp::Load => VIEW_METADATA,
            }),
            needs_decals,
            has_mtoon_outline,
            has_xray_silhouette,
            scene_color_opaque,
            reflectance,
            before_transparent,
            after_transparent,
            has_transparent_z_write,
            has_pre_oit_transparent,
            weighted,
            sorted,
            transparency_effects,
            after_opaque,
            opaque_project,
            transmission_depth,
            composite: composite.active,
            motion,
            indirect,
            shading_normals,
            feature_depth,
            decal_exclusions: needs_decals && batches.has_decal_exclusions,
        },
    }
    .plan();
    topology.mrt = topology
        .mrt
        .admitted(graph.format(), &renderer.view_support.limits, |reason| {
            renderer
                .view_skips
                .borrow_mut()
                .insert("opaque_mrt", reason);
        });
    let steps = topology.steps;
    topology.color.surface_replay |=
        reactive_materials || (steps.shading_normals && !topology.mrt.normal);
    let continues_after_opaque = topology.color.continues_after_opaque;
    let prior_scene = graph.scene_color();
    let replace_outline = (matches!(view.load, ViewLoadOp::ClearViewport(_))
        || preserves_outside && background.is_some_and(Background::is_opaque))
        && graph.has_shared_transient_producer(Outline3d::MASK_LABEL);
    let ibl = renderer
        .gpu
        .as_ref()
        .filter(|gpu| gpu.device == *graph.device())
        .map(|gpu| &gpu.ibl);
    let environments = scene.environments(graph.device(), ibl);
    if environments.needs_bake(view.id, ibl, |id| scene.camera_environment(id))? {
        let scratch = graph.transient(texture::ENVIRONMENT_BAKE, ibl::radiance_descriptor());
        graph.add_pass(PassId("3d.ibl_bake"), IBL_BAKE, &[], &[scratch]);
    }
    let spec = super::pipeline::ResolvedLighting::new(
        renderer.specialization_policy,
        scene.specialization(view.id, batches),
    );
    shared_plan.metadata.insert(spec);
    if environments.bake_view == Some(view.id) {
        renderer.plan_probe_capture(
            graph,
            PROBE_CAPTURE,
            first_declaration,
            ibl::IblRenderer::planned_captures(ibl, environments.probes()),
        )?;
    }
    let finish = |shared| {
        target.plans.borrow_mut().insert(
            view.id,
            PlannedView {
                topology,
                shared,
                recording: Default::default(),
            },
        );
        Ok(())
    };
    if let Some(step) = steps.empty_step {
        match step {
            CLEAR => {
                let scene = graph.next_version(prior_scene);
                graph.add_pass(PassId("3d.clear"), CLEAR, &[], &[scene]);
                graph.set_scene_color(scene);
            }
            CLEAR_VIEWPORT => {
                let scene = graph.next_version(prior_scene);
                let reads = topology.color.seed_prior.then_some(prior_scene);
                renderer.plan_step(Auxiliary::Color(graph.format(), 1, Some(false)));
                graph.add_pass(
                    PassId("3d.clear_viewport"),
                    CLEAR_VIEWPORT,
                    reads.as_slice(),
                    &[scene],
                );
                graph.set_scene_color(scene);
            }
            _ => {
                graph.add_pass(PassId("3d.view_metadata"), VIEW_METADATA, &[], &[]);
            }
        }
        if replace_outline {
            plan_outline(renderer, graph, None, None, false, true)?;
        }
        let mut reads = Vec::new();
        if needs_final_depth {
            let depth = plan_depth(
                renderer,
                graph,
                topology.depth.raster,
                publish_depth,
                preserves_outside,
                (Vec::new(), Vec::new()),
            )?;
            if reflection_depth {
                reads.push((Render3dShared::SSR_DEPTH_LABEL, depth));
            }
            if publish_normal {
                plan_normals(renderer, graph, depth, preserves_outside)?;
            }
            if keep_depth {
                graph.set_view_depth(depth);
            }
        }
        if steps.motion
            && !(matches!(view.load, ViewLoadOp::Load)
                && graph.has_shared_transient_producer(Render3dShared::VELOCITY_LABEL))
        {
            renderer.plan_step(Auxiliary::Motion(Fullscreen::Sky));
            plan_motion(
                graph,
                MOTION,
                None,
                None,
                preserves_outside,
                false,
                Vec::new(),
            )?;
        }
        let opaque = graph.scene_color();
        let processed = graph.process_opaque_color(opaque, &reads)?;
        if processed != opaque {
            let destination = graph.next_version(opaque);
            renderer.plan_step(Auxiliary::Color(graph.format(), 1, None));
            graph.add_pass(
                PassId("3d.empty_opaque_effect"),
                SCENE_COLOR_COPY,
                &[processed.with_key(texture::COPY_SOURCE)],
                &[destination.with_key(texture::COPY_DESTINATION)],
            );
            graph.set_scene_color(destination);
        }

        return finish(shared_plan);
    }

    let shared = shared_plan.declare(graph)?;
    let mut atlas = None;
    if let Some(cascades) = &batches.shadows.cascades {
        // Internal consumers sample the persistent array directly. Only export a
        // graph texture when a separate pipeline requests the shared CSM label.
        let (reads, mut writes) = shared_plan.bindings(CSM, &shared);
        if publish_csm {
            let mut desc = shadows::descriptor(cascades.resolution);
            desc.usage |= wgpu::TextureUsages::COPY_DST;
            let key = texture::CSM;
            let label = Render3dShared::CSM_LABEL;
            writes.push(plan_attachment(graph, label, key, desc, true, false)?.0);
        }
        graph.add_pass(PassId("3d.csm"), CSM, &reads, &writes);
    }
    if let Some(plan) = &batches.shadows.local {
        let descriptor = local_shadows::descriptor(plan.layout);
        let (map, first) = if target.draws.shared_atlas_owner(&scene).is_some() {
            graph.shared_transient("3d.local_shadow_atlas", texture::ATLAS, descriptor)?
        } else {
            (graph.transient(texture::ATLAS, descriptor), true)
        };
        if first {
            let (reads, _) = shared_plan.bindings(ATLAS, &shared);
            graph.add_pass(PassId("3d.shadow_atlas"), ATLAS, &reads, &[map]);
        }
        atlas = Some(map);
    }

    let color_chain = topology.color;
    let depth_chain = topology.depth;
    let samples = color_chain.samples;
    renderer.plan_effects(color_chain.raster.format, samples, false);
    let multisampled = samples == MsaaSamples::X4;
    let resolve_final = depth_chain.resolve_final;
    let resolve_early = depth_chain.resolve_early;
    if steps.indirect {
        let (reads, _) = shared_plan.bindings(CULL_MAIN, &shared);
        graph.add_pass(PassId("3d.cull_main"), CULL_MAIN, &reads, &[]);
    }
    let mut depth = plan_depth(
        renderer,
        graph,
        depth_chain.raster,
        !multisampled && publish_depth,
        preserves_outside,
        shared_plan.bindings(DEPTH, &shared),
    )?;
    if steps.indirect {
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
            renderer,
            graph,
            depth,
            needs_screen_depth
                || steps.reflectance
                || opaque_history && !steps.after_opaque
                || !resolve_final && surface_depth,
            publish_depth && !resolve_final,
            preserves_outside,
        )?
    } else {
        depth
    };
    let ao = needs_gtao.then(|| {
        plan_gtao(
            graph,
            resolved_depth,
            gtao::raw_extent(capacity.viewport, extent, settings.and_then(|s| s.gtao)),
        )
    });

    if !shared_plan.order.is_empty() {
        let (mut reads, writes) = shared_plan.bindings(SHARED_PREPARE, &shared);
        if shared_plan.screen_depth {
            reads.push(resolved_depth);
            reads.extend(ao);
        }
        graph.add_pass(PassId("3d.shared_prepare"), SHARED_PREPARE, &reads, &writes);
    }
    let lighting_inputs = [atlas, ao];

    let planner = ViewPlanner {
        renderer,
        view,
        batches,
        topology,
        shared_plan: &shared_plan,
        shared: &shared,
        prior_scene,
        lighting_inputs,
        surface_depth,
        publish_depth,
        replace_outline,
        reactive_scratch: Default::default(),
    };
    let mrt = topology.mrt;
    renderer.plan_auxiliary(batches, needs_gtao, opaque_history);
    let RasterLayers {
        mut mesh_color,
        mut scene_color,
        raster_depth,
        scene_color_copy,
        mut feature_scene_color,
        mut surfaces,
    } = planner.opaque(
        graph,
        depth,
        resolved_depth,
        opaque_history,
        feature_needs_scene_color,
    )?;
    if !steps.transmission_depth {
        planner.outlines(graph, raster_depth, scene_color_copy)?;
    }

    let cloud = shared_plan
        .metadata
        .get::<crate::ProjectedLightMask>()
        .is_some();
    let opaque_snapshot = scene_color_copy.filter(|_| steps.scene_color_opaque);
    let capture = |pass, cloud| {
        let mut materials = target.material_requests.borrow_mut();
        materials.specialization = spec;
        materials.capture_opaque_replay(&scene, batches, pass, cloud);
    };
    let replay_reads = |depth, step| {
        std::iter::once(depth)
            .chain(opaque_snapshot)
            .chain(lighting_inputs.into_iter().flatten())
            .chain(shared_plan.bindings(step, &shared).0)
    };
    let center_depth = depth_chain
        .reflection_depth
        .map(|desc| {
            plan_attachment(
                graph,
                Render3dShared::DEPTH_LABEL,
                texture::DEPTH,
                desc,
                depth_chain.reuse_reflection_depth && publish_depth,
                false,
            )
            .map(|(texture, _)| texture)
        })
        .transpose()?;
    if steps.reflectance {
        if multisampled && center_depth.is_none() {
            renderer.plan_step(Auxiliary::SurfaceResolve(SurfaceReplay::Reflectance));
        }
        plan_reflectance(
            graph,
            raster_depth,
            samples,
            center_depth,
            replay_reads(raster_depth, REFLECTANCE),
        )?;
        let replay = if center_depth.is_some() {
            SurfaceReplay::Center
        } else {
            SurfaceReplay::Reflectance
        };
        capture(
            DrawPass::SurfaceReplay(replay.samples(samples), replay),
            cloud,
        );
    }
    let boundary_depth = raster_depth;
    let replay_velocity = steps.motion && !mrt.velocity;
    let msaa_feature_velocity = multisampled
        && replay_velocity
        && shared_plan
            .surface_writes
            .contains(FeatureFlags::WRITE_SURFACE_VELOCITY);
    let msaa_feature_normal = multisampled
        && shared_plan
            .surface_writes
            .contains(FeatureFlags::WRITE_SURFACE_NORMALS);
    let msaa_feature_bloom_mask = multisampled
        && publish_bloom_mask
        && shared_plan
            .surface_writes
            .contains(FeatureFlags::WRITE_BLOOM_MASK);
    let replay_normal = publish_normal && !mrt.normal;
    let opaque_normal = replay_normal && graph.has_opaque_consumer(Render3dShared::NORMAL_LABEL);
    let velocity_pass =
        |graph: &mut ViewGraph<'_>, step: ViewStepId, raster_depth, feature_reads| -> GpuResult {
            plan_motion(
                graph,
                step,
                Some((raster_depth, samples)),
                opaque_snapshot,
                preserves_outside,
                msaa_feature_velocity,
                feature_reads,
            )?;
            let wireframe = batches.shading == crate::CameraShading3d::Wireframe;
            capture(DrawPass::Motion(samples, wireframe), false);
            Ok(())
        };
    let normal_pass = |graph: &mut ViewGraph<'_>, raster_depth, final_depth, step| -> GpuResult {
        let normals = plan_normals(renderer, graph, final_depth, preserves_outside)?;
        if steps.shading_normals || msaa_feature_normal {
            let mut reads = replay_reads(raster_depth, step).collect::<Vec<_>>();
            if multisampled {
                renderer.plan_step(Auxiliary::SurfaceResolve(SurfaceReplay::Normals));
                plan_shading_normals(
                    graph,
                    step,
                    raster_depth,
                    normals,
                    &reads,
                    msaa_feature_normal,
                    steps.shading_normals,
                );
            } else {
                reads.push(normals);
                let shaded = graph.next_version(normals);
                graph.add_pass(PassId("3d.shading_normals"), step, &reads, &[shaded]);
            }
            capture(
                DrawPass::SurfaceReplay(samples, SurfaceReplay::Normals),
                cloud,
            );
        }
        Ok(())
    };
    // Consumers at the opaque boundary must see the current depth version. Only
    // replay these outputs again if a later raster pass advances that version.
    surfaces.finish_features(renderer, mrt, graph, raster_depth);
    let mut effect_reads = Vec::new();
    let wants_depth = graph.has_opaque_consumer(Render3dShared::DEPTH_LABEL)
        || opaque_normal
        || ((steps.reflectance || reflection_depth) && center_depth.is_none());
    let opaque_depth = if !multisampled || !wants_depth {
        raster_depth
    } else if resolve_early && raster_depth == depth {
        resolved_depth
    } else {
        plan_depth_resolve(renderer, graph, raster_depth, true, false, false)?
    };
    if publish_depth {
        effect_reads.push((Render3dShared::DEPTH_LABEL, opaque_depth));
    }
    if steps.reflectance || reflection_depth {
        effect_reads.push((
            Render3dShared::SSR_DEPTH_LABEL,
            center_depth.unwrap_or(opaque_depth),
        ));
    }
    if replay_velocity {
        // FeatureHook::Motion reads execute strictly after AFTER_TRANSPARENT to avoid graph cycles.
        velocity_pass(graph, MOTION_OPAQUE, raster_depth, Vec::new())?;
    }
    if opaque_normal {
        normal_pass(graph, raster_depth, opaque_depth, SHADING_NORMALS)?;
    }
    // process_opaque_color is also the no-op query for a view with no effects.
    let opaque_color = if multisampled && (steps.reflectance || continues_after_opaque) {
        feature_scene_color.required("missing opaque color resolve")?
    } else if multisampled {
        scene_color
    } else {
        mesh_color
    };
    let color = graph.process_opaque_color(opaque_color, &effect_reads)?;
    if multisampled && continues_after_opaque {
        if color != opaque_color {
            if color_chain.apply_opaque_delta {
                renderer.plan_step(Auxiliary::SsrDelta);
                mesh_color = color_chain.apply_delta(graph, mesh_color, opaque_color, color);
            } else {
                // Unsigned attachments cannot represent the negative HDR residual.
                renderer.plan_step(Auxiliary::Color(graph.format(), 4, None));
                mesh_color = graph.next_version(mesh_color);
                graph.add_pass(
                    PassId("3d.opaque_effect_seed"),
                    MSAA_SEED,
                    &[color.with_key(texture::COPY_SOURCE)],
                    &[mesh_color.with_key(texture::COPY_DESTINATION)],
                );
            }
        }
    } else if color != opaque_color || (multisampled && steps.reflectance) {
        let destination = graph.next_version(if multisampled && steps.reflectance {
            prior_scene
        } else {
            opaque_color
        });
        renderer.plan_step(Auxiliary::Color(graph.format(), 1, None));
        graph.add_pass(
            PassId("3d.opaque_effect_color"),
            SCENE_COLOR_COPY,
            &[color.with_key(texture::COPY_SOURCE)],
            &[destination.with_key(texture::COPY_DESTINATION)],
        );
        mesh_color = destination;
        scene_color = destination;
    }
    if feature_needs_scene_color && (multisampled || color != opaque_color) {
        feature_scene_color = Some(color.with_key(texture::OPAQUE_COLOR));
    }
    let transparent_scene_color = if batches.uses_scene_color && color != opaque_color {
        Some(color.with_key(texture::OPAQUE_COLOR))
    } else {
        scene_color_copy.filter(|_| batches.uses_scene_color)
    };

    let layers = RasterLayers {
        mesh_color,
        scene_color,
        raster_depth,
        scene_color_copy,
        feature_scene_color,
        surfaces,
    };
    let (raster_depth, resolved_depth, resolve_final) = planner.transparent(
        graph,
        layers,
        depth,
        resolved_depth,
        resolve_final,
        transparent_scene_color,
    )?;

    if replay_velocity && raster_depth != boundary_depth {
        velocity_pass(
            graph,
            MOTION,
            raster_depth,
            shared_plan.bindings(MOTION, &shared).0,
        )?;
    } else if (mrt.velocity || replay_velocity) && shared_plan.motion_inputs {
        // Motion hooks may consume outputs produced after opaque rasterization.
        let (reads, _) = shared_plan.bindings(MOTION, &shared);
        graph.add_pass(PassId("3d.motion_inputs"), MOTION_INPUTS, &reads, &[]);
    }
    let final_depth = if depth_chain.reuse_reflection_depth {
        let resolved = graph.next_version(center_depth.expect("planned SSR depth"));
        renderer.plan_step(Auxiliary::DepthResolve);
        graph.add_pass(
            PassId("3d.depth_resolve"),
            DEPTH_RESOLVE,
            &[raster_depth],
            &[resolved],
        );
        resolved
    } else if resolve_final {
        plan_depth_resolve(
            renderer,
            graph,
            raster_depth,
            surface_depth,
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
    if replay_normal && (!opaque_normal || raster_depth != boundary_depth) {
        normal_pass(graph, raster_depth, final_depth, FINAL_SHADING_NORMALS)?;
    }
    if reactive_materials {
        let write = graph.reactive_mask_write()?;
        let mut inputs = replay_reads(final_depth, MATERIAL_REACTIVE).collect::<Vec<_>>();
        inputs.extend(write.previous().map(|p| p.texture));
        graph.add_pass(
            PassId("3d.material_reactive"),
            MATERIAL_REACTIVE,
            &inputs,
            &[write.output().texture],
        );
        capture(
            DrawPass::SurfaceReplay(MsaaSamples::Off, SurfaceReplay::Reactive),
            cloud,
        );
    }
    if mesh_bloom_mask || msaa_feature_bloom_mask {
        plan_bloom_mask(
            renderer,
            graph,
            raster_depth,
            transparent_scene_color,
            multisampled,
            mesh_bloom_mask,
            msaa_feature_bloom_mask,
        )?;
    }
    for (id, (output, label, format)) in surface_passes {
        if msaa_feature_normal && output == FeatureSurfaceOutputs::Normals {
            continue;
        }
        if msaa_feature_velocity && output == FeatureSurfaceOutputs::Velocity {
            // Already recorded at 4× MSAA into `VELOCITY_SAMPLES` before `MOTION_RESOLVE`.
            continue;
        }
        if msaa_feature_bloom_mask && output == FeatureSurfaceOutputs::BloomMask {
            // Already recorded at 4× MSAA before `3d.bloom_mask_resolve`.
            continue;
        }
        let key = GraphResourceKey::new("nara.3d", label);
        let (target, prior) = if output == FeatureSurfaceOutputs::ReactiveMask {
            let write = graph.reactive_mask_write()?;
            (
                write.output().texture.with_key(key),
                write.previous().map(|p| p.texture.with_key(key)),
            )
        } else {
            let descriptor = PooledTextureDescriptor::target(extent, format);
            plan_attachment(graph, label, key, descriptor, true, true)?
        };
        let mut reads: Vec<_> = std::iter::once(final_depth).chain(prior).collect();
        if output == FeatureSurfaceOutputs::ReactiveMask {
            reads.append(&mut planner.reactive_scratch.borrow_mut());
        }
        graph.add_pass(id, ViewStepId::new(label), &reads, &[target]);
    }

    let mut materials = target.material_requests.borrow_mut();
    materials.specialization = spec;
    materials.indirect_shadows = renderer.driven.shadow_limits().is_some();
    if let Some(warm) = &mut materials.concrete {
        match background {
            Some(Background::Skybox { .. }) => warm.sky(graph.format(), samples, false, mrt),
            Some(Background::Atmosphere(_)) => warm.sky(graph.format(), samples, true, mrt),
            _ => {}
        }
    }
    if steps.decal_exclusions {
        materials.capture_decal_exclusions(&scene, batches, &target.draws.instances, samples);
    }
    materials.capture(
        &scene,
        batches,
        (graph.format(), samples, mrt),
        (
            graph.has_shared_transient_consumer(Outline3d::MASK_LABEL),
            cloud,
            mesh_bloom_mask,
        ),
    );
    drop(materials);
    finish(shared_plan)
}

use super::{motion::Fullscreen, pso_delivery::Auxiliary};

mod opaque;
mod transparent;

/// Inputs common to mesh passes within a single graph declaration. Handles cannot
/// survive a fallback declaration, even when the topology is unchanged.
struct ViewPlanner<'a> {
    renderer: &'a Gpu3dPass,
    view: &'a ExtractedView,
    batches: &'a super::batch::ViewBatches,
    topology: chains::ViewPlan3d,
    shared_plan: &'a SharedPlan,
    shared: &'a [(GraphResourceKey, GraphTextureHandle)],
    prior_scene: GraphTextureHandle,
    lighting_inputs: [Option<GraphTextureHandle>; 2],
    surface_depth: bool,
    publish_depth: bool,
    replace_outline: bool,
    reactive_scratch: std::cell::RefCell<Vec<GraphTextureHandle>>,
}

struct RasterLayers {
    mesh_color: GraphTextureHandle,
    scene_color: GraphTextureHandle,
    raster_depth: GraphTextureHandle,
    scene_color_copy: Option<GraphTextureHandle>,
    feature_scene_color: Option<GraphTextureHandle>,
    surfaces: attachments::SurfaceLayers,
}

impl ViewPlanner<'_> {
    fn multisampled(&self) -> bool {
        self.topology.color.samples == MsaaSamples::X4
    }

    fn snapshot(&self, graph: &mut ViewGraph<'_>) -> GraphTextureHandle {
        graph.transient(
            texture::OPAQUE_COLOR,
            PooledTextureDescriptor::target(graph.extent(), graph.format()),
        )
    }

    fn copy_snapshot(
        &self,
        graph: &mut ViewGraph<'_>,
        name: &'static str,
        color: GraphTextureHandle,
        dest: GraphTextureHandle,
    ) {
        if self.multisampled() {
            return;
        }
        self.renderer
            .plan_step(Auxiliary::Color(graph.format(), 1, None));
        graph.add_pass(
            PassId(name),
            SCENE_COLOR_COPY,
            &[color.with_key(texture::COPY_SOURCE)],
            &[dest.with_key(texture::COPY_DESTINATION)],
        );
    }

    fn lit_inputs(
        &self,
        step: ViewStepId,
        depth: GraphTextureHandle,
        color: GraphTextureHandle,
        snapshot: Option<GraphTextureHandle>,
    ) -> Vec<GraphTextureHandle> {
        let (mut reads, _) = self.shared_plan.bindings(step, self.shared);
        reads.extend([depth, color]);
        reads.extend(snapshot);
        reads.extend(self.lighting_inputs.into_iter().flatten());
        reads
    }

    /// Advance both attachments together, resolving the last MSAA layer to the scene.
    fn layer(
        &self,
        graph: &mut ViewGraph<'_>,
        step: ViewStepId,
        (color, depth): (GraphTextureHandle, GraphTextureHandle),
        later: bool,
        copy: Option<GraphTextureHandle>,
    ) -> Layer {
        let reads = self.lit_inputs(step, depth, color, None);
        let multisampled = self.multisampled();
        let color = graph.next_version(color);
        let depth = graph.next_version(depth);
        let mut writes = vec![color.with_key(texture::COLOR), depth];
        let scene = if multisampled && !later {
            graph.next_version(self.prior_scene)
        } else {
            color
        };
        if multisampled && let Some(resolve) = (!later).then_some(scene).or(copy) {
            writes.push(resolve.with_key(texture::RESOLVE_COLOR));
        }

        Layer {
            color,
            depth,
            scene,
            reads,
            writes,
        }
    }

    fn outlines(
        &self,
        graph: &mut ViewGraph<'_>,
        raster_depth: GraphTextureHandle,
        scene_color_copy: Option<GraphTextureHandle>,
    ) -> GpuResult {
        let draw_depth = (graph.has_shared_transient_consumer(Outline3d::MASK_LABEL)
            && !self.batches.outlines.is_empty())
        .then_some(raster_depth);
        if draw_depth.is_some() || self.replace_outline {
            plan_outline(
                self.renderer,
                graph,
                draw_depth,
                scene_color_copy,
                self.multisampled(),
                self.replace_outline,
            )
        } else {
            Ok(())
        }
    }
}

struct Layer {
    color: GraphTextureHandle,
    depth: GraphTextureHandle,
    scene: GraphTextureHandle,
    reads: Vec<GraphTextureHandle>,
    writes: Vec<GraphTextureHandle>,
}
