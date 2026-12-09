use std::sync::Arc;

use nara_ecs::World;

use crate::{
    Extent2d, PostProcessMode, RenderFramePacket, ViewLoadOp,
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
        step: u8,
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
    shared_consumers: Vec<&'static str>,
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
        let mut shared_consumers: Vec<_> = candidates
            .iter()
            .flat_map(|effect| effect.labels.iter().copied())
            .collect();
        shared_consumers.sort_unstable();
        shared_consumers.dedup();
        let needs_hdr = passes.prepare_views(world, packet, &shared_consumers);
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
                &shared_consumers,
            )
        };
        let mut views = declare_views(hdr.is_some() || linear_blit)?;
        let has_effect = |views: &DeclaredViews| {
            candidates.iter().any(|effect| {
                effect
                    .labels
                    .iter()
                    .all(|label| shared_resource(&views.shared_transients, label).is_some())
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
            scene,
            output,
            mut color,
            mut last,
        } = views;
        let effects = candidates
            .into_iter()
            .filter_map(|effect| effect.resolve(&shared_transients))
            .collect::<Result<Vec<_>, _>>()?;

        if let Some(hdr) = hdr {
            let effects_2d = frame.post_process();
            append_post_process(
                &mut graph,
                color,
                output,
                extent,
                last.as_slice(),
                effects_2d
                    .bloom
                    .filter(|_| effects_2d.has_bloom())
                    .map(|bloom| (hdr.bloom, bloom.radius)),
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
                shared_consumers,
            },
            hdr,
        ))
    }

    pub fn shared_consumers(&self) -> &[&'static str] {
        &self.shared_consumers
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
    scene: ResourceId,
    output: ResourceId,
    color: ResourceId,
    last: Option<PassIndex>,
}

