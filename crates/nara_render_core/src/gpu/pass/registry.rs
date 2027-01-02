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

mod execution;
#[cfg(not(target_family = "wasm"))]
mod native;
mod presentation;

const MAX_PENDING_WINDOW_SUBMISSIONS: usize = 8;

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

type ReconstructionFactory = fn() -> Box<dyn crate::gpu::ReconstructionPass>;

struct OverlayMaskCache<P = wgpu::RenderPipeline> {
    epoch: crate::gpu::GpuEpoch,
    entries: HashMap<
        wgpu::TextureFormat,
        (
            P,
            crate::gpu::BindingCache<wgpu::TextureView, wgpu::BindGroup>,
        ),
    >,
}

impl<P> OverlayMaskCache<P> {
    fn get_or_insert_with(
        slot: &mut Option<Self>,
        epoch: crate::gpu::GpuEpoch,
        format: wgpu::TextureFormat,
        create: impl FnOnce() -> P,
    ) -> &mut (
        P,
        crate::gpu::BindingCache<wgpu::TextureView, wgpu::BindGroup>,
    ) {
        if slot.as_ref().is_some_and(|cache| cache.epoch != epoch) {
            *slot = None;
        }
        let cache = slot.get_or_insert_with(|| Self {
            epoch,
            entries: HashMap::new(),
        });
        cache
            .entries
            .entry(format)
            .or_insert_with(|| (create(), Default::default()))
    }
}

/// Device-local world renderers, post-process effects, and overlays.
///
/// A desktop plugin can initialize this registry as a `NonSend` during app configuration.
/// The presenter takes ownership when it creates the renderer. Offscreen hosts register on their
/// renderer directly. Each overlay loads and updates the final color attachment.
#[derive(Default)]
pub struct RenderPassRegistry {
    overlay_mask: Option<OverlayMaskCache>,
    pub(in crate::gpu) receipts: Vec<(WindowId, RenderPresentationStamp, bool)>,
    #[cfg(not(target_family = "wasm"))]
    adapters: native::Adapters,
    #[cfg(not(target_family = "wasm"))]
    native_reconstruction: Option<Box<dyn crate::gpu::NativeReconstructionDispatcher>>,
    reconstruction: Option<Box<dyn crate::gpu::ReconstructionPass>>,
    reconstruction_factory: Option<ReconstructionFactory>,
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
    pub fn set_reconstruction_factory(&mut self, factory: ReconstructionFactory) {
        self.reconstruction_factory = Some(factory);
    }
    pub(in crate::gpu) fn initialize_reconstruction(&mut self) {
        if self.reconstruction.is_none()
            && let Some(create) = self.reconstruction_factory
        {
            self.reconstruction = Some(create());
        }
    }
    pub fn register_reconstruction(
        &mut self,
        pass: impl crate::gpu::ReconstructionPass,
    ) -> Result<(), WgpuRenderError> {
        if self.reconstruction.is_some() {
            return Err(WgpuRenderError::InvalidTarget(
                "duplicate reconstruction pass",
            ));
        }
        self.reconstruction = Some(Box::new(pass));
        Ok(())
    }
    pub fn reconstruction(&self) -> Option<&dyn crate::gpu::ReconstructionPass> {
        self.reconstruction.as_deref()
    }
    pub fn reconstruction_mut(&mut self) -> Option<&mut dyn crate::gpu::ReconstructionPass> {
        self.reconstruction.as_deref_mut()
    }

    pub fn record_reconstruction(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        binding: crate::gpu::ReconstructionBinding<'_>,
    ) -> Result<(), WgpuRenderError> {
        let pass = self
            .reconstruction
            .as_deref_mut()
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing reconstruction pass",
            ))?;
        pass.record(
            crate::gpu::ReconstructionContext {
                device,
                encoder,
                #[cfg(not(target_family = "wasm"))]
                native: self.native_reconstruction.as_deref_mut(),
            },
            binding,
        )
    }
    /// Install a thread-local adapter dispatcher alongside the reconstruction pass.
    #[cfg(not(target_family = "wasm"))]
    pub fn install_native_reconstruction<T: crate::gpu::NativeReconstructionDispatcher>(
        &mut self,
        registry: T,
    ) -> Result<(), WgpuRenderError> {
        if self.native_reconstruction.is_some() {
            return Err(WgpuRenderError::InvalidTarget(
                "duplicate native reconstruction registry",
            ));
        }
        self.native_reconstruction = Some(Box::new(registry));
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn native_reconstruction_mut(
        &mut self,
    ) -> Option<&mut dyn crate::gpu::NativeReconstructionDispatcher> {
        self.native_reconstruction.as_deref_mut()
    }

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
        self.reconstruction
            .as_ref()
            .is_none_or(|p| p.supports_pipelined_execution())
            && self.native_reconstruction.is_none()
            && self.producers.values().all(|entry| {
                entry.producer.supports_pipelined_execution()
                    && entry.producer.pipelined_transfer().is_some()
            })
            && self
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
        let reconstruction = self
            .reconstruction
            .map(|p| p.into_thread_pass().expect("opted-in reconstruction"));
        Box::new(move || Self {
            adapters: Default::default(),
            native_reconstruction: None,
            reconstruction: reconstruction.map(|restore| restore()),
            reconstruction_factory: self.reconstruction_factory,
            producers: producers
                .into_iter()
                .map(|(id, producer, state)| {
                    (id, crate::gpu::producer::ProducerEntry { producer, state })
                })
                .collect(),
            atlas_mounts: self.atlas_mounts,
            view_transfers: self.view_transfers,
            overlay_mask: self.overlay_mask,
            receipts: self.receipts,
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
        if self.reconstruction.is_some() && pending.reconstruction.is_some() {
            return Err(WgpuRenderError::InvalidTarget(
                "duplicate reconstruction pass",
            ));
        }
        #[cfg(not(target_family = "wasm"))]
        if pending.native_reconstruction.is_some() {
            if self.native_reconstruction.is_some() {
                return Err(WgpuRenderError::InvalidTarget(
                    "duplicate native reconstruction registry",
                ));
            }
            self.adapters = std::mem::take(&mut pending.adapters);
            self.native_reconstruction = pending.native_reconstruction.take();
        }
        if let Some(pass) = pending.reconstruction.take() {
            self.reconstruction = Some(pass);
        }
        self.producers.extend(pending.producers.drain());
        #[cfg(not(target_family = "wasm"))]
        self.view_transfers.extend(pending.view_transfers.drain());
        if let Some(factory) = pending.reconstruction_factory.take() {
            self.reconstruction_factory = Some(factory);
        }
        self.views.append(&mut pending.views);
        self.overlays.append(&mut pending.overlays);
        self.view_overlays.append(&mut pending.view_overlays);
        self.post_process.append(&mut pending.post_process);
        Ok(())
    }

    fn overlays_mut(&mut self) -> impl Iterator<Item = &mut Box<dyn RenderPass>> {
        self.overlays
            .iter_mut()
            .map(|(_, pass)| pass)
            .chain(self.view_overlays.iter_mut().map(|(_, _, pass)| pass))
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/pass/registry.rs"]
mod tests;
