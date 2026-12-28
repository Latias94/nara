//! Main-thread, transactional producers of persistent frame images.
use super::{
    GpuContext, GpuEpoch, GpuFrameResources, GpuSubmission, PooledTextureDescriptor, TextureLease,
    WgpuImageOutput, WgpuNativeWorkStats, WgpuRenderError,
};
use crate::{RenderFramePacket, RenderImagePacket};
use nara_ecs::World;
use std::sync::Arc;

/// Planning is read-only and can run without a subsequent recording attempt.
pub struct ImagePlanContext<'a> {
    pub world: &'a World,
    pub frame: &'a RenderFramePacket,
    pub image: RenderImagePacket,
    pub epoch: GpuEpoch,
    pub committed: Option<&'a WgpuImageOutput>,
}

/// Upper bound on additional leases checked out during recording. A first-frame
/// transparent fallback requires one lease. Existing ring slots cost zero.
#[derive(Debug, Default, Clone, Copy)]
pub struct ImageProducerPlan {
    pub new_leases: usize,
}

pub struct ImageProducerContext<'a> {
    pub world: &'a World,
    pub frame: &'a RenderFramePacket,
    pub image: RenderImagePacket,
    pub gpu: &'a GpuContext,
    pub encoder: &'a mut wgpu::CommandEncoder,
    pub work: &'a mut WgpuNativeWorkStats,
    pub committed: Option<&'a WgpuImageOutput>,
    pub(super) resources: &'a mut GpuFrameResources,
    pub(super) remaining: usize,
}

impl ImageProducerContext<'_> {
    pub fn epoch(&self) -> GpuEpoch {
        self.gpu.epoch()
    }

    pub fn device(&self) -> &wgpu::Device {
        self.gpu.device()
    }

    pub fn queue(&self) -> &wgpu::Queue {
        self.gpu.queue()
    }

    pub fn retain_for_submission(&mut self, resource: impl Send + Sync + 'static) {
        self.resources.retained.push(Box::new(resource));
    }

    pub fn acquire_texture(
        &mut self,
        descriptor: PooledTextureDescriptor,
    ) -> Result<Arc<TextureLease>, WgpuRenderError> {
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or(WgpuRenderError::Capacity("producer lease plan"))?;
        self.resources
            .textures
            .acquire(self.gpu, descriptor, self.work)
    }

    pub fn acquire_output(&mut self, copy_dst: bool) -> Result<Arc<TextureLease>, WgpuRenderError> {
        let mut descriptor = PooledTextureDescriptor::target(
            self.image.extent(),
            WgpuImageOutput::format_for(self.image),
        );
        if copy_dst {
            descriptor.usage |= wgpu::TextureUsages::COPY_DST;
        }
        self.acquire_texture(descriptor)
    }

    /// Claim a ring slot before writing. Each outstanding consumer and GPU submission
    /// holds a reference, as does the most recent committed image.
    pub fn writable_output(
        &self,
        slot: &Arc<TextureLease>,
    ) -> Result<WgpuImageOutput, WgpuRenderError> {
        if Arc::strong_count(slot) != 1 {
            return Err(WgpuRenderError::TargetsBusy);
        }
        let output = WgpuImageOutput::new(slot.clone())?;
        if !output.matches_target(self.gpu, self.image) {
            return Err(WgpuRenderError::InvalidTarget(
                "producer slot descriptor or epoch",
            ));
        }
        Ok(output)
    }
}

pub enum ImageProduction {
    Updated(WgpuImageOutput),
    ReuseCommitted(WgpuImageOutput),
    /// Leave the prior image visible, or publish transparent black on first use.
    NotReady,
}

/// A producer owns its image target exclusively. Only an accepted update receives
/// commit. Record errors, abandoned updates and non-updating attempts receive abort.
pub trait PersistentImageProducer {
    fn plan(&self, context: &ImagePlanContext<'_>) -> Result<ImageProducerPlan, WgpuRenderError>;
    fn record(
        &mut self,
        context: &mut ImageProducerContext<'_>,
    ) -> Result<ImageProduction, WgpuRenderError>;
    fn commit(&mut self, submission: &GpuSubmission);
    fn abort(&mut self);
    fn clear_caches(&mut self);
}

#[derive(Default)]
pub(super) struct ProducerState {
    pub committed: Option<(WgpuImageOutput, RenderFramePacket)>,
    pub pending: bool,
}
pub(super) struct ProducerEntry {
    pub producer: Box<dyn PersistentImageProducer>,
    pub state: ProducerState,
}

impl ProducerEntry {
    pub fn abort(&mut self) {
        if std::mem::take(&mut self.state.pending) {
            self.producer.abort();
        }
    }

    pub fn clear(&mut self) {
        self.abort();
        self.state.committed = None;
        self.producer.clear_caches();
    }

    pub fn submitted(
        &mut self,
        output: &WgpuImageOutput,
        packet: &RenderFramePacket,
        ticket: &GpuSubmission,
    ) {
        self.state.committed = Some((output.clone(), packet.clone()));
        if std::mem::take(&mut self.state.pending) {
            self.producer.commit(ticket);
        }
    }
}
