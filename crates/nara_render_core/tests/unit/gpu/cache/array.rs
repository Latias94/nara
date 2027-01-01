#[cfg(not(target_family = "wasm"))]
use super::super::{bc, image_format};
use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};

use super::*;

const EXTENT: ImageExtent = ImageExtent::new(4, 4);

fn rgba(extent: ImageExtent, color_space: ImageColorSpace, levels: &[u8]) -> ImageAsset {
    let pixels = levels
        .iter()
        .enumerate()
        .flat_map(|(level, &value)| {
            let mip = extent.mip_extent(level as u32).unwrap();
            std::iter::repeat_n(value, 4 * mip.pixel_count() as usize)
        })
        .collect();
    ImageAsset::with_mips(
        extent,
        ImageFormat::Rgba8,
        color_space,
        levels.len() as u32,
        pixels,
    )
    .unwrap()
}

#[test]
fn array_shape_and_device_limits_are_checked_before_upload() {
    let limits = wgpu::Limits {
        max_texture_dimension_2d: 4,
        max_texture_array_layers: 2,
        ..Default::default()
    };
    let first = rgba(EXTENT, ImageColorSpace::Linear, &[40]);
    assert_eq!(
        validate_layers(std::slice::from_ref(&first), &limits)
            .unwrap()
            .1,
        1
    );
    assert_eq!(
        validate_layers(&[first.clone(), first.clone()], &limits)
            .unwrap()
            .1,
        2
    );
    assert!(matches!(
        validate_layers(&[], &limits),
        Err(WgpuRenderError::InvalidTarget(_))
    ));
    assert!(matches!(
        validate_layers(&[first.clone(), first.clone(), first.clone()], &limits),
        Err(WgpuRenderError::Capacity("sampled image array layers"))
    ));
    assert!(matches!(
        validate_layers(
            &[rgba(ImageExtent::new(5, 4), ImageColorSpace::Linear, &[40])],
            &limits
        ),
        Err(WgpuRenderError::Capacity("sampled image array extent"))
    ));
    for different in [
        rgba(ImageExtent::new(2, 4), ImageColorSpace::Linear, &[40]),
        rgba(EXTENT, ImageColorSpace::Srgb, &[40]),
        rgba(EXTENT, ImageColorSpace::Linear, &[40, 45]),
        ImageAsset::new(
            EXTENT,
            ImageFormat::Bc4,
            ImageColorSpace::Linear,
            vec![0; 8],
        )
        .unwrap(),
    ] {
        assert!(matches!(
            validate_layers(&[first.clone(), different], &limits),
            Err(WgpuRenderError::Validation(_))
        ));
    }
}

#[test]
fn cache_identity_includes_layer_order_and_pixels() {
    let make = |value| rgba(EXTENT, ImageColorSpace::Linear, &[40, value]);
    let forward = [make(60), make(80)];
    let reversed = [make(80), make(60)];
    let changed = [make(60), make(100)];
    let identical = [make(60), make(80)];
    let key = |layers: &[ImageAsset]| ImageArrayKey::new(&layers[0], layers);
    assert!(key(&forward) == key(&identical));
    assert!(key(&forward) != key(&reversed));
    assert!(key(&forward) != key(&changed));
    assert!(key(&forward) != key(&forward[..1]));
}

