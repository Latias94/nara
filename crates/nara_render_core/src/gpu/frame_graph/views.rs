use super::*;

impl GpuContext {
    /// Selects a sampled, blendable linear color attachment for scene intermediates.
    pub fn linear_scene_format(&self) -> Option<wgpu::TextureFormat> {
        select_linear_scene_format(|format| {
            crate::gpu::texture_cache::device_format_features(
                self.adapter(),
                self.device().features(),
                format,
            )
        })
    }
}

fn select_linear_scene_format(
    features: impl Fn(wgpu::TextureFormat) -> wgpu::TextureFormatFeatures,
) -> Option<wgpu::TextureFormat> {
    use wgpu::{TextureFormat, TextureFormatFeatureFlags as Flags, TextureUsages as Usage};
    [
        SceneComposite::FORMAT,
        TextureFormat::Rgba8Unorm,
        TextureFormat::Bgra8Unorm,
    ]
    .into_iter()
    .find(|&format| {
        let supported = features(format);
        supported.allowed_usages.contains(
            Usage::RENDER_ATTACHMENT | Usage::TEXTURE_BINDING | Usage::COPY_SRC | Usage::COPY_DST,
        ) && supported
            .flags
            .contains(Flags::BLENDABLE | Flags::FILTERABLE)
    })
}

