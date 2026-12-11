use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bytemuck::Pod;
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::{Extent2d, gpu::WgpuRenderError};

pub(crate) fn immutable_buffer(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &'static str,
    usage: wgpu::BufferUsages,
    bytes: &[u8],
) -> Result<wgpu::Buffer, WgpuRenderError> {
    let size = bytes.len() as u64;
    let limits = gpu.device().limits();
    if size > limits.max_buffer_size
        || (usage.contains(wgpu::BufferUsages::STORAGE)
            && size > limits.max_storage_buffer_binding_size)
    {
        return Err(WgpuRenderError::Capacity(label));
    }
    let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: true,
    });
    buffer
        .get_mapped_range_mut(..)
        .map_err(|err| WgpuRenderError::Device(err.to_string()))?
        .copy_from_slice(bytes);
    buffer.unmap();
    Ok(buffer)
}

pub(crate) fn uniform_entry<T>(buffer: &wgpu::Buffer, offset: u64) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding: 0,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset,
            size: NonZeroU64::new(size_of::<T>() as u64),
        }),
    }
}

pub(crate) fn buffer_layout(
    binding: u32,
    ty: wgpu::BufferBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

pub(crate) fn texture_layout(
    binding: u32,
    visibility: wgpu::ShaderStages,
    sample_type: wgpu::TextureSampleType,
    view_dimension: wgpu::TextureViewDimension,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Texture {
            sample_type,
            view_dimension,
            multisampled: false,
        },
        count: None,
    }
}

pub(crate) fn sampler_layout(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::SamplerBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Sampler(ty),
        count: None,
    }
}

pub(crate) fn repeat_linear_sampler(device: &wgpu::Device, label: &str) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some(label),
        address_mode_u: wgpu::AddressMode::Repeat,
        address_mode_v: wgpu::AddressMode::Repeat,
        address_mode_w: wgpu::AddressMode::Repeat,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    })
}

pub(crate) fn storage_image_layout(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: wgpu::TextureFormat::Rgba16Float,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    }
}

pub(crate) fn texture_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

pub(crate) fn sampler_entry(binding: u32, sampler: &wgpu::Sampler) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Sampler(sampler),
    }
}

pub(crate) fn hdr_storage_image(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
    extent: Extent2d,
    extra_usage: wgpu::TextureUsages,
) -> wgpu::TextureView {
    gpu.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::TEXTURE_BINDING
            | extra_usage,
        view_formats: &[],
    })
    .create_view(&Default::default())
}

pub(crate) fn uniform_buffer<T: Pod>(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
) -> wgpu::Buffer {
    gpu.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: size_of::<T>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

pub(crate) fn copy_uniform<T: Pod>(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &'static str,
    buffer: &wgpu::Buffer,
    uniform: &T,
) -> Result<(), WgpuRenderError> {
    // The same scratch buffer can serve consecutive views, even within a single submission.
    let upload = gpu.upload_buffer(
        label,
        wgpu::BufferUsages::COPY_SRC,
        bytemuck::bytes_of(uniform),
    )?;
    gpu.encoder()
        .copy_buffer_to_buffer(&upload, 0, buffer, 0, size_of::<T>() as u64);
    Ok(())
}

/// An encoded initialization can be reused by later commands in queue order. Dropping a failed
/// encoder also drops its callback, which allows a later frame to retry the initialization.
#[derive(Default)]
pub(crate) struct GpuInitialization(Arc<AtomicBool>);

impl GpuInitialization {
    pub(crate) fn run(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        encode: impl FnOnce(&mut RenderFeature3dPrepare<'_, '_>),
    ) {
        if Arc::strong_count(&self.0) == 1 && !self.0.load(Ordering::Acquire) {
            encode(gpu);
            let ready = Arc::clone(&self.0);
            gpu.encoder()
                .on_submitted_work_done(move || ready.store(true, Ordering::Release));
        }
    }
}
