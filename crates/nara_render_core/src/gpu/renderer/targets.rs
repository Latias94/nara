//! Target presentation and the public image, view and desktop submission paths.

use super::*;

impl Renderer {
    /// Commit a confirmed host window exactly once, including image-backed windows.
    pub fn present_window(
        &mut self,
        world: &mut World,
        report: &mut RenderReport,
        target: RenderFrameTarget,
    ) -> Result<(), WgpuRenderError> {
        if !Arc::ptr_eq(&report.owner, &self.identity)
            || report.world != world.id()
            || report.submitted != report.ticket.ticket()
            || !report.awaiting_presentation(target)
            || report.ticket.ticket().epoch != self.context.epoch()
        {
            return Err(WgpuRenderError::StaleSubmission);
        }
        let index = report.target_indices[&target.logical_id()];
        let entry = &mut report.targets[index];
        let packet = &entry.packet;
        if let Err(error) = self.passes.publish_window(world, packet) {
            entry.publication = Publication::Rejected;
            self.resources.journal.publish(packet, false);
            self.resources.settle_views(&mut self.passes, false, false);
            if packet.presentation_window().is_some() {
                self.refresh_memory_budget(Some(&self.effective_memory_budget(world)));
            }
            return Err(error);
        }
        entry.publication = Publication::Published;
        self.resources.settle_views(&mut self.passes, false, false);
        Ok(())
    }

