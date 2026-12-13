use nara_render_core::gpu::multisampled_color_descriptor;
use nara_render_core::{
    Extent2d, ExtractedView, ViewLoadOp,
    gpu::{
        GraphResourceKey, GraphTextureHandle, PooledTextureDescriptor, SceneColorMips, ViewGraph,
        ViewStepId, WgpuRenderError,
    },
    graph::PassId,
};

use super::{
    DrawPass, Gpu3dPass, feature_csm_requested, gtao, ibl, local_shadows, raster,
    reflectance::{self, SurfaceReplay},
    scene::Background,
    shadows, validate_viewport,
};
use crate::{MsaaSamples, Outline3d, Render3dShared, RenderFeature3d, RenderFeature3dStage};

mod attachments;
mod features;

pub(super) mod texture {
    use super::GraphResourceKey;
    pub(in crate::gpu) const DEPTH: GraphResourceKey = GraphResourceKey::new("nara.3d", "3d.depth");
    pub(in crate::gpu) const DEPTH_SNAPSHOT: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.opaque_depth");
    pub(in crate::gpu) const NORMAL: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.normal");
    pub(in crate::gpu) const VELOCITY: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.velocity");
    pub(in crate::gpu) const VELOCITY_SAMPLES: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.velocity_samples");
    pub(in crate::gpu) const PREVIOUS_VELOCITY: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.previous_velocity");
    pub(in crate::gpu) const CSM: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.cascades");
    pub(in crate::gpu) const ATLAS: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.local_shadow_atlas");
    pub(in crate::gpu) const GTAO_RAW: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.gtao_raw");
    pub(in crate::gpu) const GTAO: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.gtao_filtered");
    pub(in crate::gpu) const ENVIRONMENT_BAKE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.ibl_radiance");
    pub(in crate::gpu) const PROBE_RADIANCE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.probe_radiance");
    pub(in crate::gpu) const COLOR: GraphResourceKey = GraphResourceKey::new("nara.3d", "3d.color");
    pub(in crate::gpu) const RESOLVE_COLOR: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.resolve_color");
    pub(in crate::gpu) const COPY_SOURCE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.copy_source");
    pub(in crate::gpu) const COPY_DESTINATION: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.copy_destination");
    pub(in crate::gpu) const OPAQUE_COLOR: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.scene_color_copy");
    pub(in crate::gpu) const DECAL_EXCLUSIONS: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.decal_exclusions");
    pub(in crate::gpu) const SSR_SURFACE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.ssr.surface");
    pub(in crate::gpu) const SSR_F0: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.ssr.f0");
    pub(in crate::gpu) const SSR_ENVIRONMENT: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.ssr.environment");
    pub(in crate::gpu) const OUTLINE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.outline");
    pub(in crate::gpu) const TRANSMISSION_RESOLVE: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.transmission_resolve");
    pub(in crate::gpu) const SCENE_COLOR_MIPS: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.scene_color_mips");
    pub(in crate::gpu) const FEATURE_SCRATCH: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.feature_scratch");
}

pub(super) use attachments::needs_gtao;
use attachments::{
    depth_descriptor, plan_attachment, plan_depth, plan_depth_resolve, plan_motion, plan_normals,
    plan_outline, plan_reflectance, plan_shading_normals,
};
use features::with_feature_scratch;
pub(super) use features::{SharedPlan, StageNeeds, feature_active, feature_stage};

