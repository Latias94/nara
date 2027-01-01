use std::any::Any;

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

/// A padded 4x4 texel tile, including four RGBA distance-field layers.
pub const MIN_GLYPH_ATLAS_BYTES: u64 = 4 * 4 * 4 * 4;

/// Records GPU commands into the renderer's current frame encoder.
pub trait RenderPass: Any {
    /// Draw into a transparent premultiplied layer and merge its coverage into the mask without replay. The overlay reserves scratch slot zero.
    fn reactive_alpha_layer(&self) -> bool {
        false
    }
    /// Opt into the last R-grid mask attachment before reconstruction.
    fn writes_reactive_mask(&self, _plan: &crate::gpu::ResolvedViewPlan) -> bool {
        false
    }
    fn history_hook(&mut self) -> Option<&mut dyn crate::gpu::HistoryHook> {
        None
    }

    /// Opt in when this overlay copies into its color target. The graph adds
    /// COPY_DST to that intermediate only. Imported targets must already support
    /// the usage. Declare scratch texture usages separately in scratch_textures.
    fn needs_target_copy_dst(&self) -> bool {
        false
    }

    /// Whether a view overlay needs a graph node and retained view depth.
    fn is_active_for_view(
        &self,
        _world: &World,
        _frame: &RenderFramePacket,
        _view: &ExtractedView,
    ) -> bool {
        true
    }

    /// A pass can temporarily require host execution even when it has a transfer function.
    fn supports_pipelined_execution(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        {
            self.pipelined_transfer().is_some()
        }
        #[cfg(target_family = "wasm")]
        {
            false
        }
    }

    /// Return a stable, type-checked conversion for this pass. The default keeps
    /// thread-affine extensions on the host even if they request pipelining.
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(&self) -> Option<crate::gpu::post_process::RenderPassTransfer> {
        None
    }

