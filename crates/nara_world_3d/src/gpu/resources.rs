use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bytemuck::Pod;
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::gpu::WgpuRenderError;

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
    let mut resident = nara_render_core::gpu::ResidentBuffer::new(label, usage)?
        .with_growth(nara_render_core::gpu::BufferGrowth::Exact);
    let stamp = gpu.frame_packet().presentation_stamp();
    resident.stage_upload(&mut gpu.uploads(), stamp, bytes, None)?;
    resident.finish_staged(stamp, true, None, |_| {});
    resident
        .buffer()
        .cloned()
        .ok_or(WgpuRenderError::Capacity(label))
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
    visibility: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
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

// GL decides the texture target at allocation time. A view cannot change it.
pub(crate) fn fallback_descriptors(
    backend: wgpu::Backend,
) -> [(
    wgpu::TextureDescriptor<'static>,
    wgpu::TextureViewDescriptor<'static>,
); 2] {
    use wgpu::TextureViewDimension::{D2, D2Array};
    [
        (D2, 1, wgpu::TextureUsages::TEXTURE_BINDING),
        (
            D2Array,
            nara_render_core::gpu::gl_safe_d2_array_layers(backend, 1, 1, 1),
            // Water still binds the current foam output when dispatch is skipped.
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
        ),
    ]
    .map(|(dimension, layers, usage)| {
        (
            wgpu::TextureDescriptor {
                label: Some("nara_world_empty_field"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: layers,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage,
                view_formats: &[],
                texture_binding_view_dimension: None,
            },
            wgpu::TextureViewDescriptor {
                dimension: Some(dimension),
                array_layer_count: Some(1),
                ..Default::default()
            },
        )
    })
}

pub(crate) fn fallback_views(
    backend: wgpu::Backend,
    mut allocate: impl FnMut(&wgpu::TextureDescriptor<'_>) -> wgpu::Texture,
) -> [wgpu::TextureView; 2] {
    fallback_descriptors(backend).map(|(texture, view)| allocate(&texture).create_view(&view))
}

#[test]
fn fallback_views_use_distinct_physical_targets_on_gl() {
    for (backend, layers) in [(wgpu::Backend::Gl, 2), (wgpu::Backend::Vulkan, 1)] {
        let [(plane, plane_view), (array, array_view)] = fallback_descriptors(backend);
        assert_eq!(plane.size.depth_or_array_layers, 1);
        assert_eq!(plane_view.dimension, Some(wgpu::TextureViewDimension::D2));
        assert_eq!(array.size.depth_or_array_layers, layers);
        assert!(
            array.usage.contains(
                wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING
            )
        );
        assert_eq!(
            array_view.dimension,
            Some(wgpu::TextureViewDimension::D2Array)
        );
        assert_eq!(array_view.array_layer_count, Some(1));
    }
}
