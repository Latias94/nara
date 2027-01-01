//! CPU staging buffers, remap callbacks and YUV conversion commands.
use super::{Result, VideoStats, buffer};
use nara_render_core::gpu::*;
use nara_video::*;
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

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
    planes: Vec<wgpu::Texture>,
    group: wgpu::BindGroup,
    pub(super) status: Arc<UploadStatus>,
    pub(super) retries: u8,
    pub(super) repaired: bool,
}
const VIDEO_UNIFORM_BYTES: u64 = 48;
pub(super) struct UploadLayout {
    planes: Vec<wgpu::TextureDescriptor<'static>>,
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
        context.encoder.copy_buffer_to_buffer(
            &self.staging,
            0,
            &self.uniform,
            0,
            VIDEO_UNIFORM_BYTES,
        );
        let mut offset = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        for (p, t) in planes.0.iter().zip(&self.planes) {
            let pitch = p
                .row_bytes
                .next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
            context.encoder.copy_buffer_to_texture(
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