    /// Declare image dependencies before graph planning, including during redraw.
    fn frame_image_reads(
        &self,
        _world: &World,
        _frame: &RenderFramePacket,
        _read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Stable table and disjoint ownership partition, including future mounts.
    /// Two passes in one partition would independently cache the same surfaces.
    fn atlas_owner(&self) -> Option<(usize, u64)> {
        None
    }

    /// Identity is used only for deduplication, never to order unrelated mount tables.
    fn atlas_mounts(&self, _visit: &mut dyn FnMut(usize, u64, bool, u64)) {}
    fn apply_atlas_shares(&mut self, _share: &dyn Fn(usize, u64) -> u64) {}

    /// Starts recording a new submission.
    fn begin_frame(&mut self) {}

    /// Discards unpublished results when any pass rejects the submission.
    fn abort_frame(&mut self) {}

    /// Captures immutable input for the destination that the host is about to render.
    fn prepare(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    /// Freeze one destination on the host. All destinations are prepared before
    /// execution. Override this if normal preparation uses a single scratch slot.
    #[cfg(not(target_family = "wasm"))]
    fn freeze(&mut self, world: &World, frame: &RenderFramePacket) {
        self.prepare(world, frame);
    }

    /// Declares scratch textures used only by this overlay's node, in binding order.
    /// During planning, derive the descriptors from the GPU, world, packet, and attachment
    /// geometry without side effects or relying on `begin_frame` or `prepare` for this target.
    /// View overlays receive the scene attachment's extent and format. Screen overlays receive
    /// the final output's extent and format.
    ///
    /// Queue-writable `COPY_DST` textures stay exclusive within a submission. WebGPU forbids
    /// queue writes to `Depth32Float`, so encoder-ordered copies may alias across disjoint
    /// graph lifetimes.
    fn scratch_textures(
        &self,
        _gpu: &GpuContext,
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
    /// Manually assembled packets may have no camera extraction snapshot.
    fn camera_request(
        &self,
        _world: &World,
        _view: &ExtractedView,
    ) -> Option<nara_render_settings::TemporalCameraRequest> {
        None
    }

    /// The same admission result used to declare the active view's graph.
    fn resolved_view_plan(
        &self,
        context: &crate::gpu::RenderPassContext<'_>,
    ) -> Option<crate::gpu::ResolvedViewPlan> {
        context.resolved_view_plan()
    }

    fn history_hook(&mut self) -> Option<&mut dyn crate::gpu::HistoryHook> {
        None
    }

    /// A pass can temporarily require host execution even when it has a transfer function.
    fn supports_pipelined_execution(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        {
            self.pipelined_transfer().is_some()
        }
        #[cfg(target_family = "wasm")]
        {
            false
        }
    }

    /// Return a stable, type-checked conversion for this pass. The default keeps
    /// thread-affine extensions on the host even if they request pipelining.
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(&self) -> Option<crate::gpu::post_process::RenderViewPassTransfer> {
        None
    }

    /// Stable shader inventory known before device creation.
    fn pipeline_cache_fingerprint(&self) -> Option<[u8; 32]> {
        None
    }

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

    /// Appends per-submission sampled image mip demands aggregated across extracted views.
    fn collect_mip_demands(&self, _out: &mut Vec<nara_render_settings::ImageMipDemand>) {}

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

    /// Final R-domain producers see the completed world overlays and all mask writers.
    fn finalize_view(
        &self,
        _graph: &mut ViewGraph<'_>,
        _view: &ExtractedView,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Whether the host should allocate a cooperative startup budget for this pass.
    fn has_startup_prewarm(&self) -> bool {
        false
    }

    /// Prepare the current submission after all target graphs are known. Future views must
    /// remain on their own budget. Hosts with a startup budget use step_startup_prewarm first.
    fn prepare_draw_pipelines(&mut self, _gpu: &GpuContext) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Advances startup pipeline prewarming by up to `budget` compilations before surface acquire.
    fn step_startup_prewarm(
        &mut self,
        _gpu: &GpuContext,
        _budget: Option<usize>,
    ) -> Result<Option<crate::gpu::PsoPrewarmReport>, WgpuRenderError> {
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
pub trait TargetPresentation: Default + 'static + crate::gpu::renderer::MaybeSend {
    fn publish(self, world: &World, frame: &RenderFramePacket);
}

#[cfg(not(target_family = "wasm"))]
type SnapshotValue = dyn Any + Send;
#[cfg(target_family = "wasm")]
type SnapshotValue = dyn Any;

type PresentationPublisher = fn(Box<SnapshotValue>, &World, &RenderFramePacket);

/// Publishes each type once, in the order hooks first requested its snapshot.
#[derive(Default)]
pub struct TargetPresentations(Vec<(Box<SnapshotValue>, PresentationPublisher)>);

impl TargetPresentations {
    pub fn snapshot<T: TargetPresentation>(&mut self) -> &mut T {
        let index = self.0.iter().position(|(value, _)| value.is::<T>());
        let index = index.unwrap_or_else(|| {
            self.0.push((Box::<T>::default(), |value, world, frame| {
                value
                    .downcast::<T>()
                    .expect("target presentation type")
                    .publish(world, frame);
            }));
            self.0.len() - 1
        });
        self.0[index]
            .0
            .downcast_mut()
            .expect("target presentation type")
    }

    pub(super) fn publish(self, world: &World, frame: &RenderFramePacket) {
        for (value, publish) in self.0 {
            publish(value, world, frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::{
        ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, gpu::RenderPassRegistry,
        graph::PassId,
    };
    use nara_window::{Window, WindowResolution};

    type Log = Arc<Mutex<Vec<u8>>>;

    #[derive(Default)]
    struct Snapshot<const ID: u8>(Log);

    impl<const ID: u8> TargetPresentation for Snapshot<ID> {
        fn publish(self, _: &World, _: &RenderFramePacket) {
            self.0.lock().unwrap().push(ID);
        }
    }

    struct Overlay<const ID: u8>(Log);

    impl<const ID: u8> RenderPass for Overlay<ID> {
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            Ok(())
        }

        fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
            Some(self)
        }
    }

    impl<const ID: u8> RenderPresentationHook for Overlay<ID> {
        fn collect_target_presentation(
            &mut self,
            _: &RenderFramePacket,
            all: &mut TargetPresentations,
        ) {
            all.snapshot::<Snapshot<ID>>().0 = Arc::clone(&self.0);
        }

        fn on_presented(
            &mut self,
            _: &mut World,
            _: &RenderFramePacket,
        ) -> Result<(), WgpuRenderError> {
            self.0.lock().unwrap().push(10 + ID);
            if ID == 9 {
                return Err(WgpuRenderError::InvalidTarget("failed presentation"));
            }
            Ok(())
        }
    }

    #[test]
    fn presentation_follows_overlay_registration_then_first_snapshot_request() {
        let mut registry = RenderPassRegistry::default();
        let log = Log::default();
        registry
            .register_overlay(PassId("third"), Overlay::<3>(log.clone()))
            .unwrap();
        registry
            .register_overlay(PassId("first"), Overlay::<1>(log.clone()))
            .unwrap();
        registry
            .register_overlay(PassId("again"), Overlay::<3>(log.clone()))
            .unwrap();
        let mut world = World::new();
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(source, 7, &views);
        let mut window = Window::new("order", WindowResolution::new(64, 64));
        window.id = WindowId::new(1);
        builder.add_window(&window, true);
        let frame = builder.build().unwrap();
        let packet = &frame.packets()[0];
        registry.on_submitted(&world, packet, None);
        registry.on_presented(&mut world, packet).unwrap();
        assert_eq!(*log.lock().unwrap(), [13, 11, 13, 3, 1]);
        log.lock().unwrap().clear();
        registry
            .register_overlay(PassId("failed"), Overlay::<9>(log.clone()))
            .unwrap();
        registry.on_submitted(&world, packet, None);
        assert!(registry.on_presented(&mut world, packet).is_err());
        assert_eq!(*log.lock().unwrap(), [13, 11, 13, 19]);
    }
}
