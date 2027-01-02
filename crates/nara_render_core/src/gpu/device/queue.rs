use super::*;

impl GpuContext {
    /// Submits work on the epoch's queue, retaining any same-epoch external images through
    /// verified consumer retirement. The producer must already have submitted its output.
    pub fn submit(
        &self,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
        images: &[WgpuImageOutput],
    ) -> Result<GpuSubmission, WgpuRenderError> {
        let owner = self.owner()?;
        self.collect(&owner)?;
        for image in images {
            image.texture_for_submission(self)?;
        }
        let retained = images
            .iter()
            .cloned()
            .map(|image| Box::new(image) as Box<dyn Send + Sync>)
            .collect();
        self.submit_owned(&owner, commands, retained)
            .map(|(submission, _)| submission)
    }

    pub(in crate::gpu) fn submit_owned(
        &self,
        owner: &GpuBoundary<'_>,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
        retained: Vec<Box<dyn Send + Sync>>,
    ) -> Result<(GpuSubmission, Option<wgpu::SubmissionIndex>), WgpuRenderError> {
        let (submission, raw, _) =
            self.submit_owned_with_staging(owner, commands, retained, std::iter::empty())?;
        Ok((submission, raw))
    }

    pub(in crate::gpu) fn submit_owned_with_staging<'a>(
        &self,
        owner: &GpuBoundary<'_>,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
        retained: Vec<Box<dyn Send + Sync>>,
        staging: impl IntoIterator<Item = &'a GpuMapBuffer>,
    ) -> Result<
        (
            GpuSubmission,
            Option<wgpu::SubmissionIndex>,
            StagingMapResults,
        ),
        WgpuRenderError,
    > {
        self.collect(owner)?;
        #[cfg(target_arch = "wasm32")]
        let (commands, proof) = {
            let proof = self.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_submission_proof"),
                size: 4,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: true,
            });
            proof
                .get_mapped_range_mut(..)
                .map_err(|error| WgpuRenderError::Device(error.to_string()))?
                .copy_from_slice(&[1; 4]);
            proof.unmap();
            let mut encoder = self.create_command_encoder("nara_device_sync");
            encoder.clear_buffer(&proof, 0, None);
            let commands = commands.into_iter().chain([encoder.finish()]);
            (commands, proof)
        };
        owner.check_live()?;
        let submission = owner.reserve_submission(retained)?;
        let ticket = submission.ticket();
        #[cfg(not(target_arch = "wasm32"))]
        let raw = {
            let (raw, error) =
                submit_in_error_scopes(self.device(), || self.queue().submit(commands));
            if let Some(error) = error {
                self.collect(owner)?;
                owner.reject_submission(ticket);
                return Err(error);
            }
            raw
        };
        #[cfg(target_arch = "wasm32")]
        let raw = self.queue().submit(commands);
        // Issue frame staging remaps before completion hooks and WebGPU proof readbacks so
        // staging maps precede proof replies on FIFO browser wire protocols and gate ticket
        // settlement until every upload buffer from this frame is reusable.
        let staging_maps = staging
            .into_iter()
            .map(|buffer| {
                self.map_buffer_inner(owner, &submission, buffer, wgpu::MapMode::Write, true)
            })
            .collect();
        let hub = Arc::downgrade(&self.binding.hub.ingress);
        let completion = submission.clone();
        self.queue().on_submitted_work_done(move || {
            completion.mark_completed();
            if let Some(hub) = hub.upgrade() {
                #[cfg(not(target_arch = "wasm32"))]
                hub.enqueue(GpuEvent::Verified(ticket));
                #[cfg(target_arch = "wasm32")]
                hub.enqueue(GpuEvent::QueueDrained(ticket));
            }
        });
        #[cfg(target_arch = "wasm32")]
        {
            owner.set_web_proof(ticket, proof.clone());
            let hub = Arc::downgrade(&self.binding.hub.ingress);
            proof.map_async(wgpu::MapMode::Read, .., move |result| {
                if let Some(hub) = hub.upgrade() {
                    hub.enqueue(GpuEvent::VerifyWeb {
                        ticket,
                        ok: result.is_ok(),
                    });
                }
            });
        }
        self.collect(owner)?;
        Ok((submission, raw, staging_maps))
    }

    /// Requests a map whose callback result is delivered through the epoch's owner boundary.
    pub fn map_buffer(
        &self,
        submission: &GpuSubmission,
        buffer: &GpuMapBuffer,
        mode: wgpu::MapMode,
    ) -> Result<GpuMap, WgpuRenderError> {
        let owner = self.owner()?;
        self.map_buffer_owned(&owner, submission, buffer, mode)
    }

    pub(in crate::gpu) fn map_buffer_owned(
        &self,
        owner: &GpuBoundary<'_>,
        submission: &GpuSubmission,
        buffer: &GpuMapBuffer,
        mode: wgpu::MapMode,
    ) -> Result<GpuMap, WgpuRenderError> {
        self.map_buffer_inner(owner, submission, buffer, mode, false)
    }

    fn map_buffer_inner(
        &self,
        owner: &GpuBoundary<'_>,
        submission: &GpuSubmission,
        buffer: &GpuMapBuffer,
        mode: wgpu::MapMode,
        gates_submission: bool,
    ) -> Result<GpuMap, WgpuRenderError> {
        self.validate_owner(owner)?;
        let epoch = self.epoch();
        if buffer.epoch != epoch {
            return Err(WgpuRenderError::StaleSubmission);
        }
        let (mapping, map) = if gates_submission {
            owner.reserve_submission_map(submission)?
        } else {
            owner.reserve_map(submission)?
        };
        let hub = Arc::downgrade(&self.binding.hub.ingress);
        buffer.buffer().map_async(mode, .., move |result| {
            if let Some(hub) = hub.upgrade() {
                hub.enqueue(GpuEvent::Mapped {
                    epoch,
                    map,
                    ok: result.is_ok(),
                });
            }
        });
        Ok(mapping)
    }

    pub fn create_map_buffer(&self, descriptor: &wgpu::BufferDescriptor<'_>) -> GpuMapBuffer {
        GpuMapBuffer {
            buffer: self.device().create_buffer(descriptor),
            epoch: self.epoch(),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn submit_in_error_scopes<T>(
    device: &wgpu::Device,
    submit: impl FnOnce() -> T,
) -> (T, Option<WgpuRenderError>) {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    let (result, scopes) = capture_gpu_errors(device, submit);
    let mut context = Context::from_waker(Waker::noop());
    let mut error = None;
    for scope in scopes {
        let outcome = match pin!(scope).poll(&mut context) {
            Poll::Ready(error) => error.map(scoped_gpu_error),
            Poll::Pending => Some(WgpuRenderError::Device(
                "native submission error scope pending".into(),
            )),
        };
        error = error.or(outcome);
    }
    (result, error)
}