#[expect(clippy::too_many_arguments)]
pub(super) fn declare_views(
    world: &World,
    frame: &RenderInput,
    gpu: &GpuContext,
    (target_format, encode_srgb): (wgpu::TextureFormat, bool),
    linear: bool,
    passes: &RenderPassRegistry,
    effects: &[EffectCandidate],
    shared_consumers: &[Vec<&'static str>],
    (target_consumers, submission): (&[&'static str], Option<&SubmissionPlan>),
) -> Result<DeclaredViews, WgpuRenderError> {
    let packet = frame.packet();
    let canvas = packet.world_canvas();
    let extent = canvas.map_or(packet.target().extent(), |canvas| canvas.extent());
    let scene_format = if linear {
        gpu.linear_scene_format()
            .ok_or(WgpuRenderError::InvalidTarget(
                "no supported linear scene attachment format",
            ))?
    } else if canvas.is_some() {
        WgpuImageOutput::FORMAT
    } else {
        target_format
    };
    let mut graph = FrameGraph::default();
    let mut shared_transients = Vec::new();
    let mut extras = ViewExtras::default();
    let mut view_keys = Vec::new();
    let mut submission_textures = Vec::new();
    let mut history = Vec::new();
    let full_clear = matches!(packet.views(), [view] if !matches!(view.load, ViewLoadOp::Load)
        && Some(view.viewport) == crate::ViewportRect::from_extent(extent));
    let mut plans = Vec::with_capacity(packet.views().len());
    for (index, view) in packet.views().iter().enumerate() {
        let mut settings = frame.camera_post_process(index);
        if scene_format != SceneComposite::FORMAT {
            settings.bloom = None;
        }
        let enabled = packet.post_process_mode() == PostProcessMode::Inherit;
        let isolated = (enabled || packet.post_process_mode() == PostProcessMode::ReconstructOnly)
            && linear
            && (!matches!(view.load, ViewLoadOp::Load)
                || view.dimension() == crate::ViewDimension::ThreeD
                || settings.is_active()
                || effects.iter().any(|effect| effect.view == Some(index)));
        let overlays: Vec<_> = passes
            .view_overlays(view.dimension())
            .filter(|(_, _, pass)| pass.is_active_for_view(world, packet, view))
            .collect();
        let copy_raster = overlays
            .iter()
            .any(|(_, _, pass)| pass.needs_target_copy_dst());
        plans.push(ViewPlan {
            settings,
            isolated,
            overlays,
            replaces_raster: !matches!(view.load, ViewLoadOp::Load)
                && Some(view.viewport) == crate::ViewportRect::from_extent(extent),
            copy_raster,
            copy_output: false,
            mutable_output: false,
        });
    }
    // A Load view inherits the last full-raster output. Propagate its usage and
    // mutability demand back to the declaration of that texture, stopping at each
    // camera replacement.
    let mut copy_scene = false;
    let mut downstream_writes_color = false;
    for plan in plans.iter_mut().rev() {
        if plan.isolated && plan.replaces_raster {
            plan.copy_output = std::mem::take(&mut copy_scene);
            plan.mutable_output = downstream_writes_color;
            downstream_writes_color = false;
        } else {
            downstream_writes_color = true;
        }
        if !plan.isolated || full_clear {
            copy_scene |= plan.copy_raster;
        }
    }
    let separate_scene = linear || canvas.is_some();
    let output = if encode_srgb {
        let copy = (!separate_scene && copy_scene)
            || passes
                .screen_overlays()
                .any(|(_, _, pass)| pass.needs_target_copy_dst());
        graph.transient(
            "presentation.color",
            color_target(packet.target().extent(), target_format, copy),
        )
    } else {
        graph.import("target.color")
    };
    // A full replacement has no D-grid base to preserve. Its scene root is the
    // camera raster itself, which must have a physical slot even before the first pass.
    let scene_extent = if full_clear {
        frame
            .view_plan(packet.views()[0].id)
            .map_or(extent, |plan| plan.resolution.render_allocation)
    } else {
        extent
    };
    let scene = if separate_scene {
        graph.transient(
            "scene.color",
            color_target(scene_extent, scene_format, copy_scene),
        )
    } else {
        output
    };
    let mut color = scene;
    let mut last = None;
    if packet.views().is_empty() || linear && !full_clear {
        color = graph.next_version(color);
        last = Some(graph.add_pass(
            PassId("nara.clear"),
            if packet.views().is_empty() {
                FrameNode::Clear(None)
            } else {
                FrameNode::ClearTransparent
            },
            &[],
            &[color],
            &[],
        ));
    }
    let mut pipeline_view_counts = HashMap::new();
    let mut has_scoped_effect = false;
    for (index, (view, plan)) in packet.views().iter().zip(plans).enumerate() {
        let ViewPlan {
            settings,
            isolated,
            replaces_raster,
            overlays,
            copy_raster,
            copy_output,
            mutable_output,
        } = plan;
        let scoped = effects.iter().filter(|effect| effect.view == Some(index));
        let previous = color;
        let viewport = view.viewport;
        if isolated && !replaces_raster && matches!(view.load, ViewLoadOp::Clear(_)) {
            color = graph.next_version(color);
            last = Some(graph.add_pass(
                PassId("nara.view.clear"),
                FrameNode::Clear(Some(index)),
                &[],
                &[color],
                last.as_slice(),
            ));
        }
        let admitted = frame
            .view_plan(view.id)
            .ok_or(WgpuRenderError::InvalidTarget("invalid view plan"))?;
        if admitted
            .transaction
            .is_some_and(|t| t.view().epoch != gpu.epoch())
        {
            return Err(WgpuRenderError::InvalidTarget("stale view transaction"));
        }
        let reconstruct = admitted.reconstruction != super::super::ReconstructionMode::Identity;
        if reconstruct && !isolated {
            return Err(WgpuRenderError::InvalidTarget(
                "reconstruction needs an isolated camera",
            ));
        }
        let raster = if reconstruct && !full_clear {
            graph.transient(
                "reconstruct.source",
                color_target(
                    admitted.resolution.render_allocation,
                    scene_format,
                    copy_raster,
                ),
            )
        } else if isolated && !full_clear {
            let preserve_copy = copy_raster
                || (packet.post_process_mode() == PostProcessMode::ReconstructOnly
                    && replaces_raster
                    && copy_output);
            graph.transient(
                "post.camera",
                color_target(extent, scene_format, preserve_copy),
            )
        } else {
            color
        };
        let seed = isolated && !full_clear && !matches!(view.load, ViewLoadOp::Clear(_));
        if seed {
            last = Some(graph.seed_camera_layer(raster, last.as_slice()));
        }
        // Views with camera-local processing rejoin the scene as layers. A shared Load
        // view draws against the previous color so its blend modes use that destination.
        let view_graph = declare_one_view(
            &mut graph,
            &mut shared_transients,
            &mut view_keys,
            &mut pipeline_view_counts,
            ViewDescription {
                extras: &mut extras,
                plan: admitted,
                world,
                packet,
                gpu,
                extent: admitted.resolution.render_allocation,
                scene_format,
                passes,
                overlays,
                index,
                view,
                shared_consumers: &shared_consumers[index],
                target_consumers,
                effects,
                history: &mut history,
                submission,
                submission_textures: &mut submission_textures,
                isolated,
                copy_reconstruct_output: packet.post_process_mode()
                    == PostProcessMode::ReconstructOnly
                    && replaces_raster
                    && copy_output,
                color: raster,
                last,
            },
        )?;
        let (view_color, view_last) =
            if isolated && packet.post_process_mode() == PostProcessMode::Inherit {
                let mut chain = PostChain {
                    exposure: extras
                        .exposures
                        .iter()
                        .find(|(v, _)| *v == index)
                        .map(|(_, t)| t.texture.resource),
                    compact_bloom: frame.compact_bloom.contains(&index),
                    graph: &mut graph,
                    extent,
                    format: scene_format,
                    view: Some(index),
                    copy_output,
                    color: view_graph.0,
                    last: view_graph.1,
                };
                let planned = scoped
                    .filter(|effect| {
                        effect.stage != PostProcessStage::BeforeTransparent
                            && !(effect.stage == PostProcessStage::AfterView
                                && effect.domain == Some(crate::gpu::RenderDomain::Render))
                    })
                    .map(|effect| {
                        let planned = effect.resolve(&shared_transients)?;
                        if planned.is_some() {
                            history.extend(effect.history.clone());
                        }
                        Ok::<_, WgpuRenderError>(planned)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let mut planned: Vec<_> = planned.into_iter().flatten().collect();
                has_scoped_effect |= !planned.is_empty();
                if settings.bloom.is_some() && view.dimension() == crate::ViewDimension::ThreeD {
                    history.push(history_group(
                        packet,
                        view.id,
                        [crate::gpu::post_process::bloom::history_texture(
                            viewport.extent(),
                        )],
                        false,
                    ));
                }
                let direct_output = (canvas.is_none_or(|canvas| {
                    canvas.canvas().sampling() == crate::DisplaySampling::Nearest
                }) && replaces_raster
                    && packet.views().len() == 1)
                    .then_some(output);
                chain.camera(
                    settings,
                    &mut planned,
                    frame.grading.get(&index),
                    |effect| {
                        passes.post_processes().nth(effect.index).is_some_and(
                            |(_, _, _, _, pass)| {
                                matches!(
                                    pass.composite_parameters(
                                        world,
                                        packet,
                                        PostProcessInvocation {
                                            view: Some(view),
                                            index: effect.invocation,
                                        },
                                    ),
                                    Some(crate::gpu::CompositeParameters::ColorGrading(_))
                                )
                            },
                        )
                    },
                    viewport.extent(),
                    (
                        shared_resource(&shared_transients, VELOCITY_LABEL, Some(index)),
                        shared_resource(&shared_transients, BLOOM_MASK_LABEL, Some(index)),
                    ),
                    direct_output,
                );
                (chain.color, chain.last)
            } else {
                view_graph
            };
        (color, last) = if isolated && !replaces_raster {
            let base = if matches!(view.load, ViewLoadOp::Clear(_)) {
                color
            } else {
                previous
            };
            let merged = graph.next_version(base);
            let merge = graph.add_pass(
                PassId("nara.post.camera_composite"),
                FrameNode::PostProcess {
                    step: PostProcessStep::MergeView {
                        blend: matches!(view.load, ViewLoadOp::Load),
                    },
                    view: Some(index),
                },
                &[view_color, base],
                &[merged],
                view_last.as_slice(),
            );
            (merged, Some(merge))
        } else if graph.is_write_once(view_color) && mutable_output {
            // ReconstructOnly can end directly on a WriteOnce history texture. Copy into a
            // fresh mutable transient before downstream views version and write `color`.
            let mutable = graph.transient(
                "reconstruct.color",
                color_target(extent, scene_format, copy_output),
            );
            let copy = graph.add_pass(
                PassId("nara.reconstruct.copy"),
                FrameNode::PostProcess {
                    step: PostProcessStep::Copy,
                    view: None,
                },
                &[view_color],
                &[mutable],
                view_last.as_slice(),
            );
            (mutable, Some(copy))
        } else {
            (view_color, view_last)
        };
    }
    Ok(DeclaredViews {
        graph,
        extras,
        shared_transients,
        view_keys,
        submission_textures,
        scene,
        output,
        color,
        last,
        has_scoped_effect,
        history,
    })
}

pub(super) fn color_target(
    extent: Extent2d,
    format: wgpu::TextureFormat,
    copy: bool,
) -> PooledTextureDescriptor {
    let mut desc = PooledTextureDescriptor::target(extent, format);
    if copy {
        desc.usage |= wgpu::TextureUsages::COPY_DST;
    }
    desc
}

type ViewOverlay<'a> = (usize, PassId, &'a dyn crate::gpu::RenderPass);

struct ViewPlan<'a> {
    settings: CameraPostProcess,
    isolated: bool,
    replaces_raster: bool,
    overlays: Vec<ViewOverlay<'a>>,
    copy_raster: bool,
    copy_output: bool,
    mutable_output: bool,
}

struct ViewDescription<'a> {
    extras: &'a mut ViewExtras,
    plan: super::super::ResolvedViewPlan,
    overlays: Vec<ViewOverlay<'a>>,
    world: &'a World,
    packet: &'a RenderFramePacket,
    gpu: &'a GpuContext,
    extent: Extent2d,
    scene_format: wgpu::TextureFormat,
    passes: &'a RenderPassRegistry,
    index: usize,
    view: &'a crate::ExtractedView,
    shared_consumers: &'a [&'static str],
    target_consumers: &'a [&'static str],
    effects: &'a [EffectCandidate],
    history: &'a mut Vec<HistoryGroup>,
    submission: Option<&'a SubmissionPlan>,
    submission_textures: &'a mut Vec<(GraphResourceKey, ResourceId)>,
    isolated: bool,
    copy_reconstruct_output: bool,
    color: ResourceId,
    last: Option<PassIndex>,
}

