use super::*;
use crate::gpu::{
    ViewBatches, motion,
    pipeline::{DEPTH_FORMAT, OUTLINE_FORMAT},
    scene::ViewSettings,
};

pub(super) fn plan_motion(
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

pub(super) fn plan_depth(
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

pub(super) fn plan_depth_resolve(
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

pub(super) fn plan_normals(
    graph: &mut ViewGraph<'_>,
    depth: ResourceId,
    load: bool,
) -> Result<ResourceId, WgpuRenderError> {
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
    Ok(normals)
}

pub(super) fn plan_shading_normals(
    graph: &mut ViewGraph<'_>,
    depth: ResourceId,
    normals: ResourceId,
    samples: MsaaSamples,
    mut reads: Vec<ResourceId>,
) {
    let shaded = graph.next_version(normals);
    if samples == MsaaSamples::X4 {
        let mut descriptor = msaa::color_descriptor(graph.extent(), reflectance::FORMAT);
        descriptor.usage |= wgpu::TextureUsages::TEXTURE_BINDING;
        let multisampled = graph.transient("3d.shading_normal_samples", descriptor);
        graph.add_pass(
            PassId("3d.shading_normals"),
            SHADING_NORMALS,
            &reads,
            &[multisampled],
        );
        graph.add_pass(
            PassId("3d.shading_normals_resolve"),
            SHADING_NORMALS_RESOLVE,
            &[depth, multisampled, normals],
            &[shaded],
        );
    } else {
        reads.push(normals);
        graph.add_pass(
            PassId("3d.shading_normals"),
            SHADING_NORMALS,
            &reads,
            &[shaded],
        );
    }
}

pub(super) fn plan_reflectance(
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

pub(super) fn plan_attachment(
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

pub(super) fn plan_outline(
    graph: &mut ViewGraph<'_>,
    depth: Option<ResourceId>,
    scene_color: Option<ResourceId>,
    multisampled: bool,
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
    let Some(depth) = depth else {
        return Ok(());
    };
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

pub(super) const fn depth_descriptor(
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

pub(in crate::gpu) fn has_decals(
    renderer: &Gpu3dPass,
    batches: &ViewBatches,
    after_opaque: bool,
) -> bool {
    batches.has_decal_receivers(after_opaque)
        && renderer
            .decal_scene
            .has_for_view(batches.layers, &batches.frustum)
}

pub(in crate::gpu) fn needs_gtao(
    batches: &ViewBatches,
    settings: Option<&ViewSettings>,
    feature_depth: bool,
) -> bool {
    (!batches.opaque().is_empty() || feature_depth)
        && settings.is_some_and(|view| view.gtao.is_some())
}
