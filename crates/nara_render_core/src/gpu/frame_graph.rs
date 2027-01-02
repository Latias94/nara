use crate::gpu::GpuAllocationId;
use std::{collections::HashMap, sync::Arc};

use nara_ecs::World;

use crate::{
    Extent2d, PostProcessMode, RenderFramePacket, ViewLoadOp, ViewPipelineId,
    graph::{CompiledPass, CompiledRenderGraph, PassId, PassIndex, RenderGraph, ResourceId},
};

use super::{
    GpuContext, PersistentTextureKey, PooledTextureDescriptor, PostProcessInvocation,
    PostProcessStage, PostProcessViewScope, RenderInput, RenderPassRegistry, RenderTargetView,
    SubmissionFieldTexture, TextureLease, WgpuImageOutput, WgpuRenderError,
    pass::HistoryGroup,
    post_process::{
        BLOOM_MASK_LABEL, COLOR_GRADING_PASS, CameraPostProcess, FXAA_PASS, PostProcessStep,
        SceneComposite, VELOCITY_LABEL,
    },
    submission::{SubmissionBindings, SubmissionPlan},
};

mod attachment;
pub use attachment::{
    AttachmentEscape, AttachmentInitial, AttachmentIntent, AttachmentRole, AttachmentWriteInfo,
    PhysicalPassCount,
};
mod bindings;
mod features;
pub use features::{
    ComputeFeatureSpec, DepthUsage, FEATURE_DEPTH, FeaturePipeline, FullscreenEffectSpec,
    GeometryFeatureSpec, RenderPhase,
};
mod inspection;
pub(super) use inspection::FrameGraph;
pub use inspection::{
    RenderGraphEdgeInfo, RenderGraphInspection, RenderGraphPassInfo, RenderGraphPassKind,
    RenderGraphResourceInfo,
};
mod composite;
mod effects;
mod reconstruction;
mod view;
use reconstruction::ViewExtras;
mod views;

pub use bindings::{GraphPass, GraphTexture};
#[cfg(not(target_family = "wasm"))]
pub(super) use view::ParallelCommandBatch;
#[cfg(not(target_family = "wasm"))]
pub use view::ParallelCommandEncoder;

/// Named bindings and the submission-local command channel for one view step.
#[derive(Clone, Copy)]
pub struct ViewPassResources<'a> {
    pub(super) inner: bindings::ViewPassResources<'a>,
    #[cfg(not(target_family = "wasm"))]
    pub(super) commands: Option<&'a std::sync::Mutex<ParallelCommandBatch>>,
}

impl<'a> ViewPassResources<'a> {
    pub(super) fn new(inner: bindings::ViewPassResources<'a>) -> Self {
        Self {
            inner,
            #[cfg(not(target_family = "wasm"))]
            commands: None,
        }
    }

    /// Returns a storage buffer imported by the feature pipeline and declared by this step.
    pub fn storage(self, key: GraphResourceKey) -> Result<&'a wgpu::Buffer, WgpuRenderError> {
        self.inner.storage(key)
    }

    /// Active recording policy. Serial targets have no worker channel.
    pub fn threading_mode(self) -> nara_render_settings::RenderThreadingMode {
        #[cfg(not(target_family = "wasm"))]
        if self.commands.is_some() {
            return nara_render_settings::RenderThreadingMode::SameFrameParallel;
        }
        nara_render_settings::RenderThreadingMode::SingleThreaded
    }
}

