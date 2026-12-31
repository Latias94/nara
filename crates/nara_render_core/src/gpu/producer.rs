//! Transactional producers of persistent frame images.
use super::{
    GpuContext, GpuEpoch, GpuFrameResources, GpuSubmission, GpuWorkStatus, PooledTextureDescriptor,
    TextureLease, WgpuImageOutput, WgpuNativeWorkStats, WgpuRenderError,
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
    /// Total backing bytes for new leases, including any producer-specific scratch.
    pub new_lease_bytes: u64,
}

impl ImageProducerPlan {
    /// Reserve new slots matching the registered output, excluding resident slots.
    #[must_use]
    pub fn outputs(image: RenderImagePacket, new_leases: usize) -> Self {
        let output = PooledTextureDescriptor::image_output(image);
        Self {
            new_leases,
            new_lease_bytes: output
                .backing_bytes(false)
                .saturating_mul(new_leases as u64),
        }
    }
}

pub struct ImageProducerContext<'a, W = &'a World> {
    pub world: W,
    pub frame: &'a RenderFramePacket,
    pub image: RenderImagePacket,
    pub gpu: &'a GpuContext,
    pub encoder: &'a mut wgpu::CommandEncoder,
    #[cfg(feature = "timestamp-support")]
    pub(super) timing: Option<&'a mut crate::gpu::timing::TimestampRecording>,
    pub work: &'a mut WgpuNativeWorkStats,
    pub committed: Option<&'a WgpuImageOutput>,
    pub(super) resources: &'a mut GpuFrameResources,
    pub(super) remaining: ImageProducerPlan,
}

crate::gpu::descriptor::impl_pass_encoder!(ImageProducerContext<'_, W>, W);

impl<W> ImageProducerContext<'_, W> {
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
        let bytes = descriptor.backing_bytes(self.gpu.memoryless_attachments());
        self.remaining.new_lease_bytes = self
            .remaining
            .new_lease_bytes
            .checked_sub(bytes)
            .ok_or(WgpuRenderError::Capacity("producer lease byte plan"))?;
        self.remaining.new_leases = self
            .remaining
            .new_leases
            .checked_sub(1)
            .ok_or(WgpuRenderError::Capacity("producer lease plan"))?;
        self.resources
            .textures
            .acquire(self.gpu, descriptor, self.work)
    }

    pub fn acquire_output(&mut self, copy_dst: bool) -> Result<Arc<TextureLease>, WgpuRenderError> {
        let mut descriptor = PooledTextureDescriptor::image_output(self.image);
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
pub trait PersistentImageProducer: std::any::Any {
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

    /// Only producers that implement world-free recording can transfer to the worker.
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(&self) -> Option<super::post_process::ProducerTransfer> {
        None
    }

    /// Freeze the inputs for this producer's destination before the host resumes simulation.
    fn extract(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    fn record_extracted(
        &mut self,
        _context: &mut ImageProducerContext<'_, ()>,
    ) -> Result<ImageProduction, WgpuRenderError> {
        Err(WgpuRenderError::InvalidTarget(
            "producer requires main thread",
        ))
    }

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
    pub registration: Option<crate::RenderImageRegistration>,
    queued: Option<Queued<(WgpuImageOutput, RenderFramePacket)>>,
}

struct Queued<T> {
    candidate: T,
    ticket: GpuSubmission,
    updated: bool,
}

impl ProducerState {
    pub fn verifying(&self) -> bool {
        self.queued.is_some()
    }
}

// A producer has a single uncommitted update. Do not start another transaction
// until the owner has consumed the WebGPU proof for this one.
fn settle<T>(
    queued: &mut Option<Queued<T>>,
    committed: &mut Option<T>,
    producer: &mut dyn PersistentImageProducer,
) {
    let Some(candidate) = queued.as_ref() else {
        return;
    };
    let status = candidate.ticket.status();
    if status == GpuWorkStatus::Pending {
        return;
    }
    let candidate = queued.take().unwrap();
    if status == GpuWorkStatus::Complete {
        *committed = Some(candidate.candidate);
        if candidate.updated {
            producer.commit(&candidate.ticket);
        }
    } else if candidate.updated {
        producer.abort();
    }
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
        if self.state.queued.take().is_some_and(|q| q.updated) {
            self.producer.abort();
        }
        self.state.registration = None;
        self.state.committed = None;
        self.producer.clear_caches();
    }

    pub fn settle(&mut self) {
        settle(
            &mut self.state.queued,
            &mut self.state.committed,
            self.producer.as_mut(),
        );
    }

    fn await_verification(
        &mut self,
        candidate: (WgpuImageOutput, RenderFramePacket),
        ticket: &GpuSubmission,
        updated: bool,
    ) {
        self.state.queued = Some(Queued {
            candidate,
            ticket: ticket.clone(),
            updated,
        });
        self.settle();
    }

    pub fn submitted(
        &mut self,
        output: &WgpuImageOutput,
        packet: &RenderFramePacket,
        ticket: &GpuSubmission,
    ) {
        let updated = std::mem::take(&mut self.state.pending);
        let candidate = (output.clone(), packet.clone());
        // Native submission is checked synchronously. Only WebGPU requires an
        // asynchronous proof in addition to queue acceptance.
        if cfg!(target_arch = "wasm32") {
            self.await_verification(candidate, ticket, updated);
        } else {
            self.state.committed = Some(candidate);
            if updated {
                self.producer.commit(ticket);
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/producer.rs"]
mod tests;
