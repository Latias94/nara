use super::*;

impl EffectCandidate {
    pub(super) fn applies_to(&self, view: usize) -> bool {
        self.view.is_none_or(|index| index == view)
    }

    pub(super) fn resolve(
        &self,
        shared: &[SharedTransient],
    ) -> Result<Option<PlannedEffect>, WgpuRenderError> {
        self.resolve_reads(|label| shared_resource(shared, label, self.view))
    }

    pub(super) fn resolve_reads(
        &self,
        mut resolve: impl FnMut(&str) -> Option<ResourceId>,
    ) -> Result<Option<PlannedEffect>, WgpuRenderError> {
        let scratch = self.scratch.clone()?;
        let Some(mut view_reads) = self
            .labels
            .iter()
            .map(|label| resolve(label))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        if let Some(label) = self.optional_label {
            view_reads.extend(resolve(label));
        }
        Ok(Some(PlannedEffect {
            seed: self.seed,
            index: self.index,
            invocation: self.invocation,
            id: self.id,
            stage: self.stage,
            output: self.output,
            view_reads,
            scratch,
        }))
    }
}

pub(super) fn shared_resource(
    shared: &[SharedTransient],
    label: &str,
    view: Option<usize>,
) -> Option<ResourceId> {
    shared.iter().find_map(|entry| {
        (entry.label == label
            && view.map_or_else(
                || entry.scope.is_none() && !entry.writers.is_empty(),
                |view| entry.writers.contains(&view),
            ))
        .then_some(entry.resource)
    })
}

pub(super) fn resolve_post_process_invocations<'a>(
    world: &'a World,
    packet: &'a RenderFramePacket,
    extent: Extent2d,
    stage: PostProcessStage,
    pipeline: Option<ViewPipelineId>,
    scope: &'a PostProcessViewScope,
) -> impl Iterator<Item = Option<usize>> + 'a {
    use PostProcessStage::*;
    let views = packet.views();
    let per_camera = matches!(scope, PostProcessViewScope::Target)
        && (pipeline.is_some()
            || match stage {
                BeforeTransparent => true,
                AfterView => false,
                BeforeToneMapping | AfterBloom => !views.is_empty(),
                AfterToneMapping => {
                    matches!(views, [view] if Some(view.viewport) == crate::ViewportRect::from_extent(extent))
                }
            });
    let cameras = if per_camera { views.len() } else { 0 };
    scope
        .invocations(packet)
        .take_while(move |_| !per_camera)
        .chain((0..cameras).map(Some))
        .filter(move |view| match view {
            Some(index) => pipeline.is_none_or(|id| views[*index].pipeline(world) == id),
            None => stage != AfterView,
        })
}

pub(super) fn plan_effects(
    world: &World,
    frame: &RenderInput,
    extent: Extent2d,
    gpu: &GpuContext,
    passes: &RenderPassRegistry,
) -> Vec<EffectCandidate> {
    let packet = frame.packet();
    if packet.post_process_mode() != PostProcessMode::Inherit {
        return Vec::new();
    }
    let Some(format) = gpu.linear_scene_format() else {
        return Vec::new();
    };
    let output = PooledTextureDescriptor::target(extent, format);
    let mut effects = Vec::new();
    for (index, id, stage, pipeline, pass) in passes.post_processes() {
        let scope = pass.view_scope(world, packet);
        for view in resolve_post_process_invocations(world, packet, extent, stage, pipeline, &scope)
        {
            let extracted = view.map(|index| &packet.views()[index]);
            let output = if stage == PostProcessStage::BeforeTransparent
                || pass.render_domain() == Some(crate::gpu::RenderDomain::Render)
            {
                extracted
                    .and_then(|v| frame.view_plan(v.id))
                    .map_or(output, |p| {
                        PooledTextureDescriptor::target(p.resolution.render_allocation, format)
                    })
            } else {
                output
            };
            for invocation in 0..pass.invocation_count(world, extracted) {
                let scratch = pass
                    .plan_resolved_view(
                        world,
                        packet,
                        output,
                        gpu,
                        PostProcessInvocation {
                            view: extracted,
                            index: invocation,
                        },
                        extracted.and_then(|v| frame.view_plan(v.id)).as_ref(),
                    )
                    .transpose();
                if let Some(scratch) = scratch {
                    effects.push(EffectCandidate {
                        domain: pass.render_domain(),
                        seed: extracted.is_some_and(|v| {
                            if stage == PostProcessStage::BeforeTransparent
                                || pass.render_domain() == Some(crate::gpu::RenderDomain::Render)
                            {
                                frame.view_plan(v.id).is_some_and(|p| {
                                    needs_scope_seed(
                                        p.resolution.render_rect,
                                        p.resolution.render_allocation,
                                        pass.overwrites_viewport(),
                                    )
                                })
                            } else {
                                needs_scope_seed(v.viewport, extent, pass.overwrites_viewport())
                            }
                        }),
                        index,
                        invocation,
                        id,
                        stage,
                        output,
                        view,
                        labels: pass.required_view_transients().to_vec(),
                        optional_label: pass.optional_view_transient(),
                        view_demands: if scratch.is_ok() {
                            pass.view_demands()
                        } else {
                            &[]
                        },
                        history: extracted.and_then(|view| {
                            let requests = pass.history_textures(view);
                            (!requests.is_empty())
                                .then(|| history_group(packet, view.id, requests, false))
                        }),
                        scratch,
                    });
                }
            }
        }
    }
    effects.sort_by_key(|effect| effect.stage as u8);
    effects
}

