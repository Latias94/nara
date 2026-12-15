use crate::gpu::GpuAllocationId;
use std::{collections::HashMap, sync::Arc};

use nara_ecs::World;

use crate::{
    Extent2d, PostProcessMode, RenderFramePacket, ViewLoadOp, ViewPipelineId,
    graph::{CompiledPass, CompiledRenderGraph, PassId, PassIndex, RenderGraph, ResourceId},
};

use super::{
    GpuContext, PersistentTextureKey, PooledTextureDescriptor, PostProcessInvocation,
    PostProcessStage, RenderInput, RenderPassRegistry, RenderTargetView, SubmissionFieldTexture,
    TextureLease, WgpuImageOutput, WgpuRenderError,
    pass::HistoryGroup,
    post_process::{
        COLOR_GRADING_PASS, CameraPostProcess, FXAA_PASS, PostProcessStep, SceneComposite,
        VELOCITY_LABEL,
    },
    submission::{SubmissionBindings, SubmissionPlan},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameNode {
    Clear(Option<usize>),
    ClearTransparent,
    View {
        view: usize,
        pipeline: ViewPipelineId,
        step: ViewStepId,
        keys_start: usize,
        scene: ResourceId,
    },
    ViewOverlay {
        view: usize,
        overlay: usize,
        depth: bool,
    },
    PostProcess {
        step: PostProcessStep,
        view: Option<usize>,
    },
    Effect {
        index: usize,
        invocation: usize,
        view: Option<usize>,
    },
    BlitScene,
    Overlay(usize),
}

#[derive(PartialEq, Eq)]
pub(super) struct FrameDeclaration {
    graph: RenderGraph<PooledTextureDescriptor, FrameNode>,
    scene: ResourceId,
    output: ResourceId,
    shared_transients: Vec<SharedTransient>,
    view_keys: Vec<GraphResourceKey>,
    submission_textures: Vec<(GraphResourceKey, ResourceId)>,
    pub(super) history: Vec<HistoryGroup>,
}

pub(super) struct FramePlan {
    pub declaration: FrameDeclaration,
    pub graph: CompiledRenderGraph<PooledTextureDescriptor, FrameNode>,
    pub pass_ids: Arc<[PassId]>,
    pub shared_outputs: Arc<[&'static str]>,
}

/// Immutable per-destination demand shared by dependency ordering and graph declaration.
pub(super) struct FrameRequirements {
    candidates: Vec<EffectCandidate>,
    target_consumers: Vec<&'static str>,
    pub shared_consumers: Vec<Vec<&'static str>>,
}
impl FrameRequirements {
    pub fn inspect(
        world: &World,
        frame: &RenderInput,
        gpu: &GpuContext,
        passes: &RenderPassRegistry,
    ) -> Self {
        let packet = frame.packet();
        let extent = packet
            .world_canvas()
            .map_or(packet.target().extent(), |canvas| canvas.extent());
        let candidates = plan_effects(world, packet, extent, gpu, passes);
        let target_consumers: Vec<_> = candidates
            .iter()
            .filter(|effect| effect.view.is_none())
            .flat_map(|effect| effect.labels.iter().copied())
            .collect();
        let shared_consumers: Vec<Vec<_>> = (0..packet.views().len())
            .map(|view| {
                let mut labels: Vec<_> = candidates
                    .iter()
                    .filter(|effect| effect.applies_to(view))
                    .flat_map(|effect| effect.labels.iter().chain(effect.view_demands).copied())
                    .collect();
                if frame.camera_post_process(view).bloom.is_some() {
                    labels.push(VELOCITY_LABEL);
                }
                labels.sort_unstable();
                labels.dedup();
                labels
            })
            .collect();
        Self {
            candidates,
            target_consumers,
            shared_consumers,
        }
    }
}
impl FrameDeclaration {
    pub fn new(
        world: &World,
        frame: &RenderInput,
        gpu: &GpuContext,
        target_format: wgpu::TextureFormat,
        passes: &mut RenderPassRegistry,
        submission: Option<&SubmissionPlan>,
        requirements: FrameRequirements,
    ) -> Result<Self, WgpuRenderError> {
        let packet = frame.packet();
        let target_extent = packet.target().extent();
        let canvas = packet.world_canvas();

        let FrameRequirements {
            candidates,
            target_consumers,
            shared_consumers,
        } = requirements;
        let needs_hdr = passes.extract_views(world, packet, &shared_consumers);
        let enabled = packet.post_process_mode() == PostProcessMode::Inherit;
        let wants_composite = frame.has_camera_post_process()
            || enabled
                && (needs_hdr
                    || packet
                        .views()
                        .iter()
                        .any(|view| view.dimension() == crate::ViewDimension::ThreeD));
        let declare = |linear, candidates: &[EffectCandidate]| {
            declare_views(
                world,
                frame,
                gpu.device(),
                target_format,
                linear,
                passes,
                candidates,
                &shared_consumers,
                (&target_consumers, submission),
            )
        };
        let mut views = declare(
            needs_hdr || wants_composite || !candidates.is_empty(),
            &candidates,
        )?;
        let target_effects = candidates
            .iter()
            .filter(|effect| effect.view.is_none())
            .map(|effect| effect.resolve(&views.shared_transients))
            .collect::<Result<Vec<_>, _>>()?;
        let has_effects = wants_composite
            || views.has_scoped_effect
            || target_effects.iter().any(Option::is_some);
        if !needs_hdr && !has_effects && !candidates.is_empty() {
            views = declare(false, &[])?;
        }
        let DeclaredViews {
            mut graph,
            shared_transients,
            view_keys,
            submission_textures,
            history,
            scene,
            output,
            mut color,
            mut last,
            ..
        } = views;
        if has_effects && color != output {
            for effect in target_effects.iter().flatten() {
                let (result, pass) =
                    append_effect(&mut graph, color, last.as_slice(), effect, None);
                color = result;
                last = Some(pass);
            }
            last = Some(graph.add_pass(
                PassId("nara.post.output"),
                FrameNode::PostProcess {
                    step: PostProcessStep::Output,
                    view: None,
                },
                &[color],
                &[output],
                last.as_slice(),
            ));
            color = output;
        } else if !has_effects && (canvas.is_some() || needs_hdr) {
            last = Some(graph.add_pass(
                if canvas.is_some() {
                    PassId("nara.canvas")
                } else {
                    PassId("nara.scene_output")
                },
                FrameNode::BlitScene,
                &[color],
                &[output],
                last.as_slice(),
            ));
            color = output;
        }

        for (index, id, pass) in passes.screen_overlays() {
            let next = graph.next_version(color);
            let mut writes = vec![next];
            append_overlay_scratch(
                &mut graph,
                &mut writes,
                &pass.scratch_textures(world, packet, target_extent, target_format),
            );
            last = Some(graph.add_pass(
                id,
                FrameNode::Overlay(index),
                &[color],
                &writes,
                last.as_slice(),
            ));
            color = next;
        }
        Ok(Self {
            graph,
            scene,
            output,
            shared_transients,
            view_keys,
            submission_textures,
            history,
        })
    }

    pub fn compile(self) -> Result<FramePlan, WgpuRenderError> {
        let graph = self
            .graph
            .compile_with_reuse(PooledTextureDescriptor::can_alias)?;
        Ok(FramePlan {
            shared_outputs: self
                .shared_transients
                .iter()
                .filter(|shared| !shared.writers.is_empty())
                .map(|shared| shared.label)
                .collect(),
            declaration: self,
            pass_ids: graph.passes().iter().map(|pass| pass.id).collect(),
            graph,
        })
    }
}

struct DeclaredViews {
    graph: RenderGraph<PooledTextureDescriptor, FrameNode>,
    shared_transients: Vec<SharedTransient>,
    view_keys: Vec<GraphResourceKey>,
    submission_textures: Vec<(GraphResourceKey, ResourceId)>,
    scene: ResourceId,
    output: ResourceId,
    color: ResourceId,
    last: Option<PassIndex>,
    history: Vec<HistoryGroup>,
    has_scoped_effect: bool,
}

#[expect(clippy::too_many_arguments)]
fn declare_views(
    world: &World,
    frame: &RenderInput,
    device: &wgpu::Device,
    target_format: wgpu::TextureFormat,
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
        SceneComposite::FORMAT
    } else if canvas.is_some() {
        WgpuImageOutput::FORMAT
    } else {
        target_format
    };
    let mut graph = RenderGraph::new();
    let mut shared_transients = Vec::new();
    let mut view_keys = Vec::new();
    let mut submission_textures = Vec::new();
    let mut history = Vec::new();
    let output = graph.import("target.color");
    let scene = if linear || canvas.is_some() {
        graph.transient(
            "scene.color",
            PooledTextureDescriptor::target(extent, scene_format),
        )
    } else {
        output
    };
    let mut color = scene;
    let mut last = None;
    let full_clear = matches!(packet.views(), [view] if !matches!(view.load, ViewLoadOp::Load)
        && Some(view.viewport) == crate::ViewportRect::from_extent(extent));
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
    for (index, view) in packet.views().iter().enumerate() {
        let settings = frame.camera_post_process(index);
        let scoped = effects.iter().filter(|effect| effect.view == Some(index));
        let enabled = packet.post_process_mode() == PostProcessMode::Inherit;
        let isolated = enabled && linear;
        let previous = color;
        let viewport = view.viewport;
        let replaces_raster = !matches!(view.load, ViewLoadOp::Load)
            && Some(viewport) == crate::ViewportRect::from_extent(extent);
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
        let raster = if isolated && !full_clear {
            graph.transient(
                "post.camera",
                PooledTextureDescriptor::target(extent, scene_format),
            )
        } else {
            color
        };
        let seed = isolated && !full_clear && !matches!(view.load, ViewLoadOp::Clear(_));
        if seed {
            last = Some(graph.add_pass(
                PassId("nara.view.layer_clear"),
                FrameNode::ClearTransparent,
                &[],
                &[raster],
                last.as_slice(),
            ));
        }
        // Plan against an independent layer. Load still means source-over when the layer
        // rejoins the display raster, including when camera viewports overlap.
        let view_graph = declare_one_view(
            &mut graph,
            &mut shared_transients,
            &mut view_keys,
            &mut pipeline_view_counts,
            ViewDescription {
                world,
                packet,
                device,
                extent,
                scene_format,
                passes,
                index,
                view,
                shared_consumers: &shared_consumers[index],
                target_consumers,
                effects,
                history: &mut history,
                submission,
                submission_textures: &mut submission_textures,
                isolated,
                color: raster,
                last,
            },
        )?;
        if isolated {
            let mut chain = PostChain {
                graph: &mut graph,
                extent,
                view: Some(index),
                color: view_graph.0,
                last: view_graph.1,
            };
            let planned = scoped
                .filter(|effect| effect.stage != PostProcessStage::BeforeTransparent)
                .map(|effect| {
                    let planned = effect.resolve(&shared_transients)?;
                    if planned.is_some() {
                        history.extend(effect.history.clone());
                    }
                    Ok::<_, WgpuRenderError>(planned)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let planned: Vec<_> = planned.into_iter().flatten().collect();
            has_scoped_effect |= !planned.is_empty();
            if settings.bloom.is_some() && view.dimension() == crate::ViewDimension::ThreeD {
                history.push(history_group(
                    packet,
                    view.id,
                    [super::post_process::bloom::history_texture(
                        viewport.extent(),
                    )],
                    false,
                ));
            }
            let direct_output = (replaces_raster && packet.views().len() == 1).then_some(output);
            chain.camera(
                settings,
                &planned,
                viewport.extent(),
                shared_resource(&shared_transients, VELOCITY_LABEL, Some(index)),
                direct_output,
            );
            (color, last) = if replaces_raster {
                (chain.color, chain.last)
            } else {
                let base = if matches!(view.load, ViewLoadOp::Clear(_)) {
                    color
                } else {
                    previous
                };
                let merged = chain.graph.next_version(base);
                let merge = chain.graph.add_pass(
                    PassId("nara.post.camera_composite"),
                    FrameNode::PostProcess {
                        step: PostProcessStep::MergeView {
                            blend: matches!(view.load, ViewLoadOp::Load),
                        },
                        view: Some(index),
                    },
                    &[chain.color, base],
                    &[merged],
                    chain.last.as_slice(),
                );
                (merged, Some(merge))
            };
        } else {
            (color, last) = view_graph;
        }
    }
    Ok(DeclaredViews {
        graph,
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

struct ViewDescription<'a> {
    world: &'a World,
    packet: &'a RenderFramePacket,
    device: &'a wgpu::Device,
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
    color: ResourceId,
    last: Option<PassIndex>,
}

fn declare_one_view(
    graph: &mut RenderGraph<PooledTextureDescriptor, FrameNode>,
    shared_transients: &mut Vec<SharedTransient>,
    view_keys: &mut Vec<GraphResourceKey>,
    pipeline_view_counts: &mut HashMap<ViewPipelineId, usize>,
    description: ViewDescription<'_>,
) -> Result<(ResourceId, Option<PassIndex>), WgpuRenderError> {
    let ViewDescription {
        world,
        packet,
        device,
        extent,
        scene_format,
        passes,
        index,
        view,
        shared_consumers,
        target_consumers,
        effects,
        history,
        submission,
        submission_textures,
        isolated,
        color,
        last,
    } = description;
    let pipeline = view.pipeline(world);
    let pipeline_view_index = pipeline_view_counts.entry(pipeline).or_insert(0);
    let mut view_graph = ViewGraph {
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
        scene: color,
        device,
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
        has_overlays: passes.view_overlays(view.dimension()).next().is_some(),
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
    for (overlay, id, pass) in passes.view_overlays(view.dimension()) {
        let scratch = pass.scratch_textures(world, packet, extent, scene_format);
        view_graph.overlay(overlay, id, &scratch);
    }
    for (id, step) in std::mem::take(&mut view_graph.final_color_reads) {
        view_graph.add_pass(id, step, &[view_graph.scene_color()], &[]);
    }
    if view_graph.invalid_bindings {
        return Err(WgpuRenderError::InvalidTarget(
            "duplicate texture key in a view pass",
        ));
    }
    Ok((view_graph.color, view_graph.last))
}

struct PlannedEffect {
    seed: bool,
    index: usize,
    invocation: usize,
    id: PassId,
    stage: PostProcessStage,
    output: PooledTextureDescriptor,
    view_reads: Vec<ResourceId>,
    scratch: Vec<PooledTextureDescriptor>,
}

pub(super) struct EffectCandidate {
    seed: bool,
    index: usize,
    invocation: usize,
    id: PassId,
    stage: PostProcessStage,
    output: PooledTextureDescriptor,
    pub(super) view: Option<usize>,
    pub(super) labels: Vec<&'static str>,
    view_demands: &'static [&'static str],
    history: Option<HistoryGroup>,
    scratch: Result<Vec<PooledTextureDescriptor>, WgpuRenderError>,
}

impl EffectCandidate {
    fn applies_to(&self, view: usize) -> bool {
        self.view.is_none_or(|index| index == view)
    }

    fn resolve(
        &self,
        shared: &[SharedTransient],
    ) -> Result<Option<PlannedEffect>, WgpuRenderError> {
        self.resolve_reads(|label| shared_resource(shared, label, self.view))
    }

    fn resolve_reads(
        &self,
        mut resolve: impl FnMut(&str) -> Option<ResourceId>,
    ) -> Result<Option<PlannedEffect>, WgpuRenderError> {
        let scratch = self.scratch.clone()?;
        let Some(view_reads) = self.labels.iter().map(|label| resolve(label)).collect() else {
            return Ok(None);
        };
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

fn shared_resource(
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

fn plan_effects(
    world: &World,
    packet: &RenderFramePacket,
    extent: Extent2d,
    gpu: &GpuContext,
    passes: &RenderPassRegistry,
) -> Vec<EffectCandidate> {
    if packet.post_process_mode() != PostProcessMode::Inherit {
        return Vec::new();
    }
    let sole_view = matches!(packet.views(), [view] if Some(view.viewport) == crate::ViewportRect::from_extent(extent));
    let output = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
    let mut effects = Vec::new();
    for (index, id, stage, pipeline, pass) in passes.post_processes() {
        let scope = pass.view_scope(world, packet);
        let per_camera = pipeline.is_some() && scope == super::PostProcessViewScope::Target
            || stage != PostProcessStage::AfterView
                && matches!(scope, super::PostProcessViewScope::Target)
                && (sole_view
                    || matches!(
                        stage,
                        PostProcessStage::BeforeToneMapping | PostProcessStage::AfterBloom
                    ) && !packet.views().is_empty());
        let invocations = scope
            .invocations(packet)
            .filter(|_| !per_camera)
            .chain((0..packet.views().len()).filter(|_| per_camera).map(Some));
        for view in invocations {
            if matches!(
                stage,
                PostProcessStage::AfterView | PostProcessStage::BeforeTransparent
            ) && view.is_none()
            {
                continue;
            }
            if let Some(pipeline) = pipeline
                && !view.is_some_and(|view| packet.views()[view].pipeline(world) == pipeline)
            {
                continue;
            }
            let extracted = view.map(|index| &packet.views()[index]);
            for invocation in 0..pass.invocation_count(world, extracted) {
                let scratch = pass
                    .plan_view_with_gpu(
                        world,
                        packet,
                        output,
                        gpu,
                        PostProcessInvocation {
                            view: extracted,
                            index: invocation,
                        },
                    )
                    .transpose();
                if let Some(scratch) = scratch {
                    effects.push(EffectCandidate {
                        seed: extracted.is_some_and(|v| {
                            needs_scope_seed(v.viewport, extent, pass.overwrites_viewport())
                        }),
                        index,
                        invocation,
                        id,
                        stage,
                        output,
                        view,
                        labels: pass.required_view_transients().to_vec(),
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

struct PostChain<'a> {
    graph: &'a mut RenderGraph<PooledTextureDescriptor, FrameNode>,
    extent: Extent2d,
    view: Option<usize>,
    color: ResourceId,
    last: Option<PassIndex>,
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
    ) {
        let target = output.unwrap_or_else(|| {
            self.graph.transient(
                id,
                PooledTextureDescriptor::target(self.extent, SceneComposite::FORMAT),
            )
        });
        let reads = [self.color, extra.unwrap_or(self.color)];
        self.last = Some(self.graph.add_pass(
            PassId(id),
            FrameNode::PostProcess {
                step,
                view: self.view,
            },
            &reads[..1 + usize::from(extra.is_some())],
            &[target],
            self.last.as_slice(),
        ));
        self.color = target;
    }

    fn camera(
        &mut self,
        settings: CameraPostProcess,
        effects: &[PlannedEffect],
        viewport_extent: Extent2d,
        velocity: Option<ResourceId>,
        output: Option<ResourceId>,
    ) {
        use PostProcessStage::*;
        self.effects(effects, &[AfterView, BeforeToneMapping]);
        let mut bloom = settings.bloom.map(|bloom| {
            let texture = SceneComposite::declare_bloom(
                self.graph,
                self.color,
                viewport_extent,
                self.last.as_slice(),
                bloom,
                self.view,
                velocity,
            );
            (bloom.mode, texture)
        });
        if effects.iter().any(|effect| effect.stage == AfterBloom) {
            if let Some((mode, texture)) = bloom.take() {
                self.pass(
                    "nara.bloom.composite",
                    PostProcessStep::MergeBloom(mode),
                    Some(texture),
                    None,
                );
            }
            self.effects(effects, &[AfterBloom]);
        }
        let (mode, texture) = bloom.unzip();
        let mut after = effects
            .iter()
            .filter(|effect| effect.stage == AfterToneMapping)
            .peekable();
        let finish = after.peek().is_none();
        self.pass(
            "nara.composite",
            PostProcessStep::Composite {
                bloom: mode,
                finish,
            },
            texture,
            output.filter(|_| finish),
        );
        if finish {
            return;
        }
        while after
            .peek()
            .is_some_and(|effect| [COLOR_GRADING_PASS, FXAA_PASS].contains(&effect.id))
        {
            self.append(after.next().unwrap());
        }
        if settings.vignette.is_some() {
            let direct = after.peek().is_none() && settings.fade.is_none();
            self.pass(
                "nara.post.vignette",
                PostProcessStep::Vignette,
                None,
                output.filter(|_| direct),
            );
        }
        for effect in after {
            self.append(effect);
        }
        if settings.fade.is_some() {
            self.pass("nara.post.fade", PostProcessStep::Fade, None, output);
        }
    }
}

fn needs_scope_seed(viewport: crate::ViewportRect, extent: Extent2d, overwrites: bool) -> bool {
    !overwrites || Some(viewport) != crate::ViewportRect::from_extent(extent)
}
fn append_effect(
    graph: &mut RenderGraph<PooledTextureDescriptor, FrameNode>,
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
            .map(|descriptor| graph.transient("post.scratch", descriptor.normalized())),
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

#[derive(PartialEq, Eq)]
struct SharedTransient {
    label: &'static str,
    descriptor: PooledTextureDescriptor,
    resource: ResourceId,
    writers: Vec<usize>,
    scope: Option<usize>,
}

/// A step within a view pipeline. Independent pipelines can reuse step names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ViewStepId(&'static str);

impl ViewStepId {
    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }
}

/// A name for a texture binding within a graph pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GraphResourceKey {
    pub domain: &'static str,
    pub name: &'static str,
    index: usize,
    scope: Option<std::num::NonZeroU64>,
}

impl GraphResourceKey {
    pub const SCENE_COLOR: Self = Self::new("nara.view", "scene_color");

    pub const fn new(domain: &'static str, name: &'static str) -> Self {
        Self {
            domain,
            name,
            index: 0,
            scope: None,
        }
    }

    /// Partitions a submission texture by the stable identity of its source set.
    pub const fn scoped(self, identity: std::num::NonZeroU64) -> Self {
        Self {
            scope: Some(identity),
            ..self
        }
    }
    pub(super) fn is_scoped(self) -> bool {
        self.scope.is_some()
    }

    /// Names an element of a repeated resource such as a canvas layer or a probe face.
    pub const fn indexed(self, index: usize) -> Self {
        Self { index, ..self }
    }
}

/// The binding name and exact SSA version of a texture in a view's graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GraphTextureHandle {
    resource: ResourceId,
    key: GraphResourceKey,
}

impl GraphTextureHandle {
    /// Binds this version under another name for a particular step.
    pub const fn with_key(self, key: GraphResourceKey) -> Self {
        Self { key, ..self }
    }
}

/// Declares one view's graph nodes and the final attachments passed to its overlays.
pub struct ViewGraph<'a> {
    graph: &'a mut RenderGraph<PooledTextureDescriptor, FrameNode>,
    shared_transients: &'a mut Vec<SharedTransient>,
    shared_consumers: &'a [&'static str],
    target_consumers: &'a [&'static str],
    effects: &'a [EffectCandidate],
    history: &'a mut Vec<HistoryGroup>,
    submission: Option<&'a SubmissionPlan>,
    submission_textures: &'a mut Vec<(GraphResourceKey, ResourceId)>,
    packet: &'a RenderFramePacket,
    isolated: bool,
    scene: ResourceId,
    device: &'a wgpu::Device,
    extent: Extent2d,
    format: wgpu::TextureFormat,
    view: usize,
    pipeline: ViewPipelineId,
    pipeline_view_index: usize,
    keys: &'a mut Vec<GraphResourceKey>,
    invalid_bindings: bool,
    color: ResourceId,
    replaced_scene: bool,
    depth: Option<ResourceId>,
    last: Option<PassIndex>,
    has_overlays: bool,
    final_color_reads: Vec<(PassId, ViewStepId)>,
}

fn history_group(
    packet: &RenderFramePacket,
    view: crate::RenderViewId,
    requests: impl IntoIterator<Item = (&'static str, PooledTextureDescriptor)>,
    optional: bool,
) -> HistoryGroup {
    let target = packet.temporal_target();
    HistoryGroup {
        requests: requests
            .into_iter()
            .map(|(slot, descriptor)| (PersistentTextureKey { view, slot, target }, descriptor))
            .collect(),
        optional,
    }
}

impl ViewGraph<'_> {
    /// Whether a compiled submission pass publishes this texture before destination recording.
    pub fn has_submission_texture(&self, key: GraphResourceKey) -> bool {
        self.submission.is_some_and(|plan| plan.has_texture(key))
    }

    pub fn has_submission_textures(&self) -> bool {
        self.submission.is_some_and(|plan| !plan.is_empty())
    }

    /// Imports a published texture as a read-only input to this destination's graph.
    pub fn submission_texture(&mut self, key: GraphResourceKey) -> Option<GraphTextureHandle> {
        if !self.has_submission_texture(key) {
            return None;
        }
        let resource = if let Some(&(_, resource)) =
            self.submission_textures.iter().find(|entry| entry.0 == key)
        {
            resource
        } else {
            let resource = self.graph.import_read_only(key.name);
            self.submission_textures.push((key, resource));
            resource
        };
        Some(GraphTextureHandle { resource, key })
    }

    /// Declares a group of ping-pong histories required by this view's nodes.
    /// Optional groups are admitted together and may fall back without temporal accumulation.
    pub fn history_textures(
        &mut self,
        requests: impl IntoIterator<Item = (&'static str, PooledTextureDescriptor)>,
        optional: bool,
    ) {
        self.history.push(history_group(
            self.packet,
            self.packet.views()[self.view].id,
            requests,
            optional,
        ));
    }

    /// Runs camera effects that consume the opaque raster before transparent geometry.
    pub fn process_opaque_color(
        &mut self,
        color: GraphTextureHandle,
        reads: &[(&str, GraphTextureHandle)],
    ) -> Result<GraphTextureHandle, WgpuRenderError> {
        let mut result = color;
        for candidate in self.effects.iter().filter(|effect| {
            effect.view == Some(self.view) && effect.stage == PostProcessStage::BeforeTransparent
        }) {
            let Some(effect) = candidate.resolve_reads(|label| {
                reads
                    .iter()
                    .find(|(name, _)| *name == label)
                    .map(|(_, handle)| handle.resource)
                    .or_else(|| shared_resource(self.shared_transients, label, Some(self.view)))
            })?
            else {
                continue;
            };
            self.history.extend(candidate.history.clone());
            let (resource, pass) = append_effect(
                self.graph,
                result.resource,
                self.last.as_slice(),
                &effect,
                Some(self.view),
            );
            self.last = Some(pass);
            result = GraphTextureHandle {
                resource,
                key: color.key,
            };
        }
        Ok(result)
    }

    pub const fn device(&self) -> &wgpu::Device {
        self.device
    }

    pub const fn extent(&self) -> Extent2d {
        self.extent
    }

    pub const fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    pub const fn view_index(&self) -> usize {
        self.view
    }

    /// Index within the pipeline-specific packet passed to extraction and recording.
    pub const fn pipeline_view_index(&self) -> usize {
        self.pipeline_view_index
    }

    pub const fn has_view_overlays(&self) -> bool {
        self.has_overlays
    }

    pub const fn scene_color(&self) -> GraphTextureHandle {
        GraphTextureHandle {
            resource: self.color,
            key: GraphResourceKey::SCENE_COLOR,
        }
    }

    /// Publishes the latest version of the shared scene color attachment.
    /// A version of another attachment rejects the frame plan.
    pub fn set_scene_color(&mut self, color: GraphTextureHandle) {
        self.replaced_scene |= !self.graph.same_root(self.color, color.resource);
        self.color = color.resource;
    }

    /// Supplies the version of view depth read by subsequent overlays.
    pub fn set_view_depth(&mut self, depth: GraphTextureHandle) {
        self.depth = Some(depth.resource);
    }

    pub fn transient(
        &mut self,
        key: GraphResourceKey,
        descriptor: PooledTextureDescriptor,
    ) -> GraphTextureHandle {
        GraphTextureHandle {
            resource: self.graph.transient(key.name, descriptor.normalized()),
            key,
        }
    }

    /// Whether an active post-process plan requests this named view attachment.
    pub fn has_shared_transient_consumer(&self, label: &'static str) -> bool {
        self.shared_consumers.contains(&label)
    }

    fn shared_scope(&self, label: &'static str) -> Option<usize> {
        (self.isolated
            && self.shared_consumers.contains(&label)
            && !self.target_consumers.contains(&label))
        .then_some(self.view)
    }

    /// Whether a preceding declaration scheduled a writer for the named attachment.
    pub fn has_shared_transient_producer(&self, label: &'static str) -> bool {
        self.shared_transients.iter().any(|entry| {
            entry.label == label
                && entry.scope == self.shared_scope(label)
                && !entry.writers.is_empty()
        })
    }

    /// Declares or reuses the attachment with this shared label on the current target.
    /// When the returned flag is true, declare its first producer. Reusing the label returns
    /// the latest written version. To update it in place, write a `next_version` of that ID.
    ///
    /// # Errors
    ///
    /// Returns [`WgpuRenderError::InvalidTarget`] if the label already has a different descriptor.
    pub fn shared_transient(
        &mut self,
        label: &'static str,
        key: GraphResourceKey,
        descriptor: PooledTextureDescriptor,
    ) -> Result<(GraphTextureHandle, bool), WgpuRenderError> {
        let descriptor = descriptor.normalized();
        let scope = self.shared_scope(label);
        if let Some(shared) = self
            .shared_transients
            .iter()
            .find(|shared| shared.label == label && shared.scope == scope)
        {
            if shared.descriptor != descriptor {
                return Err(WgpuRenderError::InvalidTarget(
                    "shared transient uses conflicting texture descriptors",
                ));
            }
            return Ok((
                GraphTextureHandle {
                    resource: shared.resource,
                    key,
                },
                shared.writers.is_empty(),
            ));
        }
        let resource = self.graph.transient(label, descriptor);
        self.shared_transients.push(SharedTransient {
            label,
            descriptor,
            resource,
            writers: Vec::new(),
            scope,
        });
        Ok((GraphTextureHandle { resource, key }, true))
    }

    pub fn next_version(&mut self, previous: GraphTextureHandle) -> GraphTextureHandle {
        GraphTextureHandle {
            resource: self.graph.next_version(previous.resource),
            ..previous
        }
    }

    /// Schedules a view step that reads the completed scene color after the view's overlays.
    pub fn read_final_color(&mut self, id: PassId, step: ViewStepId) {
        self.final_color_reads.push((id, step));
    }

    /// A view records its steps in declaration order within the destination's graph.
    pub fn add_pass(
        &mut self,
        id: PassId,
        step: ViewStepId,
        reads: &[GraphTextureHandle],
        writes: &[GraphTextureHandle],
    ) {
        let keys_start = self.keys.len();
        for handles in [reads, writes] {
            self.invalid_bindings |= handles.iter().enumerate().any(|(index, handle)| {
                handles[..index].iter().any(|other| other.key == handle.key)
            });
            self.keys.extend(handles.iter().map(|handle| handle.key));
        }
        let reads: Vec<_> = reads.iter().map(|handle| handle.resource).collect();
        let writes: Vec<_> = writes.iter().map(|handle| handle.resource).collect();
        self.append(
            id,
            FrameNode::View {
                view: self.view,
                pipeline: self.pipeline,
                step,
                keys_start,
                scene: self.scene,
            },
            &reads,
            &writes,
        );
    }

    fn append(&mut self, id: PassId, node: FrameNode, reads: &[ResourceId], writes: &[ResourceId]) {
        for entry in &mut *self.shared_transients {
            if let Some(resource) = writes
                .iter()
                .rev()
                .find(|&&resource| self.graph.same_root(entry.resource, resource))
            {
                entry.resource = *resource;
                if entry.writers.last() != Some(&self.view) {
                    entry.writers.push(self.view);
                }
            }
        }
        self.last = Some(
            self.graph
                .add_pass(id, node, reads, writes, self.last.as_slice()),
        );
    }

    fn clear(&mut self, preserve_outside: bool) {
        let next = self.graph.next_version(self.color);
        let previous = (preserve_outside && self.last.is_some()).then_some(self.color);
        self.append(
            PassId("nara.view.clear"),
            FrameNode::Clear(Some(self.view)),
            previous.as_slice(),
            &[next],
        );
        self.color = next;
    }

    fn overlay(&mut self, overlay: usize, id: PassId, scratch: &[PooledTextureDescriptor]) {
        let next = self.graph.next_version(self.color);
        let mut writes = vec![next];
        let reads = [self.color, self.depth.unwrap_or(self.color)];
        append_overlay_scratch(self.graph, &mut writes, scratch);
        self.append(
            id,
            FrameNode::ViewOverlay {
                view: self.view,
                overlay,
                depth: self.depth.is_some(),
            },
            &reads[..1 + usize::from(self.depth.is_some())],
            &writes,
        );
        self.color = next;
    }
}

fn append_overlay_scratch(
    graph: &mut RenderGraph<PooledTextureDescriptor, FrameNode>,
    writes: &mut Vec<ResourceId>,
    descriptors: &[PooledTextureDescriptor],
) {
    writes.extend(
        descriptors
            .iter()
            .map(|descriptor| graph.transient("overlay.scratch", descriptor.normalized())),
    );
}

#[derive(Clone, Copy)]
pub(super) struct GraphBindings<'a> {
    plan: &'a FramePlan,
    slots: &'a [Arc<TextureLease>],
    output_root: ResourceId,
    output: RenderTargetView<'a>,
    submission: &'a SubmissionBindings,
}

impl<'a> GraphBindings<'a> {
    pub fn new(
        plan: &'a FramePlan,
        slots: &'a [Arc<TextureLease>],
        output: RenderTargetView<'a>,
        submission: &'a SubmissionBindings,
    ) -> Self {
        Self {
            plan,
            slots,
            output_root: plan.declaration.output,
            output,
            submission,
        }
    }

    pub fn scene_target(self) -> Result<RenderTargetView<'a>, WgpuRenderError> {
        Ok(self.bind(self.plan.declaration.scene)?.target)
    }

    pub(super) fn bind(self, id: ResourceId) -> Result<GraphTexture<'a>, WgpuRenderError> {
        if let Some(slot) = self.plan.graph.slot(id) {
            let lease = self.slots.get(slot).ok_or(WgpuRenderError::InvalidTarget(
                "render graph slot has no texture lease",
            ))?;
            Ok(GraphTexture {
                target: lease.target(),
                texture: lease.texture(),
                allocation_id: Some(lease.allocation_id()),
            })
        } else if self.plan.declaration.graph.same_root(id, self.output_root) {
            Ok(GraphTexture {
                target: self.output,
                texture: Some(self.output.view.texture()),
                allocation_id: None,
            })
        } else if let Some(field) = self.submission_field(id) {
            Ok(field.texture)
        } else {
            Err(WgpuRenderError::InvalidTarget(
                "render graph resource has no bound texture",
            ))
        }
    }

    fn submission_field(self, id: ResourceId) -> Option<SubmissionFieldTexture<'a>> {
        let (key, _) = self
            .plan
            .declaration
            .submission_textures
            .iter()
            .find(|entry| entry.1 == id)?;
        Some(self.submission.get(key)?.view())
    }

    pub fn pass(self, node: &'a CompiledPass<FrameNode>) -> GraphPass<'a> {
        GraphPass {
            bindings: self,
            reads: &node.reads,
            writes: &node.writes,
        }
    }

    pub fn view_pass(
        self,
        node: &'a CompiledPass<FrameNode>,
        keys_start: usize,
    ) -> ViewPassResources<'a> {
        let split = keys_start + node.reads.len();
        ViewPassResources {
            pass: self.pass(node),
            reads: &self.plan.declaration.view_keys[keys_start..split],
            writes: &self.plan.declaration.view_keys[split..split + node.writes.len()],
        }
    }
}

/// The named reads and writes declared for a view step.
#[derive(Clone, Copy)]
pub struct ViewPassResources<'a> {
    pass: GraphPass<'a>,
    reads: &'a [GraphResourceKey],
    writes: &'a [GraphResourceKey],
}

impl<'a> ViewPassResources<'a> {
    pub fn read(self, key: GraphResourceKey) -> Result<GraphTexture<'a>, WgpuRenderError> {
        let index = self
            .reads
            .iter()
            .position(|&candidate| candidate == key)
            .ok_or_else(|| {
                WgpuRenderError::Validation(format!("view step did not declare read {key:?}"))
            })?;
        self.pass.read(index)
    }

    pub fn write(self, key: GraphResourceKey) -> Result<GraphTexture<'a>, WgpuRenderError> {
        let index = self
            .writes
            .iter()
            .position(|&candidate| candidate == key)
            .ok_or_else(|| {
                WgpuRenderError::Validation(format!("view step did not declare write {key:?}"))
            })?;
        self.pass.write(index)
    }

    pub fn has_read(self, key: GraphResourceKey) -> bool {
        self.reads.contains(&key)
    }

    pub fn has_write(self, key: GraphResourceKey) -> bool {
        self.writes.contains(&key)
    }

    /// Returns the world field behind a declared read, including its published metadata.
    pub fn submission_field(self, key: GraphResourceKey) -> Option<SubmissionFieldTexture<'a>> {
        let index = self.reads.iter().position(|&candidate| candidate == key)?;
        self.pass.bindings.submission_field(self.pass.reads[index])
    }
}

/// The native texture and default attachment view bound to a pass's declared resource.
#[derive(Clone, Copy)]
pub struct GraphTexture<'a> {
    pub target: RenderTargetView<'a>,
    pub texture: Option<&'a wgpu::Texture>,
    pub allocation_id: Option<GpuAllocationId>,
}

