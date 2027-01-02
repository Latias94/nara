use super::*;
use crate::gpu::GpuResult;
use crate::gpu::{
    ViewBatches, motion,
    pipeline::{DEPTH_FORMAT, OUTLINE_FORMAT},
    scene::ViewSettings,
};
use nara_render_core::gpu::{AttachmentIntent, AttachmentRole};

pub(super) fn plan_gtao(
    graph: &mut ViewGraph<'_>,
    depth: GraphTextureHandle,
    raw_extent: nara_render_core::Extent2d,
) -> GraphTextureHandle {
    let descriptor = gtao::descriptor(graph.extent());
    let raw = graph.transient(texture::GTAO_RAW, gtao::descriptor(raw_extent));
    let filtered = graph.transient(texture::GTAO, descriptor);
    graph.add_pass(PassId("3d.gtao"), GTAO, &[depth], &[raw]);
    graph.add_pass(
        PassId("3d.gtao_blur"),
        GTAO_BLUR,
        &[depth, raw],
        &[filtered],
    );
    filtered
}

// A feature without a prepass can cover mesh pixels. Compare its
// depth against the preceding mesh layer, reusing the feature's own snapshot when possible.
#[derive(Default)]
pub(super) struct SurfaceLayers {
    pub handles: Vec<GraphTextureHandle>,
    snapshot: Option<GraphTextureHandle>,
}

impl SurfaceLayers {
    pub fn before_feature(
        &mut self,
        graph: &mut ViewGraph<'_>,
        depth: GraphTextureHandle,
        snapshot: Option<GraphTextureHandle>,
    ) {
        if self.handles.is_empty() || self.snapshot.is_some() {
            return;
        }
        self.snapshot = Some(snapshot.unwrap_or_else(|| {
            let copy = graph.transient(
                texture::DEPTH_SNAPSHOT,
                depth_descriptor(graph.extent(), MsaaSamples::Off, true),
            );
            graph.add_pass(
                PassId("3d.feature_surface_depth"),
                DEPTH_COPY,
                &[depth],
                &[copy.with_key(texture::DEPTH)],
            );
            copy
        }));
    }

    pub fn finish_features(
        &mut self,
        renderer: &Gpu3dPass,
        mrt: crate::gpu::pipeline::OpaqueMrt,
        graph: &mut ViewGraph<'_>,
        depth: GraphTextureHandle,
    ) {
        if let Some(snapshot) = self.snapshot.take() {
            renderer.plan_step(Auxiliary::FeatureSurface(mrt.normal, mrt.velocity));
            let mut reads = vec![depth, snapshot];
            let mut writes = Vec::new();
            extend_surfaces(graph, &mut self.handles, &mut reads, &mut writes);
            graph.add_pass(
                PassId("3d.feature_depth_surfaces"),
                FEATURE_DEPTH_SURFACES,
                &reads,
                &writes,
            );
        }
    }
}

// Each subsequent depth-writing layer loads the preceding version of the same attachments.
pub(super) fn extend_surfaces(
    graph: &mut ViewGraph<'_>,
    surfaces: &mut [GraphTextureHandle],
    reads: &mut Vec<GraphTextureHandle>,
    writes: &mut Vec<GraphTextureHandle>,
) {
    for handle in surfaces {
        reads.push(*handle);
        *handle = graph.next_version(*handle);
        writes.push(*handle);
    }
}

