use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

use nara_asset::{
    SegmentBudgetConfig, SegmentError, SegmentGet, SegmentMemory, SegmentSink, SegmentTransport,
    SegmentedAssetBackend,
    cooked::{AssetBuildManifest, AssetSegmentDescriptor, encode_npak},
};

use super::*;
use crate::prepare_tests::{
    gpu::shared_gpu,
    gpu_fixtures::{lock_error_scopes, no_bc_gpu},
};

pub(super) fn tracked(value: u64) -> u64 {
    if cfg!(feature = "gpu-resource-stats") {
        value
    } else {
        0
    }
}

const LEVELS: [[u8; 4]; 4] = [
    [64, 128, 192, 255],
    [128, 192, 64, 255],
    [192, 64, 128, 255],
    [32, 96, 160, 128],
];
const ROW_BYTES: u64 = 4 * 16;

#[test]
#[ignore = "requires a native WGPU adapter without BC enabled"]
#[cfg(feature = "gpu-resource-stats")]
fn retain_charges_bc_strips_even_when_the_submission_never_requests_an_image() {
    use crate::gpu::work::FrameWorkScope;

    let gpu = no_bc_gpu();
    let image = ImageAsset::new(
        ImageExtent::new(4, 4),
        ImageFormat::Bc4,
        ImageColorSpace::Linear,
        vec![0; 8],
    )
    .unwrap();
    let mut cache = GpuImageCache::new(&gpu, "retain accounting", 1)
        .with_staging_bytes_per_frame(2 * bc::ROW_ALIGNMENT);
    let mut first = WgpuNativeWorkStats::default();
    assert!(matches!(
        cache.view(&gpu, &mut first, &image, 1),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert_eq!(
        (first.issued_texture_write_calls, first.total_uploaded_bytes),
        (1, 512)
    );
    let scope = FrameWorkScope::begin(gpu.device());
    cache.retain(|_, _| true);
    let mut second = WgpuNativeWorkStats::default();
    scope.collect(&mut second);
    assert_eq!(
        (
            second.issued_texture_write_calls,
            second.total_uploaded_bytes
        ),
        (1, 512)
    );
    let mut third = WgpuNativeWorkStats::default();
    cache.view(&gpu, &mut third, &image, 3).unwrap();
    assert_eq!(third, WgpuNativeWorkStats::default());
    gpu.queue().submit([]);
}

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

struct NoTransfers;

impl SegmentTransport for NoTransfers {
    fn get(&self, _: SegmentGet, _: SegmentSink) -> Result<Box<dyn Send + Sync>, SegmentError> {
        panic!("image upload staging must not start segment transfers");
    }
}

pub(super) fn staging_backend(gpu_staging_bytes: usize) -> SegmentedAssetBackend {
    let empty_pack = encode_npak(&[]).unwrap();
    SegmentedAssetBackend::new(
        AssetBuildManifest::new(
            AssetSegmentDescriptor {
                byte_len: empty_pack.len() as u64,
                digest: blake3::hash(&empty_pack),
                product_count: 0,
                dependencies: Vec::new(),
            },
            Vec::new(),
            Default::default(),
        )
        .unwrap(),
        NoTransfers,
        SegmentBudgetConfig {
            gpu_staging_bytes,
            ..Default::default()
        },
    )
}

#[test]
fn staging_contention_is_retryable_but_an_oversized_upload_is_not() {
    let backend = staging_backend(8);
    let source = RuntimeAssetSource::new(backend.clone());
    let occupied = backend.reserve_gpu_staging(4).unwrap();
    assert!(matches!(
        reserve_upload(Some(&source), 8),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert!(matches!(
        reserve_upload(Some(&source), 9),
        Err(WgpuRenderError::Capacity("GPU image staging budget"))
    ));
    drop(occupied);
    assert!(reserve_upload(Some(&source), 8).unwrap().is_some());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn rgba8_images_and_arrays_fit_a_segmented_staging_budget_in_row_stripes() {
    const BUDGET: usize = 128 * 1024;
    let gpu = shared_gpu(None);
    let _scopes = lock_error_scopes();
    let scope = gpu.device().push_error_scope(wgpu::ErrorFilter::Validation);
    let backend = staging_backend(BUDGET);
    let source = RuntimeAssetSource::new(backend.clone());
    let mut cache = GpuImageCache::new(&gpu, "RGBA8 staging test", 2);
    cache.set_asset_source(Some(&source));
    let mut work = WgpuNativeWorkStats::default();
    let layers: Arc<[ImageAsset]> = Arc::from(std::array::from_fn::<_, 4, _>(|index| {
        ImageAsset::new(
            ImageExtent::new(256, 256),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![64 * index as u8; 2 * BUDGET],
        )
        .unwrap()
    }));

    cache.view(&gpu, &mut work, &layers[0], 1).unwrap();
    assert_eq!(work.issued_texture_write_calls, tracked(2));
    let array = cache.array_view(&gpu, &mut work, &layers, 1).unwrap();
    assert_eq!(array.texture().depth_or_array_layers(), 4);
    assert_eq!(work.issued_texture_write_calls, tracked(10));
    assert_eq!(backend.budget_used(SegmentMemory::GpuStaging), 0);

    gpu.queue().submit([]);
    gpu.device()
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
    assert!(pollster::block_on(scope.pop()).is_none());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn image_uploads_charge_exact_staging_bytes_and_release_the_lease() {
    let gpu = no_bc_gpu();
    assert!(
        !gpu.device()
            .features()
            .contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
    );
    let _scopes = lock_error_scopes();
    let scope = gpu.device().push_error_scope(wgpu::ErrorFilter::Validation);
    let no_staging = staging_backend(0);
    let denied = RuntimeAssetSource::new(no_staging.clone());

    for (format, pixels, bytes) in [
        (ImageFormat::Rgba8, vec![255; 64], 64),
        (ImageFormat::Bc4, vec![0; 8], 4 * bc::ROW_ALIGNMENT),
    ] {
        let image = ImageAsset::new(
            ImageExtent::new(4, 4),
            format,
            ImageColorSpace::Linear,
            pixels,
        )
        .unwrap();
        let mut cache = GpuImageCache::new(&gpu, "staging budget test", 1);
        let mut work = WgpuNativeWorkStats::default();
        cache.set_asset_source(Some(&denied));
        assert!(matches!(
            cache.view(&gpu, &mut work, &image, 1),
            Err(WgpuRenderError::Capacity("GPU image staging budget"))
        ));
        assert_eq!(work.issued_texture_write_calls, 0);
        assert_eq!(no_staging.budget_used(SegmentMemory::GpuStaging), 0);
        assert!(cache.resident_view(Some(image.content_hash())).is_none());

        let exact = staging_backend(bytes);
        let source = RuntimeAssetSource::new(exact.clone());
        cache.set_asset_source(Some(&source));
        let occupied = exact.reserve_gpu_staging(1).unwrap();
        assert!(matches!(
            cache.view(&gpu, &mut work, &image, 2),
            Err(WgpuRenderError::TargetsBusy)
        ));
        assert_eq!(work.issued_texture_write_calls, 0);
        assert_eq!(exact.budget_used(SegmentMemory::GpuStaging), 1);
        drop(occupied);

        let view = cache.view(&gpu, &mut work, &image, 3).unwrap();
        assert_eq!(work.issued_texture_write_calls, tracked(1));
        assert_eq!(cache.resident_view(Some(image.content_hash())), Some(&view));
        assert_eq!(exact.budget_used(SegmentMemory::GpuStaging), 0);
    }
    gpu.queue().submit([]);
    gpu.device()
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
    assert!(pollster::block_on(scope.pop()).is_none());
}

#[test]
#[ignore = "requires a native WGPU compute adapter"]
fn bc_mips_sample_identically_on_native_and_fallback_devices() {
    let native = shared_gpu(None);
    let bc = wgpu::Features::TEXTURE_COMPRESSION_BC;
    let has_bc = native.adapter().features().contains(bc);
    assert_eq!(native.device().features().contains(bc), has_bc);
    let fallback = no_bc_gpu();
    assert!(!fallback.device().features().contains(bc));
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
    let _scopes = lock_error_scopes();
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
        (3, tracked(12))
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
            submission_index: submission,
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

#[test]
#[ignore = "requires a native WGPU adapter"]
fn fallback_stages_all_mips_before_publication_and_retires_on_epoch_change() {
    let gpu = no_bc_gpu();
    let image = |value: u8| {
        let pixels = (0..7_u8)
            .flat_map(|block| {
                [
                    value + block * 4,
                    value + block * 4 + 1,
                    0,
                    0x90,
                    0x24,
                    0,
                    0x90,
                    0x24,
                ]
            })
            .collect();
        ImageAsset::with_mips(
            ImageExtent::new(8, 8),
            ImageFormat::Bc4,
            ImageColorSpace::Linear,
            4,
            pixels,
        )
        .unwrap()
    };
    let first = image(64);
    let second = image(128);
    let mut cache = GpuImageCache::new(&gpu, "staged BC test", 2)
        .with_staging_bytes_per_frame(4 * bc::ROW_ALIGNMENT);
    let mut work = WgpuNativeWorkStats::default();
    let hash = Some(first.content_hash());
    for frame in 1..4 {
        assert!(matches!(
            cache.view(&gpu, &mut work, &first, frame),
            Err(WgpuRenderError::TargetsBusy)
        ));
        assert!(cache.resident_view(hash).is_none());
        let before = work;
        assert!(matches!(
            cache.view(&gpu, &mut work, &first, frame),
            Err(WgpuRenderError::TargetsBusy)
        ));
        assert!(matches!(
            cache.view(&gpu, &mut work, &second, frame),
            Err(WgpuRenderError::TargetsBusy)
        ));
        assert_eq!(work, before);
        gpu.queue().submit([]);
    }
    let view = cache.view(&gpu, &mut work, &first, 4).unwrap();
    assert_eq!(cache.resident_view(hash), Some(&view));
    assert_eq!(view.texture().mip_level_count(), 4);
    assert_eq!(work.created_texture_calls, 1);
    assert_eq!(work.issued_texture_write_calls, tracked(5));
    verify_strip_pixels(&gpu, &view);

    assert!(matches!(
        cache.view(&gpu, &mut work, &second, 5),
        Err(WgpuRenderError::TargetsBusy)
    ));
    gpu.queue().submit([]);
    assert_eq!(cache.pending.len(), 1);
    let next = no_bc_gpu();
    assert_ne!(next.epoch(), gpu.epoch());
    assert!(cache.view(&next, &mut work, &second, 6).is_err());
    assert!(cache.pending.is_empty());
    assert!(cache.resident_view(Some(second.content_hash())).is_none());

    assert!(matches!(
        cache.view(&gpu, &mut work, &second, 7),
        Err(WgpuRenderError::TargetsBusy)
    ));
    gpu.queue().submit([]);
    gpu.owner().unwrap().close();
    assert!(matches!(
        cache.view(&gpu, &mut work, &second, 8),
        Err(WgpuRenderError::DeviceUnavailable)
    ));
    assert!(cache.pending.is_empty());
    assert!(cache.resident_view(hash).is_none());
    assert!(cache.resident_view(Some(second.content_hash())).is_none());
}

fn verify_strip_pixels(gpu: &GpuContext, view: &wgpu::TextureView) {
    let shader = gpu.device().create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(r"
            @group(0) @binding(0) var image: texture_2d<f32>;
            @group(0) @binding(1) var<storage, read_write> pixels: array<u32, 85>;

            @compute @workgroup_size(1)
            fn main() {
                var index = 0u;
                for (var level = 0; level < 4; level++) {
                    let extent = vec2i(textureDimensions(image, level));
                    for (var y = 0; y < extent.y; y++) {
                        for (var x = 0; x < extent.x; x++) {
                            pixels[index] = u32(round(textureLoad(image, vec2i(x, y), level).r * 255.0));
                            index++;
                        }
                    }
                }
            }
        ".into()),
    });
    let pipeline = gpu
        .device()
        .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &shader,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
    let buffer = |usage| {
        gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 85 * 4,
            usage,
            mapped_at_creation: false,
        })
    };
    let values = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
    let readback = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
    let group = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: values.as_entire_binding(),
            },
        ],
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&values, 0, &readback, 0, Some(85 * 4));
    let submission = gpu.queue().submit([encoder.finish()]);
    let (sender, receiver) = mpsc::channel();
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            sender.send(result).unwrap()
        });
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(Duration::from_secs(10)),
        })
        .unwrap();
    receiver
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    let mapped = readback.slice(..).get_mapped_range().unwrap();
    let actual = bytemuck::cast_slice::<_, u32>(&mapped);
    let mut index = 0;
    for (level, width, first_block) in [(0, 8_u32, 0), (1, 4, 4), (2, 2, 5), (3, 1, 6)] {
        for y in 0..width {
            for x in 0..width {
                let block = first_block + (y / 4) * width.div_ceil(4_u32) + x / 4;
                assert_eq!(
                    actual[index],
                    64 + block * 4 + y % 2,
                    "mip {level} ({x}, {y})"
                );
                index += 1;
            }
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn abandoned_upload_yields_the_only_pending_slot_to_a_new_image() {
    let gpu = no_bc_gpu();
    let image = |value| {
        ImageAsset::new(
            ImageExtent::new(8, 8),
            ImageFormat::Bc4,
            ImageColorSpace::Linear,
            vec![value; 32],
        )
        .unwrap()
    };
    let a = image(16);
    let b = image(32);
    let mut cache = GpuImageCache::new(&gpu, "capacity-one staging", 1)
        .with_staging_bytes_per_frame(4 * bc::ROW_ALIGNMENT);
    let mut work = WgpuNativeWorkStats::default();
    assert!(matches!(
        cache.view(&gpu, &mut work, &a, 1),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert!(
        cache
            .pending
            .contains_key(&UploadKey::Image(a.content_hash()))
    );
    assert!(matches!(
        cache.view(&gpu, &mut work, &b, 2),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert!(
        !cache
            .pending
            .contains_key(&UploadKey::Image(a.content_hash()))
    );
    assert!(
        cache
            .pending
            .contains_key(&UploadKey::Image(b.content_hash()))
    );
    assert!(cache.view(&gpu, &mut work, &b, 3).is_ok());
    assert!(cache.resident_view(Some(a.content_hash())).is_none());
    gpu.queue().submit([]);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn uploading_window_defers_without_discarding_sibling_frames() {
    check_sibling(no_bc_gpu(), false);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_busy_pass_preserves_siblings_with_and_without_bc() {
    check_sibling(shared_gpu(None), true);
    check_sibling(no_bc_gpu(), true);
}

fn check_sibling(gpu: GpuContext, inject: bool) {
    for format in [
        wgpu::TextureFormat::Rgba8UnormSrgb,
        wgpu::TextureFormat::Rgba8Unorm,
    ] {
        check_sibling_format(gpu.clone(), inject, format);
    }
}

fn check_sibling_format(gpu: GpuContext, inject: bool, format: wgpu::TextureFormat) {
    use crate::{
        ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderFrameTarget,
        gpu::{RenderPass, RenderTargetView, Renderer},
        graph::PassId,
    };
    use nara_ecs::World;
    use nara_window::{Window, WindowId, WindowResolution};

    struct WindowImages {
        inject: bool,
        large: ImageAsset,
        small: ImageAsset,
    }

    impl RenderPass for WindowImages {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let RenderFrameTarget::Window(window) = context.frame.target() else {
                unreachable!()
            };
            let index = context.frame.frame_index();
            let first = window.id == WindowId::PRIMARY;
            let red = if first {
                1.0
            } else {
                // Both presentation paths encode linear scene colors to sRGB bytes.
                f64::from(nara_core::Color::from_srgb_u8(index as u8 * 60, 0, 0, 255).r)
            };
            let green = if first && index != 1 { 1.0 } else { 0.0 };
            // The first window must keep its old pixels even when the missing image is
            // discovered after this pass has already encoded commands into its attachment.
            drop(context.begin_color_pass(
                "window marker",
                wgpu::LoadOp::Clear(wgpu::Color {
                    r: red,
                    g: green,
                    b: 0.0,
                    a: 1.0,
                }),
            ));
            if self.inject && first && (2..4).contains(&index) {
                return Err(WgpuRenderError::TargetsBusy);
            }
            context.sampled_image(if !self.inject && first && index != 1 {
                &self.large
            } else {
                &self.small
            })?;
            context.record_draw_calls(1);
            Ok(())
        }
    }

    let mut renderer = Renderer::new(gpu.clone());
    let mut world = World::new();
    world.insert_resource(crate::gpu::RenderMemoryBudget {
        staging_bytes_per_frame: Some(4 * 1024 * 1024),
        ..Default::default()
    });
    let size = WindowResolution::new(4, 4);
    let windows = [WindowId::PRIMARY, WindowId::new(2)].map(|id| Window {
        id,
        resolution: size,
        ..Default::default()
    });
    let textures = windows.each_ref().map(|_| {
        gpu.device().create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    });
    let views = textures
        .each_ref()
        .map(|texture| texture.create_view(&Default::default()));
    let attachments = [0, 1].map(|i| {
        (
            windows[i].id,
            RenderTargetView {
                view: &views[i],
                format,
                extent: crate::Extent2d::new(4, 4).unwrap(),
            },
        )
    });
    let large = ImageAsset::new(
        ImageExtent::new(4096, 3072),
        ImageFormat::Bc4,
        ImageColorSpace::Linear,
        vec![64; 4096 * 3072 / 2],
    )
    .unwrap();
    let small = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap();
    renderer
        .passes_mut()
        .register_overlay(
            PassId("upload isolation"),
            WindowImages {
                inject,
                large,
                small,
            },
        )
        .unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let views = ExtractedViews::default();
    for index in 1..=4 {
        let mut frame = RenderFrameBuilder::new(source, index, &views);
        for window in &windows {
            frame.add_window(window, true);
        }
        let frame = frame.build().unwrap();
        let output = renderer.render_frame(&world, &frame, &attachments).unwrap();
        assert_eq!(
            output.report.includes_target(frame.packets()[0].target()),
            index == 1 || index == 4
        );
        assert!(output.report.includes_target(frame.packets()[1].target()));
        let sibling = frame.packets()[1].target();
        let encode = !format.has_srgb_suffix();
        assert_eq!(
            output
                .report
                .pass_ids(sibling)
                .contains(&PassId("nara.present_srgb")),
            encode
        );
        assert_eq!(output.report.draw_calls(sibling), 1 + usize::from(encode));
        assert_eq!(
            window_pixel(&gpu, &textures[0]),
            [255, if index == 4 { 255 } else { 0 }, 0, 255]
        );
        assert_eq!(
            window_pixel(&gpu, &textures[1]),
            [index as u8 * 60, 0, 0, 255]
        );
    }
    renderer.check_errors().unwrap();
}

fn window_pixel(gpu: &GpuContext, texture: &wgpu::Texture) -> [u8; 4] {
    let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 4,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: Default::default(),
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    let submission = gpu.queue().submit([encoder.finish()]);
    let (sender, receiver) = mpsc::channel();
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            sender.send(result).unwrap()
        });
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(Duration::from_secs(10)),
        })
        .unwrap();
    receiver
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    let mapped = readback.slice(..).get_mapped_range().unwrap();
    (*mapped).try_into().unwrap()
}

#[test]
fn mobile_upload_selects_only_enabled_formats_and_preserves_color_space() {
    use ImageFormat::*;
    use wgpu::{Features as F, TextureFormat as T};
    for (i, format) in [
        Etc2Rgb8Unorm,
        Etc2Rgb8UnormSrgb,
        Etc2Rgba8Unorm,
        Etc2Rgba8UnormSrgb,
        Astc4x4Unorm,
        Astc4x4UnormSrgb,
        Astc6x6Unorm,
        Astc6x6UnormSrgb,
        Astc8x8Unorm,
        Astc8x8UnormSrgb,
    ]
    .into_iter()
    .enumerate()
    {
        let side = format.block_width();
        let color = format.mobile_color_space().unwrap();
        let make = |w| {
            ImageAsset::new(
                ImageExtent::new(w, side),
                format,
                color,
                vec![0; format.bytes_per_block() as usize],
            )
            .unwrap()
        };
        let image = make(side);
        let features = if i < 4 {
            F::TEXTURE_COMPRESSION_ETC2
        } else {
            F::TEXTURE_COMPRESSION_ASTC
        };
        let native = upload_format(&image, features);
        assert_eq!(native.required_features(), features);
        assert_eq!(native.has_srgb_suffix(), i % 2 == 1);
        assert_eq!(native.block_dimensions(), (side, side));
        assert_eq!(native.block_copy_size(None), Some(format.bytes_per_block()));
        let fallback = if i % 2 == 0 {
            T::Rgba8Unorm
        } else {
            T::Rgba8UnormSrgb
        };
        assert_eq!(upload_format(&image, F::all() - features), fallback);
        assert_eq!(upload_format(&make(side - 1), features), fallback);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter without BC enabled"]
fn fallback_cache_retries_past_soft_capacity_without_restarting_uploads() {
    let gpu = no_bc_gpu();
    let mut cache =
        GpuImageCache::new(&gpu, "fallback working set", 1024).with_dynamic_ceiling(16_384);
    assert_eq!(cache.staging_bytes_per_frame, 16 << 20);
    cache.set_staging_budget(Some(1201 * bc::ROW_ALIGNMENT));
    let images: Vec<_> = (0..1201u64)
        .map(|id| {
            ImageAsset::new(
                ImageExtent::new(4, 4),
                ImageFormat::Bc4,
                ImageColorSpace::Linear,
                id.to_le_bytes().to_vec(),
            )
            .unwrap()
        })
        .collect();
    let mut work = WgpuNativeWorkStats::default();
    for frame in 1..=5 {
        cache.retain(|_, used| frame - used <= 3);
        let result = images
            .iter()
            .try_for_each(|image| cache.view(&gpu, &mut work, image, frame).map(drop));
        if frame < 4 {
            assert!(matches!(result, Err(WgpuRenderError::TargetsBusy)));
        } else {
            result.unwrap();
        }
        gpu.queue().submit([]);
    }
    assert_eq!(work.created_texture_calls, 1201);
    assert_eq!(cache.images.entries.len(), 1201);
}

#[test]
#[ignore = "requires a native WGPU adapter without BC enabled"]
fn dynamic_ceiling_retries_completed_strips_without_reuploading_images_or_arrays() {
    let gpu = no_bc_gpu();
    let layers = |format, bytes| {
        Arc::<[ImageAsset]>::from([ImageAsset::new(
            ImageExtent::new(4, 4),
            format,
            ImageColorSpace::Linear,
            bytes,
        )
        .unwrap()])
    };
    let bc = layers(ImageFormat::Bc4, vec![1; 8]);
    let other = layers(ImageFormat::Bc4, vec![2; 8]);
    let blocker = layers(ImageFormat::Rgba8, vec![255; 64]);
    for array in [false, true] {
        let mut cache = GpuImageCache::new(&gpu, "dynamic ceiling", 1024)
            .with_dynamic_ceiling(1)
            .with_staging_bytes_per_frame(2 * bc::ROW_ALIGNMENT);
        let mut work = WgpuNativeWorkStats::default();
        let request = |cache: &mut GpuImageCache,
                       work: &mut WgpuNativeWorkStats,
                       layers: &Arc<[ImageAsset]>,
                       frame| {
            if array {
                cache.array_view(&gpu, work, layers, frame)
            } else {
                cache.view(&gpu, work, &layers[0], frame)
            }
        };
        request(&mut cache, &mut work, &blocker, 0).unwrap();
        assert!(matches!(
            request(&mut cache, &mut work, &bc, 1),
            Err(WgpuRenderError::TargetsBusy)
        ));
        let occupied = request(&mut cache, &mut work, &blocker, 1).unwrap();
        cache.advance_previous_frame(&mut work, None);
        let progress = &cache.pending.values().next().unwrap().progress;
        assert_eq!(progress.layer, 1);
        let uploaded = work;
        assert_eq!(uploaded.created_texture_calls, 2);
        assert_eq!(
            request(&mut cache, &mut work, &blocker, 2).unwrap(),
            occupied
        );
        for image in [&bc, &other] {
            assert!(matches!(
                request(&mut cache, &mut work, image, 2),
                Err(WgpuRenderError::Capacity(_))
            ));
        }
        assert_eq!(cache.pending.len(), 1);
        cache.retain(|_, _| true);
        // The completed texture can now replace the idle blocker without a new upload.
        request(&mut cache, &mut work, &bc, 3).unwrap();
        assert!(cache.pending.is_empty());
        assert_eq!(work, uploaded);
        assert!(matches!(
            request(&mut cache, &mut work, &other, 3),
            Err(WgpuRenderError::Capacity(_))
        ));
        assert_eq!(work, uploaded);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pending_uploads_use_their_own_image_or_array_ceiling() {
    let gpu = no_bc_gpu();
    let backend = staging_backend(4);
    let source = RuntimeAssetSource::new(backend.clone());
    let lease = backend.reserve_gpu_staging(4).unwrap();
    let mut cache = GpuImageCache::new(&gpu, "pending slots", 4);
    cache.set_asset_source(Some(&source));
    cache.images.enable_growth(1);
    cache.arrays.enable_growth(2);
    let mut work = WgpuNativeWorkStats::default();
    for value in 0..3 {
        let layers: Arc<[ImageAsset]> = Arc::from([ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![value; 4],
        )
        .unwrap()]);
        assert!(matches!(
            cache.view(&gpu, &mut work, &layers[0], 1),
            Err(WgpuRenderError::TargetsBusy)
        ));
        assert!(matches!(
            cache.array_view(&gpu, &mut work, &layers, 1),
            Err(WgpuRenderError::TargetsBusy)
        ));
    }
    assert_eq!(cache.pending.len(), 3);
    drop(lease);
    cache.advance_previous_frame(&mut work, None);
    assert!(cache.pending.is_empty());
    assert_eq!(
        (cache.images.entries.len(), cache.arrays.entries.len()),
        (1, 2)
    );
    assert_eq!(work.created_texture_calls, 3);
}

#[test]
#[ignore = "requires a native WGPU compute adapter"]
fn image_uploads_rgba16f_directly_and_preserves_linear_hdr_values_above_one() {
    use nara_asset::image::f32_to_f16;

    let gpu = shared_gpu(None);
    let device = gpu.device();
    let _scopes = lock_error_scopes();
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);

    let extent = ImageExtent::new(4, 2);
    let expected = [12.5_f32, 3.25, 0.125, 0.75];
    let mut base = Vec::with_capacity(extent.pixel_count() as usize * 8);
    for _ in 0..extent.pixel_count() {
        for lane in expected {
            base.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
        }
    }
    let image = ImageAsset::new(
        extent,
        ImageFormat::Rgba16Float,
        ImageColorSpace::Linear,
        base,
    )
    .unwrap();
    let mut cache = GpuImageCache::new(&gpu, "HDR upload test", 2);
    let mut stats = WgpuNativeWorkStats::default();
    let view = cache.view(&gpu, &mut stats, &image, 1).unwrap();
    assert_eq!(view.texture().format(), wgpu::TextureFormat::Rgba16Float);
    assert_eq!(stats.created_texture_calls, 1);
    assert_eq!(stats.issued_texture_write_calls, tracked(1));
    // Steady-state cache hit causes zero texture creations or writes.
    let cached = cache.view(&gpu, &mut stats, &image, 2).unwrap();
    assert_eq!(cached, view);
    assert_eq!(stats.created_texture_calls, 1);
    assert_eq!(stats.issued_texture_write_calls, tracked(1));

    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(
            r"
            @group(0) @binding(0) var image: texture_2d<f32>;
            @group(0) @binding(1) var<storage, read_write> out: vec4f;

            @compute @workgroup_size(1)
            fn main() {
                out = textureLoad(image, vec2i(2, 1), 0);
            }
            "
            .into(),
        ),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &shader,
        entry_point: Some("main"),
        compilation_options: Default::default(),
        cache: None,
    });
    let storage = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 16,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 16,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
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
                resource: storage.as_entire_binding(),
            },
        ],
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&storage, 0, &readback, 0, Some(16));
    let submission = gpu.queue().submit([encoder.finish()]);
    let (tx, rx) = mpsc::channel();
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
    device
        .poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(Duration::from_secs(10)),
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap();
    assert!(pollster::block_on(scope.pop()).is_none());
    let mapped = readback.slice(..).get_mapped_range().unwrap();
    let actual: &[f32] = bytemuck::cast_slice(&mapped);
    for (c, (&got, &want)) in actual.iter().zip(&expected).enumerate() {
        assert!((got - want).abs() < 1e-2, "channel {c}: {got} != {want}");
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pending_uploads_mip_streaming_full_res_view_replaces_in_progress_tail_staged_upload() {
    use nara_asset::image::{
        ImageFlags, ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SimpleProvider {
        levels: Vec<Vec<u8>>,
        mip0_calls: Arc<AtomicUsize>,
    }
    impl ImageMipProvider for SimpleProvider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            if level == 0 {
                self.mip0_calls.fetch_add(1, Ordering::Relaxed);
            }
            Ok(self.levels[level as usize].clone())
        }
    }

    let extent = ImageExtent::new(256, 256);
    let mip_count = extent.mip_level_count(); // 9 mips
    let tail_base = 2; // 64x64 tail
    let mut levels = Vec::with_capacity(mip_count as usize);
    for level in 0..mip_count {
        let ext = extent.mip_extent(level).unwrap();
        let px = if level == 0 {
            [255, 0, 0, 255]
        } else {
            [0, 0, 255, 255]
        };
        levels.push(px.repeat(ext.pixel_count() as usize));
    }
    let mut tail_pixels = Vec::new();
    for bytes in &levels[tail_base as usize..] {
        tail_pixels.extend_from_slice(bytes);
    }
    let mip0_calls = Arc::new(AtomicUsize::new(0));
    let stable_id = ImageContentHash::for_streamable(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        mip_count,
        *blake3::hash(b"pending-tail-override").as_bytes(),
        b"pending-tail-override",
    );
    let streamable = ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            mip_count,
            tail_base,
            stable_id,
            tail_pixels,
            Arc::new(SimpleProvider {
                levels,
                mip0_calls: Arc::clone(&mip0_calls),
            }),
        )
        .unwrap(),
    );
    let hash = streamable.content_hash();

    let gpu = shared_gpu(None);
    // 4 KiB per frame: fits one 256-pixel row (1 KiB) so tail 64x64 (16 KiB) stays partial in `pending`.
    let mut cache =
        GpuImageCache::new(&gpu, "pending tail override", 4).with_staging_bytes_per_frame(4 * 1024);
    let mut work = WgpuNativeWorkStats::default();

    // Frame 1: ordinary `view` creates a partial tail-mip `StagedImage` (base_mip == 2) in `pending`.
    assert!(matches!(
        cache.view(&gpu, &mut work, &streamable, 1),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert_eq!(cache.pending.len(), 1);
    assert_eq!(
        cache.pending.get(&UploadKey::Image(hash)).unwrap().base_mip,
        tail_base
    );

    // Frame 2: `full_res_view` MUST drop the in-progress tail upload and start a fresh base_mip == 0
    // upload rather than publishing a tail texture!
    cache.set_staging_budget(Some(4 * 1024 * 1024));
    let view = cache
        .full_res_view(&gpu, &mut work, &streamable, 2)
        .unwrap();
    assert_eq!(cache.resident_base_mip(hash), Some(0));
    assert_eq!(view.texture().width(), 256);
    assert_eq!(view.texture().height(), 256);
    assert_eq!(mip0_calls.load(Ordering::Relaxed), 1);
}

fn fallback_gpu() -> GpuContext {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    descriptor.backend_options.noop.features = Some(wgpu::Features::empty());
    GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap()
}

fn blocks(format: ImageFormat, value: u8) -> ImageAsset {
    // Compressed bases must be block-aligned. Mip three is exactly 7x5.
    let side = format.block_width();
    let extent = ImageExtent::new(56u32.next_multiple_of(side), 40u32.next_multiple_of(side));
    let bytes = (0..4)
        .map(|level| {
            let e = extent.mip_extent(level).unwrap();
            e.width.div_ceil(side) * e.height.div_ceil(side) * format.bytes_per_block()
        })
        .sum::<u32>();
    ImageAsset::with_mips(
        extent,
        format,
        ImageColorSpace::Linear,
        4,
        vec![value; bytes as usize],
    )
    .unwrap()
}

#[test]
fn decoded_cost_uses_physical_channels_and_separate_padded_rows() {
    use ImageFormat::*;
    use wgpu::TextureFormat::{R8Unorm, Rg8Unorm, Rgba8Unorm};
    for (format, physical, channels) in [
        (Bc4, R8Unorm, 1),
        (Bc5, Rg8Unorm, 2),
        (Bc7, Rgba8Unorm, 4),
        (Etc2Rgb8Unorm, Rgba8Unorm, 4),
        (Etc2Rgba8Unorm, Rgba8Unorm, 4),
        (Astc4x4Unorm, Rgba8Unorm, 4),
        (Astc6x6Unorm, Rgba8Unorm, 4),
        (Astc8x8Unorm, Rgba8Unorm, 4),
    ] {
        let asset = blocks(format, 0);
        let plan = resolve_mip_plan(&asset, wgpu::Features::empty(), 3, true);
        assert_eq!(plan.physical_extent, ImageExtent::new(7, 5));
        assert_eq!(plan.format, physical);
        for layers in [1, 3] {
            let cost = plan.upload_cost(&asset, layers, 4).unwrap();
            assert!(cost.decoded_fallback);
            assert_eq!(cost.resident_bytes, 35 * channels * u64::from(layers));
            assert_eq!(cost.staging_bytes, 5 * 256 * layers as usize);
            assert_eq!(cost.minimum_staging_bytes, 256);
        }
    }
    let asset = blocks(Bc7, 0);
    let mut plan = resolve_mip_plan(&asset, wgpu::Features::empty(), 3, true);
    plan.physical_extent = ImageExtent::new(u32::MAX, 1);
    assert!(matches!(
        plan.upload_cost(&asset, 1, 4),
        Err(WgpuRenderError::Capacity(_))
    ));
    plan.physical_extent = ImageExtent::new(16384, 16384);
    let large = plan.upload_cost(&asset, 4, 4);
    if usize::BITS == 32 {
        assert!(large.is_err());
    } else {
        assert_eq!(large.unwrap().staging_bytes as u64, 1u64 << 32);
    }
}

#[test]
fn decoded_admission_precedes_creation_and_resume_charges_once() {
    let gpu = fallback_gpu();
    let make = |value| {
        ImageAsset::new(
            ImageExtent::new(8, 4),
            ImageFormat::Bc5,
            ImageColorSpace::Linear,
            vec![value; 32],
        )
        .unwrap()
    };
    let a = make(0);
    let b = make(1);
    let layers = Arc::from([a.clone(), b.clone()]);
    let mut cache = GpuImageCache::new(&gpu, "decoded", 4);
    let mut work = WgpuNativeWorkStats::default();
    for cap in [0, 255] {
        cache.set_staging_budget(Some(cap));
        assert!(
            matches!(cache.full_res_view(&gpu,&mut work,&a,1),Err(WgpuRenderError::ByteBudget { requested:256,used:0,limit,.. }) if limit == cap as u64)
        );
    }
    cache.set_staging_budget(Some(256));
    cache.set_sampled_image_budget_bytes(63);
    assert!(matches!(
        cache.full_res_view(&gpu, &mut work, &a, 2),
        Err(WgpuRenderError::ByteBudget {
            requested: 64,
            used: 0,
            limit: 63,
            ..
        })
    ));
    cache.set_sampled_image_budget_bytes(64);
    cache.attachments = Some(AttachmentBudget {
        used: 10,
        history: 20,
        limit: 93,
        ..AttachmentBudget::new(93, 10)
    });
    assert!(matches!(
        cache.view(&gpu, &mut work, &a, 2),
        Err(WgpuRenderError::ByteBudget {
            requested: 64,
            used: 30,
            limit: 93,
            ..
        })
    ));
    assert_eq!((work.created_texture_calls, cache.sampled.used()), (0, 0));
    cache.attachments = Some(AttachmentBudget::new(94, 10));
    cache.attachments.as_mut().unwrap().history = 20;
    for frame in 2..5 {
        for _ in 0..2 {
            assert!(matches!(
                cache.full_res_view(&gpu, &mut work, &a, frame),
                Err(WgpuRenderError::TargetsBusy)
            ));
        }
        assert_eq!(cache.mip_residency_stats().pending_upload_bytes, 64);
        assert_eq!(cache.sampled.used(), 64);
        assert_eq!(
            cache.attachments.as_ref().unwrap().decoded.used(),
            if frame == 2 { 64 } else { 0 }
        );
        assert_eq!(work.total_uploaded_bytes, tracked(256 * (frame - 1)));
        assert!(matches!(
            cache.view(&gpu, &mut work, &b, frame),
            Err(WgpuRenderError::ByteBudget { used: 64, .. })
        ));
        cache.attachments = Some(AttachmentBudget::new(94, 10));
        cache.attachments.as_mut().unwrap().history = 20;
    }
    let view = cache.full_res_view(&gpu, &mut work, &a, 5).unwrap();
    assert_eq!(view, cache.view(&gpu, &mut work, &a, 5).unwrap());
    assert_eq!(work.created_texture_calls, tracked(1));
    assert_eq!(cache.mip_residency_stats().pending_upload_bytes, 0);
    cache.attachments = None;
    cache.set_sampled_image_budget_bytes(191);
    assert!(matches!(
        cache.array_view(&gpu, &mut work, &layers, 7),
        Err(WgpuRenderError::ByteBudget {
            requested: 128,
            used: 64,
            limit: 191,
            ..
        })
    ));
    cache.set_sampled_image_budget_bytes(192);
    assert!(matches!(
        cache.array_view(&gpu, &mut work, &layers, 7),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert!(matches!(
        cache.view(&gpu, &mut work, &b, 7),
        Err(WgpuRenderError::ByteBudget {
            requested: 64,
            used: 192,
            limit: 192,
            ..
        })
    ));
    assert_eq!(cache.sampled.used(), 192);
    cache.set_staging_budget(Some(2048));
    cache.array_view(&gpu, &mut work, &layers, 8).unwrap();
    assert_eq!(cache.active_bytes(), 192);
    assert_eq!(work.created_texture_calls, tracked(2));
    cache.retain(|_, _| false);
    assert_eq!(cache.sampled.used(), 0);
    cache.set_staging_budget(Some(256));
    assert!(matches!(
        cache.view(&gpu, &mut work, &a, 9),
        Err(WgpuRenderError::TargetsBusy)
    ));
    cache.unavailable.store(true, Ordering::Release);
    cache.retain(|_, _| true);
    assert_eq!(cache.sampled.used(), 0);
}

fn streamable_bc4(id: u8) -> ImageAsset {
    use nara_asset::image::{
        ImageFlags, ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor,
    };
    struct Prefix;
    impl ImageMipProvider for Prefix {
        fn load_mip(&self, _: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            Ok(vec![0; 32])
        }
    }
    let extent = ImageExtent::new(8, 8);
    let hash = ImageContentHash::for_streamable(
        extent,
        ImageFormat::Bc4,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        4,
        [id; 32],
        b"pin",
    );
    ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent,
            ImageFormat::Bc4,
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            4,
            1,
            hash,
            vec![0; 24],
            Arc::new(Prefix),
        )
        .unwrap(),
    )
}

#[test]
fn migration_budget_failure_rolls_back_the_entire_batch() {
    let gpu = fallback_gpu();
    let mut cache = GpuImageCache::new(&gpu, "migration rollback", 4);
    let mut work = WgpuNativeWorkStats::default();
    let assets = [streamable_bc4(1), streamable_bc4(2)];
    for asset in &assets {
        cache.view(&gpu, &mut work, asset, 1).unwrap();
        cache.submit_mip_demand(ImageMipDemand::pinned(asset.content_hash()));
    }
    // Two 21-byte tails fit alongside exactly one 85-byte full chain.
    cache.set_sampled_image_budget_bytes(127);
    let mut encoder = gpu.create_command_encoder("migration rollback");
    assert!(matches!(
        cache.stage_pending_migrations(&gpu, &mut encoder, &mut work, 2),
        Err(WgpuRenderError::ByteBudget {
            used: 127,
            requested: 85,
            ..
        })
    ));
    drop(encoder);
    assert!(!cache.has_pending_migrations());
    assert_eq!(cache.streaming.pending_migration_bytes, 0);
    assert_eq!(cache.sampled.used(), 42);
    for asset in &assets {
        let hash = asset.content_hash();
        assert_eq!(cache.resident_base_mip(hash), Some(1));
        cache.submit_mip_demand(ImageMipDemand::pinned(hash));
    }
    cache.set_sampled_image_budget_bytes(212);
    let mut encoder = gpu.create_command_encoder("migration retry");
    assert_eq!(
        cache
            .stage_pending_migrations(&gpu, &mut encoder, &mut work, 3)
            .unwrap(),
        2
    );
    assert_eq!(cache.rollback_pending_migrations(), 2);
    assert_eq!(cache.sampled.used(), 42);
}

#[test]
fn staging_budget_refills_once_per_actual_frame() {
    let gpu = fallback_gpu();
    let mut cache = GpuImageCache::new(&gpu, "frame budget", 4).with_staging_bytes_per_frame(512);
    cache.start_upload_frame(1);
    cache.remaining = 0;
    cache.retain_for_frame(8);
    assert_eq!(cache.remaining, 512);
    cache.remaining -= 256;
    cache.start_upload_frame(8);
    assert_eq!(cache.remaining, 256);
    cache.retain_for_frame(8);
    cache.retain_for_frame(7);
    assert_eq!(cache.remaining, 256);
    cache.start_upload_frame(9);
    assert_eq!(cache.remaining, 512);
}

#[test]
fn pinned_decoded_migration_resumes_and_rolls_back_without_publishing_strips() {
    let gpu = fallback_gpu();
    let asset = streamable_bc4(9);
    let hash = asset.content_hash();
    let mut cache = GpuImageCache::new(&gpu, "pin", 4);
    let mut work = WgpuNativeWorkStats::default();
    cache.view(&gpu, &mut work, &asset, 1).unwrap();
    assert_eq!(cache.sampled.used(), 21);
    let stage = |cache: &mut GpuImageCache, frame, work: &mut WgpuNativeWorkStats| {
        cache.submit_mip_demand(ImageMipDemand::pinned(hash));
        let mut encoder = gpu.create_command_encoder("pin");
        cache.stage_pending_migrations(&gpu, &mut encoder, work, frame)
    };
    cache.set_sampled_image_budget_bytes(105);
    assert!(matches!(
        cache.full_res_view(&gpu, &mut work, &asset, 2),
        Err(WgpuRenderError::ByteBudget {
            requested: 85,
            used: 21,
            limit: 105,
            ..
        })
    ));
    assert!(matches!(
        stage(&mut cache, 2, &mut work),
        Err(WgpuRenderError::ByteBudget {
            requested: 85,
            used: 21,
            limit: 105,
            ..
        })
    ));
    cache.set_sampled_image_budget_bytes(106);
    cache.set_staging_budget(Some(255));
    assert!(matches!(
        cache.full_res_view(&gpu, &mut work, &asset, 3),
        Err(WgpuRenderError::ByteBudget {
            requested: 256,
            limit: 255,
            ..
        })
    ));
    assert!(matches!(
        stage(&mut cache, 3, &mut work),
        Err(WgpuRenderError::ByteBudget { requested: 256, .. })
    ));
    assert_eq!(work.created_texture_calls, tracked(1));
    cache.set_staging_budget(Some(512));
    cache.attachments = Some(AttachmentBudget::new(84, 0));
    assert!(matches!(
        stage(&mut cache, 4, &mut work),
        Err(WgpuRenderError::ByteBudget {
            requested: 85,
            used: 0,
            limit: 84,
            ..
        })
    ));
    assert_eq!(cache.sampled.used(), 21);
    assert_eq!(work.created_texture_calls, tracked(1));
    cache.attachments = Some(AttachmentBudget::new(85, 0));
    assert_eq!(stage(&mut cache, 5, &mut work).unwrap(), 0);
    assert_eq!(cache.attachments.as_ref().unwrap().decoded.used(), 85);
    assert_eq!(cache.sampled.used(), 106);
    let other = blocks(ImageFormat::Bc4, 3);
    assert!(matches!(
        cache.view(&gpu, &mut work, &other, 5),
        Err(WgpuRenderError::ByteBudget {
            used: 106,
            limit: 106,
            ..
        })
    ));
    // No renewed demand cancels an incomplete promotion and releases its reservation.
    let mut encoder = gpu.create_command_encoder("cancel");
    assert_eq!(
        cache
            .stage_pending_migrations(&gpu, &mut encoder, &mut work, 6)
            .unwrap(),
        0
    );
    assert_eq!(cache.mip_residency_stats().pending_migration_bytes, 0);
    assert_eq!(cache.sampled.used(), 21);
    for frame in 7..=10 {
        let previous = work.total_uploaded_bytes;
        assert_eq!(
            stage(&mut cache, frame, &mut work).unwrap(),
            usize::from(frame == 10)
        );
        assert_eq!(work.total_uploaded_bytes - previous, tracked(512));
        assert_eq!(cache.resident_base_mip(hash), Some(1));
        assert_eq!(cache.mip_residency_stats().pending_migration_bytes, 85);
        assert_eq!(cache.sampled.used(), 106);
    }
    assert_eq!(work.created_texture_calls, tracked(3));
    assert_eq!(cache.rollback_pending_migrations(), 1);
    assert_eq!(cache.attachments.as_ref().unwrap().decoded.used(), 0);
    assert_eq!(cache.sampled.used(), 21);
    cache.set_staging_budget(Some(4096));
    assert_eq!(stage(&mut cache, 11, &mut work).unwrap(), 1);
    assert_eq!(cache.commit_pending_migrations(None), 1);
    assert_eq!(cache.attachments.as_ref().unwrap().decoded.used(), 85);
    cache.retain(|_, _| false);
    assert_eq!(cache.attachments.as_ref().unwrap().decoded.used(), 0);
    cache.clear();
    assert_eq!(cache.sampled.used(), 0);
}

#[test]
fn fallback_charges_follow_pending_resident_and_white_views() {
    let gpu = fallback_gpu();
    let mut work = WgpuNativeWorkStats::default();
    let mut cache = GpuImageCache::new(&gpu, "fallback", 1);
    cache.set_sampled_image_budget_bytes(0);
    assert!(matches!(
        cache.white_view(&gpu, &mut work, 0),
        Err(WgpuRenderError::ByteBudget {
            requested: 4,
            limit: 0,
            ..
        })
    ));
    cache.set_sampled_image_budget_bytes(64);
    cache.attachments = Some(AttachmentBudget::new(3, 0));
    assert!(matches!(
        cache.white_view(&gpu, &mut work, 0),
        Err(WgpuRenderError::ByteBudget {
            requested: 4,
            limit: 3,
            ..
        })
    ));
    assert_eq!((work.created_texture_calls, cache.sampled.used()), (0, 0));
    assert!(cache.resident_view(None).is_none());
    let budget = AttachmentBudget::new(64, 0);
    cache.attachments = Some(budget.clone());
    let make = |value| {
        ImageAsset::new(
            ImageExtent::new(8, 8),
            ImageFormat::Bc4,
            ImageColorSpace::Linear,
            vec![value; 32],
        )
        .unwrap()
    };
    let image = make(0);
    cache.set_staging_budget(Some(256));
    for frame in 1..=2 {
        assert!(matches!(
            cache.view(&gpu, &mut work, &image, frame),
            Err(WgpuRenderError::TargetsBusy)
        ));
        assert_eq!(budget.decoded.used(), 64);
        if frame == 1 {
            cache.set_staging_budget(Some(255));
            cache.set_staging_budget(Some(256));
        } else {
            cache.set_sampled_image_budget_bytes(0);
            cache.set_sampled_image_budget_bytes(64);
        }
        assert_eq!(budget.decoded.used(), 0);
    }
    cache.set_staging_budget(Some(4096));
    cache.view(&gpu, &mut work, &image, 3).unwrap();
    assert_eq!(budget.decoded.used(), 64);
    cache.retain(|_, _| false);
    assert_eq!(budget.decoded.used(), 0);
    cache.view(&gpu, &mut work, &make(1), 4).unwrap();
    cache.clear();
    assert_eq!(budget.decoded.used(), 0);
    for frame in 5..=6 {
        cache.white_view(&gpu, &mut work, frame).unwrap();
        cache.white_view(&gpu, &mut work, frame).unwrap();
        assert_eq!(
            (
                budget.decoded.used(),
                cache.mip_residency_stats().active_bytes
            ),
            (4, 4)
        );
        if frame == 5 {
            cache.clear();
        } else {
            cache.unavailable.store(true, Ordering::Release);
            cache.retain(|_, _| true);
        }
        assert_eq!((budget.decoded.used(), cache.sampled.used()), (0, 0));
    }
}
