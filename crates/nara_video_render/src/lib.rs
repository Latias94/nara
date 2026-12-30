//! Transactional, main-thread video outputs for the shared renderer.
#![forbid(unsafe_code)]
use nara_asset::{Handle, RenderImage2d, TextureRef};
pub use nara_render_core::gpu::WgpuRenderError;
use nara_render_core::gpu::*;
use nara_video::*;
use std::{
    cell::RefCell,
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
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoStats {
    pub created_texture_calls: u64,
    pub created_buffer_calls: u64,
    pub video_pipeline_creations: u64,
    pub video_bind_group_creations: u64,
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
struct Upload {
    staging: wgpu::Buffer,
    uniform: wgpu::Buffer,
    planes: Vec<wgpu::Texture>,
    group: wgpu::BindGroup,
    ready: Arc<AtomicU8>,
}
impl Upload {
    fn new(
        d: &wgpu::Device,
        pipe: &wgpu::RenderPipeline,
        c: &VideoStreamConfig,
        stats: &mut VideoStats,
    ) -> Result<Self> {
        let mut size = 256u64;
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
            size += (row.next_multiple_of(256) * h) as u64;
            planes.push(d.create_texture(&wgpu::TextureDescriptor {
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
            }));
            stats.created_texture_calls += 1;
        }
        if size > d.limits().max_buffer_size {
            return Err(WgpuRenderError::Capacity("video upload"));
        }
        let staging = buffer(
            d,
            size,
            wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
            true,
        );
        let uniform = buffer(
            d,
            48,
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
            ready: Arc::new(AtomicU8::new(1)),
        })
    }
    fn remap(&self) {
        let ready = self.ready.clone();
        self.staging
            .map_async(wgpu::MapMode::Write, .., move |result| {
                ready.store(if result.is_ok() { 1 } else { 2 }, Ordering::Release)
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
            .slice(..48)
            .copy_from_slice(bytemuck::cast_slice(&params));
        let mut base = 256;
        for p in &planes.0 {
            let pitch = p.row_bytes.next_multiple_of(256);
            for y in 0..p.rows {
                mapped
                    .slice(base..base + p.row_bytes)
                    .copy_from_slice(p.row(y).unwrap());
                base += pitch;
            }
        }
        drop(mapped);
        self.ready.store(0, Ordering::Release);
        self.staging.unmap();
        encoder.copy_buffer_to_buffer(&self.staging, 0, &self.uniform, 0, 48);
        let mut offset = 256;
        for (p, t) in planes.0.iter().zip(&self.planes) {
            let pitch = p.row_bytes.next_multiple_of(256);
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
struct Slot {
    output: Arc<TextureLease>,
    upload: Option<Upload>,
}
struct Pool {
    epoch: GpuEpoch,
    slots: Vec<Slot>,
    pipe: Option<wgpu::RenderPipeline>,
    cursor: usize,
}
struct State {
    config: VideoStreamConfig,
    extent: [u32; 2],
    generation: StreamGeneration,
    external: bool,
    count: usize,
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
    producer: bool,
}
impl Clone for VideoTexture {
    fn clone(&self) -> Self {
        Self {
            image: self.image,
            state: self.state.clone(),
            endpoint: Rc::default(),
            producer: false,
        }
    }
}
impl Drop for VideoTexture {
    fn drop(&mut self) {
        let retired = {
            let mut s = self.state.borrow_mut();
            if s.external && (self.producer || s.sender.ptr_eq(&Rc::downgrade(&self.endpoint))) {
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
            producer: false,
            image: RenderImage2d::allocate_handle()
                .map_err(|_| WgpuRenderError::Capacity("video handle"))?,
            state: Rc::new(RefCell::new(State {
                config,
                extent,
                generation,
                external,
                count,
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
    pub fn reset(&self, g: StreamGeneration) -> std::result::Result<(), VideoError> {
        let mut s = self.state.borrow_mut();
        if g <= s.generation {
            return Err(VideoError::StaleGeneration);
        }
        if s.recording || s.recorded.is_some() || s.clear_recorded {
            return Err(VideoError::InvalidState);
        }
        let retired = s.input.take();
        // NotReady retains the last committed output. Explicitly clear it if
        // the new generation has not produced its first frame by the next pass.
        s.clear_pending = s.pool.is_some();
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
        if let Some(i) = s.recorded.take() {
            let pool = s.pool.as_mut().unwrap();
            if let Some(upload) = &pool.slots[i].upload {
                upload.remap()
            }
            if commit {
                pool.cursor = (i + 1) % pool.slots.len();
                let retired = s.input.take();
                s.stats.commits += 1;
                drop(s);
                drop(retired);
            }
        }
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
    }
}
impl State {
    fn fallback(&mut self, c: &mut ImageProducerContext<'_>) -> Result<ImageProduction> {
        if !self.clear_pending {
            return Ok(c
                .committed
                .cloned()
                .map_or(ImageProduction::NotReady, ImageProduction::ReuseCommitted));
        }
        // Publish a separate blank lease until a ring slot can accept the new input.
        let slot = c.acquire_output(self.external)?;
        let blank = c.writable_output(&slot)?;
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
        let new_leases = if s.input.is_none() {
            usize::from(s.clear_pending || c.committed.is_none())
        } else if s.pool.as_ref().is_none_or(|p| p.epoch != c.epoch) {
            s.count
        } else {
            usize::from(s.clear_pending)
        };
        Ok(ImageProducerPlan::outputs(c.image, new_leases))
    }
    fn record(&mut self, c: &mut ImageProducerContext<'_>) -> Result<ImageProduction> {
        self.producer = true;
        let mut state = self.state.borrow_mut();
        let s = &mut *state;
        if s.recording || s.recorded.is_some() {
            return Err(WgpuRenderError::InvalidTarget(
                "video recording in progress",
            ));
        }
        if s.input.is_none() {
            return s.fallback(c);
        }
        if s.pool.as_ref().is_none_or(|p| p.epoch != c.epoch()) {
            if s.config
                .coded_size
                .iter()
                .any(|x| *x > c.device().limits().max_texture_dimension_2d)
            {
                return Err(WgpuRenderError::Capacity("video dimensions"));
            }
            let pipe = (!s.external).then(|| {
                s.stats.video_pipeline_creations += 1;
                pipeline(c.device(), VIDEO, FORMAT)
            });
            let mut slots = vec![];
            let before = s.stats;
            for _ in 0..s.count {
                let output = c.acquire_output(s.external)?;
                let upload = pipe
                    .as_ref()
                    .map(|p| Upload::new(c.device(), p, &s.config, &mut s.stats))
                    .transpose()?;
                slots.push(Slot { output, upload })
            }
            c.work.created_buffer_calls +=
                s.stats.created_buffer_calls - before.created_buffer_calls;
            c.work.created_texture_calls +=
                s.stats.created_texture_calls - before.created_texture_calls;
            s.pool = Some(Pool {
                epoch: c.epoch(),
                slots,
                pipe,
                cursor: 0,
            });
        }
        let input = s.input.as_ref().unwrap();
        let p = s.pool.as_ref().unwrap();
        for delta in 0..s.count {
            let i = (p.cursor + delta) % s.count;
            let slot = &p.slots[i];
            if Arc::strong_count(&slot.output) != 1 {
                continue;
            }
            let out = c.writable_output(&slot.output)?;
            match input {
                Input::Cpu(f) => {
                    let upload = slot.upload.as_ref().unwrap();
                    match upload.ready.load(Ordering::Acquire) {
                        1 => {}
                        0 => continue,
                        _ => return Err(WgpuRenderError::InvalidTarget("video remap failed")),
                    }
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
        s.pool = None;
        let retired = s.input.take();
        drop(s);
        drop(retired);
    }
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