impl PostChain<'_> {
    fn append(&mut self, effect: &PlannedEffect) {
        let (color, pass) = append_effect(
            self.graph,
            self.color,
            self.last.as_slice(),
            effect,
            self.view,
        );
        self.color = color;
        self.last = Some(pass);
    }

    fn effects(&mut self, effects: &[PlannedEffect], stages: &[PostProcessStage]) {
        for effect in effects
            .iter()
            .filter(|effect| stages.contains(&effect.stage))
        {
            self.append(effect);
        }
    }

    fn pass(
        &mut self,
        id: &'static str,
        step: PostProcessStep,
        extra: Option<ResourceId>,
        output: Option<ResourceId>,
        last: bool,
    ) {
        let target = output.filter(|_| last).unwrap_or_else(|| {
            self.graph.transient(
                id,
                views::color_target(self.extent, self.format, last && self.copy_output),
            )
        });
        let exposure = self.exposure.filter(|_| {
            matches!(
                step,
                PostProcessStep::Composite { .. } | PostProcessStep::Graded { .. }
            )
        });
        let reads = [
            self.color,
            extra.or(exposure).unwrap_or(self.color),
            exposure.unwrap_or(self.color),
        ];
        self.last = Some(self.graph.add_pass(
            PassId(id),
            FrameNode::PostProcess {
                step,
                view: self.view,
            },
            &reads[..1 + usize::from(extra.is_some()) + usize::from(exposure.is_some())],
            &[target],
            self.last.as_slice(),
        ));
        self.color = target;
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn camera(
        &mut self,
        settings: CameraPostProcess,
        effects: &mut [PlannedEffect],
        grading: Option<&crate::gpu::CompositeInvocation>,
        mut is_extra_pre_finish: impl FnMut(&PlannedEffect) -> bool,
        viewport_extent: Extent2d,
        (velocity, bloom_mask): (Option<ResourceId>, Option<ResourceId>),
        output: Option<ResourceId>,
    ) {
        use super::super::post_process::CameraFinish;
        use PostProcessStage::*;
        self.effects(effects, &[AfterView, BeforeToneMapping]);
        let mut bloom = settings.bloom.map(|bloom| {
            let texture = SceneComposite::declare_bloom(
                self.graph,
                self.color,
                viewport_extent,
                self.last.as_slice(),
                (bloom, self.compact_bloom),
                self.view,
                (velocity, bloom_mask),
            );
            (bloom.mode, texture)
        });
        if crate::gpu::CompositeBloom::split_before_tonemap(
            effects.iter().map(|effect| effect.stage),
        ) {
            if let Some((mode, texture)) = bloom.take() {
                self.pass(
                    "nara.bloom.composite",
                    PostProcessStep::MergeBloom(mode),
                    Some(texture),
                    None,
                    false,
                );
            }
            self.effects(effects, &[AfterBloom]);
        }
        let (mode, texture) = bloom.unzip();
        let mut after: Vec<_> = effects
            .iter_mut()
            .filter(|effect| effect.stage == AfterToneMapping)
            .collect();
        let fused = grading.is_some_and(|inv| {
            matches!(
                inv.parameters,
                crate::gpu::CompositeParameters::ColorGrading(_)
            ) && after.first().is_some_and(|e| {
                e.index == inv.effect_index
                    && e.invocation == inv.invocation_index
                    && e.id == inv.pass
                    && !e.seed
                    && e.scratch.is_empty()
                    && e.view_reads.is_empty()
            })
        });
        let remaining = if fused {
            &mut after[1..]
        } else {
            &mut after[..]
        };
        let pre_finish_len = remaining
            .iter()
            .rposition(|effect| {
                [COLOR_GRADING_PASS, FXAA_PASS].contains(&effect.id) || is_extra_pre_finish(effect)
            })
            .map_or(0, |index| index + 1);
        let finish_all = remaining.is_empty();
        let fuse_pre_finish = pre_finish_len == 0;
        let has_vignette = settings.vignette.is_some();
        let has_grain = settings.film_grain.is_some();
        let has_fade = settings.fade.is_some();
        let composite_finish = CameraFinish {
            vignette: fuse_pre_finish && has_vignette,
            film_grain: fuse_pre_finish && has_grain,
            fade: finish_all && has_fade,
        };
        self.pass(
            "nara.composite",
            if fused {
                PostProcessStep::Graded {
                    bloom: mode,
                    finish: composite_finish,
                }
            } else {
                PostProcessStep::Composite {
                    bloom: mode,
                    finish: composite_finish,
                }
            },
            texture,
            output,
            finish_all,
        );
        if finish_all {
            return;
        }
        let (pre_finish, post_finish) = remaining.split_at_mut(pre_finish_len);
        let emit_pre_custom_finish = !fuse_pre_finish && (has_vignette || has_grain);
        let mut pre = pre_finish.iter_mut().peekable();
        while let Some(effect) = pre.next() {
            if self.copy_output
                && pre.peek().is_none()
                && post_finish.is_empty()
                && !emit_pre_custom_finish
                && !has_fade
            {
                effect.output.usage |= wgpu::TextureUsages::COPY_DST;
            }
            self.append(effect);
        }
        if post_finish.is_empty() {
            if emit_pre_custom_finish || has_fade {
                let finish = CameraFinish {
                    vignette: emit_pre_custom_finish && has_vignette,
                    film_grain: emit_pre_custom_finish && has_grain,
                    fade: has_fade,
                };
                let name = match (finish.vignette, finish.film_grain, finish.fade) {
                    (true, false, false) => "nara.post.vignette",
                    (false, false, true) => "nara.post.fade",
                    _ => "nara.post.finish",
                };
                self.pass(
                    name,
                    PostProcessStep::FinishCamera(finish),
                    None,
                    output,
                    true,
                );
            }
            return;
        }
        if emit_pre_custom_finish {
            let finish = CameraFinish {
                vignette: has_vignette,
                film_grain: has_grain,
                fade: false,
            };
            let name = if finish.vignette && !finish.film_grain {
                "nara.post.vignette"
            } else {
                "nara.post.finish"
            };
            self.pass(
                name,
                PostProcessStep::FinishCamera(finish),
                None,
                output,
                false,
            );
        }
        let mut post = post_finish.iter_mut().peekable();
        while let Some(effect) = post.next() {
            if self.copy_output && post.peek().is_none() && !has_fade {
                effect.output.usage |= wgpu::TextureUsages::COPY_DST;
            }
            self.append(effect);
        }
        if has_fade {
            self.pass(
                "nara.post.fade",
                PostProcessStep::FinishCamera(CameraFinish {
                    vignette: false,
                    film_grain: false,
                    fade: true,
                }),
                None,
                output,
                true,
            );
        }
    }
}

