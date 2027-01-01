//! Transactional texture publication, slot ownership and pressure recovery.
use super::{Result, VideoStats, VideoUploadExhausted, buffer, pipeline, upload::*};
use nara_asset::{Handle, RenderImage2d, TextureRef};
use nara_core::MemoryPressureLevel;
use nara_render_core::gpu::*;
use nara_video::*;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const VIDEO: &str = include_str!(concat!(env!("OUT_DIR"), "/VIDEO.wgsl"));
pub trait ExternalFrameCopy {
    fn copy(&self, queue: &wgpu::Queue, target: &wgpu::Texture) -> Result<()>;
}
enum Input {
    Cpu(DecodedVideoFrame),
    External(Box<dyn ExternalFrameCopy>),
}
struct Slot {
    output: Arc<TextureLease>,
    upload: Option<Upload>,
}
fn ready_slots(
    cursor: usize,
    count: usize,
    available: impl Fn(usize) -> bool,
) -> impl Iterator<Item = usize> {
    (0..count)
        .map(move |delta| (cursor + delta) % count)
        .filter(move |&i| available(i))
}
struct Pool {
    epoch: GpuEpoch,
    slots: Vec<Slot>,
    pipe: Option<wgpu::RenderPipeline>,
    cursor: usize,
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct UploadPlan {
    epoch: GpuEpoch,
    can_upload: bool,
    new_slots: usize,
    clear: bool,
}

struct State {
    config: VideoStreamConfig,
    extent: [u32; 2],
    generation: StreamGeneration,
    external: bool,
    configured_slots: usize,
    pressure: MemoryPressureLevel,
    next_generation: Option<StreamGeneration>,
    input: Option<Input>,
    sender: std::rc::Weak<()>,
    pool: Option<Pool>,
    recording: bool,
    recorded: Option<usize>,
    clear_pending: bool,
    clear_recorded: bool,
    stats: VideoStats,
}
/// Non-owning view for external callbacks. It expires with the texture.
#[derive(Clone)]
pub struct VideoTextureObserver(std::rc::Weak<RefCell<State>>);
impl VideoTextureObserver {
    pub fn stats(&self) -> Option<VideoStats> {
        Some(self.0.upgrade()?.try_borrow().ok()?.stats)
    }
}
/// Clones share the logical image. Each external submission is owned by
/// the handle that submitted it until commit, cancellation or handle drop.
pub struct VideoTexture {
    image: Handle<RenderImage2d>,
    state: Rc<RefCell<State>>,
    endpoint: Rc<()>,
    producer_bound: bool,
    // Per producer handle, so another clone cannot overwrite an admitted plan.
    planned: Cell<Option<UploadPlan>>,
}
impl Clone for VideoTexture {
    fn clone(&self) -> Self {
        Self {
            image: self.image,
            state: self.state.clone(),
            endpoint: Rc::default(),
            producer_bound: false,
            planned: Cell::new(None),
        }
    }
}
impl Drop for VideoTexture {
    fn drop(&mut self) {
        let retired = {
            let mut s = self.state.borrow_mut();
            if s.external
                && (self.producer_bound || s.sender.ptr_eq(&Rc::downgrade(&self.endpoint)))
            {
                s.sender = Default::default();
                s.input.take()
            } else {
                None
            }
        };
        drop(retired);
    }
}
impl VideoTexture {
    /// Allocate the upload ring with the same depth as the player queue.
    pub fn for_budget(
        config: VideoStreamConfig,
        extent: [u32; 2],
        generation: StreamGeneration,
        budget: &RenderMemoryBudget,
        external: bool,
    ) -> Result<Self> {
        Self::new(
            config,
            extent,
            generation,
            budget.resolved_video_upload_slots(),
            external,
        )
    }

