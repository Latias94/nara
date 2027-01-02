use super::*;
use wgpu::{TextureAspect, TextureDimension, TextureFormat, TextureUsages, TextureViewDimension};

#[test]
fn cache_idle_budget_matches_the_standard_desktop_preset() {
    use nara_render_settings::{RenderBudgetPreset, RenderMemoryBudget};
    let default =
        RenderMemoryBudget::for_preset(RenderBudgetPreset::Desktop).idle_texture_budget_bytes;
    assert_eq!(default, RenderMemoryBudget::DEFAULT_IDLE_BUDGET_BYTES);
    for cache in [TextureCache::default(), TextureCache::with_max_active(2)] {
        assert_eq!(lock_pool(&cache.0).idle_budget_bytes, default);
    }
}

#[test]
#[cfg(panic = "unwind")]
fn interrupted_texture_creation_releases_its_active_slot() {
    let cache = TextureCache::default();
    let failure = std::panic::catch_unwind(|| {
        let _reservation = {
            let mut pool = cache.0.lock().unwrap();
            ActiveReservation::new(&cache, &mut pool.transient)
        };
        assert_eq!(cache.residency().1, 1);
        panic!("texture view creation failed");
    });
    assert!(failure.is_err());
    assert_eq!(cache.residency().1, 0);
}

#[test]
fn graph_slot_reuse_is_independent_of_lease_drop_order() {
    let mut pool = TexturePool::default();
    for ordinal in [2, 1, 3] {
        pool.textures.push_back(CachedTexture {
            ordinal,
            handle: (),
            allocation: OnceLock::new(),
            descriptor: target(),
            estimated_bytes: 256,
            last_used_frame: 7,
        });
    }
    for expected in 1..=3 {
        assert_eq!(pool.take_matching(target()).unwrap().ordinal, expected);
    }
}

fn target() -> PooledTextureDescriptor {
    PooledTextureDescriptor::target(Extent2d::new(8, 8).unwrap(), TextureFormat::Rgba8Unorm)
}

fn validate(descriptor: PooledTextureDescriptor) -> Result<(), WgpuRenderError> {
    let features = wgpu::Features::empty();
    descriptor.validate(wgpu::Limits::default(), features, |format| {
        format.guaranteed_format_features(features)
    })
}

#[test]
fn normalizes_implicit_view_dimensions() {
    let target = target();
    for (dimension, layers, view) in [
        (TextureDimension::D1, 1, TextureViewDimension::D1),
        (TextureDimension::D2, 1, TextureViewDimension::D2),
        (TextureDimension::D2, 6, TextureViewDimension::D2Array),
        (TextureDimension::D3, 8, TextureViewDimension::D3),
    ] {
        let implicit = PooledTextureDescriptor {
            size: wgpu::Extent3d {
                height: 1,
                depth_or_array_layers: layers,
                ..target.size
            },
            usage: TextureUsages::TEXTURE_BINDING,
            dimension,
            view_dimension: None,
            ..target
        };
        let explicit = PooledTextureDescriptor {
            view_dimension: Some(view),
            ..implicit
        };
        assert_eq!(implicit.normalized(), explicit);
        assert_eq!(explicit.normalized(), explicit);
    }
    let single_layer_array = PooledTextureDescriptor {
        view_dimension: Some(TextureViewDimension::D2Array),
        ..target
    };
    assert_eq!(single_layer_array.normalized(), single_layer_array);
}