pub(super) fn needs_scope_seed(
    viewport: crate::ViewportRect,
    extent: Extent2d,
    overwrites: bool,
) -> bool {
    !overwrites || Some(viewport) != crate::ViewportRect::from_extent(extent)
}
pub(super) fn append_effect(
    graph: &mut FrameGraph,
    color: ResourceId,
    after: &[PassIndex],
    effect: &PlannedEffect,
    view: Option<usize>,
) -> (ResourceId, PassIndex) {
    let mut next = graph.transient("post.color", effect.output);
    if view.is_some() && effect.seed {
        graph.add_pass(
            PassId("nara.post.scope_seed"),
            FrameNode::PostProcess {
                step: PostProcessStep::Copy,
                view: None,
            },
            &[color],
            &[next],
            after,
        );
        next = graph.next_version(next);
    }
    let mut reads = vec![color];
    reads.extend_from_slice(&effect.view_reads);
    let mut writes = vec![next];
    writes.extend(
        effect
            .scratch
            .iter()
            .map(|descriptor| graph.scratch("post.scratch", *descriptor)),
    );
    let pass = graph.add_pass(
        effect.id,
        FrameNode::Effect {
            index: effect.index,
            invocation: effect.invocation,
            view,
        },
        &reads,
        &writes,
        after,
    );
    (next, pass)
}
