use crate::gpu::GpuAllocationId;
use std::{collections::HashMap, sync::Arc};

use nara_ecs::World;

use crate::{
    Extent2d, PostProcessMode, RenderFramePacket, ViewLoadOp, ViewPipelineId,
    graph::{CompiledPass, CompiledRenderGraph, PassId, PassIndex, RenderGraph, ResourceId},
};

use super::{
    GpuContext, PooledTextureDescriptor, PostProcessStage, RenderInput, RenderPassRegistry,
    RenderTargetView, TextureLease, WgpuImageOutput, WgpuRenderError,
    post_process::{BloomMode, CompositeDestination, HdrSettings, PostProcessStep, SceneComposite},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameNode {
    Clear(Option<usize>),
    View {
        view: usize,
        pipeline: ViewPipelineId,
        step: ViewStepId,
        keys_start: usize,
    },
    ViewOverlay {
        view: usize,
        overlay: usize,
        depth: bool,
    },
    PostProcess(PostProcessStep),
    Effect {
        index: usize,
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
}

pub(super) struct FramePlan {
    pub declaration: FrameDeclaration,
    pub graph: CompiledRenderGraph<PooledTextureDescriptor, FrameNode>,
    pub pass_ids: Arc<[PassId]>,
    pub shared_outputs: Arc<[&'static str]>,
}

impl FrameDeclaration {
    pub fn new(
        world: &World,
        frame: &RenderInput,
        gpu: &GpuContext,
        target_format: wgpu::TextureFormat,
        passes: &mut RenderPassRegistry,
    ) -> Result<(Self, Option<HdrSettings>), WgpuRenderError> {
        let packet = frame.packet();
        let target_extent = packet.target().extent();
        let canvas = packet.world_canvas();
        let extent = canvas.map_or(target_extent, |canvas| canvas.extent());
        let candidates = plan_effects(world, packet, extent, gpu, passes);
        let shared_consumers: Vec<Vec<_>> = (0..packet.views().len())
            .map(|view| {
                let mut labels: Vec<_> = candidates
                    .iter()
                    .filter(|effect| {
                        effect.views.contains(&None) || effect.views.contains(&Some(view))
                    })
                    .flat_map(|effect| effect.labels.iter().copied())
                    .collect();
                labels.sort_unstable();
                labels.dedup();
                labels
            })
            .collect();
        let needs_hdr = passes.extract_views(world, packet, &shared_consumers);
        let mut hdr = frame.hdr().or_else(|| {
            (needs_hdr && packet.post_process_mode() == PostProcessMode::Inherit)
                .then(HdrSettings::default)
        });
        if candidates.iter().any(|effect| effect.labels.is_empty()) {
            hdr.get_or_insert_with(HdrSettings::default);
        }
        let linear_blit = needs_hdr && hdr.is_none();
        let declare_views = |linear| {
            declare_views(
                world,
                packet,
                gpu.device(),
                target_format,
                linear,
                passes,
                (&candidates, &shared_consumers),
            )
        };
        let mut views = declare_views(hdr.is_some() || linear_blit)?;
        let has_effect = |views: &DeclaredViews| {
            views.has_view_effects
                || candidates.iter().any(|effect| {
                    effect.stage != PostProcessStage::AfterView
                        && effect
                            .supported_views(&views.shared_transients)
                            .next()
                            .is_some()
                })
        };
        if hdr.is_none() && has_effect(&views) {
            let linear = declare_views(true)?;
            if has_effect(&linear) {
                hdr = Some(HdrSettings::default());
                views = linear;
            }
        }
        let DeclaredViews {
            mut graph,
            shared_transients,
            view_keys,
            scene,
            output,
            mut color,
            mut last,
            ..
        } = views;
        let effects = candidates
            .iter()
            .filter(|effect| effect.stage != PostProcessStage::AfterView)
            .filter_map(|effect| effect.resolve(&shared_transients))
            .collect::<Result<Vec<_>, _>>()?;

        if hdr.is_some() {
            let scene_effects = frame.post_process();
            append_post_process(
                &mut graph,
                color,
                output,
                extent,
                last.as_slice(),
                scene_effects
                    .bloom
                    .filter(|_| scene_effects.has_bloom())
                    .map(|bloom| (bloom.mode, bloom.radius)),
                &effects,
            );
            color = output;
            last = None;
        } else if canvas.is_some() || linear_blit {
            graph.add_pass(
                if canvas.is_some() {
                    PassId("nara.canvas")
                } else {
                    PassId("nara.scene_output")
                },
                FrameNode::BlitScene,
                &[color],
                &[output],
                last.as_slice(),
            );
            color = output;
            last = None;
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
        Ok((
            Self {
                graph,
                scene,
                output,
                shared_transients,
                view_keys,
            },
            hdr,
        ))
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
    scene: ResourceId,
    output: ResourceId,
    color: ResourceId,
    last: Option<PassIndex>,
    has_view_effects: bool,
}

fn declare_views(
    world: &World,
    packet: &RenderFramePacket,
    device: &wgpu::Device,
    target_format: wgpu::TextureFormat,
    linear: bool,
    passes: &RenderPassRegistry,
    (effects, shared_consumers): (&[EffectCandidate], &[Vec<&'static str>]),
) -> Result<DeclaredViews, WgpuRenderError> {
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
    let mut has_view_effects = false;
    if packet.views().is_empty() {
        color = graph.next_version(color);
        last = Some(graph.add_pass(
            PassId("nara.clear"),
            FrameNode::Clear(None),
            &[],
            &[color],
            &[],
        ));
    }
    let mut pipeline_view_counts = HashMap::new();
    for (index, view) in packet.views().iter().enumerate() {
        let pipeline = view.pipeline(world);
        let pipeline_view_index = pipeline_view_counts.entry(pipeline).or_insert(0);
        let mut view_graph = ViewGraph {
            graph: &mut graph,
            shared_transients: &mut shared_transients,
            shared_consumers: &shared_consumers[index],
            device,
            extent,
            format: scene_format,
            view: index,
            pipeline,
            pipeline_view_index: *pipeline_view_index,
            keys: &mut view_keys,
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
        color = view_graph.color;
        last = view_graph.last;
        for effect in effects.iter().filter(|effect| {
            effect.stage == PostProcessStage::AfterView && effect.views.contains(&Some(index))
        }) {
            let Some(reads) = effect
                .labels
                .iter()
                .map(|label| shared_resource(&shared_transients, label, Some(index)))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            has_view_effects = true;
            if linear {
                let effect = effect.resolve_with_reads(vec![Some(index)], reads)?;
                let (result, composite) = append_effect(
                    &mut graph,
                    color,
                    extent,
                    last.as_slice(),
                    &effect,
                    Some(index),
                );
                color = result;
                last = Some(composite);
            }
        }
    }

    Ok(DeclaredViews {
        graph,
        shared_transients,
        view_keys,
        scene,
        output,
        color,
        last,
        has_view_effects,
    })
}

struct PlannedEffect {
    index: usize,
    id: PassId,
    stage: PostProcessStage,
    views: Vec<Option<usize>>,
    view_reads: Vec<ResourceId>,
    scratch: Vec<PooledTextureDescriptor>,
}

struct EffectCandidate {
    index: usize,
    id: PassId,
    stage: PostProcessStage,
    views: Vec<Option<usize>>,
    labels: Vec<&'static str>,
    scratch: Result<Vec<PooledTextureDescriptor>, WgpuRenderError>,
}

impl EffectCandidate {
    fn supported_views<'a>(
        &'a self,
        shared: &'a [SharedTransient],
    ) -> impl Iterator<Item = Option<usize>> + 'a {
        self.views.iter().copied().filter(|&view| {
            self.labels
                .iter()
                .all(|label| shared_resource(shared, label, view).is_some())
        })
    }

    fn resolve(
        &self,
        shared: &[SharedTransient],
    ) -> Option<Result<PlannedEffect, WgpuRenderError>> {
        let views: Vec<_> = self.supported_views(shared).collect();
        if views.is_empty() {
            return None;
        }
        let view_reads = self
            .labels
            .iter()
            .map(|label| shared_resource(shared, label, None))
            .collect::<Option<Vec<_>>>()?;
        Some(self.resolve_with_reads(views, view_reads))
    }

    fn resolve_with_reads(
        &self,
        views: Vec<Option<usize>>,
        view_reads: Vec<ResourceId>,
    ) -> Result<PlannedEffect, WgpuRenderError> {
        Ok(PlannedEffect {
            index: self.index,
            id: self.id,
            stage: self.stage,
            views,
            view_reads,
            scratch: self.scratch.clone()?,
        })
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
                || !entry.writers.is_empty(),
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
    passes
        .post_processes()
        .filter_map(|(index, id, stage, pass)| {
            let scratch = pass.plan_with_gpu(world, packet, extent, gpu).transpose()?;
            let views: Vec<_> = pass
                .view_scope(world, packet)
                .invocations(packet)
                .filter(|view| stage != PostProcessStage::AfterView || view.is_some())
                .collect();
            if views.is_empty() {
                return None;
            }
            Some(EffectCandidate {
                index,
                id,
                stage,
                views,
                labels: pass.required_view_transients().to_vec(),
                scratch,
            })
        })
        .collect()
}

fn append_post_process(
    graph: &mut RenderGraph<PooledTextureDescriptor, FrameNode>,
    scene: ResourceId,
    output: ResourceId,
    extent: Extent2d,
    last_view: &[PassIndex],
    mut bloom: Option<(BloomMode, f32)>,
    effects: &[PlannedEffect],
) {
    let mut scene = append_effects(
        graph,
        scene,
        extent,
        last_view,
        effects
            .iter()
            .filter(|effect| effect.stage == PostProcessStage::BeforeToneMapping),
    );
    let mut after_bloom = effects
        .iter()
        .filter(|effect| effect.stage == PostProcessStage::AfterBloom)
        .peekable();
    if after_bloom.peek().is_some() {
        // Keep the fused bloom/tone-map path when no effect needs the intermediate HDR raster.
        if let Some(bloom) = bloom.take() {
            scene = SceneComposite::declare_bloom_merge(graph, scene, extent, last_view, bloom);
        }
        scene = append_effects(graph, scene, extent, last_view, after_bloom);
    }
    let mut after = effects
        .iter()
        .filter(|effect| effect.stage == PostProcessStage::AfterToneMapping)
        .peekable();
    let (composite, destination) = if after.peek().is_some() {
        (
            graph.transient(
                "post.composite",
                PooledTextureDescriptor::target(extent, SceneComposite::FORMAT),
            ),
            CompositeDestination::Raster,
        )
    } else {
        (output, CompositeDestination::Output)
    };
    SceneComposite::declare(
        graph,
        scene,
        composite,
        extent,
        last_view,
        bloom,
        destination,
    );
    if destination == CompositeDestination::Raster {
        let result = append_effects(graph, composite, extent, &[], after);
        graph.add_pass(
            PassId("nara.post.output"),
            FrameNode::PostProcess(PostProcessStep::Output),
            &[result],
            &[output],
            &[],
        );
    }
}

fn append_effects<'a>(
    graph: &mut RenderGraph<PooledTextureDescriptor, FrameNode>,
    mut color: ResourceId,
    extent: Extent2d,
    mut after: &[PassIndex],
    effects: impl Iterator<Item = &'a PlannedEffect>,
) -> ResourceId {
    for effect in effects {
        for &view in &effect.views {
            (color, _) = append_effect(graph, color, extent, after, effect, view);
            after = &[];
        }
    }
    color
}

fn append_effect(
    graph: &mut RenderGraph<PooledTextureDescriptor, FrameNode>,
    color: ResourceId,
    extent: Extent2d,
    after: &[PassIndex],
    effect: &PlannedEffect,
    view: Option<usize>,
) -> (ResourceId, PassIndex) {
    let descriptor = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
    let mut next = graph.transient("post.color", descriptor);
    if view.is_some() {
        graph.add_pass(
            PassId("nara.post.scope_seed"),
            FrameNode::PostProcess(PostProcessStep::Passthrough(None)),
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
            view,
        },
        &reads,
        &writes,
        after,
    );
    if let Some(view) = view {
        let merged = graph.next_version(color);
        let composite = graph.add_pass(
            PassId("nara.post.scope_composite"),
            FrameNode::PostProcess(PostProcessStep::Passthrough(Some(view))),
            &[next, color],
            &[merged],
            &[],
        );
        (merged, composite)
    } else {
        (next, pass)
    }
}

#[derive(PartialEq, Eq)]
struct SharedTransient {
    label: &'static str,
    descriptor: PooledTextureDescriptor,
    resource: ResourceId,
    writers: Vec<usize>,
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
}

impl GraphResourceKey {
    pub const SCENE_COLOR: Self = Self::new("nara.view", "scene_color");

    pub const fn new(domain: &'static str, name: &'static str) -> Self {
        Self {
            domain,
            name,
            index: 0,
        }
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

impl ViewGraph<'_> {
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

    /// Whether a preceding declaration scheduled a writer for the named attachment.
    pub fn has_shared_transient_producer(&self, label: &'static str) -> bool {
        self.shared_transients
            .iter()
            .any(|entry| entry.label == label && !entry.writers.is_empty())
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
        if let Some(shared) = self
            .shared_transients
            .iter()
            .find(|shared| shared.label == label)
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
}

impl<'a> GraphBindings<'a> {
    pub fn new(
        plan: &'a FramePlan,
        slots: &'a [Arc<TextureLease>],
        output: RenderTargetView<'a>,
    ) -> Self {
        Self {
            plan,
            slots,
            output_root: plan.declaration.output,
            output,
        }
    }

    pub fn scene_target(self) -> Result<RenderTargetView<'a>, WgpuRenderError> {
        Ok(self.bind(self.plan.declaration.scene)?.target)
    }

    fn bind(self, id: ResourceId) -> Result<GraphTexture<'a>, WgpuRenderError> {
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
        } else {
            Err(WgpuRenderError::InvalidTarget(
                "render graph resource has no bound texture",
            ))
        }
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
                    .find(|entry| entry.resource == *resource)
            })
            .map_or(&[], |entry| entry.writers.as_slice())
    }

    /// Tracks the backing allocation of a pooled read across graph submissions.
    /// The token expires when the texture pool retires the allocation.
    pub fn read_residency(self, index: usize) -> Option<GpuAllocationId> {
        let id = *self.reads.get(index)?;
        let slot = self.bindings.plan.graph.slot(id)?;
        Some(self.bindings.slots.get(slot)?.allocation_id())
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