#[test]
fn rejects_invalid_multisample_and_usage_combinations() {
    let target = target();
    let msaa = PooledTextureDescriptor {
        sample_count: 4,
        ..target
    };
    assert!(validate(msaa).is_ok());
    for invalid in [
        PooledTextureDescriptor {
            sample_count: 3,
            ..msaa
        },
        PooledTextureDescriptor {
            sample_count: 8,
            ..msaa
        },
        PooledTextureDescriptor {
            format: TextureFormat::Rgba32Float,
            ..msaa
        },
        PooledTextureDescriptor {
            mip_level_count: 2,
            ..msaa
        },
        PooledTextureDescriptor {
            dimension: TextureDimension::D3,
            view_dimension: Some(TextureViewDimension::D3),
            ..msaa
        },
        PooledTextureDescriptor {
            size: wgpu::Extent3d {
                depth_or_array_layers: 2,
                ..target.size
            },
            ..msaa
        },
        PooledTextureDescriptor {
            view_dimension: Some(TextureViewDimension::D2Array),
            ..msaa
        },
        PooledTextureDescriptor {
            usage: msaa.usage | TextureUsages::STORAGE_BINDING,
            ..msaa
        },
        PooledTextureDescriptor {
            usage: TextureUsages::TEXTURE_BINDING,
            ..msaa
        },
        PooledTextureDescriptor {
            usage: TextureUsages::empty(),
            ..target
        },
    ] {
        assert!(
            matches!(validate(invalid), Err(WgpuRenderError::InvalidTarget(_))),
            "{invalid:?}"
        );
    }
}

#[test]
fn rejects_unavailable_formats_and_format_specific_usages() {
    let compressed = PooledTextureDescriptor {
        format: TextureFormat::Bc1RgbaUnorm,
        usage: TextureUsages::TEXTURE_BINDING,
        ..target()
    };
    assert!(matches!(
        validate(compressed),
        Err(WgpuRenderError::InvalidTarget(_))
    ));

    let storage = PooledTextureDescriptor {
        usage: TextureUsages::STORAGE_BINDING,
        ..target()
    };
    assert!(validate(storage).is_ok());
    assert!(matches!(
        validate(PooledTextureDescriptor {
            format: TextureFormat::Rgba8UnormSrgb,
            ..storage
        }),
        Err(WgpuRenderError::InvalidTarget(_))
    ));
}

#[test]
fn rejects_incompatible_dimensions_and_multiplanar_mip_extents() {
    let target = target();
    for invalid in [
        PooledTextureDescriptor {
            size: wgpu::Extent3d {
                height: 1,
                ..target.size
            },
            dimension: TextureDimension::D1,
            view_dimension: Some(TextureViewDimension::D1),
            ..target
        },
        PooledTextureDescriptor {
            format: TextureFormat::Depth32Float,
            dimension: TextureDimension::D3,
            view_dimension: Some(TextureViewDimension::D3),
            ..target
        },
    ] {
        assert!(matches!(
            validate(invalid),
            Err(WgpuRenderError::InvalidTarget(_))
        ));
    }

    let features = wgpu::Features::TEXTURE_FORMAT_NV12;
    for (width, valid) in [(8, true), (6, false), (7, false)] {
        let descriptor = PooledTextureDescriptor {
            size: wgpu::Extent3d {
                width,
                ..target.size
            },
            format: TextureFormat::NV12,
            view_aspect: TextureAspect::Plane0,
            usage: TextureUsages::TEXTURE_BINDING,
            mip_level_count: 2,
            ..target
        };
        assert_eq!(
            descriptor
                .validate(wgpu::Limits::default(), features, |format| {
                    format.guaranteed_format_features(features)
                })
                .is_ok(),
            valid,
            "{descriptor:?}"
        );
    }
}

