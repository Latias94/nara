use std::{
    any::{Any, TypeId},
    collections::HashMap,
};

use nara_asset::Handle;
use nara_ecs::World;
use nara_window::WindowId;

use crate::{
    Extent2d, ExtractedView, RenderFramePacket, RenderImage2d, RenderViewId,
    gpu::{
        GpuContext, GpuTelemetry, PooledTextureDescriptor, RenderShaderErrors, SubmissionGraph,
        SubmissionPassContext, ViewGraph, ViewPassResources, ViewStepId, WgpuRenderError,
    },
};

use super::RenderPassContext;

/// Records GPU commands into the renderer's current frame encoder.
pub trait RenderPass {
    /// Starts recording a new submission.
    fn begin_frame(&mut self) {}

    /// Discards unpublished results when any pass rejects the submission.
    fn abort_frame(&mut self) {}

    /// Captures immutable input for the destination that the host is about to render.
    fn prepare(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    /// Declares scratch textures used only by this overlay's node, in binding order.
    /// During planning, derive the descriptors from the world, target packet, and attachment
    /// geometry without side effects or relying on `begin_frame` or `prepare` for this target.
    /// View overlays receive the scene attachment's extent and format. Screen overlays receive
    /// the final output's extent and format.
    ///
    /// Textures with `COPY_DST` are isolated from other nodes in the same submission so
    /// queue uploads cannot replace data before an earlier node consumes it.
    fn scratch_textures(
        &self,
        _world: &World,
        _frame: &RenderFramePacket,
        _extent: Extent2d,
        _format: wgpu::TextureFormat,
    ) -> Vec<PooledTextureDescriptor> {
        Vec::new()
    }

    /// The renderer submits the encoder after every pass succeeds.
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError>;

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        None
    }

    /// Drops device-bound caches (such as pipelines or bind groups) after device loss.
    fn clear_caches(&mut self) {}
}

/// Draws one world view into the scene raster before post-processing and overlays.
pub trait RenderViewPass: Any {
    /// Reports the pass's latest published GPU statistics and active material errors.
    fn collect_telemetry(&self, _telemetry: &mut GpuTelemetry, _errors: &mut RenderShaderErrors) {}

    /// Supplies the current GPU before frame extraction.
    fn prepare_device(&mut self, _gpu: &GpuContext) {}

    /// Starts CPU extraction before target planning. A complete batch lists all destinations,
    /// including windows waiting for an attachment. A single-target submission only updates
    /// the views of its destination. Each packet includes only the views routed to this pipeline.
    fn begin_frame_extraction(
        &mut self,
        _world: &World,
        _frames: &[&RenderFramePacket],
        _complete: bool,
    ) {
    }

    /// Applies or discards extraction changes after the whole submission is accepted or rejected.
    fn finish_frame_extraction(&mut self, _submitted: bool) {}

    /// Withdraws observations shared with consumers when this pass leaves the registry.
    fn on_removed(&mut self) {}

    /// Advances frame-local state and captures submission-wide data before graph planning.
    /// Each packet contains only the views routed to this pipeline.
    fn begin_frame(&mut self, _world: &World, _frames: &[&RenderFramePacket]) {}

