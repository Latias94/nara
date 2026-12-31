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
pub(super) const SURFACES: [SurfaceOutput; 3] = [
    reflectance::FEATURE_NORMALS,
    super::motion::FEATURE_VELOCITY,
    REACTIVE,
];

impl FeatureSurfaceOutputs {
    pub(super) fn flag(self) -> FeatureFlags {
        match self {
            Self::Normals => FeatureFlags::WRITE_SURFACE_NORMALS,
            Self::Velocity => FeatureFlags::WRITE_SURFACE_VELOCITY,
            Self::ReactiveMask => FeatureFlags::WRITE_REACTIVE_MASK,
        }
    }
}

fn surface_passes(
    writes: FeatureFlags,
    requested: [bool; 3],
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
                _ => PassId(label),
            };
            Some((id, surface))
        })
}

use attachments::{
    depth_descriptor, extend_surfaces, needs_gtao, plan_attachment, plan_depth, plan_depth_resolve,
    plan_gtao, plan_motion, plan_normals, plan_outline, plan_reflectance, plan_shading_normals,
};
use features::with_feature_scratch;
pub(super) use features::{
    SharedPlan, StageNeeds, feature_active, feature_stage, raster_feature_active,
};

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
        graph.add_pass(PassId("3d.pre_visibility"), index, |pass| {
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
    let extent = graph.extent();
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
    let motion = settings.is_some_and(|settings| settings.motion_vectors);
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
    let mut shared_plan =
        SharedPlan::with_submission_textures(feature_stages, view, has_csm, metadata, |key| {
            graph.has_submission_texture(key)
        })?;
    for feature in feature_stages.into_iter().flatten() {
        if feature_active(feature.as_ref(), view, has_csm) {
            feature.declare_history(view, graph);
        }
    }
    let [opaque, before, composite, after] = shared_plan.stages;
    let feature_depth = shared_plan.stages.iter().any(|stage| stage.depth_prepass);
    let needs_gtao = needs_gtao(batches, settings, feature_depth);
    let opaque_history = renderer.view_support.history_error.is_none()
        && batches.shading == crate::CameraShading3d::Lit
        && (shared_plan.opaque_history
            || needs_gtao && settings.is_some_and(|settings| settings.ssil.is_some()));
    let needs_screen_depth = needs_gtao || shared_plan.screen_depth;
    let needs_decals = renderer.has_decals(batches, opaque.active);
    let has_mtoon_outline = !batches.mtoon_outlines.is_empty();
    let has_transparent_z_write = !batches.transparent_z_write().is_empty();
    let has_pre_oit_transparent = batches.has_pre_oit_transparent();
    let transparency_effects = renderer.has_transparency_effects(batches);
    let sorted = batches.has_sorted() || transparency_effects;
    let weighted = !batches.oit().is_empty();

    let after_opaque = opaque.active;
    let before_transparent = before.active || composite.active;
    let after_transparent = after.active;
    let feature_needs_scene_color = before.scene_color || after.scene_color;
    let feature_needs_opaque_depth = before.opaque_depth || after.opaque_depth;
    let wants_scene_color = batches.uses_scene_color || feature_needs_scene_color;
    let scene_color_opaque = !batches.scene_color_opaque().is_empty();
    let transmission_depth = batches.transmission_writes_depth();
    let keep_depth = graph.has_view_overlays();
    let publish_depth = graph.has_shared_transient_consumer(Render3dShared::DEPTH_LABEL);
    let publish_normal = graph.has_shared_transient_consumer(Render3dShared::NORMAL_LABEL);
    let reflectance = graph.format() == reflectance::FORMAT
        && graph.has_shared_transient_consumer(Render3dShared::SSR_SURFACE_LABEL)
        && settings.is_some_and(|settings| settings.ssr)
        && !batches.all_opaque().is_empty();

    let reflection_depth = graph.has_shared_transient_consumer(Render3dShared::SSR_DEPTH_LABEL);
    let shading_normals = publish_normal
        && batches.shading != crate::CameraShading3d::Wireframe
        && !batches.all_opaque().is_empty();
    let mut surface_passes = surface_passes(
        shared_plan.surface_writes,
        [
            publish_normal,
            motion,
            graph.has_shared_transient_consumer(REACTIVE.1),
        ],
    )
    .peekable();
    let surface_depth = publish_depth
        || publish_normal
        || surface_passes.peek().is_some()
        || (reflection_depth && !reflectance);
    let needs_final_depth = keep_depth || surface_depth;
    let samples = settings.map_or(MsaaSamples::Off, |settings| settings.samples);
    let indirect = batches.indirect_arguments != 0;
    let empty = batches.is_empty()
        && !(has_csm && publish_csm)
        && background.is_none()
        && !transparency_effects
        && !after_opaque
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
        fuse_surfaces: samples == MsaaSamples::Off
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
    topology.color.surface_replay |= steps.shading_normals && !topology.mrt.normal;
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
            plan_motion(graph, MOTION, None, None, preserves_outside, Vec::new())?;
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
    let mut resolve_final = depth_chain.resolve_final;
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
    let mut resolved_depth = if resolve_early {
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
            gtao::raw_extent(view.viewport, graph.extent(), settings.and_then(|s| s.gtao)),
        )
    });

    let chains::OpaqueColor {
        output: opaque_color,
        input: color_input,
        snapshot: scene_color_copy,
    } = color_chain.plan(graph, prior_scene, || {
        renderer.plan_step(Auxiliary::Color(color_chain.raster.format, 4, None))
    });
    let snapshot_resolve = scene_color_copy.filter(|_| multisampled);
    if !shared_plan.order.is_empty() {
        let (mut reads, writes) = shared_plan.bindings(SHARED_PREPARE, &shared);
        if shared_plan.screen_depth {
            reads.push(resolved_depth);
            reads.extend(ao);
        }
        graph.add_pass(PassId("3d.shared_prepare"), SHARED_PREPARE, &reads, &writes);
    }
    let lighting_inputs = [atlas, ao];
    let opaque_resolves_final = color_chain.opaque_resolves_final;
    let snapshot_from_opaque =
        snapshot_resolve.is_some() && !steps.needs_decals && !steps.has_mtoon_outline;
    let mut scene_color = if opaque_resolves_final {
        graph.next_version(prior_scene)
    } else {
        opaque_color
    };
    let mut raster_depth = depth;
    if steps.after_opaque {
        raster_depth = graph.next_version(depth);
    }
    let opaque_resolve = if snapshot_from_opaque {
        snapshot_resolve
    } else {
        opaque_resolves_final.then_some(scene_color).or_else(|| {
            (multisampled && opaque_history).then(|| {
                graph.transient(
                    texture::OPAQUE_COLOR,
                    PooledTextureDescriptor::target(extent, graph.format()),
                )
            })
        })
    };
    let mrt = topology.mrt;
    renderer.plan_auxiliary(batches, needs_gtao, opaque_history);
    if matches!(view.load, ViewLoadOp::ClearViewport(_)) {
        renderer.plan_step(if mrt.count() > 1 {
            Auxiliary::MrtClear(graph.format(), mrt)
        } else {
            Auxiliary::Color(graph.format(), samples.count(), Some(true))
        });
    }
    if steps.motion {
        if multisampled {
            renderer.plan_step(Auxiliary::Motion(Fullscreen::SurfaceMsaa));
            renderer.plan_step(Auxiliary::Motion(Fullscreen::Resolve));
        } else {
            renderer.plan_step(Auxiliary::Motion(Fullscreen::Surface));
        }
    }

    let (mut opaque_inputs, mut opaque_writes) = shared_plan.bindings(OPAQUE, &shared);
    let mut surfaces = attachments::SurfaceLayers::default();
    if mrt.normal {
        // Depth-only features need geometric normals. A viewport must also clear just its own pixels.
        let normal = if steps.feature_depth || preserves_outside {
            let seed = plan_normals(renderer, graph, depth, preserves_outside)?;
            opaque_inputs.push(seed);
            graph.next_version(seed)
        } else {
            plan_attachment(
                graph,
                Render3dShared::NORMAL_LABEL,
                texture::NORMAL,
                gtao::normal_descriptor(extent),
                true,
                false,
            )?
            .0
        };
        surfaces.handles.push(normal);
    }
    if mrt.velocity {
        let (seed, prior) = plan_attachment(
            graph,
            Render3dShared::VELOCITY_LABEL,
            texture::VELOCITY,
            PooledTextureDescriptor::target(extent, super::motion::FORMAT),
            true,
            preserves_outside,
        )?;
        let reads: Vec<_> = std::iter::once(depth).chain(prior).collect();
        graph.add_pass(
            PassId(Render3dShared::VELOCITY_LABEL),
            MOTION_SEED,
            &reads,
            &[seed],
        );
        opaque_inputs.push(seed);
        surfaces.handles.push(graph.next_version(seed));
    }
    if steps.after_opaque {
        surfaces.before_feature(graph, depth, None);
    }
    opaque_writes.extend_from_slice(&surfaces.handles);
    opaque_inputs.extend(
        [depth]
            .into_iter()
            .chain(lighting_inputs.into_iter().flatten()),
    );
    opaque_inputs.extend(color_input);
    opaque_writes.push(opaque_color.with_key(texture::COLOR));
    opaque_writes.extend(opaque_resolve.map(|target| target.with_key(texture::RESOLVE_COLOR)));
    opaque_writes.extend(steps.after_opaque.then_some(raster_depth));
    let opaque_reads =
        with_feature_scratch(graph, view, feature_stages[0], has_csm, &opaque_inputs);
    graph.add_pass(
        PassId("3d.opaque_sky"),
        OPAQUE,
        &opaque_reads,
        &opaque_writes,
    );
    graph.set_attachment_intent(opaque_color, color_chain.opaque_intent())?;
    if opaque_history {
        graph.history_textures(gtao::history_descriptors(extent), true);
        let history_color = opaque_resolve
            .unwrap_or(opaque_color)
            .with_key(texture::OPAQUE_COLOR);
        // The history color includes the AfterOpaque draws. Sample the matching depth version.
        let history_depth = if !multisampled {
            raster_depth
        } else if steps.after_opaque || !resolve_early {
            plan_depth_resolve(renderer, graph, raster_depth, true, false, false)?
        } else {
            resolved_depth
        };
        let mut reads = vec![history_color, history_depth];
        reads.extend(ao);
        graph.add_pass(PassId("3d.opaque_history"), OPAQUE_HISTORY, &reads, &[]);
    }
    let mut mesh_color = opaque_color;
    if steps.needs_decals {
        let excluded = steps.decal_exclusions.then(|| {
            let mask = graph.transient(
                texture::DECAL_EXCLUSIONS,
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
        let decal_resolves_final = color_chain.decal_resolves_final;
        scene_color = if decal_resolves_final {
            graph.next_version(prior_scene)
        } else {
            mesh_color
        };
        let decal_resolve = decal_resolves_final
            .then_some(scene_color)
            .or(snapshot_resolve.filter(|_| !steps.has_mtoon_outline));
        graph.add_pass(
            PassId("3d.decals"),
            DECALS,
            &[raster_depth, opaque_color, excluded.unwrap_or(raster_depth)]
                [..2 + usize::from(excluded.is_some())],
            &[
                mesh_color.with_key(texture::COLOR),
                decal_resolve
                    .unwrap_or(mesh_color)
                    .with_key(texture::RESOLVE_COLOR),
            ][..1 + usize::from(decal_resolve.is_some())],
        );
    }
    let snapshot = |graph: &mut ViewGraph<'_>| {
        graph.transient(
            texture::OPAQUE_COLOR,
            PooledTextureDescriptor::target(extent, graph.format()),
        )
    };
    let copy_snapshot =
        |graph: &mut ViewGraph<'_>, name, color: GraphTextureHandle, dest: GraphTextureHandle| {
            if multisampled {
                return;
            }
            renderer.plan_step(Auxiliary::Color(graph.format(), 1, None));
            graph.add_pass(
                PassId(name),
                SCENE_COLOR_COPY,
                &[color.with_key(texture::COPY_SOURCE)],
                &[dest.with_key(texture::COPY_DESTINATION)],
            );
        };
    // Each depth-writing layer advances both raster attachments. Resolve directly
    // to the scene on the last MSAA layer, otherwise to the next requested snapshot.
    let layer = |graph: &mut ViewGraph<'_>,
                 step,
                 (color, depth),
                 later: bool,
                 copy: Option<GraphTextureHandle>| {
        let (mut reads, _) = shared_plan.bindings(step, &shared);
        reads.extend([depth, color]);
        reads.extend(lighting_inputs.into_iter().flatten());
        let color = graph.next_version(color);
        let depth = graph.next_version(depth);
        let mut writes = vec![color.with_key(texture::COLOR), depth];
        let scene = if multisampled && !later {
            graph.next_version(prior_scene)
        } else {
            color
        };
        if multisampled && let Some(resolve) = (!later).then_some(scene).or(copy) {
            writes.push(resolve.with_key(texture::RESOLVE_COLOR));
        }
        (color, depth, scene, reads, writes)
    };
    if steps.has_mtoon_outline {
        surfaces.before_feature(graph, raster_depth, None);
        let later = steps.scene_color_opaque || steps.reflectance || continues_after_opaque;
        let (color, next_depth, scene, inputs, writes) = layer(
            graph,
            MTOON_OUTLINE,
            (mesh_color, raster_depth),
            later,
            snapshot_resolve,
        );
        scene_color = scene;
        graph.add_pass(PassId("3d.mtoon_outline"), MTOON_OUTLINE, &inputs, &writes);
        mesh_color = color;
        raster_depth = next_depth;
    }
    if let Some(copy) = scene_color_copy {
        copy_snapshot(graph, "3d.scene_color_copy", mesh_color, copy);
    }
    let mut feature_scene_color = scene_color_copy;
    if steps.scene_color_opaque {
        let copy =
            scene_color_copy.required("3D scene-color opaque pass requires a color snapshot")?;
        let post_opaque_copy = ((continues_after_opaque && feature_needs_scene_color)
            || (multisampled && (steps.reflectance || continues_after_opaque)))
            .then(|| snapshot(graph));
        let (color, next_depth, scene, mut inputs, mut writes) = layer(
            graph,
            SCENE_COLOR_OPAQUE,
            (mesh_color, raster_depth),
            steps.reflectance || continues_after_opaque,
            post_opaque_copy,
        );
        scene_color = scene;
        inputs.push(copy);
        surfaces.finish_features(renderer, mrt, graph, raster_depth);
        extend_surfaces(graph, &mut surfaces.handles, &mut inputs, &mut writes);
        graph.add_pass(
            PassId("3d.scene_color_opaque"),
            SCENE_COLOR_OPAQUE,
            &inputs,
            &writes,
        );
        mesh_color = color;
        raster_depth = next_depth;
        if let Some(post_copy) = post_opaque_copy {
            copy_snapshot(
                graph,
                "3d.post_opaque_scene_color_copy",
                mesh_color,
                post_copy,
            );
            feature_scene_color = Some(post_copy);
        }
    }
    let outlines = |graph: &mut ViewGraph<'_>, raster_depth| {
        let draw_depth = (graph.has_shared_transient_consumer(Outline3d::MASK_LABEL)
            && !batches.outlines.is_empty())
        .then_some(raster_depth);
        if draw_depth.is_some() || replace_outline {
            plan_outline(
                renderer,
                graph,
                draw_depth,
                scene_color_copy,
                multisampled,
                replace_outline,
            )
        } else {
            Ok(())
        }
    };
    if !steps.transmission_depth {
        outlines(graph, raster_depth)?;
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
    let replay_normal = publish_normal && !mrt.normal;
    let velocity_pass =
        |graph: &mut ViewGraph<'_>, step: ViewStepId, raster_depth, feature_reads| -> GpuResult {
            plan_motion(
                graph,
                step,
                Some((raster_depth, samples)),
                opaque_snapshot,
                preserves_outside,
                feature_reads,
            )?;
            let wireframe = batches.shading == crate::CameraShading3d::Wireframe;
            capture(DrawPass::Motion(samples, wireframe), false);
            Ok(())
        };
    let normal_pass = |graph: &mut ViewGraph<'_>, raster_depth, final_depth| -> GpuResult {
        let normals = plan_normals(renderer, graph, final_depth, preserves_outside)?;
        if steps.shading_normals {
            let mut reads = replay_reads(raster_depth, SHADING_NORMALS).collect::<Vec<_>>();
            if multisampled {
                renderer.plan_step(Auxiliary::SurfaceResolve(SurfaceReplay::Normals));
                plan_shading_normals(graph, raster_depth, normals, &reads);
            } else {
                reads.push(normals);
                let shaded = graph.next_version(normals);
                graph.add_pass(
                    PassId("3d.shading_normals"),
                    SHADING_NORMALS,
                    &reads,
                    &[shaded],
                );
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
    let wants_depth = publish_depth
        || replay_normal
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
    if replay_normal {
        normal_pass(graph, raster_depth, opaque_depth)?;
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
    let plan_feature_layer =
        |graph: &mut ViewGraph<'_>,
         (step, name): (ViewStepId, &'static str),
         surfaces: &mut attachments::SurfaceLayers,
         needs: StageNeeds,
         stage_scene_color: Option<GraphTextureHandle>,
         (color, depth): (GraphTextureHandle, GraphTextureHandle)| {
            let stage = feature_stage(step).expect("feature step");
            let read_only = step == OPAQUE_COMPOSITE;
            let mut inputs = vec![depth, color];
            if !read_only {
                inputs.extend(stage_scene_color.filter(|_| needs.scene_color));
                let mut prior_depth = None;
                if needs.opaque_depth {
                    let (resolve, copy) = if step == BEFORE_TRANSPARENT {
                        (
                            "3d.before_transparent_depth_resolve",
                            "3d.before_transparent_depth_copy",
                        )
                    } else {
                        ("3d.feature_depth_resolve", "3d.feature_depth_copy")
                    };
                    let snapshot = graph.transient(
                        texture::DEPTH_SNAPSHOT,
                        depth_descriptor(extent, MsaaSamples::Off, true),
                    );
                    let (name, step) = if multisampled {
                        renderer.plan_step(Auxiliary::DepthResolve);
                        (resolve, DEPTH_RESOLVE)
                    } else {
                        (copy, DEPTH_COPY)
                    };
                    graph.add_pass(
                        PassId(name),
                        step,
                        &[depth],
                        &[snapshot.with_key(texture::DEPTH)],
                    );
                    inputs.push(snapshot);
                    prior_depth = Some(snapshot);
                }
                surfaces.before_feature(graph, depth, prior_depth);
            }
            let color = graph.next_version(color);
            let resolved = topology
                .feature_resolves(step)
                .then(|| graph.next_version(prior_scene));
            let next_depth = if read_only {
                depth
            } else {
                graph.next_version(depth)
            };
            if needs.scene_lighting {
                inputs.extend([atlas, ao].into_iter().flatten());
            }
            let (shared_reads, mut writes) = shared_plan.bindings(step, &shared);
            inputs.extend(shared_reads);
            let reads = with_feature_scratch(
                graph,
                view,
                feature_stages[stage as usize],
                has_csm,
                &inputs,
            );
            writes.push(color.with_key(texture::COLOR));
            writes.extend(resolved.map(|target| target.with_key(texture::RESOLVE_COLOR)));
            if !read_only {
                writes.push(next_depth);
            }
            graph.add_pass(PassId(name), step, &reads, &writes);
            (color, next_depth, resolved.unwrap_or(color))
        };
    for (stage, needs) in [
        ((BEFORE_TRANSPARENT, "3d.before_transparent"), before),
        ((OPAQUE_COMPOSITE, "3d.opaque_composite"), composite),
    ] {
        if needs.active {
            (mesh_color, raster_depth, scene_color) = plan_feature_layer(
                graph,
                stage,
                &mut surfaces,
                needs,
                feature_scene_color,
                (mesh_color, raster_depth),
            );
        }
    }
    let mut transparent_scene_color = if batches.uses_scene_color && color != opaque_color {
        Some(color.with_key(texture::OPAQUE_COLOR))
    } else {
        scene_color_copy.filter(|_| batches.uses_scene_color)
    };
    if steps.has_transparent_z_write {
        let later = topology.later_transparent || steps.after_transparent;
        let post_z_write_copy = (((steps.has_pre_oit_transparent || steps.sorted)
            && batches.uses_scene_color)
            || after.scene_color)
            .then(|| snapshot(graph));
        surfaces.before_feature(graph, raster_depth, None);
        let (color, next_depth, scene, inputs, outputs) = layer(
            graph,
            TRANSPARENT,
            (mesh_color, raster_depth),
            later,
            post_z_write_copy,
        );
        scene_color = scene;
        graph.add_pass(
            PassId("3d.transparent_z_write"),
            TRANSPARENT_Z_WRITE,
            &inputs,
            &outputs,
        );
        mesh_color = color;
        raster_depth = next_depth;
        if let Some(post_copy) = post_z_write_copy {
            copy_snapshot(
                graph,
                "3d.post_z_write_scene_color_copy",
                mesh_color,
                post_copy,
            );
            transparent_scene_color = Some(post_copy);
            if after.scene_color {
                feature_scene_color = Some(post_copy);
            }
        }
    }
    if steps.has_pre_oit_transparent {
        let color = graph.next_version(mesh_color);
        let (mut inputs, _) = shared_plan.bindings(TRANSPARENT, &shared);
        inputs.extend([raster_depth, mesh_color]);
        inputs.extend(transparent_scene_color);
        inputs.extend(lighting_inputs.into_iter().flatten());
        graph.add_pass(
            PassId("3d.transparent_pre_oit"),
            TRANSPARENT_PRE_OIT,
            &inputs,
            &[color.with_key(texture::COLOR)],
        );
        mesh_color = color;
    }
    if steps.weighted {
        // Accumulate against the latest single-sample reverse-Z depth. Reuse this
        // resolve for overlays and post effects when no later stage can write depth.
        if multisampled && (!resolve_early || raster_depth != depth) {
            let final_here = !steps.transmission_depth && !steps.after_transparent;
            resolved_depth = plan_depth_resolve(
                renderer,
                graph,
                raster_depth,
                final_here && surface_depth,
                final_here && publish_depth,
                preserves_outside,
            )?;
            resolve_final &= !final_here;
        }
        let oit_depth = if multisampled {
            resolved_depth
        } else {
            raster_depth
        };
        let accum = graph.transient(
            texture::OIT_ACCUM,
            PooledTextureDescriptor::target(extent, oit::ACCUM_FORMAT),
        );
        let reveal = graph.transient(
            texture::OIT_REVEAL,
            PooledTextureDescriptor::target(extent, oit::REVEAL_FORMAT),
        );
        let (mut inputs, _) = shared_plan.bindings(TRANSPARENT, &shared);
        inputs.extend([oit_depth, mesh_color]);
        inputs.extend(lighting_inputs.into_iter().flatten());
        graph.add_pass(PassId("3d.oit_accum"), OIT_ACCUM, &inputs, &[accum, reveal]);

        // Blend into the current raster attachment so refraction sees the composite
        // and subsequent features retain their original multisample color and depth.
        renderer.plan_step(Auxiliary::OitComposite(graph.format(), samples.count()));
        let color = graph.next_version(mesh_color);
        let resolve = (multisampled && !steps.sorted && !steps.after_transparent)
            .then(|| graph.next_version(prior_scene));
        let mut outputs = vec![color.with_key(texture::COLOR)];
        outputs.extend(resolve.map(|target| target.with_key(texture::RESOLVE_COLOR)));
        graph.add_pass(
            PassId("3d.oit_composite"),
            OIT_COMPOSITE,
            &[mesh_color, accum, reveal],
            &outputs,
        );
        mesh_color = color;
        scene_color = resolve.unwrap_or(color);
    }
    if steps.sorted {
        let color = graph.next_version(mesh_color);
        let resolves = topology.sorted_resolves();
        scene_color = if resolves {
            graph.next_version(prior_scene)
        } else {
            color
        };
        let (mut inputs, _) = shared_plan.bindings(TRANSPARENT, &shared);
        inputs.extend([raster_depth, mesh_color]);
        inputs.extend(transparent_scene_color);
        inputs.extend(lighting_inputs.into_iter().flatten());
        let mut outputs = vec![color.with_key(texture::COLOR)];
        outputs.extend(resolves.then_some(scene_color.with_key(texture::RESOLVE_COLOR)));
        if steps.transmission_depth {
            surfaces.finish_features(renderer, mrt, graph, raster_depth);
            raster_depth = graph.next_version(raster_depth);
            outputs.push(raster_depth);
            extend_surfaces(graph, &mut surfaces.handles, &mut inputs, &mut outputs);
        }
        let label = if batches.stock_transmission {
            // One pair of scratch textures is reused between all ordered refraction layers.
            if multisampled {
                outputs.push(graph.transient(
                    texture::TRANSMISSION_RESOLVE,
                    PooledTextureDescriptor::target(extent, graph.format()),
                ));
            }
            outputs.push(graph.transient(
                texture::SCENE_COLOR_MIPS,
                SceneColorMips::descriptor(view.viewport, graph.format()),
            ));
            "3d.scene_color_mips"
        } else {
            "3d.transparent"
        };
        graph.add_pass(PassId(label), TRANSPARENT, &inputs, &outputs);
        mesh_color = color;
    }
    if steps.transmission_depth {
        outlines(graph, raster_depth)?;
    }
    if steps.after_transparent {
        // VFX reads the attached depth as a texture. Close that read-only pass before
        // granting writable depth to features.
        (_, raster_depth, scene_color) = plan_feature_layer(
            graph,
            (AFTER_TRANSPARENT, "3d.after_transparent"),
            &mut surfaces,
            after,
            feature_scene_color,
            (mesh_color, raster_depth),
        );
    }
    surfaces.finish_features(renderer, mrt, graph, raster_depth);
    graph.set_scene_color(scene_color);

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
    if replay_normal && raster_depth != boundary_depth {
        normal_pass(graph, raster_depth, final_depth)?;
    }
    for (id, (output, label, format)) in surface_passes {
        let key = GraphResourceKey::new("nara.3d", label);
        let descriptor = PooledTextureDescriptor::target(graph.extent(), format);
        let preserve = output != FeatureSurfaceOutputs::ReactiveMask || preserves_outside;
        let (target, prior) = plan_attachment(graph, label, key, descriptor, true, preserve)?;
        if output == FeatureSurfaceOutputs::ReactiveMask && prior.is_some() {
            renderer.plan_step(Auxiliary::Color(format, 1, Some(false)));
        }
        let reads: Vec<_> = std::iter::once(final_depth).chain(prior).collect();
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
        ),
    );
    drop(materials);
    finish(shared_plan)
}

use super::{motion::Fullscreen, pso_delivery::Auxiliary};