#[test]
fn validates_cube_views_and_texture_aspects() {
    let target = target();
    for (view, width, layers, valid) in [
        (TextureViewDimension::Cube, 8, 6, true),
        (TextureViewDimension::Cube, 4, 6, false),
        (TextureViewDimension::Cube, 8, 12, false),
        (TextureViewDimension::CubeArray, 8, 12, true),
        (TextureViewDimension::CubeArray, 4, 12, false),
        (TextureViewDimension::CubeArray, 8, 7, false),
        (TextureViewDimension::D3, 8, 1, false),
    ] {
        let descriptor = PooledTextureDescriptor {
            size: wgpu::Extent3d {
                width,
                depth_or_array_layers: layers,
                ..target.size
            },
            usage: TextureUsages::TEXTURE_BINDING,
            view_dimension: Some(view),
            ..target
        };
        assert_eq!(validate(descriptor).is_ok(), valid, "{descriptor:?}");
    }

    let depth_view = PooledTextureDescriptor {
        view_aspect: TextureAspect::DepthOnly,
        ..target
    };
    assert!(matches!(
        validate(depth_view),
        Err(WgpuRenderError::InvalidTarget(_))
    ));
    let depth_view = PooledTextureDescriptor {
        format: TextureFormat::Depth24PlusStencil8,
        ..depth_view
    };
    assert!(validate(depth_view).is_ok());
}

#[test]
fn byte_estimate_counts_whole_blocks_across_mips_layers_and_samples() {
    let compressed = wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 12,
            height: 12,
            depth_or_array_layers: 2,
        },
        mip_level_count: 4,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: TextureFormat::Bc1RgbaUnorm,
        usage: TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    };
    assert_eq!(
        estimated_allocation_bytes(&compressed, false),
        (9 + 4 + 1 + 1) * 2 * 8
    );

    let msaa = wgpu::TextureDescriptor {
        size: target().size,
        mip_level_count: 1,
        sample_count: 4,
        format: TextureFormat::Rgba16Float,
        usage: TextureUsages::RENDER_ATTACHMENT,
        ..compressed
    };
    assert_eq!(estimated_allocation_bytes(&msaa, true), 8 * 8 * 8 * 4);
}

