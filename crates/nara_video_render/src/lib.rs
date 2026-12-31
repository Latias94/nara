//! Transactional, main-thread video outputs for the shared renderer.
#![forbid(unsafe_code)]
use nara_asset::{Handle, RenderImage2d, TextureRef};
use nara_core::MemoryPressureLevel;
pub use nara_render_core::gpu::WgpuRenderError;
use nara_render_core::gpu::*;
use nara_video::*;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
mod stream;
pub use stream::*;
mod cutscene;
pub use cutscene::*;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const VIDEO: &str = include_str!(concat!(env!("OUT_DIR"), "/VIDEO.wgsl"));
type Result<T> = std::result::Result<T, WgpuRenderError>;

/// Match player queue depth to the upload ring. Encoded input uses a quarter,
/// half or all of the platform packet and byte ceilings, independently of overrides.
#[must_use]
pub fn video_limits_for_budget(budget: &RenderMemoryBudget) -> VideoLimits {
    let platform = VideoLimits::default();
    let divisor = match budget.preset {
        RenderBudgetPreset::CompactTbdr => 4,
        RenderBudgetPreset::BalancedUma => 2,
        RenderBudgetPreset::Desktop => 1,
    };
    VideoLimits {
        max_decoded_frames: budget.resolved_video_upload_slots(),
        decoded_bytes: usize::try_from(budget.resolved_video_decoded_budget_bytes())
            .unwrap_or(usize::MAX),
        max_encoded_packets: platform.max_encoded_packets / divisor,
        encoded_bytes: platform.encoded_bytes / divisor,
    }
}

