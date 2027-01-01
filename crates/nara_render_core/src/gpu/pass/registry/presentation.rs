use super::*;

use super::super::TargetPresentations;

impl RenderPassRegistry {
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
            self.receipts.push((window, presentation.stamp, false));
            self.on_surface_invalidated(world, window);
            return Err(error);
        }
        self.receipts.push((window, presentation.stamp, true));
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
        self.receipts.push((window, stamp, false));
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
                let mut snapshots = TargetPresentations::default();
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
                let mut snapshots = TargetPresentations::default();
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
        let is_evictable = |p: &ImagePresentation| match &p.lifetime {
            ImagePresentationLifetime::External => true,
            ImagePresentationLifetime::Leased(lease) => lease.strong_count() == 0,
            ImagePresentationLifetime::Registered(_) => false,
        };
        let mut excess = self
            .image_outputs
            .iter()
            .filter(|p| is_evictable(p))
            .count()
            .saturating_sub(Self::MAX_RETAINED_IMAGE_OUTPUTS);
        self.image_outputs.retain(|p| {
            if excess > 0 && is_evictable(p) {
                excess -= 1;
                retired.push((p.image, p.stamp));
                false
            } else {
                true
            }
        });
        for (image, stamp) in retired {
            self.notify_image_invalidated(world, image, Some(stamp));
            retire_history(image);
        }
    }

    pub fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        if let Some(discarded) = self.windows.remove(&window) {
            self.receipts
                .extend(discarded.into_iter().map(|p| (window, p.stamp, false)));
        }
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
        for (window, discarded) in self.windows.drain() {
            self.receipts
                .extend(discarded.into_iter().map(|p| (window, p.stamp, false)));
        }
        for hook in self.hooks() {
            hook.on_surface_detached(world);
        }
    }

    pub fn sync_window_input(&mut self, world: &mut World) {
        for hook in self.hooks() {
            hook.sync_window_input(world);
        }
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