/// Attachments in the same order as the pass declaration's read and write lists.
#[derive(Clone, Copy)]
pub struct GraphPass<'a> {
    bindings: GraphBindings<'a>,
    reads: &'a [ResourceId],
    writes: &'a [ResourceId],
}

impl<'a> GraphPass<'a> {
    pub(super) fn read_view_indices(self, index: usize) -> &'a [usize] {
        self.reads
            .get(index)
            .and_then(|resource| {
                self.bindings
                    .plan
                    .declaration
                    .shared_transients
                    .iter()
                    .find(|entry| {
                        self.bindings
                            .plan
                            .declaration
                            .graph
                            .same_root(entry.resource, *resource)
                    })
            })
            .map_or(&[], |entry| entry.writers.as_slice())
    }

    /// Tracks the backing allocation of a pooled read across graph submissions.
    /// The token expires when the texture pool retires the allocation.
    pub fn read_residency(self, index: usize) -> Option<GpuAllocationId> {
        let id = *self.reads.get(index)?;
        self.bindings.bind(id).ok()?.allocation_id
    }

    /// Tracks the backing allocation of a pooled write across graph submissions.
    pub fn write_residency(self, index: usize) -> Option<GpuAllocationId> {
        let id = *self.writes.get(index)?;
        let slot = self.bindings.plan.graph.slot(id)?;
        Some(self.bindings.slots.get(slot)?.allocation_id())
    }

    pub fn read(self, index: usize) -> Result<GraphTexture<'a>, WgpuRenderError> {
        self.reads
            .get(index)
            .copied()
            .ok_or(WgpuRenderError::InvalidTarget(
                "render graph pass did not declare this read",
            ))
            .and_then(|id| self.bindings.bind(id))
    }

    pub fn write(self, index: usize) -> Result<GraphTexture<'a>, WgpuRenderError> {
        self.writes
            .get(index)
            .copied()
            .ok_or(WgpuRenderError::InvalidTarget(
                "render graph pass did not declare this write",
            ))
            .and_then(|id| self.bindings.bind(id))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/frame_graph.rs"]
mod tests;