#[cfg(not(target_family = "wasm"))]
fn gpu() -> GpuContext {
    crate::prepare_tests::gpu::shared_gpu(None)
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn multisampling_uses_enabled_adapter_specific_sample_counts() {
    let default_context = gpu();
    let feature = wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES;
    if !default_context.adapter().features().contains(feature) {
        return;
    }
    let context = crate::prepare_tests::gpu::isolated_gpu(
        None,
        super::super::GpuDeviceRequirements {
            required_features: feature,
            ..Default::default()
        },
    );
    let target = target();
    let flags = context
        .adapter()
        .get_texture_format_features(target.format)
        .flags;
    let cache = TextureCache::default();
    let mut work = WgpuNativeWorkStats::default();
    for sample_count in [2, 4, 8, 16] {
        let result = cache.acquire(
            &context,
            PooledTextureDescriptor {
                sample_count,
                usage: TextureUsages::RENDER_ATTACHMENT,
                ..target
            },
            &mut work,
        );
        if flags.sample_count_supported(sample_count) {
            assert!(result.is_ok(), "{sample_count} samples: {result:?}");
        } else {
            assert!(matches!(result, Err(WgpuRenderError::InvalidTarget(_))));
        }
    }
    context.check_signal(&mut 0).unwrap();
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn reuses_implicit_and_explicit_views_but_distinguishes_aspects() {
    let context = gpu();
    let cache = TextureCache::default();
    let mut work = WgpuNativeWorkStats::default();
    let implicit = PooledTextureDescriptor {
        format: TextureFormat::Depth24PlusStencil8,
        usage: TextureUsages::TEXTURE_BINDING,
        view_dimension: None,
        ..target()
    };
    let lease = cache.acquire(&context, implicit, &mut work).unwrap();
    let all_aspects = lease.target().view.clone();
    drop(lease);

    let explicit = PooledTextureDescriptor {
        view_dimension: Some(TextureViewDimension::D2),
        ..implicit
    };
    let lease = cache.acquire(&context, explicit, &mut work).unwrap();
    assert_eq!(lease.descriptor(), explicit);
    assert_eq!(lease.target().view, &all_aspects);
    assert_eq!(work.created_texture_calls, 1);
    drop(lease);

    let depth = PooledTextureDescriptor {
        view_aspect: TextureAspect::DepthOnly,
        ..explicit
    };
    let lease = cache.acquire(&context, depth, &mut work).unwrap();
    assert_ne!(lease.target().view, &all_aspects);
    let layout = context
        .device()
        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Depth,
                    view_dimension: TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
    let _group = context
        .device()
        .create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(lease.target().view),
            }],
        });
    context.check_signal(&mut 0).unwrap();
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn idle_byte_budget_evicts_oldest_and_skips_oversized_leases() {
    const MSAA_BYTES: u64 = 8 * 8 * 4 * 4;
    const HDR_MIP_BYTES: u64 = (8 * 8 + 4 * 4) * 8;

    let context = gpu();
    let cache = TextureCache::with_idle_budget_bytes(MSAA_BYTES + HDR_MIP_BYTES);
    let mut work = WgpuNativeWorkStats::default();
    let target = target();
    let hdr = PooledTextureDescriptor {
        format: TextureFormat::Rgba16Float,
        mip_level_count: 2,
        ..target
    };
    let msaa = PooledTextureDescriptor {
        usage: TextureUsages::RENDER_ATTACHMENT,
        sample_count: 4,
        ..target
    };

    for descriptor in [target, hdr, msaa] {
        drop(cache.acquire(&context, descriptor, &mut work).unwrap());
    }
    assert_eq!(cache.stats().idle, 2);
    for descriptor in [hdr, msaa] {
        drop(cache.acquire(&context, descriptor, &mut work).unwrap());
    }
    assert_eq!(work.created_texture_calls, 3);

    cache.set_idle_budget_bytes(MSAA_BYTES);
    assert_eq!(cache.stats().idle, 1);
    let active = cache.acquire(&context, msaa, &mut work).unwrap();
    assert_eq!(work.created_texture_calls, 3);
    drop(cache.acquire(&context, target, &mut work).unwrap());
    cache.set_idle_budget_bytes(8 * 8 * 4);
    drop(active);
    assert_eq!(cache.stats().idle, 1);
    assert_eq!(work.created_texture_calls, 4);

    cache.set_idle_budget_bytes(0);
    assert_eq!(cache.stats().idle, 0);
    context.check_signal(&mut 0).unwrap();
}

#[test]
#[cfg(panic = "unwind")]
fn poisoned_pool_reconciles_counters_before_reuse() {
    let cache = TextureCache::with_max_active(2);
    assert!(
        std::panic::catch_unwind(|| {
            let mut pool = cache.0.lock().unwrap();
            pool.transient.active = usize::MAX;
            panic!("interrupted accounting");
        })
        .is_err()
    );
    assert!(cache.0.is_poisoned());
    assert_eq!(cache.residency(), (0, 2));
    assert_eq!(cache.0.lock().unwrap().transient.created, 2);
}

