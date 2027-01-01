use std::{
    any::Any,
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Weak},
};

use nara_asset::Handle;
use nara_ecs::World;
use nara_window::WindowId;

use crate::{
    ExtractedView, RenderFramePacket, RenderFrameTarget, RenderImage2d, RenderImageRegistration,
    RenderPresentationStamp, ViewDimension, ViewPipelineId,
    gpu::{
        GpuContext, PostProcessPass, PostProcessStage, SubmissionGraph, SubmissionPassContext,
        TextureLease, ViewPassResources, ViewStepId, WgpuImageOutput, WgpuRenderError,
        submission::{SubmissionDeclaration, SubmissionPlan},
    },
    graph::{GraphError, PassId},
};

use super::{RenderPass, RenderPassContext, RenderPresentationHook, RenderViewPass};

const MAX_PENDING_WINDOW_SUBMISSIONS: usize = 8;

fn consumer_query<'a>(
    frame: &'a RenderFramePacket,
    consumers: &'a [Vec<&'static str>],
) -> impl Fn(crate::RenderViewId, &'static str) -> bool + 'a {
    move |id, label| {
        frame
            .views()
            .iter()
            .zip(consumers)
            .any(|(view, labels)| view.id == id && labels.contains(&label))
    }
}

macro_rules! frame_hook {
    ($registry:ident, $hook:ident) => {
        $registry
            .views
            .iter_mut()
            .for_each(|(_, pass)| pass.$hook());
        $registry.overlays_mut().for_each(|pass| pass.$hook());
        $registry
            .post_process
            .iter_mut()
            .for_each(|entry| entry.pass.$hook());
    };
}

struct ImagePresentation {
    image: Handle<RenderImage2d>,
    stamp: RenderPresentationStamp,
    lifetime: ImagePresentationLifetime,
}

enum ImagePresentationLifetime {
    Registered(RenderImageRegistration),
    Leased(Weak<TextureLease>),
    External,
}

struct RegisteredEffect {
    id: PassId,
    pipeline: Option<ViewPipelineId>,
    stage: PostProcessStage,
    pass: Box<dyn PostProcessPass>,
}

struct WindowPresentation {
    stamp: RenderPresentationStamp,
    snapshots: super::TargetPresentations,
}

/// Device-local world renderers, post-process effects, and overlays.
///
/// A desktop plugin can initialize this registry as a `NonSend` during app configuration.
/// The presenter takes ownership when it creates the renderer. Offscreen hosts register on their
/// renderer directly. Each overlay loads and updates the final color attachment.
#[derive(Default)]
pub struct RenderPassRegistry {
    atlas_mounts: Vec<AtlasMount>,
    pub(in crate::gpu) producers:
        HashMap<Handle<RenderImage2d>, crate::gpu::producer::ProducerEntry>,
    overlays: Vec<(PassId, Box<dyn RenderPass>)>,
    views: Vec<(ViewPipelineId, Box<dyn RenderViewPass>)>,
    #[cfg(not(target_family = "wasm"))]
    view_transfers: HashMap<ViewPipelineId, crate::gpu::post_process::RenderViewPassTransfer>,
    view_overlays: Vec<(ViewDimension, PassId, Box<dyn RenderPass>)>,
    post_process: Vec<RegisteredEffect>,
    windows: HashMap<WindowId, VecDeque<WindowPresentation>>,
    image_outputs: VecDeque<ImagePresentation>,
}

struct AtlasMount {
    table: usize,
    id: u64,
    screen: bool,
    requested: u64,
    order: usize,
    share: u64,
}

impl RenderPassRegistry {
    /// A source image must also be registered with RenderImageTargets. Its producer
    /// replaces the normal scene graph and overlays for that target only.
    pub fn register_image_producer(
        &mut self,
        handle: Handle<RenderImage2d>,
        producer: impl crate::gpu::PersistentImageProducer + 'static,
    ) -> Result<(), WgpuRenderError> {
        let std::collections::hash_map::Entry::Vacant(entry) = self.producers.entry(handle) else {
            return Err(WgpuRenderError::InvalidTarget("duplicate image producer"));
        };
        entry.insert(crate::gpu::producer::ProducerEntry {
            producer: Box::new(producer),
            state: Default::default(),
        });
        Ok(())
    }

    /// Releases the committed image and detaches the producer from this device.
    pub fn remove_image_producer(
        &mut self,
        handle: Handle<RenderImage2d>,
    ) -> Option<Box<dyn crate::gpu::PersistentImageProducer>> {
        let mut entry = self.producers.remove(&handle)?;
        entry.clear();
        Some(entry.producer)
    }

    pub fn pipeline_cache_fingerprints(&self) -> impl Iterator<Item = [u8; 32]> + '_ {
        self.views
            .iter()
            .filter_map(|(_, pass)| pass.pipeline_cache_fingerprint())
    }

    /// Maximum number of abandoned offscreen image presentations kept before pruning.
    pub const MAX_RETAINED_IMAGE_OUTPUTS: usize = 64;

    pub fn register_view_pass(
        &mut self,
        pipeline: ViewPipelineId,
        pass: impl RenderViewPass + 'static,
    ) -> Result<(), WgpuRenderError> {
        if self.views.iter().any(|(id, _)| *id == pipeline) {
            return Err(WgpuRenderError::InvalidTarget(
                "a renderer already owns this view pipeline ID",
            ));
        }
        self.views.push((pipeline, Box::new(pass)));
        Ok(())
    }

    /// Opt an already registered, Send view renderer into background recording.
    /// Its extraction must capture all per-target inputs before recording begins.
    #[cfg(not(target_family = "wasm"))]
    pub fn enable_pipelined_view_pass<P: RenderViewPass + Send>(
        &mut self,
        pipeline: ViewPipelineId,
    ) -> Result<(), WgpuRenderError> {
        if self.view_pass_mut::<P>(pipeline).is_none() {
            return Err(WgpuRenderError::InvalidTarget("view pass type mismatch"));
        }
        self.view_transfers.insert(pipeline, |pass| {
            let pass: Box<dyn Any> = pass;
            pass.downcast::<P>().expect("registered view pass type")
        });
        Ok(())
    }

    /// Removes the renderer registered for `pipeline`.
    pub fn remove_view_pass(
        &mut self,
        pipeline: ViewPipelineId,
    ) -> Option<Box<dyn RenderViewPass>> {
        let index = self.views.iter().position(|(id, _)| *id == pipeline)?;
        #[cfg(not(target_family = "wasm"))]
        self.view_transfers.remove(&pipeline);
        let (_, mut pass) = self.views.remove(index);
        pass.on_removed();
        Some(pass)
    }

    pub(in crate::gpu) fn view_renderer(
        &self,
        pipeline: ViewPipelineId,
    ) -> Option<&dyn RenderViewPass> {
        self.views
            .iter()
            .find(|(id, _)| *id == pipeline)
            .map(|(_, pass)| pass.as_ref())
    }

    /// Accesses a registered view renderer to configure its extensions in place.
    pub fn view_pass_mut<P: RenderViewPass>(&mut self, pipeline: ViewPipelineId) -> Option<&mut P> {
        let pass: &mut dyn Any = self
            .views
            .iter_mut()
            .find(|(id, _)| *id == pipeline)?
            .1
            .as_mut();
        pass.downcast_mut()
    }

    pub(in crate::gpu) fn view_overlays(
        &self,
        dimension: ViewDimension,
    ) -> impl Iterator<Item = (usize, PassId, &dyn RenderPass)> {
        self.view_overlays
            .iter()
            .enumerate()
            .filter(move |(_, (target, _, _))| *target == dimension)
            .map(|(index, (_, id, pass))| (index, *id, pass.as_ref()))
    }

    pub(in crate::gpu) fn screen_overlays(
        &self,
    ) -> impl Iterator<Item = (usize, PassId, &dyn RenderPass)> {
        self.overlays
            .iter()
            .enumerate()
            .map(|(index, (id, pass))| (index, *id, pass.as_ref()))
    }

    pub(in crate::gpu) fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (pipeline, view): (ViewPipelineId, &ExtractedView),
        step: ViewStepId,
        bindings: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.views
            .iter_mut()
            .find(|(id, _)| *id == pipeline)
            .map(|(_, pass)| pass)
            .ok_or(WgpuRenderError::InvalidTarget(
                "unregistered renderer in the frame plan",
            ))?
            .record(context, view, step, bindings)
    }

    /// Runs effects in registration order within their stage, once per target or scoped view.
    pub fn register_post_process(
        &mut self,
        id: PassId,
        stage: PostProcessStage,
        pass: impl PostProcessPass + 'static,
    ) -> Result<(), GraphError> {
        self.register_effect(None, id, stage, pass)
    }

    /// Runs a camera effect only on views routed to `pipeline`.
    /// The same pass ID can be registered independently on another pipeline.
    pub fn register_pipeline_post_process(
        &mut self,
        pipeline: ViewPipelineId,
        id: PassId,
        stage: PostProcessStage,
        pass: impl PostProcessPass + 'static,
    ) -> Result<(), GraphError> {
        self.register_effect(Some(pipeline), id, stage, pass)
    }

    fn register_effect(
        &mut self,
        pipeline: Option<ViewPipelineId>,
        id: PassId,
        stage: PostProcessStage,
        pass: impl PostProcessPass + 'static,
    ) -> Result<(), GraphError> {
        if self
            .post_process
            .iter()
            .any(|entry| entry.id == id && entry.pipeline == pipeline)
        {
            return Err(GraphError::DuplicatePass(id));
        }
        self.post_process.push(RegisteredEffect {
            id,
            pipeline,
            stage,
            pass: Box::new(pass),
        });
        Ok(())
    }

    pub fn remove_post_process(&mut self, id: PassId) -> Option<Box<dyn PostProcessPass>> {
        let index = self
            .post_process
            .iter()
            .position(|entry| entry.pipeline.is_none() && entry.id == id)?;
        Some(self.post_process.remove(index).pass)
    }

    pub fn remove_pipeline_post_process(
        &mut self,
        pipeline: ViewPipelineId,
        id: PassId,
    ) -> Option<Box<dyn PostProcessPass>> {
        let index = self
            .post_process
            .iter()
            .position(|entry| entry.pipeline == Some(pipeline) && entry.id == id)?;
        Some(self.post_process.remove(index).pass)
    }

    /// Accesses a registered effect to edit its runtime parameters and preserve its GPU caches.
    pub fn post_process_mut<P: PostProcessPass>(&mut self, id: PassId) -> Option<&mut P> {
        let entry = self
            .post_process
            .iter_mut()
            .find(|entry| entry.pipeline.is_none() && entry.id == id)?;
        let pass: &mut dyn std::any::Any = entry.pass.as_mut();
        pass.downcast_mut()
    }

    /// Iterates registered post-process passes in registration order.
    pub fn post_processes(
        &self,
    ) -> impl Iterator<
        Item = (
            usize,
            PassId,
            PostProcessStage,
            Option<ViewPipelineId>,
            &dyn PostProcessPass,
        ),
    > {
        self.post_process.iter().enumerate().map(|(index, entry)| {
            (
                index,
                entry.id,
                entry.stage,
                entry.pipeline,
                entry.pass.as_ref(),
            )
        })
    }

    pub(in crate::gpu) fn effect_mut(&mut self, index: usize) -> &mut dyn PostProcessPass {
        self.post_process[index].pass.as_mut()
    }

    #[cfg(target_family = "wasm")]
    pub fn supports_pipelined_execution(&self) -> bool {
        false
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn supports_pipelined_execution(&self) -> bool {
        self.producers.values().all(|entry| {
            entry.producer.supports_pipelined_execution()
                && entry.producer.pipelined_transfer().is_some()
        }) && self
            .overlays
            .iter()
            .all(|(_, p)| p.supports_pipelined_execution() && p.pipelined_transfer().is_some())
            && self.view_overlays.iter().all(|(_, _, p)| {
                p.supports_pipelined_execution() && p.pipelined_transfer().is_some()
            })
            && self.views.iter().all(|(id, p)| {
                if self.view_transfers.contains_key(id) {
                    return true;
                }
                p.supports_pipelined_execution() && p.pipelined_transfer().is_some()
            })
            && self.post_process.iter().all(|p| {
                p.pass.supports_pipelined_execution() && p.pass.pipelined_transfer().is_some()
            })
    }

    #[cfg(not(target_family = "wasm"))]
    pub(in crate::gpu) fn into_thread_passes(self) -> crate::gpu::renderer::ThreadPasses {
        assert!(self.supports_pipelined_execution());
        let producers = self
            .producers
            .into_iter()
            .map(|(id, entry)| {
                let transfer = entry
                    .producer
                    .pipelined_transfer()
                    .expect("opted-in producer");
                (id, transfer(entry.producer), entry.state)
            })
            .collect::<Vec<_>>();
        let overlays = self
            .overlays
            .into_iter()
            .map(|(id, p)| (id, p.pipelined_transfer().expect("opted-in overlay")(p)))
            .collect::<Vec<_>>();
        let views = self
            .views
            .into_iter()
            .map(|(id, p)| {
                (
                    id,
                    match self.view_transfers.get(&id) {
                        Some(transfer) => transfer(p),
                        None => p.pipelined_transfer().expect("opted-in view")(p),
                    },
                )
            })
            .collect::<Vec<_>>();
        let view_overlays = self
            .view_overlays
            .into_iter()
            .map(|(d, id, p)| {
                (
                    d,
                    id,
                    p.pipelined_transfer().expect("opted-in view overlay")(p),
                )
            })
            .collect::<Vec<_>>();
        let effects = self
            .post_process
            .into_iter()
            .map(|p| {
                (
                    p.id,
                    p.pipeline,
                    p.stage,
                    p.pass.pipelined_transfer().expect("opted-in effect")(p.pass),
                )
            })
            .collect::<Vec<_>>();
        Box::new(move || Self {
            producers: producers
                .into_iter()
                .map(|(id, producer, state)| {
                    (id, crate::gpu::producer::ProducerEntry { producer, state })
                })
                .collect(),
            atlas_mounts: self.atlas_mounts,
            view_transfers: self.view_transfers,
            windows: self.windows,
            image_outputs: self.image_outputs,
            overlays: overlays
                .into_iter()
                .map(|(id, p)| (id, p as Box<dyn RenderPass>))
                .collect(),
            views: views
                .into_iter()
                .map(|(id, p)| (id, p as Box<dyn RenderViewPass>))
                .collect(),
            view_overlays: view_overlays
                .into_iter()
                .map(|(d, id, p)| (d, id, p as Box<dyn RenderPass>))
                .collect(),
            post_process: effects
                .into_iter()
                .map(|(id, pipeline, stage, pass)| RegisteredEffect {
                    id,
                    pipeline,
                    stage,
                    pass,
                })
                .collect(),
        })
    }

    fn atlas_owners(&self) -> impl Iterator<Item = ((usize, u64), PassId)> + '_ {
        self.overlays
            .iter()
            .map(|(id, pass)| (*id, pass))
            .chain(self.view_overlays.iter().map(|(_, id, pass)| (*id, pass)))
            .filter_map(|(id, pass)| Some((pass.atlas_owner()?, id)))
    }

    fn validate_atlas_owners(
        &self,
        incoming: impl IntoIterator<Item = ((usize, u64), PassId)>,
    ) -> Result<(), GraphError> {
        let mut owners = HashMap::new();
        for (owner, incoming) in self.atlas_owners().chain(incoming) {
            if let Some(existing) = owners.insert(owner, incoming) {
                return Err(GraphError::AtlasOwnerConflict {
                    owner,
                    existing,
                    incoming,
                });
            }
        }
        Ok(())
    }

    pub fn register_overlay(
        &mut self,
        id: PassId,
        pass: impl RenderPass + 'static,
    ) -> Result<(), GraphError> {
        if self.overlay_ids().any(|previous| previous == id) {
            return Err(GraphError::DuplicatePass(id));
        }
        self.validate_atlas_owners(pass.atlas_owner().map(|owner| (owner, id)))?;
        self.overlays.push((id, Box::new(pass)));
        Ok(())
    }

    pub fn remove_overlay(&mut self, id: PassId) -> Option<Box<dyn RenderPass>> {
        let index = self.overlays.iter().position(|(key, _)| *key == id)?;
        Some(self.overlays.remove(index).1)
    }

    /// Draws after each matching world view, before compositing and screen overlays.
    /// A pass can use the view renderer's depth attachment when one is published.
    pub fn register_view_overlay(
        &mut self,
        dimension: ViewDimension,
        id: PassId,
        pass: impl RenderPass + 'static,
    ) -> Result<(), GraphError> {
        if self
            .view_overlays
            .iter()
            .any(|(_, previous, _)| *previous == id)
        {
            return Err(GraphError::DuplicatePass(id));
        }
        self.validate_atlas_owners(pass.atlas_owner().map(|owner| (owner, id)))?;
        self.view_overlays.push((dimension, id, Box::new(pass)));
        Ok(())
    }

    pub fn remove_view_overlay(&mut self, id: PassId) -> Option<Box<dyn RenderPass>> {
        let index = self
            .view_overlays
            .iter()
            .position(|(_, key, _)| *key == id)?;
        Some(self.view_overlays.remove(index).2)
    }

    /// Whether any screen overlay is registered, independent of view overlays.
    pub fn has_overlays(&self) -> bool {
        !self.overlays.is_empty()
    }

    pub fn overlay_ids(&self) -> impl Iterator<Item = PassId> + '_ {
        self.overlays.iter().map(|(id, _)| *id)
    }

    /// Captures overlays for a manually managed destination.
    pub fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.for_each_overlay(frame, |pass| pass.prepare(world, frame));
    }

    pub(in crate::gpu) fn for_each_overlay(
        &mut self,
        frame: &RenderFramePacket,
        mut visit: impl FnMut(&mut dyn RenderPass),
    ) {
        for (_, pass) in &mut self.overlays {
            visit(pass.as_mut());
        }
        for (dimension, _, pass) in &mut self.view_overlays {
            if frame
                .views()
                .iter()
                .any(|view| view.dimension() == *dimension)
            {
                visit(pass.as_mut());
            }
        }
    }

    pub(in crate::gpu) fn collect_post_process_errors(
        &self,
        errors: &mut Vec<crate::gpu::PostProcessShaderDiagnostic>,
    ) {
        for entry in &self.post_process {
            entry.pass.collect_diagnostics(errors);
        }
    }

    pub(in crate::gpu) fn collect_mip_demands(
        &self,
        out: &mut Vec<nara_render_settings::ImageMipDemand>,
    ) {
        for (_, pass) in &self.views {
            pass.collect_mip_demands(out);
        }
    }

    pub(in crate::gpu) fn collect_telemetry(
        &self,
        telemetry: &mut crate::gpu::GpuTelemetry,
        errors: &mut crate::gpu::RenderShaderErrors,
    ) {
        telemetry.gpu_driven_stats.clear();
        errors.material_pipeline_errors.clear();
        errors.custom_post_process_errors.clear();
        for (_, pass) in &self.views {
            pass.collect_telemetry(telemetry, errors);
        }
        self.collect_post_process_errors(&mut errors.custom_post_process_errors);
    }

    pub(in crate::gpu) fn extract_views(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        shared_consumers: &[Vec<&'static str>],
    ) -> bool {
        let mut needs_hdr = false;
        let has_consumer = consumer_query(frame, shared_consumers);
        let inherits_effects = frame.post_process_mode() == crate::PostProcessMode::Inherit;
        for (pipeline, pass) in &mut self.views {
            let scoped = frame.for_pipeline(world, *pipeline);
            if !scoped.views().is_empty() {
                pass.extract(world, &scoped, &has_consumer);
                needs_hdr |= pass.requires_linear_scene() || inherits_effects && pass.needs_hdr();
            }
        }
        needs_hdr
    }

    pub(in crate::gpu) fn frame_image_reads(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        gpu: &GpuContext,
        shared_consumers: &[Vec<&'static str>],
        mut read: impl FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        if let RenderFrameTarget::Image(image) = frame.target()
            && self.producers.contains_key(&image.image())
        {
            return Ok(());
        }
        for (_, pass) in &self.overlays {
            pass.frame_image_reads(world, frame, &mut read)?;
        }
        for (dimension, _, pass) in &self.view_overlays {
            if frame.views().iter().any(|v| v.dimension() == *dimension) {
                pass.frame_image_reads(world, frame, &mut read)?;
            }
        }
        let has_consumer = consumer_query(frame, shared_consumers);
        for (pipeline, pass) in &mut self.views {
            let scoped = frame.for_pipeline(world, *pipeline);
            if !scoped.views().is_empty() {
                pass.frame_image_reads(world, &scoped, gpu.device(), &has_consumer, &mut read)?;
            }
        }
        Ok(())
    }

    pub(in crate::gpu) fn begin_view_frame(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
    ) {
        for (pipeline, pass) in &mut self.views {
            let scoped: Vec<_> = frames
                .iter()
                .map(|frame| frame.for_pipeline(world, *pipeline))
                .collect();
            let packets: Vec<_> = scoped.iter().map(std::borrow::Cow::as_ref).collect();
            pass.begin_frame(world, &packets);
        }
    }

    pub(in crate::gpu) fn begin_view_target(
        &mut self,
        routes: &[ViewPipelineId],
        frame: &RenderFramePacket,
    ) {
        for (pipeline, pass) in &mut self.views {
            if routes.contains(pipeline) {
                pass.begin_target(frame.target());
            }
        }
    }

    pub(in crate::gpu) fn plan_submission(
        &self,
        world: &World,
        frames: &[&RenderFramePacket],
    ) -> Result<SubmissionPlan, WgpuRenderError> {
        let mut declaration = SubmissionDeclaration::default();
        let mut seen = HashSet::new();
        for view in frames.iter().flat_map(|frame| frame.views()) {
            let pipeline = view.pipeline(world);
            if seen.insert(pipeline)
                && let Some(pass) = self.view_renderer(pipeline)
            {
                pass.plan_submission(&mut SubmissionGraph {
                    declaration: &mut declaration,
                    pipeline,
                })?;
            }
        }
        declaration.compile()
    }

    pub(in crate::gpu) fn record_submission(
        &mut self,
        context: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let node = context.pass.node;
        self.views
            .iter_mut()
            .find(|(id, _)| *id == node.pipeline)
            .map(|(_, pass)| pass)
            .ok_or(WgpuRenderError::InvalidTarget(
                "unregistered renderer in the submission graph",
            ))?
            .record_submission(context, node.step)
    }

    /// Divide a renderer-wide budget once, even when multiple overlays share a table.
    pub fn apply_overlay_budget(
        &mut self,
        bytes: Option<u64>,
        pressure: nara_core::MemoryPressureLevel,
    ) {
        use nara_core::MemoryPressureLevel::*;
        let scale = |n: u64| match pressure {
            Nominal => n,
            Elevated => n.div_ceil(2),
            Critical => n.div_ceil(4),
        };
        let mut mounts = std::mem::take(&mut self.atlas_mounts);
        mounts.clear();
        for pass in self.overlays_mut() {
            pass.atlas_mounts(&mut |table, id, screen, requested| {
                mounts.push(AtlasMount {
                    table,
                    id,
                    screen,
                    requested,
                    order: mounts.len(),
                    share: 0,
                });
            });
        }
        mounts.sort_unstable_by_key(|m| (m.table, m.id, m.order));
        mounts.dedup_by_key(|m| (m.table, m.id));
        mounts.sort_unstable_by_key(|m| (!m.screen, m.id, m.order));
        let mut remaining = bytes.map(scale);
        let mut count = mounts.iter().filter(|m| m.requested > 0).count() as u64;
        for m in &mut mounts {
            if m.requested == 0 {
                continue;
            }
            m.share = if let Some(left) = &mut remaining {
                let minimum = super::traits::MIN_GLYPH_ATLAS_BYTES;
                let active = count.min(*left / minimum);
                let share = if active == 0 {
                    0
                } else {
                    left.div_ceil(active).min(m.requested)
                };
                *left -= share;
                share
            } else {
                scale(m.requested)
            };
            count -= 1;
        }
        mounts.sort_unstable_by_key(|m| (m.table, m.id));
        for pass in self.overlays_mut() {
            pass.apply_atlas_shares(&|table, id| {
                mounts
                    .binary_search_by_key(&(table, id), |m| (m.table, m.id))
                    .map_or(0, |index| mounts[index].share)
            });
        }
        self.atlas_mounts = mounts;
    }

    pub(in crate::gpu) fn begin_overlays(&mut self) {
        self.overlays_mut().for_each(|pass| pass.begin_frame());
        self.post_process
            .iter_mut()
            .for_each(|entry| entry.pass.begin_frame());
    }

    pub(in crate::gpu) fn begin_frame_extraction(
        &mut self,
        gpu: &GpuContext,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        for entry in &mut self.post_process {
            entry.pass.begin_planning();
        }
        for (pipeline, pass) in &mut self.views {
            pass.prepare_device(gpu);
            let scoped: Vec<_> = frames
                .iter()
                .map(|frame| frame.for_pipeline(world, *pipeline))
                .collect();
            let packets: Vec<_> = scoped.iter().map(std::borrow::Cow::as_ref).collect();
            pass.begin_frame_extraction(world, &packets, complete);
        }
    }

    pub(in crate::gpu) fn finish_frame_extraction(&mut self, submitted: bool) {
        for (_, pass) in &mut self.views {
            pass.finish_frame_extraction(submitted);
        }
    }

    pub(in crate::gpu) fn finish_unpresented_target(
        &mut self,
        frame: &RenderFramePacket,
        submitted: bool,
    ) {
        for (_, pass) in &mut self.views {
            pass.finish_unpresented_target(frame, submitted);
        }
    }

    pub fn has_startup_prewarm(&self) -> bool {
        self.views
            .iter()
            .any(|(_, pass)| pass.has_startup_prewarm())
    }

    pub(in crate::gpu) fn prepare_draw_pipelines(
        &mut self,
        gpu: &GpuContext,
    ) -> Result<(), WgpuRenderError> {
        for (_, pass) in &mut self.views {
            pass.prepare_draw_pipelines(gpu)?;
        }
        Ok(())
    }

    pub(in crate::gpu) fn step_startup_prewarm(
        &mut self,
        gpu: &GpuContext,
        budget: Option<usize>,
    ) -> Result<Option<crate::gpu::PsoPrewarmReport>, WgpuRenderError> {
        for (_, pass) in &mut self.views {
            if let Some(progress) = pass.step_startup_prewarm(gpu, budget)? {
                return Ok(Some(progress));
            }
        }
        Ok(None)
    }

    pub(crate) fn abort_frame(&mut self) {
        for entry in self.producers.values_mut() {
            entry.abort();
        }
        frame_hook!(self, abort_frame);
    }

    /// Transfers registrations from another registry after validating the complete batch.
    pub fn append(&mut self, pending: &mut Self) -> Result<(), WgpuRenderError> {
        if let Some(id) = pending
            .overlay_ids()
            .find(|id| self.overlay_ids().any(|old| old == *id))
        {
            return Err(GraphError::DuplicatePass(id).into());
        }
        if pending
            .views
            .iter()
            .any(|(pipeline, _)| self.views.iter().any(|(existing, _)| existing == pipeline))
        {
            return Err(WgpuRenderError::InvalidTarget(
                "a renderer already owns this view pipeline ID",
            ));
        }
        if let Some((_, id, _)) = pending.view_overlays.iter().find(|(_, id, _)| {
            self.view_overlays
                .iter()
                .any(|(_, previous, _)| previous == id)
        }) {
            return Err(GraphError::DuplicatePass(*id).into());
        }
        if let Some(entry) = pending.post_process.iter().find(|entry| {
            self.post_process.iter().any(|registered| {
                registered.id == entry.id && registered.pipeline == entry.pipeline
            })
        }) {
            return Err(GraphError::DuplicatePass(entry.id).into());
        }
        if pending
            .producers
            .keys()
            .any(|key| self.producers.contains_key(key))
        {
            return Err(WgpuRenderError::InvalidTarget("duplicate image producer"));
        }
        self.validate_atlas_owners(pending.atlas_owners())?;
        self.producers.extend(pending.producers.drain());
        #[cfg(not(target_family = "wasm"))]
        self.view_transfers.extend(pending.view_transfers.drain());
        self.views.append(&mut pending.views);
        self.overlays.append(&mut pending.overlays);
        self.view_overlays.append(&mut pending.view_overlays);
        self.post_process.append(&mut pending.post_process);
        Ok(())
    }

    pub(in crate::gpu) fn record_overlay(
        &mut self,
        index: usize,
        for_view: bool,
        context: &mut RenderPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let pass = if for_view {
            self.view_overlays.get_mut(index).map(|(_, _, pass)| pass)
        } else {
            self.overlays.get_mut(index).map(|(_, pass)| pass)
        }
        .ok_or(WgpuRenderError::InvalidTarget(
            "unregistered overlay in the frame plan",
        ))?;
        pass.execute(context)
    }

    pub fn clear_caches(&mut self) {
        self.windows.clear();
        // Published images remain tracked until the owner can withdraw their snapshots from World.
        for entry in self.producers.values_mut() {
            entry.clear();
        }
        frame_hook!(self, clear_caches);
    }

    /// Publishes a successfully displayed window using its packet from the render report.
    pub fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        let Some(window) = frame.presentation_window() else {
            return Ok(());
        };
        let Some(presentation) = self.take_window_submission(window.id, frame.presentation_stamp())
        else {
            return Ok(());
        };
        self.commit_window(world, frame, window.id, presentation)
    }

    pub(in crate::gpu) fn publish_window(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        let window = frame
            .presentation_window()
            .ok_or(WgpuRenderError::StaleSubmission)?
            .id;
        let presentation = self
            .take_window_submission(window, frame.presentation_stamp())
            .ok_or(WgpuRenderError::StaleSubmission)?;
        self.commit_window(world, frame, window, presentation)
    }

    fn commit_window(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
        window: WindowId,
        presentation: WindowPresentation,
    ) -> Result<(), WgpuRenderError> {
        let prepared = self
            .hooks()
            .try_for_each(|hook| hook.on_presented(world, frame));
        if let Err(error) = prepared {
            self.on_surface_invalidated(world, window);
            return Err(error);
        }
        presentation.snapshots.publish(world, frame);
        Ok(())
    }

    /// Releases a submitted window frame that the host will never display.
    pub fn discard_window_submission(&mut self, window: WindowId, stamp: RenderPresentationStamp) {
        if self.take_window_submission(window, stamp).is_some() {
            self.notify_window_discarded(window, stamp);
        }
    }

    fn take_window_submission(
        &mut self,
        window: WindowId,
        stamp: RenderPresentationStamp,
    ) -> Option<WindowPresentation> {
        let pending = self.windows.get_mut(&window)?;
        let index = pending
            .iter()
            .position(|candidate| candidate.stamp == stamp)?;
        let presentation = pending.remove(index);
        if pending.is_empty() {
            self.windows.remove(&window);
        }
        presentation
    }

    fn notify_window_discarded(&mut self, window: WindowId, stamp: RenderPresentationStamp) {
        for hook in self.hooks() {
            hook.on_window_discarded(window, stamp);
        }
    }

    /// Remove replaced entries once, preserving submission order for the remaining leases.
    pub(in crate::gpu) fn begin_publication(
        &mut self,
        replacing: &std::collections::HashSet<Handle<RenderImage2d>>,
    ) {
        self.image_outputs.retain(|p| !replacing.contains(&p.image));
    }

    pub(in crate::gpu) fn on_submitted(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        output: Option<&WgpuImageOutput>,
    ) {
        match (frame.presentation_window(), frame.target()) {
            (Some(window), _) => {
                let mut snapshots = super::TargetPresentations::default();
                for hook in self.hooks() {
                    hook.on_window_submitted(world, frame);
                    hook.collect_target_presentation(frame, &mut snapshots);
                }
                let pending = self.windows.entry(window.id).or_default();
                pending.push_back(WindowPresentation {
                    stamp: frame.presentation_stamp(),
                    snapshots,
                });
                if pending.len() > MAX_PENDING_WINDOW_SUBMISSIONS
                    && let Some(discarded) = pending.pop_front()
                {
                    self.notify_window_discarded(window.id, discarded.stamp);
                }
            }
            (None, RenderFrameTarget::Image(image)) => {
                let registration = frame.image_registration();
                if registration.is_some_and(|registration| !registration.is_live()) {
                    self.finish_unpresented_target(frame, true);
                    return;
                }
                let image = image.image();
                let lifetime = if let Some(registration) = registration {
                    ImagePresentationLifetime::Registered(registration.clone())
                } else if let Some(output) = output {
                    ImagePresentationLifetime::Leased(Arc::downgrade(&output.0))
                } else {
                    ImagePresentationLifetime::External
                };
                self.image_outputs.push_back(ImagePresentation {
                    image,
                    stamp: frame.presentation_stamp(),
                    lifetime,
                });
                let mut snapshots = super::TargetPresentations::default();
                for hook in self.hooks() {
                    hook.on_image_submitted(world, frame);
                    hook.collect_target_presentation(frame, &mut snapshots);
                }
                snapshots.publish(world, frame);
            }
            (None, RenderFrameTarget::Window(_)) => {
                unreachable!("window packet has window metadata")
            }
        }
    }

    pub(in crate::gpu) fn prune_image_presentations(
        &mut self,
        world: &World,
        mut retire_history: impl FnMut(Handle<RenderImage2d>),
    ) {
        // Producers may own pooled slots even after an aborted first update or after
        // the presentation history has been pruned. Follow their own registration.
        for entry in self.producers.values_mut() {
            if entry
                .state
                .registration
                .as_ref()
                .is_some_and(|r| !r.is_live())
            {
                entry.clear();
            }
        }
        let mut retired = Vec::new();
        self.image_outputs.retain(|p| {
            if matches!(&p.lifetime,ImagePresentationLifetime::Registered(reg) if !reg.is_live()) {
                retired.push((p.image, p.stamp));
                false
            } else {
                true
            }
        });
        let mut excess = self
            .image_outputs
            .len()
            .saturating_sub(Self::MAX_RETAINED_IMAGE_OUTPUTS);
        self.image_outputs.retain(|p|{
            if excess>0 && matches!(&p.lifetime,ImagePresentationLifetime::Leased(lease) if lease.strong_count()==0) {
                excess-=1;retired.push((p.image,p.stamp));false
            } else {true}
        });
        for (image, stamp) in retired {
            self.notify_image_invalidated(world, image, Some(stamp));
            retire_history(image);
        }
    }

    pub fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        self.windows.remove(&window);
        for hook in self.hooks() {
            hook.on_surface_invalidated(world, window);
        }
    }

    pub(in crate::gpu) fn on_image_invalidated(
        &mut self,
        world: &World,
        image: Handle<RenderImage2d>,
    ) {
        if let Some(entry) = self.producers.get_mut(&image) {
            entry.clear();
        }
        self.image_outputs
            .retain(|presented| presented.image != image);
        self.notify_image_invalidated(world, image, None);
    }

    fn notify_image_invalidated(
        &mut self,
        world: &World,
        image: Handle<RenderImage2d>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        for hook in self.hooks() {
            hook.on_image_invalidated(world, image, stamp);
        }
    }

    /// Notifies presentation hooks that all published image targets were invalidated.
    pub fn revoke_image_presentations(&mut self, world: &mut World) {
        for presented in std::mem::take(&mut self.image_outputs) {
            self.notify_image_invalidated(world, presented.image, Some(presented.stamp));
        }
    }

    pub fn on_surface_detached(&mut self, world: &mut World) {
        self.windows.clear();
        for hook in self.hooks() {
            hook.on_surface_detached(world);
        }
    }

    pub fn sync_window_input(&mut self, world: &mut World) {
        for hook in self.hooks() {
            hook.sync_window_input(world);
        }
    }

    fn overlays_mut(&mut self) -> impl Iterator<Item = &mut Box<dyn RenderPass>> {
        self.overlays
            .iter_mut()
            .map(|(_, pass)| pass)
            .chain(self.view_overlays.iter_mut().map(|(_, _, pass)| pass))
    }

    fn hooks(&mut self) -> impl Iterator<Item = &mut dyn RenderPresentationHook> {
        // Split the borrows so overlay and view hooks share one iterator.
        self.overlays
            .iter_mut()
            .map(|(_, pass)| pass)
            .chain(self.view_overlays.iter_mut().map(|(_, _, pass)| pass))
            .filter_map(|pass| pass.presentation_hook())
            .chain(
                self.views
                    .iter_mut()
                    .filter_map(|(_, pass)| pass.presentation_hook()),
            )
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/pass/registry.rs"]
mod tests;
