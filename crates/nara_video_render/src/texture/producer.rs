//! Transactional planning, slot selection and submission.
use super::*;
// No RefCell guard crosses an application callback or an external destructor.
struct ExternalRecording<'a> {
    state: &'a RefCell<State>,
    frame: Option<Box<dyn ExternalFrameCopy>>,
    slot: usize,
}
impl ExternalRecording<'_> {
    fn complete(&mut self) -> Result<()> {
        let mut state = self.state.borrow_mut();
        if state.pool.is_none() {
            return Err(WgpuRenderError::InvalidTarget("video recording cancelled"));
        }
        state.recorded = Some(self.slot);
        Ok(())
    }
}
impl Drop for ExternalRecording<'_> {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
        state.recording = false;
        if state.pool.is_some() && state.sender.strong_count() > 0 {
            state.input = self.frame.take().map(Input::External);
        }
        let retired = state.reconcile_pressure();
        drop(state);
        drop(retired);
    }
}
impl State {
    fn upload_plan(
        &self,
        epoch: GpuEpoch,
        committed: bool,
        budget: RenderMemoryBudget,
    ) -> UploadPlan {
        let mut target = self.target_slots();
        let resident = self
            .pool
            .as_ref()
            .filter(|p| p.epoch == epoch)
            .map_or(0, |p| p.slots.len());
        // A retained image still consumes a lease until the first recovery commit.
        // Replace it with one slot before growing the ring on the next upload.
        if committed && resident == 0 && budget.max_active_textures.is_some() {
            target = target.min(1);
        }
        let can_upload = target > 0 && self.input.is_some();
        UploadPlan {
            epoch,
            generation: self.generation,
            can_upload,
            new_slots: if can_upload {
                target.saturating_sub(resident)
            } else {
                0
            },
            clear: self.clear_pending,
        }
    }

    fn reuse(c: &ImageProducerContext<'_>) -> ImageProduction {
        c.committed
            .cloned()
            .map_or(ImageProduction::NotReady, ImageProduction::ReuseCommitted)
    }

    fn idle_output(
        &self,
        epoch: GpuEpoch,
        committed: Option<&WgpuImageOutput>,
    ) -> Option<&Arc<TextureLease>> {
        let pool = self.pool.as_ref().filter(|pool| pool.epoch == epoch)?;
        let committed = committed.and_then(WgpuImageOutput::native_texture);
        ready_slots(pool.cursor, pool.slots.len(), |i| {
            let output = &pool.slots[i].output;
            Arc::strong_count(output) == 1
                && !output
                    .texture()
                    .zip(committed)
                    .is_some_and(|(a, b)| std::ptr::eq(a, b))
        })
        .next()
        .map(|i| &pool.slots[i].output)
    }