/// No staging slot can replace the committed image. The current input is retained for retry.
#[derive(Debug)]
pub struct VideoUploadExhausted;
impl std::fmt::Display for VideoUploadExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("video upload pool exhausted")
    }
}
impl std::error::Error for VideoUploadExhausted {}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoStats {
    pub created_texture_calls: u64,
    pub created_buffer_calls: u64,
    pub video_pipeline_creations: u64,
    pub video_bind_group_creations: u64,
    pub cutscene_pipeline_creations: u64,
    pub cutscene_buffer_creations: u64,
    pub cutscene_rect_uploads: u64,
    pub remap_failures: u64,
    pub upload_rebuilds: u64,
    pub commits: u64,
    pub backpressure: u64,
}
fn pipeline(
    d: &wgpu::Device,
    shader: &'static str,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("video"),
        source: wgpu::ShaderSource::Wgsl(shader.into()),
    });
    let colors = [Some(format.into())];
    let mut desc = RasterPipeline::fullscreen("video", &module, "fs_main", &colors);
    desc.vertex = (&module, "vs_main");
    desc.create(d)
}
fn buffer(d: &wgpu::Device, size: u64, usage: wgpu::BufferUsages, mapped: bool) -> wgpu::Buffer {
    d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("video"),
        size,
        usage,
        mapped_at_creation: mapped,
    })
}
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UploadState {
    Ready,
    Mapping,
    Failed,
    Retiring,
}
struct UploadStatus(AtomicU8);
impl UploadStatus {
    fn new() -> Self {
        Self(AtomicU8::new(UploadState::Ready as u8))
    }
    fn state(&self) -> UploadState {
        match self.0.load(Ordering::Acquire) {
            0 => UploadState::Ready,
            1 => UploadState::Mapping,
            2 => UploadState::Failed,
            _ => UploadState::Retiring,
        }
    }
    fn set(&self, state: UploadState) {
        self.0.store(state as u8, Ordering::Release)
    }
    fn complete(&self, ok: bool) {
        let state = if ok {
            UploadState::Ready
        } else {
            UploadState::Failed
        };
        let _ = self.0.compare_exchange(
            UploadState::Mapping as u8,
            state as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}
struct Upload {
    staging: wgpu::Buffer,
    uniform: wgpu::Buffer,
    planes: Vec<wgpu::Texture>,
    group: wgpu::BindGroup,
    status: Arc<UploadStatus>,
    retries: u8,
    repaired: bool,
}
const VIDEO_UNIFORM_BYTES: u64 = 48;
struct UploadLayout {
    planes: Vec<wgpu::TextureDescriptor<'static>>,
    staging: u64,
    textures: u64,
}
impl UploadLayout {
    fn new(c: &VideoStreamConfig) -> Result<Self> {
        let mut staging = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let mut textures = 0u64;
        let mut planes = vec![];
        for (i, (row, h)) in c
            .format
            .layout(c.coded_size)
            .map_err(|_| WgpuRenderError::InvalidTarget("video size"))?
            .into_iter()
            .enumerate()
        {
            let (format, channels) = match (c.format, i) {
                (PixelFormat::Rgba8, _) => (wgpu::TextureFormat::Rgba8Unorm, 4),
                (PixelFormat::Nv12, 1) => (wgpu::TextureFormat::Rg8Unorm, 2),
                _ => (wgpu::TextureFormat::R8Unorm, 1),
            };
            let row_bytes = row as u64;
            staging = staging.saturating_add(
                row_bytes
                    .checked_next_multiple_of(u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT))
                    .ok_or(WgpuRenderError::Capacity("video pitch"))?
                    .saturating_mul(h as u64),
            );
            textures = textures.saturating_add(row_bytes.saturating_mul(h as u64));
            planes.push(wgpu::TextureDescriptor {
                label: Some("video plane"),
                size: wgpu::Extent3d {
                    width: (row / channels) as u32,
                    height: h as u32,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
        }
        Ok(Self {
            planes,
            staging,
            textures,
        })
    }
    fn bytes(&self) -> u64 {
        self.textures
            .saturating_add(self.staging)
            .saturating_add(VIDEO_UNIFORM_BYTES)
    }
}
impl Upload {
    fn new(
        d: &wgpu::Device,
        pipe: &wgpu::RenderPipeline,
        layout: &UploadLayout,
        stats: &mut VideoStats,
    ) -> Result<Self> {
        let size = layout.staging;
        if size > d.limits().max_buffer_size {
            return Err(WgpuRenderError::Capacity("video upload"));
        }
        let planes: Vec<_> = layout
            .planes
            .iter()
            .map(|desc| d.create_texture(desc))
            .collect();
        stats.created_texture_calls += planes.len() as u64;
        let staging = buffer(
            d,
            size,
            wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
            true,
        );
        let uniform = buffer(
            d,
            VIDEO_UNIFORM_BYTES,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            false,
        );
        stats.created_buffer_calls += 2;
        let views: Vec<_> = planes
            .iter()
            .map(|p| p.create_view(&Default::default()))
            .collect();
        let tex = |i: usize| {
            binding(
                i as u32,
                wgpu::BindingResource::TextureView(views.get(i).unwrap_or(&views[0])),
            )
        };
        let group = bind_group(
            d,
            "video",
            &pipe.get_bind_group_layout(0),
            &[
                tex(0),
                tex(1),
                tex(2),
                binding(3, uniform.as_entire_binding()),
            ],
        );
        stats.video_bind_group_creations += 1;
        Ok(Self {
            planes,
            staging,
            uniform,
            group,
            status: Arc::new(UploadStatus::new()),
            retries: 0,
            repaired: false,
        })
    }
    fn remap(&self) {
        let status = self.status.clone();
        self.staging
            .map_async(wgpu::MapMode::Write, .., move |result| {
                status.complete(result.is_ok())
            });
    }
    fn record(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pipe: &wgpu::RenderPipeline,
        view: &wgpu::TextureView,
        f: &DecodedVideoFrame,
    ) -> Result<()> {
        let FrameStorage::Cpu(planes) = &f.storage else {
            return Err(WgpuRenderError::InvalidTarget("external video"));
        };
        let v = f.visible_rect;
        let params = [
            v.x,
            v.y,
            v.width,
            v.height,
            f.pixel_format as u32,
            f.rotation as u32,
            u32::from(f.color.range == ColorRange::Limited),
            u32::from(f.color.matrix == MatrixCoefficients::Bt709),
            u32::from(f.color.transfer == TransferFunction::Srgb),
            0,
            0,
            0,
        ];
        let mut mapped = self
            .staging
            .get_mapped_range_mut(..)
            .map_err(|_| WgpuRenderError::TargetsBusy)?;
        mapped
            .slice(..VIDEO_UNIFORM_BYTES as usize)
            .copy_from_slice(bytemuck::cast_slice(&params));
        let mut base = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
        for p in &planes.0 {
            let pitch = p
                .row_bytes
                .next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
            for y in 0..p.rows {
                mapped
                    .slice(base..base + p.row_bytes)
                    .copy_from_slice(p.row(y).unwrap());
                base += pitch;
            }
        }
        drop(mapped);
        self.status.set(UploadState::Mapping);
        self.staging.unmap();
        encoder.copy_buffer_to_buffer(&self.staging, 0, &self.uniform, 0, VIDEO_UNIFORM_BYTES);
        let mut offset = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        for (p, t) in planes.0.iter().zip(&self.planes) {
            let pitch = p
                .row_bytes
                .next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
            encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.staging,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: Some(pitch as u32),
                        rows_per_image: None,
                    },
                },
                t.as_image_copy(),
                t.size(),
            );
            offset += (pitch * p.rows) as u64;
        }
        let mut pass = begin_color_pass(
            encoder,
            view,
            "video conversion",
            wgpu::LoadOp::Clear(wgpu::Color::BLACK),
        );
        pass.set_pipeline(pipe);
        pass.set_bind_group(0, &self.group, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}
pub trait ExternalFrameCopy {
    fn copy(&self, queue: &wgpu::Queue, target: &wgpu::Texture) -> Result<()>;
}
enum Input {
    Cpu(DecodedVideoFrame),
    External(Box<dyn ExternalFrameCopy>),
}
impl Drop for Upload {
    fn drop(&mut self) {
        self.status.set(UploadState::Retiring);
    }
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
            c.encoder,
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
                    upload.record(
                        c.encoder,
                        p.pipe.as_ref().unwrap(),
                        out.native_view().unwrap(),
                        f,
                    )?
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
#[test]
fn video_player_and_texture_share_budget_limits() {
    use RenderBudgetPreset::*;
    let config = VideoStreamConfig {
        codec: VideoCodec::Vp9,
        coded_size: [2048, 2048], // 16 MiB per RGBA frame.
        format: PixelFormat::Rgba8,
        profile: 0,
        bit_depth: 8,
        codec_private: vec![],
        color: Default::default(),
    };
    let platform = VideoLimits::default();
    for (preset, mib, slots, divisor) in [
        (CompactTbdr, 24, 2, 4),
        (BalancedUma, 48, 3, 2),
        (Desktop, 96, 3, 1),
    ] {
        let budget = RenderMemoryBudget::for_preset(preset);
        let limits = video_limits_for_budget(&budget);
        assert_eq!(limits.decoded_bytes, mib << 20);
        assert_eq!(limits.max_decoded_frames, slots);
        assert_eq!(
            limits.max_encoded_packets,
            platform.max_encoded_packets / divisor
        );
        assert_eq!(limits.encoded_bytes, platform.encoded_bytes / divisor);
        let texture = VideoTexture::for_budget(
            config.clone(),
            config.coded_size,
            StreamGeneration(1),
            &budget,
            false,
        )
        .unwrap();
        assert_eq!(texture.state.borrow().configured_slots, slots);
        let decoder = MockVideoDecoder {
            output_window: 2,
            ..Default::default()
        };
        let mut player = VideoPlayer::new(decoder, limits);
        if preset == CompactTbdr {
            assert_eq!(
                player.open(config.clone()),
                Err(VideoError::InsufficientOutputWindow { required: 2 })
            );
        } else {
            player.open(config.clone()).unwrap();
        }
    }
    for (slots, expected) in [
        (None, 3),
        (Some(0), 2),
        (Some(1), 2),
        (Some(2), 2),
        (Some(3), 3),
        (Some(usize::MAX), 3),
    ] {
        let budget = RenderMemoryBudget {
            video_upload_slots: slots,
            video_decoded_budget_bytes: Some(0),
            ..RenderMemoryBudget::desktop()
        };
        let limits = video_limits_for_budget(&budget);
        assert_eq!(limits.max_decoded_frames, expected);
        let mut player = VideoPlayer::new(MockVideoDecoder::default(), limits);
        assert_eq!(player.open(config.clone()), Err(VideoError::Budget));
    }
    let mut player = VideoPlayer::new(MockVideoDecoder::default(), platform);
    let g = player.open(config.clone()).unwrap();
    let t = VideoTexture::new(config.clone(), config.coded_size, g, 3, false).unwrap();
    use MemoryPressureLevel::*;
    for (level, slots) in [(Elevated, 2), (Critical, 0), (Nominal, 3)] {
        t.apply_memory_pressure(&mut player, level).unwrap();
        let state = t.state.borrow();
        assert_eq!(state.generation, player.generation());
        assert_eq!(player.poster(), level == Critical);
        assert_eq!(state.target_slots(), slots);
    }
    let budget = RenderMemoryBudget {
        video_decoded_budget_bytes: Some(12 << 20),
        video_upload_slots: Some(2),
        ..RenderMemoryBudget::desktop()
    };
    let limits = video_limits_for_budget(&budget);
    assert_eq!(limits.decoded_bytes, 12 << 20);
    assert_eq!(limits.max_decoded_frames, 2);
    assert_eq!(limits.max_encoded_packets, platform.max_encoded_packets);
    let mut player = VideoPlayer::new(MockVideoDecoder::default(), limits);
    assert_eq!(player.open(config), Err(VideoError::Budget));
}

#[cfg(test)]
#[test]
fn external_drop_can_inspect_reset_and_clear() {
    struct Reentrant(VideoTexture, Rc<std::cell::Cell<usize>>);
    impl ExternalFrameCopy for Reentrant {
        fn copy(&self, _: &wgpu::Queue, _: &wgpu::Texture) -> Result<()> {
            unreachable!()
        }
    }
    impl Drop for Reentrant {
        fn drop(&mut self) {
            let _ = self.0.stats();
            self.1.set(self.1.get() + 1);
        }
    }
    let c = VideoStreamConfig {
        codec: VideoCodec::Vp9,
        coded_size: [8, 8],
        format: PixelFormat::Rgba8,
        profile: 0,
        bit_depth: 8,
        codec_private: vec![],
        color: Default::default(),
    };
    let mut texture = VideoTexture::new(c, [8, 8], StreamGeneration(1), 2, true).unwrap();
    let count = std::rc::Rc::new(std::cell::Cell::new(0));
    for g in 1..=2 {
        texture
            .submit_external(
                StreamGeneration(g),
                Reentrant(texture.clone(), count.clone()),
            )
            .unwrap();
        if g == 1 {
            texture.reset(StreamGeneration(2)).unwrap();
        } else {
            texture.clear_caches();
        }
        assert_eq!(count.get(), g as usize);
    }
    let observer = texture.observe();
    texture
        .submit_external(
            StreamGeneration(2),
            Reentrant(texture.clone(), count.clone()),
        )
        .unwrap();
    drop(texture);
    assert_eq!(count.get(), 3);
    assert!(observer.stats().is_none());
}

#[test]
fn single_remap_failure_does_not_hide_healthy_slots() {
    let states = [
        UploadStatus::new(),
        UploadStatus::new(),
        UploadStatus::new(),
    ];
    states[0].set(UploadState::Mapping);
    states[0].complete(false);
    states[1].set(UploadState::Mapping);
    let select =
        || ready_slots(0, states.len(), |i| states[i].state() == UploadState::Ready).next();
    assert_eq!(select(), Some(2));
    states[0].set(UploadState::Retiring);
    states[0].complete(true);
    states[1].complete(true);
    assert_eq!(select(), Some(1));
    assert_eq!(states[0].state(), UploadState::Retiring);
}

#[cfg(all(test, feature = "reference-codec", not(target_family = "wasm")))]
mod gpu_tests {
    use super::*;

    fn setup(
        count: usize,
    ) -> (
        nara_render_host::OffscreenRunner,
        VideoTexture,
        VideoStreamConfig,
    ) {
        use nara_render_core::{Extent2d, RenderImagePacket, RenderImageTargets, RenderPlugin};
        use nara_render_host::OffscreenRunner;
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let c = VideoStreamConfig {
            codec: VideoCodec::Intra,
            format: PixelFormat::Rgba8,
            coded_size: [32, 32],
            color: Default::default(),
            profile: 0,
            bit_depth: 8,
            codec_private: vec![],
        };
        let texture =
            VideoTexture::new(c.clone(), c.coded_size, StreamGeneration(1), count, false).unwrap();
        let extent = Extent2d::new(32, 32).unwrap();
        let mut builder =
            OffscreenRunner::builder(gpu, Default::default(), extent, Default::default()).unwrap();
        builder
            .app_mut()
            .add_plugins(RenderPlugin::default())
            .unwrap();
        let world = builder.app_mut().world_mut().unwrap();
        world
            .resource_mut::<RenderImageTargets>()
            .insert(RenderImagePacket::new(texture.image(), extent).unwrap());
        let mut passes = RenderPassRegistry::default();
        passes
            .register_image_producer(texture.image(), texture.clone())
            .unwrap();
        world.insert_non_send(passes);
        (builder.start().unwrap(), texture, c)
    }
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn pressure_retires_mapping_slots_and_rebuilds_lazily() {
        use MemoryPressureLevel::*;
        let (mut runner, t, c) = setup(3);
        let mut draw = || {
            let frame = runner.step(std::time::Duration::ZERO).unwrap();
            runner.readback_target(&frame, t.image()).unwrap()
        };
        t.submit(test_pattern(&c, 0).unwrap()).unwrap();
        draw();
        t.set_memory_pressure(Elevated);
        assert_eq!(t.output_leases().len(), 2);
        let steady = t.stats();
        for i in 1..12 {
            t.set_memory_pressure(Elevated);
            t.submit(test_pattern(&c, i).unwrap()).unwrap();
            draw();
        }
        assert_eq!(t.stats().commits, 12);
        assert_eq!(t.stats().created_buffer_calls, steady.created_buffer_calls);
        assert_eq!(t.stats().video_pipeline_creations, 1);
        let held: Vec<_> = t
            .output_leases()
            .iter()
            .map(|w| w.upgrade().unwrap())
            .collect();
        t.submit(test_pattern(&c, 12).unwrap()).unwrap();
        let committed = draw();
        assert_eq!(t.stats().commits, 12);
        let status = t.state.borrow().pool.as_ref().unwrap().slots[0]
            .upload
            .as_ref()
            .unwrap()
            .status
            .clone();
        status.set(UploadState::Mapping);
        t.set_memory_pressure(Critical);
        status.complete(true);
        assert_eq!(status.state(), UploadState::Retiring);
        assert!(t.output_leases().is_empty());
        assert_eq!(draw(), committed);
        assert!(held.iter().all(|lease| lease.texture().is_some()));
        t.set_memory_pressure(Nominal);
        assert!(t.output_leases().is_empty());
        draw();
        assert_eq!(t.output_leases().len(), 3);
        assert_eq!(t.stats().commits, 13);
        t.set_memory_pressure(Critical);
        t.set_memory_pressure(Nominal);
        draw();
        assert!(t.output_leases().is_empty());
        assert_eq!(t.stats().video_pipeline_creations, 2);
    }
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn double_buffer_exhaustion_recovers_the_pending_frame_exactly_once() {
        let (mut runner, texture, c) = setup(2);
        let step = std::time::Duration::ZERO;
        // Alternate A and B. Fail A's original map and both repaired maps.
        for i in 0..6 {
            texture.submit(test_pattern(&c, i).unwrap()).unwrap();
            let frame = runner.step(step).unwrap();
            runner.readback_target(&frame, texture.image()).unwrap();
            assert_eq!(texture.stats().commits, u64::from(i) + 1);
            if i % 2 == 0 {
                let state = texture.state.borrow();
                let a = state.pool.as_ref().unwrap().slots[0]
                    .upload
                    .as_ref()
                    .unwrap();
                a.status.set(UploadState::Mapping);
                a.status.complete(false);
            }
        }
        assert_eq!(texture.stats().upload_rebuilds, 2);
        let pending = test_pattern(&c, 6).unwrap();
        let pts = pending.pts;
        texture.submit(pending).unwrap();
        for _ in 0..2 {
            assert_eq!(
                runner.step(step).err().unwrap().to_string(),
                VideoUploadExhausted.to_string()
            );
            assert_eq!(texture.stats().commits, 6);
        }
        texture.recover_upload_pool().unwrap();
        assert_eq!(texture.state.borrow().generation, StreamGeneration(1));
        assert!(matches!(&texture.state.borrow().input,Some(Input::Cpu(f)) if f.pts == pts));
        for _ in 0..2 {
            let out = runner.step(step).unwrap();
            runner.readback_target(&out, texture.image()).unwrap();
            assert_eq!(texture.stats().commits, 7);
        }
        assert_eq!(texture.stats().upload_rebuilds, 3);
        assert!(texture.state.borrow().input.is_none());
    }
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn all_remap_retries_exhausted_can_start_a_new_repair_cycle() {
        let (mut runner, texture, c) = setup(2);
        let step = std::time::Duration::ZERO;
        for i in 0..6 {
            texture.submit(test_pattern(&c, i).unwrap()).unwrap();
            if i >= 2 {
                assert_eq!(
                    runner.step(step).err().unwrap().to_string(),
                    VideoUploadExhausted.to_string()
                );
            }
            let frame = runner.step(step).unwrap();
            runner.readback_target(&frame, texture.image()).unwrap();
            assert_eq!(texture.stats().commits, u64::from(i) + 1);
            let state = texture.state.borrow();
            let pool = state.pool.as_ref().unwrap();
            let committed = &pool.slots[1 - pool.cursor];
            let status = &committed.upload.as_ref().unwrap().status;
            status.set(UploadState::Mapping);
            status.complete(false);
        }
        assert_eq!(texture.stats().upload_rebuilds, 4);
        texture.submit(test_pattern(&c, 6).unwrap()).unwrap();
        for _ in 0..2 {
            assert_eq!(
                runner.step(step).err().unwrap().to_string(),
                VideoUploadExhausted.to_string()
            );
            assert_eq!(texture.stats().commits, 6);
        }
        texture.recover_upload_pool().unwrap();
        for _ in 0..2 {
            let frame = runner.step(step).unwrap();
            runner.readback_target(&frame, texture.image()).unwrap();
            assert_eq!(texture.stats().commits, 7);
        }
        assert_eq!(texture.stats().upload_rebuilds, 5);
        assert_eq!(texture.stats().video_pipeline_creations, 1);
    }
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn failed_remap_is_skipped_then_repaired_without_rebuilding_the_pool() {
        let (mut runner, texture, c) = setup(3);
        for i in 0..4 {
            if i == 1 {
                let state = texture.state.borrow();
                let pool = state.pool.as_ref().unwrap();
                let status = &pool.slots[pool.cursor].upload.as_ref().unwrap().status;
                status.set(UploadState::Mapping);
                status.complete(false);
            }
            texture.submit(test_pattern(&c, i).unwrap()).unwrap();
            let out = runner.step(std::time::Duration::ZERO).unwrap();
            runner.readback_target(&out, texture.image()).unwrap();
            let stats = texture.stats();
            assert_eq!(stats.commits, u64::from(i) + 1);
            assert_eq!(stats.remap_failures, u64::from(i >= 1));
            assert_eq!(stats.upload_rebuilds, u64::from(i >= 2));
            assert_eq!(stats.video_pipeline_creations, 1);
        }
        {
            let state = texture.state.borrow();
            for slot in &state.pool.as_ref().unwrap().slots {
                let status = &slot.upload.as_ref().unwrap().status;
                status.set(UploadState::Mapping);
                status.complete(false);
            }
        }
        texture.submit(test_pattern(&c, 4).unwrap()).unwrap();
        let error = runner.step(std::time::Duration::ZERO).err().unwrap();
        assert_eq!(error.to_string(), VideoUploadExhausted.to_string());
        assert_eq!(texture.stats().commits, 4);
        let out = runner.step(std::time::Duration::ZERO).unwrap();
        runner.readback_target(&out, texture.image()).unwrap();
        assert_eq!(texture.stats().commits, 5);
        assert_eq!(texture.stats().upload_rebuilds, 2);
        assert_eq!(texture.stats().video_pipeline_creations, 1);
    }
}
