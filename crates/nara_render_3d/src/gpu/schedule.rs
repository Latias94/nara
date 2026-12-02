use nara_render_core::{
    Extent2d, ExtractedView, ViewLoadOp,
    gpu::{PooledTextureDescriptor, ViewGraph, WgpuRenderError},
    graph::{PassId, ResourceId},
};

use crate::{MsaaSamples, Outline3d};

use super::{
    Gpu3dPass, gtao, ibl,
    local_shadows::{self, AtlasLayout},
    msaa,
    pipeline::{DEPTH_FORMAT, OUTLINE_FORMAT},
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

pub(super) fn plan(
    renderer: &Gpu3dPass,
    graph: &mut ViewGraph<'_>,
    view: &ExtractedView,
) -> Result<(), WgpuRenderError> {
    let extent = graph.extent();
    validate_viewport(view.viewport, extent)?;
    let batches = renderer.draws.view(view.id)?;
    let settings = renderer.scene.views.get(&view.id);
    let background = settings.and_then(|settings| settings.background.as_ref());
    let load = matches!(view.load, ViewLoadOp::Load);
    let needs_gtao = needs_gtao(batches, settings);
    let needs_decals = has_decals(renderer, batches);
    let needs_vfx = !renderer.vfx_scene.is_empty();
    let transparent = !batches.transparent().is_empty() || needs_vfx;
    let keep_depth = graph.has_view_overlays();
    let prior_scene = graph.scene_color();
    let baked = renderer
        .gpu
        .as_ref()
        .filter(|gpu| gpu.device == *graph.device());
    let environments = renderer.scene.environments(graph.device());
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
    if batches.is_empty() && background.is_none() && !needs_vfx {
        if matches!(view.load, ViewLoadOp::Clear(_)) {
            let scene = graph.next_version(prior_scene);
            graph.add_pass(PassId("3d.clear"), CLEAR, &[], &[scene]);
            graph.set_scene_color(scene);
        }
        if keep_depth {
            let depth = graph.transient(
                "3d.depth",
                depth_descriptor(extent, MsaaSamples::Off, false),
            );
            graph.add_pass(PassId("3d.depth_prepass"), DEPTH, &[], &[depth]);
            graph.set_view_depth(depth);
        }
        return Ok(());
    }

    let mut csm = None;
    let mut atlas = None;
    if batches.needs_lighting() {
        let resolution = shadows::resolution(graph.device());
        if batches.cascades(&renderer.scene, resolution).is_some() {
            let map = graph.transient("3d.cascades", shadows::descriptor(resolution));
            graph.add_pass(PassId("3d.csm"), CSM, &[], &[map]);
            csm = Some(map);
        }
        if let Some(layout) = AtlasLayout::for_scene(&renderer.scene, graph.device())? {
            let (map, first) = graph
                .shared_transient("3d.local_shadow_atlas", local_shadows::descriptor(layout))?;
            if first {
                graph.add_pass(PassId("3d.shadow_atlas"), ATLAS, &[], &[map]);
            }
            atlas = Some(map);
        }
    }

    let samples = settings.map_or(MsaaSamples::Off, |settings| settings.samples);
    let multisampled = samples == MsaaSamples::X4;
    let needs_depth_resolve = multisampled && (keep_depth || needs_gtao);
    let depth = graph.transient(
        "3d.depth",
        depth_descriptor(
            extent,
            samples,
            needs_depth_resolve || needs_gtao || needs_decals || needs_vfx,
        ),
    );
    graph.add_pass(PassId("3d.depth_prepass"), DEPTH, &[], &[depth]);
    if graph.has_shared_transient_consumer(Outline3d::MASK_LABEL) {
        let has_draws = !batches.outlines.is_empty();
        let replace = load
            && background.is_some_and(super::Background::is_opaque)
            && graph.has_shared_transient_producer(Outline3d::MASK_LABEL);
        if has_draws || replace {
            plan_outline(graph, depth, multisampled, has_draws, replace)?;
        }
    }
    let resolved_depth = if needs_depth_resolve {
        let resolved = graph.transient(
            "3d.view_depth",
            depth_descriptor(extent, MsaaSamples::Off, needs_gtao),
        );
        graph.add_pass(
            PassId("3d.depth_resolve"),
            DEPTH_RESOLVE,
            &[depth],
            &[resolved],
        );
        resolved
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
        let color = graph.transient(
            "3d.msaa_color",
            msaa::color_descriptor(extent, graph.format()),
        );
        if load {
            graph.add_pass(PassId("3d.msaa_seed"), MSAA_SEED, &[prior_scene], &[color]);
            (graph.next_version(color), Some(color))
        } else {
            (color, None)
        }
    } else {
        (graph.next_version(prior_scene), load.then_some(prior_scene))
    };

    let mut reads = [depth; 5];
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
    let opaque_resolves = multisampled && !transparent && !needs_decals;
    let mut scene_color = if opaque_resolves {
        graph.next_version(prior_scene)
    } else {
        opaque_color
    };
    graph.add_pass(
        PassId("3d.opaque_sky"),
        OPAQUE,
        &reads[..read_count],
        &[opaque_color, scene_color][..1 + usize::from(opaque_resolves)],
    );
    let mut mesh_color = opaque_color;
    if needs_decals {
        mesh_color = graph.next_version(opaque_color);
        let decal_resolves = multisampled && !transparent;
        scene_color = if decal_resolves {
            graph.next_version(prior_scene)
        } else {
            mesh_color
        };
        graph.add_pass(
            PassId("3d.decals"),
            DECALS,
            &[depth, opaque_color],
            &[mesh_color, scene_color][..1 + usize::from(decal_resolves)],
        );
    }
    if transparent {
        let color = graph.next_version(mesh_color);
        scene_color = if multisampled {
            graph.next_version(prior_scene)
        } else {
            color
        };
        reads[color_index] = mesh_color;
        graph.add_pass(
            PassId("3d.transparent"),
            TRANSPARENT,
            &reads[..color_index + 1],
            &[color, scene_color][..1 + usize::from(multisampled)],
        );
    }
    graph.set_scene_color(scene_color);

    if keep_depth {
        graph.set_view_depth(resolved_depth);
    }
    Ok(())
}

fn plan_outline(
    graph: &mut ViewGraph<'_>,
    depth: ResourceId,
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
    graph.add_pass(
        PassId(Outline3d::MASK_LABEL),
        if first { OUTLINE_FIRST } else { OUTLINE_NEXT },
        &[depth, loaded][..1 + usize::from(!first)],
        &[color, mask][..1 + usize::from(multisampled)],
    );
    Ok(())
}

pub(super) fn has_decals(renderer: &Gpu3dPass, batches: &super::ViewBatches) -> bool {
    batches.needs_lighting() && !renderer.decal_scene.is_empty() && !batches.opaque().is_empty()
}

pub(super) fn needs_gtao(batches: &super::ViewBatches, settings: Option<&ViewSettings>) -> bool {
    !batches.opaque().is_empty() && settings.is_some_and(|view| view.gtao.is_some())
}

const fn depth_descriptor(
    extent: Extent2d,
    samples: MsaaSamples,
    sampled: bool,
) -> PooledTextureDescriptor {
    let mut usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
    if sampled {
        usage = usage.union(wgpu::TextureUsages::TEXTURE_BINDING);
    }
    PooledTextureDescriptor {
        usage,
        sample_count: samples.count(),
        ..PooledTextureDescriptor::target(extent, DEPTH_FORMAT)
    }
}