pub(super) fn plan_motion(
    graph: &mut ViewGraph<'_>,
    step: ViewStepId,
    depth: Option<(GraphTextureHandle, MsaaSamples)>,
    scene_color: Option<GraphTextureHandle>,
    preserves_outside: bool,
    feature_velocity: bool,
    mut reads: Vec<GraphTextureHandle>,
) -> GpuResult {
    let descriptor = PooledTextureDescriptor::target(graph.extent(), motion::FORMAT);
    let (velocity, prior) = plan_attachment(
        graph,
        Render3dShared::VELOCITY_LABEL,
        texture::VELOCITY,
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
    reads.push(depth);
    reads.extend(scene_color);
    if samples == MsaaSamples::X4 {
        let mut msaa_descriptor =
            multisampled_color_descriptor(graph.extent(), motion::MSAA_FORMAT, samples.count());
        msaa_descriptor.usage |= wgpu::TextureUsages::TEXTURE_BINDING;
        let multisampled = graph.transient(texture::VELOCITY_SAMPLES, msaa_descriptor);
        graph.add_pass(
            PassId("3d.velocity_samples"),
            step,
            &reads,
            &[multisampled.with_key(texture::VELOCITY)],
        );
        let resolved_source = if feature_velocity {
            let next = graph.next_version(multisampled);
            graph.add_pass(
                PassId("3d.feature_velocity_samples"),
                FEATURE_VELOCITY_MSAA,
                &[depth, multisampled.with_key(texture::VELOCITY)],
                &[next.with_key(texture::VELOCITY)],
            );
            next
        } else {
            multisampled
        };
        let reads = [
            resolved_source,
            depth,
            prior.unwrap_or(depth).with_key(texture::PREVIOUS_VELOCITY),
        ];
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
            step,
            &reads,
            &[velocity],
        );
    }
    Ok(())
}

pub(super) fn plan_depth(
    renderer: &Gpu3dPass,
    graph: &mut ViewGraph<'_>,
    descriptor: PooledTextureDescriptor,
    shared: bool,
    load: bool,
    (mut reads, mut writes): (Vec<GraphTextureHandle>, Vec<GraphTextureHandle>),
) -> GpuResult<GraphTextureHandle> {
    let (depth, prior) = plan_attachment(
        graph,
        Render3dShared::DEPTH_LABEL,
        texture::DEPTH,
        descriptor,
        shared,
        load,
    )?;
    if prior.is_some() {
        renderer.plan_step(Auxiliary::DepthClear);
    }
    reads.extend(prior);
    writes.push(depth);
    graph.add_pass(
        PassId("3d.depth_prepass"),
        if prior.is_some() { DEPTH_LOAD } else { DEPTH },
        &reads,
        &writes,
    );
    graph.set_attachment_intent(
        depth,
        chains::attachment_intent(AttachmentRole::Depth, prior.is_some()),
    )?;
    Ok(depth)
}

