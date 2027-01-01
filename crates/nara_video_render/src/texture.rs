//! Shared texture binding and generation ownership.
use super::*;
mod upload;
use upload::*;
mod producer;
#[cfg(test)]
mod tests;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const VIDEO: &str = include_str!(concat!(env!("OUT_DIR"), "/VIDEO.wgsl"));
pub trait ExternalFrameCopy {
    /// A revoked lease can never be copied again. Other copy errors remain retryable.
    fn is_revoked(&self) -> bool {
        false
    }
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
    generation: StreamGeneration,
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
    owner: Option<(std::rc::Weak<()>, GpuEpoch)>,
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
    producer_epoch: Option<GpuEpoch>,
    // Per producer handle, so another clone cannot overwrite an admitted plan.
    planned: Cell<Option<(UploadPlan, usize)>>,
}
impl Clone for VideoTexture {
    fn clone(&self) -> Self {
        Self {
            image: self.image,
            state: self.state.clone(),
            endpoint: Rc::default(),
            producer_epoch: None,
            planned: Cell::new(None),
        }
    }
}
impl Drop for VideoTexture {
    fn drop(&mut self) {
        // The registry can drop the producer while application handles survive.
        if self.producer_epoch.is_some() {
            self.clear_caches();
            return;
        }
        let retired = {
            let mut s = self.state.borrow_mut();
            if s.external && s.sender.ptr_eq(&Rc::downgrade(&self.endpoint)) {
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
            producer_epoch: None,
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
                owner: None,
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
        if s.input.is_some() {
            s.stats.backpressure += 1;
            return Err(VideoError::InvalidFrame);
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
        if !s.external {
            return Err(VideoError::InvalidState);
        }
        if s.recording || s.recorded.is_some() || s.input.is_some() {
            s.stats.backpressure += 1;
            return Err(VideoError::InvalidState);
        }
        s.sender = Rc::downgrade(&self.endpoint);
        s.input = Some(Input::External(Box::new(frame)));
        Ok(())
    }
    fn owns(&self, s: &State) -> bool {
        s.owner.as_ref().is_some_and(|(id, epoch)| {
            Some(*epoch) == self.producer_epoch && id.ptr_eq(&Rc::downgrade(&self.endpoint))
        })
    }
    fn finish(&self, commit: bool) {
        let mut s = self.state.borrow_mut();
        if !self.owns(&s) {
            return;
        }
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
}