#[test]
fn budget_and_reset_retire_evicted_textures_and_update_residency() {
    use std::{sync::mpsc, thread::ThreadId, time::Duration};

    struct DropProbe {
        id: u32,
        tx: mpsc::Sender<(u32, ThreadId)>,
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            let _ = self.tx.send((self.id, std::thread::current().id()));
        }
    }

    let (tx, rx) = mpsc::channel();
    let caller = std::thread::current().id();
    let descriptor = target();
    let mut pool_arc = Arc::new(Mutex::new(TexturePools::new(300, 8, 0)));
    {
        let mut pool = pool_arc.lock().unwrap();
        for id in 0..3 {
            let allocation = OnceLock::new();
            let _ = allocation.set(GpuAllocation::default());
            pool.transient.textures.push_back(CachedTexture {
                handle: DropProbe { id, tx: tx.clone() },
                ordinal: u64::from(id),
                allocation,
                descriptor,
                estimated_bytes: 100,
                last_used_frame: u64::from(id),
            });
        }
        assert_eq!(pool.transient.estimated_idle_bytes(), 300);
    }

    set_idle_budget_bytes_in(&pool_arc, 100);
    {
        let pool = pool_arc.lock().unwrap();
        assert_eq!(pool.transient.textures.len(), 1);
        assert_eq!(pool.transient.estimated_idle_bytes(), 100);
    }
    let mut evicted = Vec::new();
    for _ in 0..2 {
        let (id, thread_id) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        #[cfg(not(target_arch = "wasm32"))]
        assert_ne!(
            thread_id, caller,
            "evicted textures from set_idle_budget_bytes must drop on the retirement worker"
        );
        evicted.push(id);
    }
    assert_eq!(evicted, vec![0, 1]);
    assert!(rx.try_recv().is_err());

    reset_in(&mut pool_arc);
    {
        let pool = pool_arc.lock().unwrap();
        assert_eq!(pool.transient.textures.len(), 0);
        assert_eq!(pool.transient.estimated_idle_bytes(), 0);
        assert_eq!(pool.idle_budget_bytes, 100);
        assert_eq!(pool.transient.max_active, 8);
    }
    let (id, thread_id) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    #[cfg(not(target_arch = "wasm32"))]
    assert_ne!(
        thread_id, caller,
        "evicted textures from reset must drop on the retirement worker"
    );
    assert_eq!(id, 2);
}

#[test]
fn transient_opt_in_respects_descriptor_and_adapter_constraints() {
    let attachment = PooledTextureDescriptor {
        usage: TextureUsages::RENDER_ATTACHMENT,
        ..target()
    };
    let transient = attachment.with_transient_attachment(true);
    assert_eq!(
        transient.usage,
        attachment.usage | TextureUsages::TRANSIENT_ATTACHMENT
    );
    assert_eq!(transient.with_transient_attachment(false), attachment);
    assert_eq!(target().with_transient_attachment(true), target());
    let layered = PooledTextureDescriptor {
        size: wgpu::Extent3d {
            depth_or_array_layers: 2,
            ..attachment.size
        },
        ..attachment
    };
    assert_eq!(layered.with_transient_attachment(true), layered);
}

#[cfg(all(debug_assertions, panic = "unwind", not(target_family = "wasm")))]
fn attachment_view(
    device: &wgpu::Device,
    format: TextureFormat,
    sample_count: u32,
    transient: bool,
) -> wgpu::TextureView {
    let desc = PooledTextureDescriptor {
        format,
        sample_count,
        usage: TextureUsages::RENDER_ATTACHMENT,
        ..target()
    }
    .with_transient_attachment(transient);
    device
        .create_texture(&desc.allocation_descriptor("nara_test_transient_attachment"))
        .create_view(&wgpu::TextureViewDescriptor {
            label: Some("nara_test_transient_view"),
            ..Default::default()
        })
}

#[cfg(all(debug_assertions, panic = "unwind", not(target_family = "wasm")))]
#[test]
fn noop_transient_attachments_reject_invalid_ops_before_encoding() {
    use crate::gpu::{color_attachment, depth_attachment};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use wgpu::{
        LoadOp::{Clear, Load},
        StoreOp::{Discard, Store},
    };
    let (device, _) = wgpu::Device::noop(&Default::default());
    let color = attachment_view(&device, TextureFormat::Rgba8Unorm, 4, true);
    let resolved = attachment_view(&device, TextureFormat::Rgba8Unorm, 1, false);
    let invalid_target = attachment_view(&device, TextureFormat::Rgba8Unorm, 1, true);
    let clear = Clear(wgpu::Color::BLACK);
    let resolve = Some((&resolved, Discard));
    color_attachment(&color, clear, resolve).unwrap();
    color_attachment(&resolved, Load, None).unwrap();
    for (load, target) in [
        (Load, resolve),
        (clear, Some((&resolved, Store))),
        (clear, None),
        (clear, Some((&invalid_target, Discard))),
    ] {
        assert!(catch_unwind(AssertUnwindSafe(|| color_attachment(&color, load, target))).is_err());
    }
    let depth = attachment_view(&device, TextureFormat::Depth32Float, 1, true);
    let clear = Some(Clear(0.0));
    depth_attachment(&depth, clear, Discard);
    for (load, store) in [(None, Discard), (Some(Load), Discard), (clear, Store)] {
        assert!(catch_unwind(AssertUnwindSafe(|| depth_attachment(&depth, load, store))).is_err());
    }
}