    /// Apply a host pressure sample to a paired player and texture. Pressure-driven
    /// generation changes discard stale input but keep the last committed image.
    pub fn apply_memory_pressure<D: VideoDecoder>(
        &self,
        player: &mut VideoPlayer<D>,
        level: MemoryPressureLevel,
    ) -> std::result::Result<(), VideoError> {
        let previous = player.generation();
        {
            let s = self.state.borrow();
            if s.next_generation.unwrap_or(s.generation) != previous {
                return Err(VideoError::StaleGeneration);
            }
        }
        let result = match level {
            MemoryPressureLevel::Nominal => player.relieve_memory_pressure(),
            MemoryPressureLevel::Elevated => player.memory_pressure(false),
            MemoryPressureLevel::Critical => player.memory_pressure(true),
        };
        // Flush advances the generation before either decoder callback can fail.
        let mut s = self.state.borrow_mut();
        if player.generation() != previous {
            s.next_generation = Some(player.generation());
        }
        s.pressure = level;
        let retired = s.reconcile_pressure();
        drop(s);
        drop(retired);
        result
    }

    /// Independent GPU pressure. Retain any pending input for retry on recovery.
    pub fn set_memory_pressure(&self, level: MemoryPressureLevel) {
        let mut s = self.state.borrow_mut();
        s.pressure = level;
        let retired = s.reconcile_pressure();
        drop(s);
        drop(retired);
    }