impl<'a> std::ops::Deref for ViewPassResources<'a> {
    type Target = bindings::ViewPassResources<'a>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl std::ops::DerefMut for ViewPassResources<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}
use effects::{append_effect, plan_effects, shared_resource};
#[cfg(test)]
use effects::{needs_scope_seed, resolve_post_process_invocations};
use views::declare_views;

#[derive(Hash, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameNode {
    Clear(Option<usize>),
    ClearTransparent,
    View {
        view: usize,
        pipeline: ViewPipelineId,
        step: ViewStepId,
        kind: RenderGraphPassKind,
        keys_start: usize,
        scene: ResourceId,
    },
    Reconstruct {
        view: usize,
        index: usize,
    },
    ViewOverlay {
        mask: Option<usize>,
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
    PresentSrgb,
    Overlay(usize),
}

#[derive(Hash, PartialEq, Eq)]
pub(super) struct FrameDeclaration {
    graph: FrameGraph,
    scene: ResourceId,
    output: ResourceId,
    composite_target: ResourceId,
    shared_transients: Vec<SharedTransient>,
    extras: ViewExtras,
    view_keys: Vec<GraphResourceKey>,
    submission_textures: Vec<(GraphResourceKey, ResourceId)>,
    pub(super) history: Vec<HistoryGroup>,
}

pub(super) struct FramePlan {
    pub declaration: Arc<FrameDeclaration>,
    pub graph: CompiledRenderGraph<PooledTextureDescriptor, FrameNode>,
    pub inspection: Arc<RenderGraphInspection>,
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
    pub(in crate::gpu) fn common_grid(&self, index: usize) -> bool {
        use crate::gpu::post_process::{DEPTH_LABEL, NORMAL_LABEL, VELOCITY_LABEL};
        self.target_consumers
            .iter()
            .any(|&label| matches!(label, DEPTH_LABEL | VELOCITY_LABEL | NORMAL_LABEL))
            || self.candidates.iter().any(|e| {
                e.applies_to(index)
                    && match e.stage {
                        _ if e.domain.is_none()
                            && (!e.labels.is_empty()
                                || !e.view_demands.is_empty()
                                || e.optional_label.is_some()) =>
                        {
                            true
                        }
                        PostProcessStage::AfterView => e.domain.is_none(),
                        PostProcessStage::BeforeTransparent => {
                            e.domain == Some(crate::gpu::RenderDomain::Display)
                        }
                        _ => e.domain == Some(crate::gpu::RenderDomain::Render),
                    }
            })
    }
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
        let candidates = plan_effects(world, frame, extent, gpu, passes);
        let target_consumers: Vec<_> = candidates
            .iter()
            .filter(|effect| effect.view.is_none())
            .flat_map(|effect| effect.labels.iter().chain(&effect.optional_label).copied())
            .collect();
        let shared_consumers: Vec<Vec<_>> = (0..packet.views().len())
            .map(|view| {
                let mut labels: Vec<_> = candidates
                    .iter()
                    .filter(|effect| effect.applies_to(view))
                    .flat_map(|effect| {
                        effect
                            .labels
                            .iter()
                            .chain(&effect.optional_label)
                            .chain(effect.view_demands)
                            .copied()
                    })
                    .collect();
                if frame
                    .view_plan(packet.views()[view].id)
                    .is_some_and(|plan| {
                        !matches!(
                            plan.reconstruction,
                            super::ReconstructionMode::Identity
                                | super::ReconstructionMode::Spatial
                        )
                    })
                {
                    labels.extend([
                        super::post_process::DEPTH_LABEL,
                        VELOCITY_LABEL,
                        super::post_process::TEMPORAL_AA_DEMAND,
                        super::post_process::MOTION_VECTORS_DEMAND,
                    ]);
                }
                if frame.camera_post_process(view).bloom.is_some() {
                    labels.push(VELOCITY_LABEL);
                    labels.push(BLOOM_MASK_LABEL);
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
// Only window UNORM needs a transfer pass. Image targets retain their authored encoding.
fn presentation_intermediate(
    window: bool,
    format: wgpu::TextureFormat,
) -> Option<wgpu::TextureFormat> {
    use wgpu::TextureFormat::*;
    match (window, format) {
        (true, Rgba8Unorm | Bgra8Unorm) => Some(Rgba8UnormSrgb),
        (true, Rgb10a2Unorm | Rgba16Unorm) => Some(Rgba16Float),
        _ => None,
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
        let intermediate = presentation_intermediate(
            matches!(packet.target(), crate::RenderFrameTarget::Window(_)),
            target_format,
        );
        let target_format = intermediate.unwrap_or(target_format);
        let canvas = packet.world_canvas();

        let FrameRequirements {
            candidates,
            target_consumers,
            shared_consumers,
        } = requirements;
        let needs_hdr = passes.extract_views(world, packet, &shared_consumers)
            || packet.post_process_mode() == PostProcessMode::ReconstructOnly;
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
                gpu,
                (target_format, intermediate.is_some()),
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
            extras,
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
                &pass.scratch_textures(gpu, world, packet, target_extent, target_format),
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
        // Include direct 2D, canvas clears and all screen overlays in the transfer.
        let composite_target = output;
        let output = if intermediate.is_some() {
            let surface = graph.import("target.color");
            graph.add_pass(
                PassId("nara.present_srgb"),
                FrameNode::PresentSrgb,
                &[color],
                &[surface],
                last.as_slice(),
            );
            surface
        } else {
            output
        };
        Ok(Self {
            graph,
            scene,
            output,
            composite_target,
            shared_transients,
            extras,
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
            inspection: Arc::new(self.graph.inspect(&graph, &self.view_keys)),
            shared_outputs: self
                .shared_transients
                .iter()
                .filter(|shared| !shared.writers.is_empty())
                .map(|shared| shared.label)
                .collect(),
            declaration: Arc::new(self),
            pass_ids: graph.passes().iter().map(|pass| pass.id).collect(),
            graph,
        })
    }
}

struct DeclaredViews {
    graph: FrameGraph,
    shared_transients: Vec<SharedTransient>,
    extras: ViewExtras,
    view_keys: Vec<GraphResourceKey>,
    submission_textures: Vec<(GraphResourceKey, ResourceId)>,
    scene: ResourceId,
    output: ResourceId,
    color: ResourceId,
    last: Option<PassIndex>,
    history: Vec<HistoryGroup>,
    has_scoped_effect: bool,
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
    domain: Option<crate::gpu::RenderDomain>,
    seed: bool,
    index: usize,
    invocation: usize,
    id: PassId,
    stage: PostProcessStage,
    output: PooledTextureDescriptor,
    pub(super) view: Option<usize>,
    pub(super) labels: Vec<&'static str>,
    optional_label: Option<&'static str>,
    view_demands: &'static [&'static str],
    history: Option<HistoryGroup>,
    scratch: Result<Vec<PooledTextureDescriptor>, WgpuRenderError>,
}

struct PostChain<'a> {
    exposure: Option<ResourceId>,
    compact_bloom: bool,
    copy_output: bool,
    graph: &'a mut FrameGraph,
    extent: Extent2d,
    format: wgpu::TextureFormat,
    view: Option<usize>,
    color: ResourceId,
    last: Option<PassIndex>,
}

#[derive(Hash, PartialEq, Eq)]
struct SharedTransient {
    label: &'static str,
    descriptor: PooledTextureDescriptor,
    resource: ResourceId,
    writers: Vec<usize>,
    scope: Option<usize>,
}

pub use nara_render_settings::{GraphResourceKey, ViewStepId};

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
    plan: super::ResolvedViewPlan,
    extras: &'a mut ViewExtras,
    reactive: Option<super::RegionTexture>,
    pending_mask: Option<super::ReactiveMaskWrite>,
    reconstruction: Option<super::ReconstructionSources>,
    graph: &'a mut FrameGraph,
    shared_transients: &'a mut Vec<SharedTransient>,
    shared_consumers: &'a [&'static str],
    target_consumers: &'a [&'static str],
    effects: &'a [EffectCandidate],
    history: &'a mut Vec<HistoryGroup>,
    submission: Option<&'a SubmissionPlan>,
    submission_textures: &'a mut Vec<(GraphResourceKey, ResourceId)>,
    packet: &'a RenderFramePacket,
    isolated: bool,
    copy_reconstruct_output: bool,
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

fn append_overlay_scratch(
    graph: &mut FrameGraph,
    writes: &mut Vec<ResourceId>,
    descriptors: &[PooledTextureDescriptor],
) {
    writes.extend(
        descriptors
            .iter()
            .map(|descriptor| graph.scratch("overlay.scratch", *descriptor)),
    );
}

#[derive(Clone, Copy)]
pub(super) struct GraphBindings<'a> {
    histories: &'a [(ResourceId, Arc<TextureLease>)],
    plan: &'a FramePlan,
    slots: &'a [Arc<TextureLease>],
    output_root: ResourceId,
    output: RenderTargetView<'a>,
    submission: &'a SubmissionBindings,
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/frame_graph.rs"]
mod tests;