#[test]
fn gl_six_layer_non_square_array_walks_finer_from_square_1x1_tail() {
    use super::super::mip_streaming::resolve_array_mip_plan;

    // 128x64 non-square array has 8 mips: mip 6 = 2x1 (non-square), mip 7 = 1x1 (square!).
    let non_square = rgba(
        ImageExtent::new(128, 64),
        ImageColorSpace::Linear,
        &[10, 20, 30, 40, 50, 60, 70, 80],
    );
    let plan = resolve_array_mip_plan(
        &non_square,
        wgpu::Features::empty(),
        wgpu::Backend::Gl,
        6,
        7,
        true,
    )
    .expect("non-square 6-layer array must walk finer from 1x1 to 2x1 on GL");
    assert_eq!(plan.base_mip, 6);
    assert_eq!(plan.physical_extent, ImageExtent::new(2, 1));

    // A square 6-layer array (64x64) is ambiguous at every mip on GL and must be rejected.
    let square = rgba(
        ImageExtent::new(64, 64),
        ImageColorSpace::Linear,
        &[10, 20, 30, 40, 50, 60, 70],
    );
    assert!(
        resolve_array_mip_plan(
            &square,
            wgpu::Features::empty(),
            wgpu::Backend::Gl,
            6,
            6,
            true,
        )
        .is_none()
    );

    // A single-layer array is always ambiguous on GL regardless of aspect ratio.
    assert!(
        resolve_array_mip_plan(
            &non_square,
            wgpu::Features::empty(),
            wgpu::Backend::Gl,
            1,
            0,
            true,
        )
        .is_none()
    );
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use std::{sync::mpsc, time::Duration};

    use crate::prepare_tests::{
        gpu::shared_gpu,
        gpu_fixtures::{lock_error_scopes, no_bc_gpu},
    };

    use super::*;
    use crate::gpu::cache::image_tests::tracked;

    #[test]
    #[ignore = "requires a native non-OpenGL WGPU compute adapter"]
    fn one_layer_is_an_array_and_cached_queue_writes_need_no_upload_encoder() {
        let gpu = shared_gpu(None);
        let mut cache = GpuImageCache::new(&gpu, "sampled array test", 1);
        let mut work = WgpuNativeWorkStats::default();
        let levels = [40, 80, 120];
        let layers = Arc::from([rgba(EXTENT, ImageColorSpace::Linear, &levels)]);
        let _scopes = lock_error_scopes();
        let scope = gpu.device().push_error_scope(wgpu::ErrorFilter::Validation);
        let encoder = gpu.device().create_command_encoder(&Default::default());
        let view = cache.array_view(&gpu, &mut work, &layers, 1).unwrap();
        drop(encoder);

        let previous_work = work;
        let other_layers = Arc::from([rgba(EXTENT, ImageColorSpace::Linear, &levels)]);
        assert_eq!(
            view,
            cache.array_view(&gpu, &mut work, &other_layers, 2).unwrap()
        );
        assert_eq!(work, previous_work);
        assert_eq!(work.created_texture_calls, 1);
        assert_eq!(work.issued_texture_write_calls, tracked(3));
        assert_eq!(sample(&gpu, &view), levels);

        let second = Arc::from([rgba(EXTENT, ImageColorSpace::Linear, &[60, 90, 150])]);
        cache.array_view(&gpu, &mut work, &second, 3).unwrap();
        let key = ImageArrayKey::new(&layers[0], &layers);
        assert!(cache.arrays.get(&key).is_none());
        cache.retain(|_, used_at| used_at > 3);
        assert!(cache.arrays.entries.is_empty());
        gpu.queue().submit([]);
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        assert!(pollster::block_on(scope.pop()).is_none());
    }

    #[test]
    #[ignore = "requires a native WGPU compute adapter"]
    fn bc_arrays_keep_all_layers_and_mips_through_strip_fallback() {
        let native = shared_gpu(None);
        let fallback = no_bc_gpu();
        let feature = wgpu::Features::TEXTURE_COMPRESSION_BC;
        assert!(!fallback.device().features().contains(feature));
        let native_bc = native.device().features().contains(feature);
        let _scopes = lock_error_scopes();
        let scope_native = native
            .device()
            .push_error_scope(wgpu::ErrorFilter::Validation);
        let scope_fallback = fallback
            .device()
            .push_error_scope(wgpu::ErrorFilter::Validation);
        let levels = [[40, 80, 120], [180, 200, 220]];
        for format in [ImageFormat::Bc4, ImageFormat::Bc5, ImageFormat::Bc7] {
            let layers = Arc::from(levels.map(|values| {
                rgba(EXTENT, ImageColorSpace::Linear, &values)
                    .compress(format)
                    .unwrap()
            }));
            let mut cache = GpuImageCache::new(&fallback, "array BC fallback test", 2)
                .with_staging_bytes_per_frame(4 * bc::ROW_ALIGNMENT);
            let mut work = WgpuNativeWorkStats::default();
            for frame in 1..4 {
                cache.retain(|_, _| true);
                assert!(matches!(
                    cache.array_view(&fallback, &mut work, &layers, frame),
                    Err(WgpuRenderError::TargetsBusy)
                ));
                assert!(cache.arrays.entries.is_empty());
            }
            cache.retain(|_, _| true);
            let expanded = cache.array_view(&fallback, &mut work, &layers, 4).unwrap();
            assert_eq!(work.created_texture_calls, 1);
            assert_eq!(
                expanded.texture().format(),
                image_format(format, ImageColorSpace::Linear, false)
            );
            assert!(cache.pending.is_empty());

            let mut native_cache = GpuImageCache::new(&native, "array BC native test", 1);
            let mut native_work = WgpuNativeWorkStats::default();
            let direct = native_cache
                .array_view(&native, &mut native_work, &layers, 1)
                .unwrap();
            assert_eq!(
                direct.texture().format(),
                image_format(format, ImageColorSpace::Linear, native_bc)
            );
            let direct_values = sample(&native, &direct);
            let expanded_values = sample(&fallback, &expanded);
            for ((direct, expanded), expected) in direct_values
                .into_iter()
                .zip(expanded_values)
                .zip(levels.concat())
            {
                assert!(
                    direct.abs_diff(expanded) <= 2,
                    "{format:?} {direct} vs {expanded}"
                );
                assert!(
                    expanded.abs_diff(expected) <= 3,
                    "{format:?} {expanded} vs {expected}"
                );
            }
        }
        assert!(pollster::block_on(scope_native.pop()).is_none());
        assert!(pollster::block_on(scope_fallback.pop()).is_none());
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn layer_two_mid_mip_contention_preserves_active_and_background_progress() {
        use crate::gpu::cache::image_tests::staging_backend;
        let gpu = no_bc_gpu();
        let values = [[40, 80, 120], [180, 200, 220]];
        let layers = Arc::from(values.map(|levels| {
            rgba(EXTENT, ImageColorSpace::Linear, &levels)
                .compress(ImageFormat::Bc4)
                .unwrap()
        }));
        let row = bc::ROW_ALIGNMENT;
        let backend = staging_backend(row);
        let source = nara_asset::RuntimeAssetSource::new(backend.clone());
        let mut cache =
            GpuImageCache::new(&gpu, "mid-mip retry", 2).with_staging_bytes_per_frame(9 * row);
        cache.set_asset_source(Some(&source));
        let mut work = WgpuNativeWorkStats::default();
        let request = |cache: &mut GpuImageCache, work: &mut WgpuNativeWorkStats, frame| {
            cache.array_view(&gpu, work, &layers, frame)
        };
        assert!(matches!(
            request(&mut cache, &mut work, 1),
            Err(WgpuRenderError::TargetsBusy)
        ));
        let cursor = &cache.pending.values().next().unwrap().progress;
        assert_eq!((cursor.layer, cursor.level, cursor.row), (1, 0, 2));
        let occupied = backend.reserve_gpu_staging(row).unwrap();
        cache.advance_previous_frame(&mut work, None);
        assert!(matches!(
            request(&mut cache, &mut work, 2),
            Err(WgpuRenderError::TargetsBusy)
        ));
        assert_eq!(work.total_uploaded_bytes, tracked((9 * row) as u64));
        drop(occupied);
        cache.advance_previous_frame(&mut work, None);
        let view = request(&mut cache, &mut work, 3).unwrap();
        assert_eq!(work.total_uploaded_bytes, tracked((14 * row) as u64));
        assert_eq!(work.created_texture_calls, 1);
        assert_eq!(sample(&gpu, &view), values.concat());
    }

    #[test]
    #[ignore = "requires a native WGPU compute adapter"]
    fn mobile_array_fallback_samples_all_mips_and_layers() {
        let gpu = no_bc_gpu();
        let _scopes = lock_error_scopes();
        let scope = gpu.device().push_error_scope(wgpu::ErrorFilter::Validation);
        let mut cache = GpuImageCache::new(&gpu, "mobile array", 4);
        for format in [ImageFormat::Astc6x6Unorm, ImageFormat::Etc2Rgb8Unorm] {
            let side = format.block_width();
            let layers = Arc::from([1u8, 5].map(|base| {
                let bytes = (base..base + 3)
                    .flat_map(|v| {
                        if side == 6 {
                            vec![
                                252,
                                253,
                                255,
                                255,
                                255,
                                255,
                                255,
                                255,
                                0,
                                v * 17 + 2,
                                0,
                                0,
                                0,
                                0,
                                255,
                                255,
                            ]
                        } else {
                            vec![17 * v, 0, 0, 0, 0, 0, 0, 0]
                        }
                    })
                    .collect();
                ImageAsset::with_mips(
                    ImageExtent::new(side, side),
                    format,
                    ImageColorSpace::Linear,
                    3,
                    bytes,
                )
                .unwrap()
            }));
            let mut work = WgpuNativeWorkStats::default();
            let view = cache.array_view(&gpu, &mut work, &layers, 1).unwrap();
            assert_eq!(view.texture().format(), wgpu::TextureFormat::Rgba8Unorm);
            assert_eq!(sample(&gpu, &view), [19, 36, 53, 87, 104, 121]);
            assert_eq!(work.created_texture_calls, 1);
        }
        assert!(pollster::block_on(scope.pop()).is_none());
    }

    fn sample(gpu: &GpuContext, view: &wgpu::TextureView) -> Vec<u8> {
        let device = gpu.device();
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(
                r"
                @group(0) @binding(0) var image: texture_2d_array<f32>;
                @group(0) @binding(1) var<storage, read_write> pixels: array<u32>;

                @compute @workgroup_size(1)
                fn main() {
                    let mips = textureNumLevels(image);
                    for (var layer = 0u; layer < textureNumLayers(image); layer++) {
                        for (var mip = 0u; mip < mips; mip++) {
                            let edge = vec2i(textureDimensions(image, i32(mip))) - vec2i(1);
                            let red = textureLoad(image, edge, i32(layer), i32(mip)).r;
                            pixels[layer * mips + mip] = u32(round(red * 255.0));
                        }
                    }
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
        let texture = view.texture();
        let size = u64::from(texture.depth_or_array_layers() * texture.mip_level_count()) * 4;
        let make_buffer = |usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let values = make_buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
        let readback = make_buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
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
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(1, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&values, 0, &readback, 0, Some(size));
        let submission = gpu.queue().submit([encoder.finish()]);
        let (sender, receiver) = mpsc::channel();
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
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
        bytemuck::cast_slice::<_, u32>(&slice.get_mapped_range().unwrap())
            .iter()
            .map(|&value| u8::try_from(value).unwrap())
            .collect()
    }
}
