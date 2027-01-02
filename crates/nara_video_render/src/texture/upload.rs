//! Aligned plane staging and asynchronous remapping.
use super::*;
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UploadState {
    Ready,
    Mapping,
    Failed,
    Retiring,
}
pub(super) struct UploadStatus(AtomicU8);
impl UploadStatus {
    pub(super) fn new() -> Self {
        Self(AtomicU8::new(UploadState::Ready as u8))
    }
    pub(super) fn state(&self) -> UploadState {
        match self.0.load(Ordering::Acquire) {
            0 => UploadState::Ready,
            1 => UploadState::Mapping,
            2 => UploadState::Failed,
            _ => UploadState::Retiring,
        }
    }
    pub(super) fn set(&self, state: UploadState) {
        self.0.store(state as u8, Ordering::Release)
    }
    pub(super) fn complete(&self, ok: bool) {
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
pub(super) struct Upload {
    pub(super) staging: wgpu::Buffer,
    uniform: wgpu::Buffer,
    planes: Vec<(wgpu::Texture, PlaneCopy)>,
    group: wgpu::BindGroup,
    pub(super) status: Arc<UploadStatus>,
    pub(super) retries: u8,
    pub(super) repaired: bool,
}
const VIDEO_UNIFORM_BYTES: u64 = 48;
// One immutable layout drives the allocation, mapped writes and GPU copies.
#[derive(Clone, Copy)]
struct PlaneCopy {
    offset: u64,
    pitch: u32,
}

pub(super) struct UploadLayout {
    planes: Vec<(wgpu::TextureDescriptor<'static>, PlaneCopy)>,
    staging: u64,
    textures: u64,
}
impl UploadLayout {
    pub(super) fn new(c: &VideoStreamConfig) -> Result<Self> {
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
            let pitch = u32::try_from(row)
                .ok()
                .and_then(|n| n.checked_next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT))
                .ok_or(WgpuRenderError::Capacity("video pitch"))?;
            let copy = PlaneCopy {
                offset: staging,
                pitch,
            };
            // PixelFormat::layout bounds both axes to 16K.
            staging += u64::from(pitch) * h as u64;
            textures += row_bytes * h as u64;
            planes.push((
                wgpu::TextureDescriptor {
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
                    texture_binding_view_dimension: None,
                },
                copy,
            ));
        }
        Ok(Self {
            planes,
            staging,
            textures,
        })
    }
    pub(super) fn bytes(&self) -> u64 {
        self.textures
            .saturating_add(self.staging)
            .saturating_add(VIDEO_UNIFORM_BYTES)
    }
}
impl Upload {
    pub(super) fn new(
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
            .map(|(desc, copy)| (d.create_texture(desc), *copy))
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
            .map(|(p, _)| p.create_view(&Default::default()))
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
    pub(super) fn remap(&self) {
        let status = self.status.clone();
        self.staging
            .map_async(wgpu::MapMode::Write, .., move |result| {
                status.complete(result.is_ok())
            });
    }
    pub(super) fn record(
        &self,
        context: &mut ImageProducerContext<'_>,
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
        for (p, (_, copy)) in planes.0.iter().zip(&self.planes) {
            let mut base = copy.offset as usize;
            for y in 0..p.rows {
                mapped
                    .slice(base..base + p.row_bytes)
                    .copy_from_slice(p.row(y).unwrap());
                base += copy.pitch as usize;
            }
        }
        drop(mapped);
        self.status.set(UploadState::Mapping);
        self.staging.unmap();
        context.encoder.copy_buffer_to_buffer(
            &self.staging,
            0,
            &self.uniform,
            0,
            VIDEO_UNIFORM_BYTES,
        );
        for (t, copy) in &self.planes {
            context.encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.staging,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: copy.offset,
                        bytes_per_row: Some(copy.pitch),
                        rows_per_image: None,
                    },
                },
                t.as_image_copy(),
                t.size(),
            );
        }
        let mut pass = begin_color_pass(
            context,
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
impl Drop for Upload {
    fn drop(&mut self) {
        self.status.set(UploadState::Retiring);
    }
}

#[test]
fn odd_planes_share_one_aligned_copy_layout() {
    for (format, expected) in [
        (PixelFormat::Rgba8, vec![(257, 3, 1280)]),
        (PixelFormat::Nv12, vec![(257, 3, 512), (129, 2, 512)]),
        (
            PixelFormat::I420,
            vec![(257, 3, 512), (129, 2, 256), (129, 2, 256)],
        ),
    ] {
        let layout = UploadLayout::new(&VideoStreamConfig {
            codec: VideoCodec::Vp9,
            coded_size: [257, 3],
            format,
            color: Default::default(),
            profile: 0,
            bit_depth: 8,
            codec_private: vec![],
        })
        .unwrap();
        let mut offset = 256;
        assert_eq!(layout.planes.len(), expected.len());
        for ((desc, copy), (w, h, pitch)) in layout.planes.iter().zip(expected) {
            assert_eq!(
                (desc.size.width, desc.size.height, copy.pitch, copy.offset),
                (w, h, pitch, offset)
            );
            offset += u64::from(pitch * h);
        }
        assert_eq!(layout.staging, offset);
    }
}