    pub fn observe(&self) -> VideoTextureObserver {
        VideoTextureObserver(Rc::downgrade(&self.state))
    }
    pub fn new(
        config: VideoStreamConfig,
        extent: [u32; 2],
        generation: StreamGeneration,
        count: usize,
        external: bool,
    ) -> Result<Self> {
        if !(2..=3).contains(&count)
            || extent.contains(&0)
            || config.format == PixelFormat::P010
            || config.format.layout(config.coded_size).is_err()
        {
            return Err(WgpuRenderError::InvalidTarget("video descriptor"));
        }
        Ok(Self {
            endpoint: Rc::default(),
            producer_bound: false,
            planned: Cell::new(None),
            image: RenderImage2d::allocate_handle()
                .map_err(|_| WgpuRenderError::Capacity("video handle"))?,
            state: Rc::new(RefCell::new(State {
                config,
                extent,
                generation,
                external,
                configured_slots: count,
                pressure: MemoryPressureLevel::Nominal,
                next_generation: None,
                input: None,
                sender: Default::default(),
                pool: None,
                recording: false,
                recorded: None,
                clear_pending: false,
                clear_recorded: false,
                stats: VideoStats::default(),
            })),
        })
    }
    pub fn image(&self) -> Handle<RenderImage2d> {
        self.image
    }
    pub fn texture_ref(&self) -> TextureRef {
        TextureRef::render_target(self.image)
    }
    /// Non-owning diagnostics for detecting outstanding output consumers after retirement.
    pub fn output_leases(&self) -> Vec<std::sync::Weak<TextureLease>> {
        self.state
            .borrow()
            .pool
            .iter()
            .flat_map(|pool| pool.slots.iter().map(|s| Arc::downgrade(&s.output)))
            .collect()
    }
    pub fn stats(&self) -> VideoStats {
        self.state.borrow().stats
    }
    /// Start another bounded remap repair cycle after the device recovers.
    /// The current image, pending CPU frame and stream generation stay intact.
    pub fn recover_upload_pool(&self) -> std::result::Result<(), VideoError> {
        let mut s = self.state.borrow_mut();
        if s.external || s.recording || s.recorded.is_some() || s.clear_recorded {
            return Err(VideoError::InvalidState);
        }
        if let Some(pool) = &mut s.pool {
            for slot in &mut pool.slots {
                if let Some(u) = &mut slot.upload
                    && matches!(
                        u.status.state(),
                        UploadState::Failed | UploadState::Retiring
                    )
                {
                    u.retries = 0;
                }
            }
        }
        Ok(())
    }
    pub fn reset(&self, g: StreamGeneration) -> std::result::Result<(), VideoError> {
        if g <= self.state.borrow().generation {
            return Err(VideoError::StaleGeneration);
        }
        self.rebind(g)
    }
    /// Explicitly replace the stream, including when switching back to an older player.
    pub fn rebind(&self, g: StreamGeneration) -> std::result::Result<(), VideoError> {
        let mut s = self.state.borrow_mut();
        if g.instance() == s.generation.instance() && g <= s.generation {
            return Err(VideoError::StaleGeneration);
        }
        if s.recording || s.recorded.is_some() || s.clear_recorded {
            return Err(VideoError::InvalidState);
        }
        let retired = s.input.take();
        // NotReady retains the last committed output. Explicitly clear it if
        // the new generation has not produced its first frame by the next pass.
        s.clear_pending = s.pool.is_some() || s.stats.commits != 0;
        s.generation = g;
        drop(s);
        drop(retired);
        Ok(())
    }
    pub fn submit(&self, f: DecodedVideoFrame) -> std::result::Result<(), VideoError> {
        let mut s = self.state.borrow_mut();
        if f.stream_generation != s.generation {
            return Err(VideoError::StaleGeneration);
        }
        f.validate()?;
        if s.external
            || s.input.is_some()
            || !matches!(f.storage, FrameStorage::Cpu(_))
            || f.coded_size != s.config.coded_size
            || f.pixel_format != s.config.format
            || f.visible_rect.size(f.rotation) != s.extent
        {
            return Err(VideoError::InvalidFrame);
        }
        if f.color.primaries != ColorPrimaries::Bt709
            || !matches!(
                f.color.transfer,
                TransferFunction::Srgb | TransferFunction::Bt709
            )
        {
            return Err(VideoError::UnsupportedColorTransfer);
        }
        s.input = Some(Input::Cpu(f));
        Ok(())
    }
    pub fn submit_external(
        &self,
        g: StreamGeneration,
        frame: impl ExternalFrameCopy + 'static,
    ) -> std::result::Result<(), VideoError> {
        let mut s = self.state.borrow_mut();
        if s.generation != g {
            return Err(VideoError::StaleGeneration);
        }
        if !s.external || s.recording || s.recorded.is_some() || s.input.is_some() {
            return Err(VideoError::InvalidState);
        }
        s.sender = Rc::downgrade(&self.endpoint);
        s.input = Some(Input::External(Box::new(frame)));
        Ok(())
    }
    fn finish(&self, commit: bool) {
        let mut s = self.state.borrow_mut();
        if commit && (s.clear_recorded || s.recorded.is_some()) {
            s.clear_pending = false;
        }
        s.clear_recorded = false;
        let mut retired = None;
        if let Some(i) = s.recorded.take() {
            let pool = s.pool.as_mut().unwrap();
            if let Some(upload) = &mut pool.slots[i].upload {
                upload.repaired = false;
                upload.remap()
            }
            if commit {
                pool.cursor = (i + 1) % pool.slots.len();
                retired = s.input.take();
                s.stats.commits += 1;
            }
        }
        let stale = s.reconcile_pressure();
        drop(s);
        drop((retired, stale));
    }
}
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
    fn target_slots(&self) -> usize {
        match self.pressure {
            MemoryPressureLevel::Nominal => self.configured_slots,
            MemoryPressureLevel::Elevated => 2,
            MemoryPressureLevel::Critical => 0,
        }
    }