    fn fallback(
        &mut self,
        c: &mut ImageProducerContext<'_>,
        remaining: usize,
    ) -> Result<ImageProduction> {
        if !self.clear_pending {
            // NotReady also needs a lease when the renderer has no committed image.
            if c.committed.is_none() && remaining == 0 {
                return Err(WgpuRenderError::TargetsBusy);
            }
            return Ok(Self::reuse(c));
        }
        // Consumers may have pinned every idle slot since planning. Abort the
        // submission if no replacement was admitted, never expose stale pixels.
        let blank = match self.idle_output(c.epoch(), c.committed) {
            Some(slot) => c.writable_output(slot)?,
            None if remaining > 0 => {
                let slot = c.acquire_output(self.external)?;
                c.writable_output(&slot)?
            }
            None => return Err(WgpuRenderError::TargetsBusy),
        };
        drop(begin_color_pass(
            c,
            blank.native_view().unwrap(),
            "clear previous video generation",
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        ));
        self.clear_recorded = true;
        Ok(ImageProduction::Updated(blank))
    }
}
impl PersistentImageProducer for VideoTexture {
    fn plan(&self, c: &ImagePlanContext<'_>) -> Result<ImageProducerPlan> {
        let s = self.state.borrow();
        let e = c.image.extent();
        if c.image.image() != self.image
            || s.extent != [e.width, e.height]
            || WgpuImageOutput::format_for(c.image) != FORMAT
        {
            return Err(WgpuRenderError::InvalidTarget("video target"));
        }
        let upload = s.upload_plan(
            c.epoch,
            c.committed.is_some(),
            RenderMemoryBudget::effective(c.world),
        );
        let fallback = if upload.clear {
            s.idle_output(c.epoch, c.committed).is_none()
        } else {
            !upload.can_upload && c.committed.is_none()
        };
        let mut plan =
            ImageProducerPlan::outputs(c.image, upload.new_slots.max(usize::from(fallback)));
        if upload.new_slots > 0 && !s.external {
            let private = UploadLayout::new(&s.config)?
                .bytes()
                .saturating_mul(upload.new_slots as u64);
            plan.new_lease_bytes = plan.new_lease_bytes.saturating_add(private);
        }
        self.planned.set(Some((upload, plan.new_leases)));
        Ok(plan)
    }
    fn record(&mut self, c: &mut ImageProducerContext<'_>) -> Result<ImageProduction> {
        let mut state = self.state.borrow_mut();
        let s = &mut *state;
        if s.recording || s.recorded.is_some() || s.clear_recorded {
            return Err(WgpuRenderError::InvalidTarget(
                "video recording in progress",
            ));
        }
        let upload = s.upload_plan(
            c.epoch(),
            c.committed.is_some(),
            RenderMemoryBudget::effective(c.world),
        );
        // An earlier producer may have changed pressure in an external callback.
        // Never draw on an obsolete lease or scratch allocation plan.
        let (planned, leases) = self.planned.take().ok_or(WgpuRenderError::TargetsBusy)?;
        self.producer_epoch = Some(c.epoch());
        s.owner = Some((Rc::downgrade(&self.endpoint), c.epoch()));
        if planned != upload {
            return s.fallback(c, leases);
        }
        if s.pool
            .as_ref()
            .is_some_and(|pool| pool.epoch != upload.epoch)
        {
            s.pool = None;
        }
        if !upload.can_upload {
            return s.fallback(c, leases);
        }
        if upload.new_slots > 0 {
            if s.config
                .coded_size
                .iter()
                .any(|x| *x > c.device().limits().max_texture_dimension_2d)
            {
                return Err(WgpuRenderError::Capacity("video dimensions"));
            }
            let current = s.pool.as_mut();
            let pipe = match &current {
                Some(pool) => pool.pipe.clone(),
                None => (!s.external).then(|| {
                    s.stats.video_pipeline_creations += 1;
                    pipeline(c.device(), VIDEO, FORMAT)
                }),
            };
            let layout = pipe
                .as_ref()
                .map(|_| UploadLayout::new(&s.config))
                .transpose()?;
            let mut slots = vec![];
            let before = s.stats;
            for _ in 0..upload.new_slots {
                let output = c.acquire_output(s.external)?;
                let upload = pipe
                    .as_ref()
                    .zip(layout.as_ref())
                    .map(|(p, layout)| Upload::new(c.device(), p, layout, &mut s.stats))
                    .transpose()?;
                slots.push(Slot { output, upload })
            }
            c.work.created_buffer_calls +=
                s.stats.created_buffer_calls - before.created_buffer_calls;
            c.work.created_texture_calls +=
                s.stats.created_texture_calls - before.created_texture_calls;
            if let Some(pool) = current {
                pool.slots.extend(slots);
            } else {
                s.pool = Some(Pool {
                    epoch: c.epoch(),
                    slots,
                    pipe,
                    cursor: 0,
                });
            }
        }
        let p = s.pool.as_mut().unwrap();
        // Isolate failures before selecting a slot. Rebuild at most one staging buffer
        // per record boundary, leaving the immutable textures and bindings intact.
        let mut healthy = false;
        let mut can_replace = false;
        let mut newly_failed = false;
        let mut repair = None;
        for (i, slot) in p.slots.iter_mut().enumerate() {
            // Other consumers and in-flight submissions can release a slot.
            // The committed output is pinned until another slot replaces it.
            let committed = c
                .committed
                .and_then(WgpuImageOutput::native_texture)
                .zip(slot.output.texture())
                .is_some_and(|(a, b)| std::ptr::eq(a, b));
            let Some(u) = slot.upload.as_mut() else {
                can_replace |= !committed;
                healthy = true;
                continue;
            };
            match u.status.state() {
                UploadState::Ready => {
                    healthy = true;
                    can_replace |= !committed;
                    if !u.repaired {
                        u.retries = 0
                    }
                }
                UploadState::Mapping => {
                    healthy = true;
                    can_replace |= !committed;
                }
                UploadState::Failed => {
                    newly_failed = true;
                    s.stats.remap_failures += 1;
                    u.status.set(UploadState::Retiring);
                    can_replace |= !committed && u.retries < 2;
                }
                UploadState::Retiring => {
                    can_replace |= !committed && u.retries < 2;
                    if u.retries < 2 && Arc::strong_count(&slot.output) == 1 {
                        repair = Some(i);
                    }
                }
            }
        }
        // Report exhaustion once on the failing boundary. A subsequent retry may
        // repair one retired slot without resetting the device or the video clock.
        if !can_replace || (newly_failed && !healthy) {
            return Err(WgpuRenderError::Pass(Arc::new(VideoUploadExhausted)));
        }
        if let Some(i) = repair {
            let u = p.slots[i].upload.as_mut().unwrap();
            u.staging = buffer(
                c.device(),
                u.staging.size(),
                wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                true,
            );
            u.status = Arc::new(UploadStatus::new());
            u.retries += 1;
            u.repaired = true;
            s.stats.created_buffer_calls += 1;
            s.stats.upload_rebuilds += 1;
            c.work.created_buffer_calls += 1;
        }
        let input = s.input.as_ref().unwrap();
        let p = s.pool.as_ref().unwrap();
        let selected = ready_slots(p.cursor, p.slots.len(), |i| {
            let slot = &p.slots[i];
            Arc::strong_count(&slot.output) == 1
                && slot
                    .upload
                    .as_ref()
                    .is_none_or(|u| u.status.state() == UploadState::Ready)
        })
        .next();
        if let Some(i) = selected {
            let slot = &p.slots[i];
            let out = c.writable_output(&slot.output)?;
            match input {
                Input::Cpu(f) => {
                    let upload = slot.upload.as_ref().unwrap();
                    upload.record(c, p.pipe.as_ref().unwrap(), out.native_view().unwrap(), f)?
                }
                Input::External(_) => {
                    let Some(Input::External(frame)) = s.input.take() else {
                        unreachable!()
                    };
                    s.recording = true;
                    drop(state);
                    let mut guard = ExternalRecording {
                        state: &self.state,
                        frame: Some(frame),
                        slot: i,
                    };
                    let frame = guard.frame.as_ref().unwrap();
                    if let Err(error) = frame.copy(c.queue(), out.native_texture().unwrap()) {
                        if frame.is_revoked() {
                            guard.frame = None;
                        }
                        return Err(error);
                    }
                    guard.complete()?;
                    return Ok(ImageProduction::Updated(out));
                }
            }
            s.recorded = Some(i);
            return Ok(ImageProduction::Updated(out));
        }
        s.stats.backpressure += 1;
        s.fallback(c, leases - upload.new_slots)
    }
    fn commit(&mut self, _: &GpuSubmission) {
        self.finish(true)
    }
    fn abort(&mut self) {
        self.finish(false)
    }
    fn clear_caches(&mut self) {
        self.planned.set(None);
        let mut s = self.state.borrow_mut();
        let owner = self.owns(&s);
        self.producer_epoch = None;
        if !owner {
            if s.owner.is_none() && s.sender.ptr_eq(&Rc::downgrade(&self.endpoint)) {
                let retired = s.input.take();
                drop(s);
                drop(retired);
            }
            return;
        }
        s.owner = None;
        s.recorded = None;
        s.clear_pending = false;
        s.clear_recorded = false;
        // A bound producer owns the old epoch even after pressure retires its pool.
        // Consume the binding once: re-registration may clear again before recording.
        s.pool = None;
        let retired = s.input.take();
        let stale = s.reconcile_pressure();
        drop(s);
        drop((retired, stale));
    }
}
