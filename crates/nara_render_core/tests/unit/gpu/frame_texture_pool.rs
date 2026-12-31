use super::*;
use crate::Extent2d;

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn frame_texture_pool_scales_across_pipelined_frames_and_evicts_stale_idle_textures() {
    let gpu = crate::prepare_tests::gpu::shared_gpu(Some(if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    }));
    let descriptor = PooledTextureDescriptor::target(
        Extent2d::new(4, 4).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let mut work = WgpuNativeWorkStats::default();
    let cache = GpuFrameResources::new(&gpu).textures;
    const HEAVY_FRAME_LEASES: usize = 96;
    let mut acquire_frame = || {
        cache.check_available(HEAVY_FRAME_LEASES).unwrap();
        (0..HEAVY_FRAME_LEASES)
            .map(|_| cache.acquire(&gpu, descriptor, &mut work).unwrap())
            .collect::<Vec<_>>()
    };

    // Two heavy 96-texture 3D frames in flight (192 active > legacy 64/128 caps) succeed
    // without artificial count backpressure in the renderer's transient pool.
    let first = acquire_frame();
    let second = acquire_frame();
    assert_ne!(first[0].target().view, second[0].target().view);
    let created = cache.stats().created;
    assert_eq!(created, (2 * HEAVY_FRAME_LEASES) as u64);

    drop((first, second));
    assert_eq!(cache.stats().idle, 2 * HEAVY_FRAME_LEASES);
    let frames = (acquire_frame(), acquire_frame());
    assert_eq!(cache.stats().created, created);
    assert_eq!(cache.stats().idle, 0);
    drop(frames);

    // Idle textures survive throttled-pass intervals (<64 frames) and retire cleanly once stale.
    for _ in 0..63 {
        cache.advance_frame();
    }
    assert_eq!(cache.stats().idle, 2 * HEAVY_FRAME_LEASES);
    cache.advance_frame();
    assert_eq!(cache.stats().idle, 0);
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn idle_texture_budget_shares_unused_history_headroom_with_transients() {
    let gpu = crate::prepare_tests::gpu::shared_gpu(Some(if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    }));
    let descriptor = PooledTextureDescriptor::target(
        Extent2d::new(64, 64).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let tile_bytes = descriptor.backing_bytes(gpu.memoryless_attachments());
    let budget_bytes = tile_bytes * 4;
    let mut resources = GpuFrameResources::new(&gpu);
    let mut budget =
        RenderMemoryBudget::for_preset(nara_render_settings::RenderBudgetPreset::BalancedUma);
    budget.idle_texture_budget_bytes = budget_bytes;
    resources.apply_budget(budget, 0);

    // With no idle history textures, transient targets may reuse the full idle ceiling
    // instead of losing 25% to an empty persistent-history queue.
    let mut work = WgpuNativeWorkStats::default();
    let leases: Vec<_> = (0..4)
        .map(|_| {
            resources
                .textures
                .acquire(&gpu, descriptor, &mut work)
                .unwrap()
        })
        .collect();
    drop(leases);
    assert_eq!(resources.textures.estimated_idle_bytes(), budget_bytes);
    assert_eq!(resources.texture_residency().0, budget_bytes);

    // Once a retired history texture enters the idle history pool (capped at 25%),
    // resyncing keeps combined idle bytes within the configured ceiling.
    let history = resources
        .persistent_textures
        .acquire(&gpu, descriptor, &mut work)
        .unwrap();
    drop(history);
    resources.apply_budget(budget, 0);
    assert_eq!(
        resources.persistent_textures.estimated_idle_bytes(),
        tile_bytes
    );
    assert!(resources.texture_residency().0 <= budget_bytes);
}