pub(super) fn plan_depth_resolve(
    renderer: &Gpu3dPass,
    graph: &mut ViewGraph<'_>,
    depth: GraphTextureHandle,
    sampled: bool,
    shared: bool,
    load: bool,
) -> GpuResult<GraphTextureHandle> {
    renderer.plan_step(Auxiliary::DepthResolve);
    let (resolved, prior) = plan_attachment(
        graph,
        if shared {
            Render3dShared::DEPTH_LABEL
        } else {
            "3d.view_depth"
        },
        texture::DEPTH,
        depth_descriptor(graph.extent(), MsaaSamples::Off, sampled),
        shared,
        load,
    )?;
    let reads = [
        depth,
        prior
            .unwrap_or(depth)
            .with_key(GraphResourceKey::new("nara.3d", "previous_depth")),
    ];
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
    renderer: &Gpu3dPass,
    graph: &mut ViewGraph<'_>,
    depth: GraphTextureHandle,
    load: bool,
) -> GpuResult<GraphTextureHandle> {
    renderer.plan_step(Auxiliary::Normal);
    let (normals, prior) = plan_attachment(
        graph,
        Render3dShared::NORMAL_LABEL,
        texture::NORMAL,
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
    step: ViewStepId,
    depth: GraphTextureHandle,
    normals: GraphTextureHandle,
    reads: &[GraphTextureHandle],
    features: bool,
    mesh: bool,
) {
    let shaded = graph.next_version(normals);
    let mut descriptor = multisampled_color_descriptor(graph.extent(), reflectance::FORMAT, 4);
    descriptor.usage |= wgpu::TextureUsages::TEXTURE_BINDING;
    let multisampled = graph.transient(texture::NORMAL, descriptor);
    if mesh {
        graph.add_pass(PassId("3d.shading_normals"), step, reads, &[multisampled]);
    }
    let multisampled = if features {
        let mut inputs = vec![depth];
        let output = if mesh {
            inputs.push(multisampled);
            graph.next_version(multisampled)
        } else {
            multisampled
        };
        graph.add_pass(
            PassId("3d.feature_normal_samples"),
            FEATURE_NORMAL_MSAA,
            &inputs,
            &[output],
        );
        output
    } else {
        multisampled
    };
    graph.add_pass(
        PassId("3d.shading_normals_resolve"),
        SHADING_NORMALS_RESOLVE,
        &[
            depth,
            multisampled,
            normals.with_key(GraphResourceKey::new("nara.3d", "previous_normals")),
        ],
        &[shaded],
    );
}

pub(super) fn plan_reflectance(
    graph: &mut ViewGraph<'_>,
    depth: GraphTextureHandle,
    samples: MsaaSamples,
    center_depth: Option<GraphTextureHandle>,
    reads: impl Iterator<Item = GraphTextureHandle>,
) -> GpuResult {
    let labels = Render3dShared::SSR_COLORS;
    let keys = labels.map(|name| GraphResourceKey::new("nara.3d", name));
    let reads: Vec<_> = reads.collect();
    let extent = graph.extent();
    let mut targets = labels
        .into_iter()
        .zip(keys)
        .map(|(label, key)| {
            plan_attachment(
                graph,
                label,
                key,
                PooledTextureDescriptor::target(extent, reflectance::FORMAT),
                true,
                false,
            )
            .map(|(target, _)| target)
        })
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(center) = center_depth {
        targets.push(center);
        graph.add_pass(PassId("3d.reflectance"), REFLECTANCE, &reads, &targets);
    } else if samples == MsaaSamples::X4 {
        let mut descriptor = multisampled_color_descriptor(extent, reflectance::FORMAT, 4);
        descriptor.usage |= wgpu::TextureUsages::TEXTURE_BINDING;
        let multisampled = keys.map(|key| graph.transient(key, descriptor));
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
    key: GraphResourceKey,
    descriptor: PooledTextureDescriptor,
    shared: bool,
    load: bool,
) -> GpuResult<(GraphTextureHandle, Option<GraphTextureHandle>)> {
    if !shared {
        return Ok((graph.transient(key, descriptor), None));
    }
    let (prior, first) = graph.shared_transient(label, key, descriptor)?;
    if first {
        Ok((prior, None))
    } else {
        Ok((graph.next_version(prior), load.then_some(prior)))
    }
}

// Subsequent views seed a fresh 4x scratch from the shared 1x mask, then load it.
pub(super) fn outline_scratch(
    extent: Extent2d,
    first: bool,
    transient_saves_memory: bool,
) -> (PooledTextureDescriptor, AttachmentIntent) {
    let memoryless = first && transient_saves_memory;
    let desc = multisampled_color_descriptor(extent, OUTLINE_FORMAT, 4)
        .with_transient_attachment(memoryless);
    let intent = if memoryless {
        AttachmentIntent::single_clear_discard(AttachmentRole::Mask)
    } else {
        chains::attachment_intent(AttachmentRole::Mask, !first)
    };
    (desc, intent)
}

pub(super) fn plan_outline(
    renderer: &Gpu3dPass,
    graph: &mut ViewGraph<'_>,
    depth: Option<GraphTextureHandle>,
    scene_color: Option<GraphTextureHandle>,
    multisampled: bool,
    replace: bool,
) -> GpuResult {
    let extent = graph.extent();
    let (mut prior, first) = graph.shared_transient(
        Outline3d::MASK_LABEL,
        texture::OUTLINE,
        PooledTextureDescriptor::target(extent, OUTLINE_FORMAT),
    )?;
    if replace {
        renderer.plan_step(Auxiliary::OutlineClear);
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
    let (color, loaded, intent) = if multisampled {
        let (descriptor, intent) =
            outline_scratch(extent, first, renderer.view_support.transient_saves_memory);
        let scratch = graph.transient(texture::OUTLINE, descriptor);
        if first {
            (scratch, scratch, Some(intent))
        } else {
            renderer.plan_step(Auxiliary::Color(OUTLINE_FORMAT, 4, None));
            // Hardware resolve covers the attachment. Seed from the preceding mask so a
            // scissored view retains coverage recorded outside its viewport.
            graph.add_pass(
                PassId("3d.outline_msaa_seed"),
                MSAA_SEED,
                &[prior.with_key(texture::COPY_SOURCE)],
                &[scratch.with_key(texture::COPY_DESTINATION)],
            );
            (graph.next_version(scratch), scratch, Some(intent))
        }
    } else {
        (mask, prior, None)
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
        &[
            color.with_key(texture::COLOR),
            mask.with_key(texture::RESOLVE_COLOR),
        ][..1 + usize::from(multisampled)],
    );
    if let Some(intent) = intent {
        graph.set_attachment_intent(color, intent)?;
    }
    Ok(())
}

pub(super) fn plan_bloom_mask(
    _renderer: &Gpu3dPass,
    graph: &mut ViewGraph<'_>,
    depth: GraphTextureHandle,
    scene_color: Option<GraphTextureHandle>,
    multisampled: bool,
    mesh: bool,
    features: bool,
) -> GpuResult {
    const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
    let extent = graph.extent();
    let (prior, first) = graph.shared_transient(
        Render3dShared::BLOOM_MASK_LABEL,
        texture::BLOOM_MASK,
        PooledTextureDescriptor::target(extent, FORMAT),
    )?;
    let mask = if first {
        prior
    } else {
        graph.next_version(prior)
    };
    if multisampled {
        let mut descriptor = multisampled_color_descriptor(extent, FORMAT, 4);
        descriptor.usage |= wgpu::TextureUsages::TEXTURE_BINDING;
        let scratch = graph.transient(texture::BLOOM_MASK, descriptor);
        if mesh {
            let mut reads = [depth, depth];
            let mut read_count = 1;
            if let Some(scene_color) = scene_color {
                reads[read_count] = scene_color;
                read_count += 1;
            }
            graph.add_pass(
                PassId(Render3dShared::BLOOM_MASK_LABEL),
                BLOOM_MASK_FIRST,
                &reads[..read_count],
                &[scratch.with_key(texture::COLOR)],
            );
        }
        let resolved_source = if features {
            let inputs = [depth, scratch.with_key(texture::BLOOM_MASK)];
            let (input_count, output) = if mesh {
                (2, graph.next_version(scratch))
            } else {
                (1, scratch)
            };
            graph.add_pass(
                PassId("3d.feature_bloom_mask_samples"),
                FEATURE_BLOOM_MASK_MSAA,
                &inputs[..input_count],
                &[output.with_key(texture::BLOOM_MASK)],
            );
            output
        } else {
            scratch
        };
        let resolve_reads = [
            resolved_source.with_key(texture::COPY_SOURCE),
            prior.with_key(texture::COPY_DESTINATION),
        ];
        graph.add_pass(
            PassId("3d.bloom_mask_resolve"),
            if first {
                BLOOM_MASK_RESOLVE
            } else {
                BLOOM_MASK_RESOLVE_LOAD
            },
            &resolve_reads[..1 + usize::from(!first)],
            &[mask.with_key(texture::BLOOM_MASK)],
        );
    } else {
        let mut reads = [depth, prior, prior];
        let mut read_count = 1 + usize::from(!first);
        if let Some(scene_color) = scene_color {
            reads[read_count] = scene_color;
            read_count += 1;
        }
        graph.add_pass(
            PassId(Render3dShared::BLOOM_MASK_LABEL),
            if first {
                BLOOM_MASK_FIRST
            } else {
                BLOOM_MASK_NEXT
            },
            &reads[..read_count],
            &[mask.with_key(texture::COLOR)],
        );
    }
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

pub(in crate::gpu) fn needs_gtao(
    batches: &ViewBatches,
    settings: Option<&ViewSettings>,
    feature_depth: bool,
) -> bool {
    (!batches.opaque().is_empty() || feature_depth)
        && settings.is_some_and(|view| view.gtao.is_some() || view.ssil.is_some())
}