fn declare_views(
    world: &World,
    packet: &RenderFramePacket,
    device: &wgpu::Device,
    target_format: wgpu::TextureFormat,
    linear: bool,
    passes: &RenderPassRegistry,
    shared_consumers: &[&'static str],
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
    for (index, view) in packet.views().iter().enumerate() {
        let mut view_graph = ViewGraph {
            graph: &mut graph,
            shared_transients: &mut shared_transients,
            shared_consumers,
            device,
            extent,
            format: scene_format,
            view: index,
            color,
            replaced_scene: false,
            depth: None,
            last,
            has_overlays: passes.view_overlays(view.dimension()).next().is_some(),
            final_color_reads: Vec::new(),
        };
        if let Some(pass) = passes.view_renderer(view.dimension()) {
            pass.plan(&mut view_graph, view)?;
        } else if matches!(
            view.load,
            ViewLoadOp::Clear(_) | ViewLoadOp::ClearViewport(_)
        ) {
            view_graph.clear();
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
            view_graph.add_pass(id, step, &[view_graph.color], &[]);
        }
        color = view_graph.color;
        last = view_graph.last;
    }

    Ok(DeclaredViews {
        graph,
        shared_transients,
        scene,
        output,
        color,
        last,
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
    fn resolve(self, shared: &[SharedTransient]) -> Option<Result<PlannedEffect, WgpuRenderError>> {
        let view_reads = self
            .labels
            .iter()
            .map(|label| shared_resource(shared, label))
            .collect::<Option<Vec<_>>>()?;
        Some(self.scratch.map(|scratch| PlannedEffect {
            index: self.index,
            id: self.id,
            stage: self.stage,
            views: self.views,
            view_reads,
            scratch,
        }))
    }
}

fn shared_resource(shared: &[SharedTransient], label: &str) -> Option<ResourceId> {
    shared.iter().find_map(|entry| {
        (entry.label == label && !entry.writers.is_empty()).then_some(entry.resource)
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
            let views: Vec<_> = pass.view_scope(world, packet).invocations(packet).collect();
            if views.is_empty() {
                return None;
            }
            let scratch = pass.plan_with_gpu(world, packet, extent, gpu).transpose()?;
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
    let descriptor = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
    for effect in effects {
        for &view in &effect.views {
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
            graph.add_pass(
                effect.id,
                FrameNode::Effect {
                    index: effect.index,
                    view,
                },
                &reads,
                &writes,
                after,
            );
            color = if let Some(view) = view {
                let merged = graph.next_version(color);
                graph.add_pass(
                    PassId("nara.post.scope_composite"),
                    FrameNode::PostProcess(PostProcessStep::Passthrough(Some(view))),
                    &[next, color],
                    &[merged],
                    &[],
                );
                merged
            } else {
                next
            };
            after = &[];
        }
    }
    color
}

#[derive(PartialEq, Eq)]
struct SharedTransient {
    label: &'static str,
    descriptor: PooledTextureDescriptor,
    resource: ResourceId,
    writers: Vec<usize>,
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
    color: ResourceId,
    replaced_scene: bool,
    depth: Option<ResourceId>,
    last: Option<PassIndex>,
    has_overlays: bool,
    final_color_reads: Vec<(PassId, u8)>,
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

    pub const fn has_view_overlays(&self) -> bool {
        self.has_overlays
    }

    pub const fn scene_color(&self) -> ResourceId {
        self.color
    }

    /// Publishes the latest version of the shared scene color attachment.
    /// A version of another attachment rejects the frame plan.
    pub fn set_scene_color(&mut self, color: ResourceId) {
        self.replaced_scene |= !self.graph.same_root(self.color, color);
        self.color = color;
    }

    /// Supplies the version of view depth read by subsequent overlays.
    pub fn set_view_depth(&mut self, depth: ResourceId) {
        self.depth = Some(depth);
    }

    pub fn transient(
        &mut self,
        label: &'static str,
        descriptor: PooledTextureDescriptor,
    ) -> ResourceId {
        self.graph.transient(label, descriptor.normalized())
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
        descriptor: PooledTextureDescriptor,
    ) -> Result<(ResourceId, bool), WgpuRenderError> {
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
            return Ok((shared.resource, shared.writers.is_empty()));
        }
        let resource = self.graph.transient(label, descriptor);
        self.shared_transients.push(SharedTransient {
            label,
            descriptor,
            resource,
            writers: Vec::new(),
        });
        Ok((resource, true))
    }

    pub fn next_version(&mut self, resource: ResourceId) -> ResourceId {
        self.graph.next_version(resource)
    }

    /// Schedules a view step that reads the completed scene color after the view's overlays.
    pub fn read_final_color(&mut self, id: PassId, step: u8) {
        self.final_color_reads.push((id, step));
    }

    /// A view records its steps in declaration order within the destination's graph.
    pub fn add_pass(&mut self, id: PassId, step: u8, reads: &[ResourceId], writes: &[ResourceId]) {
        self.append(
            id,
            FrameNode::View {
                view: self.view,
                step,
            },
            reads,
            writes,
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

    fn clear(&mut self) {
        let next = self.graph.next_version(self.color);
        self.append(
            PassId("nara.view.clear"),
            FrameNode::Clear(Some(self.view)),
            &[],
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
            })
        } else if self.plan.declaration.graph.same_root(id, self.output_root) {
            Ok(GraphTexture {
                target: self.output,
                texture: Some(self.output.view.texture()),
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
}

/// The native texture and default attachment view bound to a pass's declared resource.
#[derive(Clone, Copy)]
pub struct GraphTexture<'a> {
    pub target: RenderTargetView<'a>,
    pub texture: Option<&'a wgpu::Texture>,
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
    pub fn read_residency(self, index: usize) -> Option<std::sync::Weak<()>> {
        let id = *self.reads.get(index)?;
        let slot = self.bindings.plan.graph.slot(id)?;
        Some(self.bindings.slots.get(slot)?.weak_residency())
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
mod tests {
    use super::*;
    use PostProcessStage::{AfterToneMapping, BeforeToneMapping};

    #[test]
    fn effects_order_around_bloom_and_composite_and_ping_pong_color() {
        let extent = Extent2d::new(16, 16).unwrap();
        let color = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
        let mut graph = RenderGraph::new();
        let scene = graph.transient("test.scene", color);
        let output = graph.import("test.output");
        let view = graph.add_pass(
            PassId("test.view"),
            FrameNode::Clear(None),
            &[],
            &[scene],
            &[],
        );
        let last = graph.add_pass(
            PassId("test.view.finish"),
            FrameNode::View { view: 0, step: 0 },
            &[],
            &[],
            &[view],
        );
        let mut effects = [
            ("test.after.1", AfterToneMapping),
            ("test.before.1", BeforeToneMapping),
            ("test.after.2", AfterToneMapping),
            ("test.before.2", BeforeToneMapping),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (id, stage))| PlannedEffect {
            index,
            id: PassId(id),
            stage,
            views: vec![None],
            view_reads: Vec::new(),
            scratch: Vec::new(),
        })
        .collect::<Vec<_>>();
        let scratch = PooledTextureDescriptor {
            usage: color.usage | wgpu::TextureUsages::COPY_DST,
            ..color
        };
        effects[0].scratch.push(scratch);
        effects[1].scratch.push(scratch);
        append_post_process(
            &mut graph,
            scene,
            output,
            extent,
            &[last],
            Some((BloomMode::Classic, 2.0)),
            &effects,
        );
        let presented = graph.next_version(output);
        graph.add_pass(
            PassId("test.overlay"),
            FrameNode::Overlay(0),
            &[output],
            &[presented],
            &[],
        );
        let compiled = graph
            .compile_with_reuse(PooledTextureDescriptor::can_alias)
            .unwrap();
        let passes = compiled.passes();
        assert!(passes.iter().map(|pass| pass.id.0).eq([
            "test.view",
            "test.view.finish",
            "test.before.1",
            "test.before.2",
            "nara.bloom.extract",
            "nara.bloom.horizontal",
            "nara.bloom.vertical",
            "nara.composite",
            "test.after.1",
            "test.after.2",
            "nara.post.output",
            "test.overlay",
        ]));
        let before = &passes[2..4];
        let after = &passes[8..10];
        let first = compiled.slot(scene).unwrap();
        let second = compiled.slot(before[0].writes[0]).unwrap();
        assert_ne!(first, second);
        assert_eq!(compiled.slot(before[1].writes[0]), Some(first));
        assert_eq!(compiled.slot(passes[7].writes[0]), Some(second));
        assert_eq!(compiled.slot(after[0].writes[0]), Some(first));
        assert_eq!(compiled.slot(after[1].writes[0]), Some(second));
        assert_eq!(passes[10].reads, [after[1].writes[0]]);
        assert_eq!(passes[10].writes, [output]);
        assert_ne!(
            compiled.slot(before[0].writes[1]),
            compiled.slot(after[0].writes[1])
        );
        assert_eq!(compiled.slot_descriptors().len(), 6);
    }

    #[test]
    fn conflicting_effect_adoption_keeps_both_registries() {
        let id = PassId("post.effect");
        let mut registered = RenderPassRegistry::default();
        let mut pending = RenderPassRegistry::default();
        registered
            .register_post_process(id, BeforeToneMapping, crate::gpu::Fxaa::default())
            .unwrap();
        pending
            .register_post_process(id, AfterToneMapping, crate::gpu::Fxaa::default())
            .unwrap();
        assert!(
            matches!(registered.adopt(&mut pending), Err(WgpuRenderError::Graph(crate::graph::GraphError::DuplicatePass(previous))) if previous == id)
        );
        assert!(registered.remove_post_process(id).is_some());
        registered.adopt(&mut pending).unwrap();
        let (_, adopted, stage, _) = registered.post_processes().next().unwrap();
        assert_eq!((adopted, stage), (id, AfterToneMapping));
        assert_eq!(pending.post_processes().count(), 0);
    }
}
