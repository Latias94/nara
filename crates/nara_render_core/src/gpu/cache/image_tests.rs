use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

use super::*;
use crate::gpu::GpuDeviceErrors;

const LEVELS: [[u8; 4]; 4] = [
    [64, 128, 192, 255],
    [128, 192, 64, 255],
    [192, 64, 128, 255],
    [32, 96, 160, 128],
];
const ROW_BYTES: u64 = 4 * 16;

const SAMPLER: &str = r"
@group(0) @binding(0) var image: texture_2d<f32>;
@group(0) @binding(1) var<storage, read_write> pixels: array<vec4f, 4>;

@compute @workgroup_size(4)
fn main(@builtin(local_invocation_index) index: u32) {
    let level = i32(index);
    let edge = vec2i(textureDimensions(image, level)) - vec2i(1);
    pixels[index] = textureLoad(image, edge, level);
}
";

struct ScopedErrors;

impl GpuDeviceErrors for ScopedErrors {
    fn observe_error(&self, _: &mut u64) -> Option<String> {
        None
    }

    fn on_device_lost(&self, _: &Arc<dyn Fn() + Send + Sync>) {}
}

#[test]
#[ignore = "requires a native WGPU compute adapter"]
fn bc_mips_sample_identically_on_native_and_fallback_devices() {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let native = GpuContext::request(instance.clone(), None).unwrap();
    let bc = wgpu::Features::TEXTURE_COMPRESSION_BC;
    let has_bc = native.adapter().features().contains(bc);
    assert_eq!(native.device().features().contains(bc), has_bc);
    let (device, queue) = pollster::block_on(
        native
            .adapter()
            .request_device(&wgpu::DeviceDescriptor::default()),
    )
    .unwrap();
    assert!(!device.features().contains(bc));
    let fallback = GpuContext::from_shared(
        instance,
        native.adapter().clone(),
        device,
        queue,
        Arc::new(ScopedErrors),
    );
    let expanded = sample_levels(&fallback, false);
    let direct = sample_levels(&native, has_bc);
    for (expanded, direct) in expanded.into_iter().zip(direct) {
        assert!((expanded - direct).abs() < 3.0 / 255.0);
    }
    println!(
        "{:?} native_bc={has_bc}, explicit fallback also sampled",
        native.adapter().get_info().backend
    );
}

fn sample_levels(gpu: &GpuContext, bc: bool) -> Vec<f32> {
    let device = gpu.device();
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(SAMPLER.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &shader,
        entry_point: Some("main"),
        compilation_options: Default::default(),
        cache: None,
    });
    let buffer = |size, usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size,
            usage,
            mapped_at_creation: false,
        })
    };
    let samples = buffer(
        ROW_BYTES,
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    );
    let readback = buffer(
        ROW_BYTES * 3,
        wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
    );
    let mut encoder = device.create_command_encoder(&Default::default());
    let mut image_cache = GpuImageCache::new(gpu, "BC mip test", 3);
    let mut stats = WgpuNativeWorkStats::default();
    let formats = [
        (
            ImageFormat::Bc4,
            ImageColorSpace::Linear,
            wgpu::TextureFormat::Bc4RUnorm,
            wgpu::TextureFormat::R8Unorm,
        ),
        (
            ImageFormat::Bc5,
            ImageColorSpace::Linear,
            wgpu::TextureFormat::Bc5RgUnorm,
            wgpu::TextureFormat::Rg8Unorm,
        ),
        (
            ImageFormat::Bc7,
            ImageColorSpace::Srgb,
            wgpu::TextureFormat::Bc7RgbaUnormSrgb,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ),
    ];
    for (index, (format, color_space, native, fallback)) in formats.into_iter().enumerate() {
        let extent = ImageExtent::new(8, 4);
        let pixels = LEVELS
            .into_iter()
            .enumerate()
            .flat_map(|(level, channels)| {
                channels.repeat(extent.mip_extent(level as u32).unwrap().pixel_count() as usize)
            })
            .collect();
        let image = ImageAsset::with_mips(extent, ImageFormat::Rgba8, color_space, 4, pixels)
            .unwrap()
            .compress(format)
            .unwrap();
        let view = image_cache.view(gpu, &mut stats, &image, 1).unwrap();
        assert_eq!(view.texture().format(), if bc { native } else { fallback });
        assert_eq!(view.texture().mip_level_count(), 4);
        assert_eq!(view, image_cache.view(gpu, &mut stats, &image, 2).unwrap());
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: samples.as_entire_binding(),
                },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(1, 1, 1);
        drop(pass);
        encoder.copy_buffer_to_buffer(
            &samples,
            0,
            &readback,
            index as u64 * ROW_BYTES,
            Some(ROW_BYTES),
        );
    }
    assert_eq!(
        (
            stats.created_texture_calls,
            stats.issued_texture_write_calls
        ),
        (3, 12)
    );

    let submission = gpu.queue().submit([encoder.finish()]);
    let (sender, receiver) = mpsc::channel();
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            sender.send(result).unwrap()
        });
    device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(Duration::from_secs(10)),
        })
        .unwrap();
    receiver
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    assert!(pollster::block_on(scope.pop()).is_none());
    let range = readback.slice(..).get_mapped_range().unwrap();
    let output = bytemuck::cast_slice::<_, f32>(&range);
    let srgb = [
        [13, 55, 134, 255],
        [55, 134, 13, 255],
        [134, 13, 55, 255],
        [4, 30, 90, 128],
    ];
    let expected = LEVELS
        .map(|[red, ..]| [red, 0, 0, 255])
        .into_iter()
        .chain(LEVELS.map(|[red, green, ..]| [red, green, 0, 255]))
        .chain(srgb)
        .flatten();
    for (channel, expected) in output.iter().zip(expected) {
        assert!(
            (channel - f32::from(expected) / 255.0).abs() < 4.0 / 255.0,
            "{channel} != {expected}/255"
        );
    }
    output.to_vec()
}
