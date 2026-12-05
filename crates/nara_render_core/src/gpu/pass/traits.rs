use std::any::Any;

use nara_asset::Handle;
use nara_ecs::World;
use nara_window::WindowId;

use crate::{
    Extent2d, ExtractedView, RenderFramePacket, RenderImage2d,
    gpu::{GraphPass, PooledTextureDescriptor, ViewGraph, WgpuRenderError},
};

use super::RenderPassContext;

/// Records GPU commands into the renderer's current frame encoder.
pub trait RenderPass {
    /// Starts a new submission and discards any unpublished results from the previous one.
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
    /// Starts CPU extraction for a submission, before discovering image reads or planning targets.
    /// The hook also runs when no destination uses this pass's view dimension.
    fn begin_frame_extraction(&mut self, _world: &World, _has_views: bool) {}

    /// Advances frame-local state after the renderer accepts the batch for recording.
    fn begin_frame(&mut self) {}

    fn abort_frame(&mut self) {}

    /// Captures CPU data for a destination. The renderer calls this during planning and again
    /// after `begin_frame` before recording the destination.
    fn prepare(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    /// Captures a destination with access to declared post-process reads. The default forwards
    /// to `prepare`. Use the lookup to avoid capturing data for unrequested shared attachments.
    fn prepare_with_shared_transients(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        _has_consumer: &dyn Fn(&'static str) -> bool,
    ) {
        self.prepare(world, frame);
    }

    /// Declares same-submission image reads inferred from this destination's draw data.
    /// Runs before graph planning. The resolved inputs are available during planning and
    /// through [`RenderPassContext::frame_image`] when recording.
    fn frame_image_reads(
        &mut self,
        _world: &World,
        _frame: &RenderFramePacket,
        _device: &wgpu::Device,
        _has_consumer: &dyn Fn(&'static str) -> bool,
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

    /// Declares a view from its prepared inputs before `begin_frame` and target recording.
    /// The result must remain valid as earlier targets record work in this submission.
    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError>;

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: u8,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError>;

    fn clear_caches(&mut self) {}
}

/// Connects an overlay's recorded frame to the window that displays it.
pub trait RenderPresentationHook {
    /// Publishes the result of this frame and target once its swapchain image presents.
    fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError>;

    /// Invalidates visible geometry while the host restores or reconfigures the surface.
    fn on_surface_invalidated(&mut self, _world: &mut World, _window: WindowId) {}

    /// Withdraws presentation and input ownership for all of the host's windows when it retires.
    fn on_surface_detached(&mut self, _world: &mut World) {}

    /// Applies input-dependent platform state even while a new presentation is pending.
    fn sync_window_input(&mut self, _world: &mut World) {}
}