pub(super) const CLEAR: ViewStepId = ViewStepId::new("clear");
pub(super) const CSM: ViewStepId = ViewStepId::new("csm");
pub(super) const ATLAS: ViewStepId = ViewStepId::new("atlas");
pub(super) const DEPTH: ViewStepId = ViewStepId::new("depth");
pub(super) const OPAQUE: ViewStepId = ViewStepId::new("opaque");
pub(super) const TRANSPARENT: ViewStepId = ViewStepId::new("transparent");
pub(super) const MSAA_SEED: ViewStepId = ViewStepId::new("msaa_seed");
pub(super) const DEPTH_RESOLVE: ViewStepId = ViewStepId::new("depth_resolve");
pub(super) const IBL_BAKE: ViewStepId = ViewStepId::new("ibl_bake");
pub(super) const GTAO: ViewStepId = ViewStepId::new("gtao");
pub(super) const GTAO_BLUR: ViewStepId = ViewStepId::new("gtao_blur");
pub(super) const DECALS: ViewStepId = ViewStepId::new("decals");
pub(super) const OUTLINE_FIRST: ViewStepId = ViewStepId::new("outline_first");
pub(super) const OUTLINE_NEXT: ViewStepId = ViewStepId::new("outline_next");
pub(super) const OUTLINE_CLEAR: ViewStepId = ViewStepId::new("outline_clear");
pub(super) const DEPTH_LOAD: ViewStepId = ViewStepId::new("depth_load");
pub(super) const DEPTH_RESOLVE_LOAD: ViewStepId = ViewStepId::new("depth_resolve_load");
pub(super) const NORMAL: ViewStepId = ViewStepId::new("normal");
pub(super) const NORMAL_LOAD: ViewStepId = ViewStepId::new("normal_load");
pub(super) const AFTER_TRANSPARENT: ViewStepId = ViewStepId::new("after_transparent");
pub(super) const DECAL_EXCLUSIONS: ViewStepId = ViewStepId::new("decal_exclusions");
pub(super) const SCENE_COLOR_COPY: ViewStepId = ViewStepId::new("scene_color_copy");
pub(super) const SCENE_COLOR_OPAQUE: ViewStepId = ViewStepId::new("scene_color_opaque");
pub(super) const CULL_MAIN: ViewStepId = ViewStepId::new("cull_main");
pub(super) const HIZ_PASS_ONE: ViewStepId = ViewStepId::new("hiz_pass_one");
pub(super) const CULL_RECOVER: ViewStepId = ViewStepId::new("cull_recover");
pub(super) const DEPTH_RECOVER: ViewStepId = ViewStepId::new("depth_recover");
pub(super) const HIZ_HISTORY: ViewStepId = ViewStepId::new("hiz_history");
pub(super) const CLEAR_VIEWPORT: ViewStepId = ViewStepId::new("clear_viewport");
pub(super) const DEPTH_COPY: ViewStepId = ViewStepId::new("depth_copy");
pub(super) const BEFORE_TRANSPARENT: ViewStepId = ViewStepId::new("before_transparent");
pub(super) const FEATURE_SCRATCH: ViewStepId = ViewStepId::new("feature_scratch");
pub(super) const SHARED_PREPARE: ViewStepId = ViewStepId::new("shared_prepare");
pub(super) const AUTO_EXPOSURE: ViewStepId = ViewStepId::new("auto_exposure");
pub(super) const MOTION_BACKGROUND: ViewStepId = ViewStepId::new("motion_background");
pub(super) const MOTION: ViewStepId = ViewStepId::new("motion");
pub(super) const MOTION_LOAD: ViewStepId = ViewStepId::new("motion_load");
pub(super) const MOTION_RESOLVE: ViewStepId = ViewStepId::new("motion_resolve");
pub(super) const REFLECTANCE: ViewStepId = ViewStepId::new("reflectance");
pub(super) const SSR_RESOLVE: ViewStepId = ViewStepId::new("ssr_resolve");
pub(super) const OPAQUE_COMPOSITE: ViewStepId = ViewStepId::new("opaque_composite");
pub(super) const PROBE_CAPTURE: ViewStepId = ViewStepId::new("probe_capture");
pub(super) const SHADING_NORMALS: ViewStepId = ViewStepId::new("shading_normals");
pub(super) const SHADING_NORMALS_RESOLVE: ViewStepId = ViewStepId::new("shading_normals_resolve");
pub(super) const VIEW_METADATA: ViewStepId = ViewStepId::new("view_metadata");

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
    let csm_consumer = publish_csm || feature_csm_requested(renderer.feature_stages(), view);
    let resolution = shadows::resolution(renderer.scene.shadow_config, graph.device());
    let has_csm = batches
        .cascades_for(&renderer.scene, resolution, csm_consumer)
        .is_some();
    let directional_cookies = renderer
        .feature_stages()
        .into_iter()
        .any(|features| raster::feature_uses_directional_cookies(features, view, has_csm));
    renderer.plan_lightmaps(batches, directional_cookies);
    let feature_stages = renderer.feature_stages();
    let shared_plan = SharedPlan::new(feature_stages, view, has_csm)?;
    for feature in feature_stages.into_iter().flatten() {
        if feature_active(feature.as_ref(), view, has_csm) {
            feature.declare_history(view, graph);
        }
    }
    let [opaque, before, composite, after] = shared_plan.stages;
    let needs_gtao = needs_gtao(
        batches,
        settings,
        [opaque, before, composite, after]
            .iter()
            .any(|stage| stage.depth_prepass),
    );
    let needs_decals = renderer.has_decals(batches, opaque.active);
    let transparency_effects = renderer.has_transparency_effects(batches);
    let transparent = !batches.transparent().is_empty() || transparency_effects;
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
    let reflectance = graph.has_shared_transient_consumer(Render3dShared::SSR_SURFACE_LABEL)
        && settings.is_some_and(|settings| settings.ssr)
        && !batches.all_opaque().is_empty();
    let after_ssr = before_transparent || transparent || after_transparent;
    let continues_color = scene_color_opaque || reflectance || after_ssr;
    let shading_normals = publish_normal
        && batches.shading != crate::CameraShading3d::Wireframe
        && !batches.all_opaque().is_empty();
    let needs_final_depth = keep_depth || publish_depth || publish_normal;
    let prior_scene = graph.scene_color();
    let replace_outline = (matches!(view.load, ViewLoadOp::ClearViewport(_))
        || preserves_outside && background.is_some_and(Background::is_opaque))
        && graph.has_shared_transient_producer(Outline3d::MASK_LABEL);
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
        let scratch = graph.transient(texture::ENVIRONMENT_BAKE, ibl::radiance_descriptor());
        graph.add_pass(PassId("3d.ibl_bake"), IBL_BAKE, &[], &[scratch]);
    }
    renderer.plan_probe_capture(graph, view.id, PROBE_CAPTURE)?;
    if batches.is_empty()
        && background.is_none()
        && !transparency_effects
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
            ViewLoadOp::Load => {
                graph.add_pass(PassId("3d.view_metadata"), VIEW_METADATA, &[], &[]);
            }
        }
        if replace_outline {
            plan_outline(graph, None, None, false, true)?;
        }
        if needs_final_depth {
            let depth = plan_depth(
                graph,
                MsaaSamples::Off,
                publish_depth || publish_normal,
                publish_depth,
                preserves_outside,
                (Vec::new(), Vec::new()),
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
        renderer
            .shared_plans
            .borrow_mut()
            .insert(view.id, shared_plan);
        return Ok(());
    }

    let shared = shared_plan.declare(graph);
    let mut csm = None;
    let mut atlas = None;
    if has_csm {
        let (map, _) = plan_attachment(
            graph,
            Render3dShared::CSM_LABEL,
            texture::CSM,
            shadows::descriptor(resolution),
            publish_csm,
            false,
        )?;
        let (reads, mut writes) = shared_plan.bindings(CSM, &shared);
        writes.push(map);
        graph.add_pass(PassId("3d.csm"), CSM, &reads, &writes);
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
                graph.shared_transient("3d.local_shadow_atlas", texture::ATLAS, descriptor)?
            } else {
                (graph.transient(texture::ATLAS, descriptor), true)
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
            || transparency_effects
            || feature_needs_opaque_depth
            || composite.active
            || reflectance
            || publish_depth
            || publish_normal
            || motion,
        !multisampled && publish_depth,
        preserves_outside,
        shared_plan.bindings(DEPTH, &shared),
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
        let raw = graph.transient(texture::GTAO_RAW, gtao::descriptor(extent));
        let filtered = graph.transient(texture::GTAO, gtao::descriptor(extent));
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
        let mut descriptor = multisampled_color_descriptor(extent, graph.format(), 4);
        if reflectance && graph.format() == reflectance::FORMAT {
            // The replay can reuse the MSAA color allocation after its final resolve.
            descriptor.usage |= wgpu::TextureUsages::TEXTURE_BINDING;
        }
        let color = graph.transient(texture::COLOR, descriptor);
        if seed_prior {
            graph.add_pass(
                PassId("3d.msaa_seed"),
                MSAA_SEED,
                &[prior_scene.with_key(texture::COPY_SOURCE)],
                &[color.with_key(texture::COPY_DESTINATION)],
            );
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

    let scene_color_copy = ((wants_scene_color && continues_color)
        || (reflectance && multisampled && !scene_color_opaque))
        .then(|| {
            graph.transient(
                texture::OPAQUE_COLOR,
                PooledTextureDescriptor::target(extent, graph.format()),
            )
        });
    let snapshot_resolve = scene_color_copy.filter(|_| multisampled);
    if !shared_plan.order.is_empty() {
        let (reads, writes) = shared_plan.bindings(SHARED_PREPARE, &shared);
        graph.add_pass(PassId("3d.shared_prepare"), SHARED_PREPARE, &reads, &writes);
    }
    let lighting_inputs = [csm, atlas, ao];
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
    let (mut opaque_inputs, mut opaque_writes) = shared_plan.bindings(OPAQUE, &shared);
    opaque_inputs.extend(
        [depth]
            .into_iter()
            .chain(lighting_inputs.into_iter().flatten()),
    );
    opaque_inputs.extend(color_input);
    opaque_writes.push(opaque_color.with_key(texture::COLOR));
    opaque_writes.extend(opaque_resolve.map(|target| target.with_key(texture::RESOLVE_COLOR)));
    opaque_writes.extend(after_opaque.then_some(raster_depth));
    let opaque_reads =
        with_feature_scratch(graph, view, feature_stages[0], has_csm, &opaque_inputs);
    graph.add_pass(
        PassId("3d.opaque_sky"),
        OPAQUE,
        &opaque_reads,
        &opaque_writes,
    );
    let mut mesh_color = opaque_color;
    if needs_decals {
        let excluded = batches.has_decal_exclusions.then(|| {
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
            &[
                mesh_color.with_key(texture::COLOR),
                decal_resolve
                    .unwrap_or(mesh_color)
                    .with_key(texture::RESOLVE_COLOR),
            ][..1 + usize::from(decal_resolve.is_some())],
        );
    }
    if !multisampled && let Some(copy) = scene_color_copy {
        graph.add_pass(
            PassId("3d.scene_color_copy"),
            SCENE_COLOR_COPY,
            &[mesh_color.with_key(texture::COPY_SOURCE)],
            &[copy.with_key(texture::COPY_DESTINATION)],
        );
    }
    let mut feature_scene_color = scene_color_copy;
    if scene_color_opaque {
        let copy = scene_color_copy.ok_or(WgpuRenderError::InvalidTarget(
            "3D scene-color opaque pass requires a color snapshot",
        ))?;
        let color = graph.next_version(mesh_color);
        let next_depth = graph.next_version(raster_depth);
        let later_after_scene_color_opaque = reflectance || after_ssr;
        let resolves_final = multisampled && !later_after_scene_color_opaque;
        let post_opaque_copy = ((after_ssr && feature_needs_scene_color)
            || (multisampled && reflectance))
            .then(|| {
                graph.transient(
                    texture::OPAQUE_COLOR,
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
            color.with_key(texture::COLOR),
            if resolves {
                resolve_target.with_key(texture::RESOLVE_COLOR)
            } else {
                next_depth
            },
            next_depth,
        ];
        let (mut inputs, _) = shared_plan.bindings(SCENE_COLOR_OPAQUE, &shared);
        inputs.extend([raster_depth, copy, mesh_color]);
        inputs.extend(lighting_inputs.into_iter().flatten());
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
                    &[mesh_color.with_key(texture::COPY_SOURCE)],
                    &[post_copy.with_key(texture::COPY_DESTINATION)],
                );
            }
            feature_scene_color = Some(post_copy);
        }
    }
    let outlines = |graph: &mut ViewGraph<'_>, raster_depth| {
        let draw_depth = (graph.has_shared_transient_consumer(Outline3d::MASK_LABEL)
            && !batches.outlines.is_empty())
        .then_some(raster_depth);
        if draw_depth.is_some() || replace_outline {
            plan_outline(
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
    if !transmission_depth {
        outlines(graph, raster_depth)?;
    }
    let mut materials = renderer.material_requests.borrow_mut();
    let cloud = shared_plan
        .metadata
        .get::<crate::ProjectedLightMask>()
        .is_some();
    let opaque_snapshot = scene_color_copy.filter(|_| scene_color_opaque);
    if reflectance {
        let reads = std::iter::once(raster_depth)
            .chain(opaque_snapshot)
            .chain(lighting_inputs.into_iter().flatten())
            .chain(shared_plan.bindings(REFLECTANCE, &shared).0);
        plan_reflectance(graph, raster_depth, samples, reads)?;
        materials.capture_opaque_replay(
            &renderer.scene,
            batches,
            DrawPass::SurfaceReplay(samples, SurfaceReplay::Reflectance),
            cloud,
            &renderer.draws.instances,
        );
        let (opaque_color, depth) = if multisampled {
            (
                feature_scene_color.expect("planned opaque resolve"),
                plan_depth_resolve(graph, raster_depth, true, false, false)?,
            )
        } else {
            (mesh_color, raster_depth)
        };
        let color = graph
            .process_opaque_color(opaque_color, &[(Render3dShared::SSR_DEPTH_LABEL, depth)])?;
        if multisampled && after_ssr {
            let seeded = graph.transient(
                texture::COLOR,
                multisampled_color_descriptor(extent, graph.format(), 4),
            );
            graph.add_pass(
                PassId("3d.ssr_msaa_seed"),
                MSAA_SEED,
                &[color.with_key(texture::COPY_SOURCE)],
                &[seeded.with_key(texture::COPY_DESTINATION)],
            );
            mesh_color = seeded;
        } else if multisampled || color != opaque_color {
            // Preserve the scene attachment's lineage for overlays and later views.
            let destination = graph.next_version(if multisampled {
                prior_scene
            } else {
                mesh_color
            });
            graph.add_pass(
                PassId("3d.ssr_scene_color"),
                SCENE_COLOR_COPY,
                &[color.with_key(texture::COPY_SOURCE)],
                &[destination.with_key(texture::COPY_DESTINATION)],
            );
            mesh_color = destination;
            scene_color = destination;
        } else {
            mesh_color = color;
            scene_color = color;
        }
        if feature_needs_scene_color && (multisampled || color != opaque_color) {
            feature_scene_color = Some(color.with_key(texture::OPAQUE_COLOR));
        }
    }
    let plan_feature_layer =
        |graph: &mut ViewGraph<'_>,
         (stage, step, name): (RenderFeature3dStage, ViewStepId, &'static str),
         needs: StageNeeds,
         final_color: bool,
         (color, depth): (GraphTextureHandle, GraphTextureHandle)| {
            let read_only = stage == RenderFeature3dStage::OpaqueComposite;
            let mut inputs = vec![depth, color];
            if !read_only {
                inputs.extend(feature_scene_color.filter(|_| needs.scene_color));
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
                }
            }
            let color = graph.next_version(color);
            let resolved = (multisampled && final_color).then(|| graph.next_version(prior_scene));
            let next_depth = if read_only {
                depth
            } else {
                graph.next_version(depth)
            };
            inputs.extend(csm.filter(|_| needs.cascades || needs.scene_lighting));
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
    let ends_before_transparency = !transparent && !after_transparent;
    for (stage, needs, final_color) in [
        (
            (
                RenderFeature3dStage::BeforeTransparent,
                BEFORE_TRANSPARENT,
                "3d.before_transparent",
            ),
            before,
            !composite.active && ends_before_transparency,
        ),
        (
            (
                RenderFeature3dStage::OpaqueComposite,
                OPAQUE_COMPOSITE,
                "3d.opaque_composite",
            ),
            composite,
            ends_before_transparency,
        ),
    ] {
        if needs.active {
            (mesh_color, raster_depth, scene_color) =
                plan_feature_layer(graph, stage, needs, final_color, (mesh_color, raster_depth));
        }
    }
    if transparent {
        let color = graph.next_version(mesh_color);
        let resolves = multisampled && !after_transparent;
        scene_color = if resolves {
            graph.next_version(prior_scene)
        } else {
            color
        };
        let (mut inputs, _) = shared_plan.bindings(TRANSPARENT, &shared);
        inputs.extend([raster_depth, mesh_color]);
        inputs.extend(scene_color_copy);
        inputs.extend(lighting_inputs.into_iter().flatten());
        let mut outputs = vec![color.with_key(texture::COLOR)];
        outputs.extend(resolves.then_some(scene_color.with_key(texture::RESOLVE_COLOR)));
        if transmission_depth {
            raster_depth = graph.next_version(raster_depth);
            outputs.push(raster_depth);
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
    if transmission_depth {
        outlines(graph, raster_depth)?;
    }
    if after_transparent {
        // VFX reads the attached depth as a texture. Close that read-only pass before
        // granting writable depth to features.
        (_, raster_depth, scene_color) = plan_feature_layer(
            graph,
            (
                RenderFeature3dStage::AfterTransparent,
                AFTER_TRANSPARENT,
                "3d.after_transparent",
            ),
            after,
            true,
            (mesh_color, raster_depth),
        );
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
    let replay_reads = |step| {
        std::iter::once(raster_depth)
            .chain(opaque_snapshot)
            .chain(lighting_inputs.into_iter().flatten())
            .chain(shared_plan.bindings(step, &shared).0)
    };
    if publish_normal {
        let normals = plan_normals(graph, final_depth, preserves_outside)?;
        if shading_normals {
            plan_shading_normals(
                graph,
                raster_depth,
                normals,
                samples,
                replay_reads(SHADING_NORMALS).collect(),
            );
            materials.capture_opaque_replay(
                &renderer.scene,
                batches,
                DrawPass::SurfaceReplay(samples, SurfaceReplay::Normals),
                cloud,
                &renderer.draws.instances,
            );
        }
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
            false,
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
            cloud,
        ),
        &renderer.draws.instances,
    );
    renderer
        .shared_plans
        .borrow_mut()
        .insert(view.id, shared_plan);
    Ok(())
}
