use super::*;

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn webgpu_frame_texture_pool_holds_two_frames_until_leases_return() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
        }),
        None,
    )
    .unwrap();
    let cache = frame_texture_cache(wgpu::Backend::BrowserWebGpu);
    let descriptor = PooledTextureDescriptor::target(
        Extent2d::new(4, 4).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let mut work = WgpuNativeWorkStats::default();
    let mut acquire_frame = || {
        cache.check_available(TextureCache::MAX_ACTIVE).unwrap();
        (0..TextureCache::MAX_ACTIVE)
            .map(|_| cache.acquire(&gpu, descriptor, &mut work).unwrap())
            .collect::<Vec<_>>()
    };

    let first = acquire_frame();
    let second = acquire_frame();
    assert!(matches!(
        cache.check_available(1),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert_ne!(first[0].target().view, second[0].target().view);
    let created = cache.stats().created;
    assert_eq!(created, (2 * TextureCache::MAX_ACTIVE) as u64);

    drop((first, second));
    assert_eq!(cache.stats().idle, 2 * TextureCache::MAX_ACTIVE);
    let frames = (acquire_frame(), acquire_frame());
    assert_eq!(cache.stats().created, created);
    assert_eq!(cache.stats().idle, 0);
    drop(frames);
}