    /// Plans submission-wide work after extraction for a pipeline with admitted views.
    fn plan_submission(&self, _graph: &mut SubmissionGraph<'_>) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Records a compiled submission step before the encoder records any destination.
    fn record_submission(
        &mut self,
        _context: &mut SubmissionPassContext<'_>,
        _step: usize,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Selects the already-extracted data for a destination before recording its view steps.
    fn begin_target(&mut self, _target: crate::RenderFrameTarget) {}

    fn abort_frame(&mut self) {}

    /// Settles GPU state for a destination that receives no presentation submission callback.
    /// Its commands were either dropped during recording or submitted for a retired image.
    fn finish_unpresented_target(&mut self, _frame: &RenderFramePacket, _submitted: bool) {}

    /// Extracts CPU data once for this pipeline's views of a destination before graph planning.
    /// Keep the capture until recording has consumed it. A batch can plan several destinations
    /// before calling [`Self::begin_target`] to select each capture for recording.
    /// `has_consumer` tests the planned effects' attachment labels and view demands.
    /// To query this shared `&World`, initialize a `QueryState` during setup with `&mut World`.
    /// Refresh its archetypes with `QueryState::update_archetypes(world)` before calling
    /// `QueryState::iter_manual(world)` here.
    fn extract(
        &mut self,
        _world: &World,
        _frame: &RenderFramePacket,
        _has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
    ) {
    }

    /// Declares same-submission image reads inferred from this destination's draw data.
    /// Runs before graph planning. The resolved inputs are available during planning and
    /// through [`RenderPassContext::frame_image`] when recording.
    fn frame_image_reads(
        &mut self,
        _world: &World,
        _frame: &RenderFramePacket,
        _device: &wgpu::Device,
        _has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
        _read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Requests a linear HDR scene attachment after preparation for destinations that inherit post-processing.
    fn needs_hdr(&self) -> bool {
        false
    }

    /// Requires a linear HDR scene attachment even on targets with effects disabled.
    /// Those targets preserve their channels through a direct output blit.
    fn requires_linear_scene(&self) -> bool {
        false
    }

    /// Declares a view from the current destination snapshot before GPU recording.
    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError>;

    /// Advances startup pipeline prewarming by up to `budget` compilations before surface acquire.
    fn step_startup_prewarm(
        &mut self,
        _gpu: &GpuContext,
        _budget: Option<usize>,
    ) -> Result<Option<(usize, usize)>, WgpuRenderError> {
        Ok(None)
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError>;

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        None
    }

    fn clear_caches(&mut self) {}
}

/// Connects recorded geometry to the exact frame made available to display or sample.
pub trait RenderPresentationHook {
    /// Retains recorded geometry for a window that can now be presented.
    fn on_window_submitted(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    /// Releases the record of a window submission that will never present.
    fn on_window_discarded(&mut self, _window: WindowId, _stamp: crate::RenderPresentationStamp) {}

    /// Publishes the submitted result once its swapchain image presents.
    fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError>;

    /// Publishes the geometry of an image output submitted on the renderer's queue.
    /// Hosts displaying a leased image can pair input with that image's presentation stamp.
    fn on_image_submitted(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    /// Contributes the views owned by this pass after GPU submission. The registry holds the
    /// aggregate until presentation for windows and publishes immediately for image outputs.
    /// The packet contains the full view order.
    fn collect_target_presentation(
        &mut self,
        _frame: &RenderFramePacket,
        _snapshots: &mut TargetPresentations,
    ) {
    }

    /// Withdraws an abandoned output's presentation or all geometry for a retired image.
    fn on_image_invalidated(
        &mut self,
        _world: &World,
        _image: Handle<RenderImage2d>,
        _stamp: Option<crate::RenderPresentationStamp>,
    ) {
    }

    /// Invalidates visible geometry while the host restores or reconfigures the surface.
    fn on_surface_invalidated(&mut self, _world: &mut World, _window: WindowId) {}

    /// Withdraws presentation and input ownership for all of the host's windows when it retires.
    fn on_surface_detached(&mut self, _world: &mut World) {}

    /// Applies input-dependent platform state even while a new presentation is pending.
    fn sync_window_input(&mut self, _world: &mut World) {}
}

/// A target-level snapshot assembled from all view passes before publication.
pub trait TargetPresentation: Default + 'static {
    fn publish(self, world: &World, frame: &RenderFramePacket);
}

type PresentationPublisher = fn(Box<dyn Any>, &World, &RenderFramePacket);

#[derive(Default)]
pub struct TargetPresentations(HashMap<TypeId, (Box<dyn Any>, PresentationPublisher)>);

impl TargetPresentations {
    pub fn snapshot<T: TargetPresentation>(&mut self) -> &mut T {
        let (value, _) = self.0.entry(TypeId::of::<T>()).or_insert_with(|| {
            (Box::<T>::default(), |value, world, frame| {
                value
                    .downcast::<T>()
                    .expect("target presentation type")
                    .publish(world, frame);
            })
        });
        value.downcast_mut().expect("target presentation type")
    }

    pub(super) fn publish(self, world: &World, frame: &RenderFramePacket) {
        for (value, publish) in self.0.into_values() {
            publish(value, world, frame);
        }
    }
}