    // Defer retirement while a recording owns slot indices. Output leases are
    // independently owned by the renderer and any outstanding consumers.
    fn reconcile_pressure(&mut self) -> Option<Input> {
        if self.recording || self.recorded.is_some() || self.clear_recorded {
            return None;
        }
        let target = self.target_slots();
        if target == 0 {
            self.pool = None;
        } else if let Some(pool) = &mut self.pool {
            // Prefer retiring idle storage to orphaning the committed lease.
            if pool.slots.len() > target
                && Arc::strong_count(&pool.slots[target].output) > 1
                && let Some(idle) = pool.slots[..target]
                    .iter()
                    .position(|slot| Arc::strong_count(&slot.output) == 1)
            {
                pool.slots.swap(idle, target);
            }
            pool.slots.truncate(target);
            pool.cursor %= pool.slots.len();
        }
        let generation = self.next_generation.take()?;
        self.generation = generation;
        self.input.take()
    }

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
        // Start with a double buffer, then add the final slot on the next upload.
        if committed && resident == 0 && budget.max_active_textures.is_some() {
            target = target.min(2);
        }
        let can_upload = target > 0 && self.input.is_some();
        UploadPlan {
            epoch,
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

    fn fallback(&mut self, c: &mut ImageProducerContext<'_>) -> Result<ImageProduction> {
        if !self.clear_pending {
            return Ok(Self::reuse(c));
        }
        // Reuse an idle pooled slot when available so stream resets/loops stay allocation-free.
        let committed = c.committed.and_then(WgpuImageOutput::native_texture);
        let pooled = self
            .pool
            .as_ref()
            .filter(|pool| pool.epoch == c.epoch())
            .and_then(|pool| {
                ready_slots(pool.cursor, pool.slots.len(), |i| {
                    let output = &pool.slots[i].output;
                    Arc::strong_count(output) == 1
                        && output
                            .texture()
                            .is_none_or(|t| !committed.is_some_and(|p| std::ptr::eq(t, p)))
                })
                .next()
                .map(|i| &pool.slots[i].output)
            });
        let blank = match pooled {
            Some(slot) => c.writable_output(slot)?,
            None => {
                let slot = c.acquire_output(self.external)?;
                c.writable_output(&slot)?
            }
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
        let fallback = upload.clear || (!upload.can_upload && c.committed.is_none());
        let mut plan =
            ImageProducerPlan::outputs(c.image, upload.new_slots.max(usize::from(fallback)));
        if upload.new_slots > 0 && !s.external {
            let private = UploadLayout::new(&s.config)?
                .bytes()
                .saturating_mul(upload.new_slots as u64);
            plan.new_lease_bytes = plan.new_lease_bytes.saturating_add(private);
        }
        self.planned.set(Some(upload));
        Ok(plan)
    }
    fn record(&mut self, c: &mut ImageProducerContext<'_>) -> Result<ImageProduction> {
        self.producer_bound = true;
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
        if self.planned.take() != Some(upload) {
            return Ok(State::reuse(c));
        }
        if !upload.can_upload {
            return s.fallback(c);
        }
        if upload.new_slots > 0 {
            if s.config
                .coded_size
                .iter()
                .any(|x| *x > c.device().limits().max_texture_dimension_2d)
            {
                return Err(WgpuRenderError::Capacity("video dimensions"));
            }
            let current = s.pool.as_mut().filter(|p| p.epoch == c.epoch());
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
                    guard
                        .frame
                        .as_ref()
                        .unwrap()
                        .copy(c.queue(), out.native_texture().unwrap())?;
                    guard.complete()?;
                    return Ok(ImageProduction::Updated(out));
                }
            }
            s.recorded = Some(i);
            return Ok(ImageProduction::Updated(out));
        }
        s.stats.backpressure += 1;
        s.fallback(c)
    }
    fn commit(&mut self, _: &GpuSubmission) {
        self.finish(true)
    }
    fn abort(&mut self) {
        self.finish(false)
    }
    fn clear_caches(&mut self) {
        let mut s = self.state.borrow_mut();
        s.recorded = None;
        s.clear_pending = false;
        s.clear_recorded = false;
        // A bound producer owns the old epoch even after pressure retires its pool.
        // Consume the binding once: re-registration may clear again before recording.
        s.pool = None;
        self.planned.set(None);
        let invalidate = std::mem::take(&mut self.producer_bound)
            || s.sender.ptr_eq(&Rc::downgrade(&self.endpoint));
        let retired = if invalidate { s.input.take() } else { None };
        let stale = s.reconcile_pressure();
        drop(s);
        drop((retired, stale));
    }
}

#[cfg(test)]
#[path = "tests.rs"]
pub(crate) mod tests;