fn declare_one_view(
    graph: &mut FrameGraph,
    shared_transients: &mut Vec<SharedTransient>,
    view_keys: &mut Vec<GraphResourceKey>,
    pipeline_view_counts: &mut HashMap<ViewPipelineId, usize>,
    description: ViewDescription<'_>,
) -> Result<(ResourceId, Option<PassIndex>), WgpuRenderError> {
    let ViewDescription {
        extras,
        plan,
        world,
        packet,
        gpu,
        extent,
        scene_format,
        passes,
        overlays,
        index,
        view,
        shared_consumers,
        target_consumers,
        effects,
        history,
        submission,
        submission_textures,
        isolated,
        copy_reconstruct_output,
        color,
        last,
    } = description;
    let pipeline = view.pipeline(world);
    let pipeline_view_index = pipeline_view_counts.entry(pipeline).or_insert(0);
    let mut view_graph = ViewGraph {
        extras,
        plan,
        reactive: None,
        pending_mask: None,
        reconstruction: None,
        graph,
        shared_transients,
        shared_consumers,
        target_consumers,
        effects,
        history,
        submission,
        submission_textures,
        packet,
        isolated,
        copy_reconstruct_output,
        scene: color,
        device: gpu.device(),
        extent,
        format: scene_format,
        view: index,
        pipeline,
        pipeline_view_index: *pipeline_view_index,
        keys: view_keys,
        invalid_bindings: false,
        color,
        replaced_scene: false,
        depth: None,
        last,
        has_overlays: !overlays.is_empty(),
        final_color_reads: Vec::new(),
    };
    *pipeline_view_index += 1;
    if let Some(pass) = passes.view_renderer(pipeline) {
        pass.plan(&mut view_graph, view)?;
    } else if pipeline != ViewPipelineId::for_dimension(view.dimension()) {
        return Err(WgpuRenderError::InvalidTarget(
            "camera selected an unregistered view pipeline",
        ));
    } else if matches!(
        view.load,
        ViewLoadOp::Clear(_) | ViewLoadOp::ClearViewport(_)
    ) {
        view_graph.clear(matches!(view.load, ViewLoadOp::ClearViewport(_)));
    }
    if view_graph.replaced_scene {
        return Err(WgpuRenderError::InvalidTarget(
            "view pass replaced scene color with an unrelated resource",
        ));
    }
    for (overlay, id, pass) in overlays {
        let mut scratch = pass.scratch_textures(gpu, world, packet, extent, scene_format);
        if pass.writes_reactive_mask(&plan) && pass.reactive_alpha_layer() {
            scratch.insert(0, color_target(extent, scene_format, false));
        }
        view_graph.overlay(overlay, id, &scratch, pass.writes_reactive_mask(&plan))?;
    }
    for (id, step) in std::mem::take(&mut view_graph.final_color_reads) {
        view_graph.add_pass(id, step, &[view_graph.scene_color()], &[]);
    }
    for candidate in effects.iter().filter(|e| {
        e.view == Some(index)
            && e.stage == PostProcessStage::AfterView
            && e.domain == Some(crate::gpu::RenderDomain::Render)
    }) {
        if let Some(effect) = candidate.resolve(view_graph.shared_transients)? {
            view_graph.history.extend(candidate.history.clone());
            let (color, last) = append_effect(
                view_graph.graph,
                view_graph.color,
                view_graph.last.as_slice(),
                &effect,
                Some(index),
            );
            view_graph.color = color;
            view_graph.last = Some(last);
        }
    }
    if let Some(pass) = passes.view_renderer(pipeline) {
        pass.finalize_view(&mut view_graph, view)?;
    }
    view_graph.finish_reconstruction(passes)?;
    if view_graph.invalid_bindings || view_graph.pending_mask.is_some() {
        return Err(WgpuRenderError::InvalidTarget(
            "duplicate texture key in a view pass",
        ));
    }
    Ok((view_graph.color, view_graph.last))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_scene_requires_a_sampled_copyable_blend_target() {
        use wgpu::{
            TextureFormat as Format, TextureFormatFeatureFlags as Flags, TextureUsages as Usage,
        };
        let supported = wgpu::TextureFormatFeatures {
            allowed_usages: Usage::RENDER_ATTACHMENT
                | Usage::TEXTURE_BINDING
                | Usage::COPY_SRC
                | Usage::COPY_DST,
            flags: Flags::BLENDABLE | Flags::FILTERABLE,
        };
        assert_eq!(
            select_linear_scene_format(|_| supported),
            Some(Format::Rgba16Float)
        );
        for missing in [
            Usage::RENDER_ATTACHMENT,
            Usage::TEXTURE_BINDING,
            Usage::COPY_SRC,
            Usage::COPY_DST,
        ] {
            assert_eq!(
                select_linear_scene_format(|format| {
                    if format == Format::Rgba16Float {
                        wgpu::TextureFormatFeatures {
                            allowed_usages: supported.allowed_usages - missing,
                            ..supported
                        }
                    } else {
                        supported
                    }
                }),
                Some(Format::Rgba8Unorm)
            );
        }
        assert_eq!(
            select_linear_scene_format(|_| wgpu::TextureFormatFeatures {
                flags: Flags::FILTERABLE,
                ..supported
            }),
            None
        );
    }
}