#[cfg(all(debug_assertions, panic = "unwind", not(target_family = "wasm")))]
#[test]
fn noop_pass_encoder_guards_raw_color_depth_and_stencil_descriptors() {
    use crate::gpu::PassEncoder;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use wgpu::{
        LoadOp::{Clear, Load},
        Operations,
        StoreOp::{Discard, Store},
    };
    let (device, _queue) = wgpu::Device::noop(&Default::default());
    let color = attachment_view(&device, TextureFormat::Rgba8Unorm, 1, true);
    let ordinary = attachment_view(&device, TextureFormat::Rgba8Unorm, 4, false);
    let combined = attachment_view(&device, TextureFormat::Depth24PlusStencil8, 1, true);
    let stencil = attachment_view(&device, TextureFormat::Stencil8, 1, true);
    let rejected = |colors: &[_], depth_stencil_attachment| {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("nara_test_transient_encoder"),
        });
        catch_unwind(AssertUnwindSafe(|| {
            drop(PassEncoder::begin_render_pass(
                &mut encoder,
                &wgpu::RenderPassDescriptor {
                    label: Some("nara_test_transient_pass"),
                    color_attachments: colors,
                    depth_stencil_attachment,
                    ..Default::default()
                },
            ));
        }))
        .is_err()
    };
    for (view, resolve_target, load, store) in [
        (&color, None, Load, Discard),
        (&color, None, Clear(wgpu::Color::BLACK), Store),
        (&ordinary, Some(&color), Clear(wgpu::Color::BLACK), Store),
    ] {
        let raw = wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target,
            ops: Operations { load, store },
        };
        assert!(rejected(&[None, Some(raw)], None));
    }
    let check = |view, depth_ops, stencil_ops| {
        rejected(
            &[],
            Some(wgpu::RenderPassDepthStencilAttachment {
                view,
                depth_ops,
                stencil_ops,
            }),
        )
    };
    let depth_clear = Some(Operations {
        load: Clear(0.0),
        store: Discard,
    });
    let stencil_clear = Some(Operations {
        load: Clear(0),
        store: Discard,
    });
    assert!(!check(&combined, depth_clear, stencil_clear));
    assert!(!check(&stencil, None, stencil_clear));
    assert!(check(&combined, None, stencil_clear));
    for ops in [
        None,
        Some(Operations {
            load: Load,
            store: Discard,
        }),
        Some(Operations {
            load: Clear(0),
            store: Store,
        }),
    ] {
        assert!(check(&combined, depth_clear, ops));
        assert!(check(&stencil, None, ops));
    }
}

#[test]
fn transient_allocation_is_free_only_on_memory_saving_adapters() {
    let mut descriptor = wgpu::TextureDescriptor {
        label: None,
        size: target().size,
        mip_level_count: 1,
        sample_count: 4,
        dimension: TextureDimension::D2,
        format: TextureFormat::Rgba16Float,
        usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TRANSIENT_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    };
    assert_eq!(estimated_allocation_bytes(&descriptor, true), 0);
    assert_eq!(
        estimated_allocation_bytes(&descriptor, false),
        8 * 8 * 8 * 4
    );
    descriptor.usage = TextureUsages::RENDER_ATTACHMENT;
    assert_eq!(estimated_allocation_bytes(&descriptor, true), 8 * 8 * 8 * 4);
}