    /// Withdraws the window's presentation and temporal histories on surface reconfiguration.
    pub fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        #[cfg(not(target_family = "wasm"))]
        self.passes
            .retire_native(|view| view.target.window_id(None) == Some(window));
        self.resources
            .retire_history(|target| target.window_id(None) == Some(window));
        self.resources.settle_views(&mut self.passes, false, false);
        self.passes.on_surface_invalidated(world, window);
        self.refresh_memory_budget(Some(&self.effective_memory_budget(world)));
    }

    /// Withdraws window histories and presentation as the host detaches its surfaces.
    pub fn on_surface_detached(&mut self, world: &mut World) {
        #[cfg(not(target_family = "wasm"))]
        self.passes
            .retire_native(|view| view.target.window_id(None).is_some());
        self.resources
            .retire_history(|target| target.window_id(None).is_some());
        self.resources.settle_views(&mut self.passes, false, false);
        self.passes.on_surface_detached(world);
        self.refresh_memory_budget(Some(&self.effective_memory_budget(world)));
    }

    /// Withdraws an image's presentation and temporal history when its target is retired.
    pub fn on_image_invalidated(&mut self, world: &World, image: Handle<RenderImage2d>) {
        self.passes.on_image_invalidated(world, image);
        #[cfg(not(target_family = "wasm"))]
        self.passes
            .retire_native(|view| view.target == RenderTarget::Image(image));
        self.resources
            .retire_history(|target| target == RenderTarget::Image(image));
        self.resources.settle_views(&mut self.passes, false, false);
        self.refresh_memory_budget(Some(&self.effective_memory_budget(world)));
    }

    /// Draws into an acquired attachment with views prepared from `world`. The caller presents it
    /// and may provide overlay snapshots through [`RenderPassRegistry::prepare`].
    pub fn render_to_view(
        &mut self,
        world: &World,
        input: &RenderInput,
        target: RenderTargetView<'_>,
    ) -> Result<RenderReport, WgpuRenderError> {
        self.validate_attachment(input, target)?;
        Ok(self
            .submit(world, &[(input, Some(JobTarget::Attached(target)))], None)?
            .report)
    }

    /// Draws into a leased image for sampling on the same queue, using caller-prepared overlays.
    /// Returns [`WgpuRenderError::TargetsBusy`] when the shared pool has no room for this target.
    pub fn render_to_image(
        &mut self,
        world: &World,
        input: &RenderInput,
    ) -> Result<(WgpuImageOutput, RenderReport), WgpuRenderError> {
        let RenderFrameTarget::Image(image) = input.packet.target() else {
            return Err(WgpuRenderError::InvalidTarget(
                "offscreen rendering requires an image packet",
            ));
        };
        self.validate_extent(input, image.extent())?;
        let RenderFrameOutput { report, mut images } =
            self.submit(world, &[(input, None)], None)?;
        let (_, output) = images
            .pop()
            .ok_or(WgpuRenderError::InvalidTarget("missing rendered image"))?;
        Ok((output, report))
    }

    /// Submits ready destinations together. Callers present only reported windows.
    /// A destination waiting for a sampled image keeps its previous presentation.
    pub fn render_frame(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, RenderTargetView<'_>)],
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        let inputs = RenderInput::capture_batch(world, frame);
        let mut jobs = Vec::with_capacity(inputs.len());
        let slots = window_slots(frame, windows, |entry| entry.0);
        for (input, attachment) in inputs.iter().zip(slots) {
            let target = match input.packet.target() {
                RenderFrameTarget::Image(_) => None,
                RenderFrameTarget::Window(_) => {
                    let &(_, target) = attachment.ok_or(WgpuRenderError::InvalidTarget(
                        "missing window attachment for frame",
                    ))?;
                    self.validate_attachment(input, target)?;
                    Some(JobTarget::Attached(target))
                }
            };
            jobs.push((input, target));
        }
        self.submit(world, &jobs, Some(frame))
    }

    /// Validates and submits a frame, acquiring window targets only after preflight succeeds.
    pub fn render_desktop_frame<F, E>(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, Extent2d, wgpu::TextureFormat)],
        images: &HashSet<Handle<RenderImage2d>>,
        prewarm_budget: Option<PrewarmBudget<'_>>,
        acquire: impl FnOnce(
            &crate::gpu::work::GpuBoundary<'_>,
            &[WindowId],
        ) -> Result<Vec<(WindowId, Extent2d, F)>, E>,
    ) -> Result<DesktopSubmission<F>, E>
    where
        F: SurfaceFrameTarget,
    {
        let prepared = self.prepare_desktop(
            world,
            frame,
            windows,
            images,
            prewarm_budget,
            |owner, needed| acquire(&owner, needed),
        )?;
        let mut output = prepared
            .output
            .map(|job| job.and_then(|job| self.run_prepared(job, world)));
        if let Some(Ok(frame)) = &mut output
            && let Err(error) = self.finish_submission(world, frame, false)
        {
            output = Some(Err(error));
        }
        Ok(DesktopSubmission {
            output,
            acquired: prepared.acquired,
            prewarm: prepared.prewarm,
        })
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn extract_desktop_frame<F, E>(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, Extent2d, wgpu::TextureFormat)],
        images: &HashSet<Handle<RenderImage2d>>,
        prewarm_budget: Option<PrewarmBudget<'_>>,
        acquire: impl FnOnce(&[WindowId]) -> Result<Vec<(WindowId, Extent2d, F)>, E>,
    ) -> Result<DesktopSubmission<F, ExtractedPipelinedFrame>, E>
    where
        F: SurfaceFrameTarget,
    {
        let mut prepared = self.prepare_desktop(
            world,
            frame,
            windows,
            images,
            prewarm_budget,
            |owner, needed| {
                drop(owner);
                acquire(needed)
            },
        )?;
        if let Some(Ok(job)) = &prepared.output
            && let Err(error) = self.freeze_passes(world, job)
        {
            prepared.output = Some(Err(error));
        }
        Ok(prepared)
    }

    fn prepare_desktop<F, E>(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, Extent2d, wgpu::TextureFormat)],
        images: &HashSet<Handle<RenderImage2d>>,
        prewarm_budget: Option<PrewarmBudget<'_>>,
        acquire: impl FnOnce(
            crate::gpu::work::GpuBoundary<'_>,
            &[WindowId],
        ) -> Result<Vec<(WindowId, Extent2d, F)>, E>,
    ) -> Result<DesktopSubmission<F, ExtractedPipelinedFrame>, E>
    where
        F: SurfaceFrameTarget,
    {
        let inputs = RenderInput::capture_batch(world, frame);
        let mut jobs = Vec::with_capacity(inputs.len());
        let slots = window_slots(frame, windows, |entry| entry.0);
        for (input, attachment) in inputs.iter().zip(slots) {
            let target = match input.packet.target() {
                RenderFrameTarget::Window(_) => {
                    let Some(&(id, extent, format)) = attachment else {
                        continue;
                    };
                    if let Err(error) = self.validate_extent(input, extent) {
                        return Ok(DesktopSubmission {
                            output: Some(Err(error)),
                            acquired: Vec::new(),
                            prewarm: None,
                        });
                    }
                    Some(JobTarget::Deferred { window: id, format })
                }
                RenderFrameTarget::Image(_) => None,
            };
            jobs.push((input, target));
        }
        let mut prewarm = None;
        let (output, acquired) = self.prepare_with_acquire(
            world,
            &jobs,
            Some(frame),
            Some(images),
            (prewarm_budget, &mut prewarm),
            |owner, needed| {
                if needed.is_empty() {
                    Ok(Vec::new())
                } else {
                    acquire(owner, needed)
                }
            },
        )?;
        Ok(DesktopSubmission {
            output,
            acquired,
            prewarm,
        })
    }
}
