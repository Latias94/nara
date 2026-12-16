use super::*;
use crate::Extent2d;

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn frame_texture_pool_scales_across_pipelined_frames_and_evicts_stale_idle_textures() {
    let gpu = crate::prepare_tests::gpu::shared_gpu(Some(wgpu::Backends::VULKAN));
    let descriptor = PooledTextureDescriptor::target(
        Extent2d::new(4, 4).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let mut work = WgpuNativeWorkStats::default();
    for backend in [wgpu::Backend::Vulkan, wgpu::Backend::BrowserWebGpu] {
        let cache = frame_texture_cache(backend);
        const HEAVY_FRAME_LEASES: usize = 96;
        let mut acquire_frame = || {
            cache.check_available(HEAVY_FRAME_LEASES).unwrap();
            (0..HEAVY_FRAME_LEASES)
                .map(|_| cache.acquire(&gpu, descriptor, &mut work).unwrap())
                .collect::<Vec<_>>()
        };

        // Two heavy 96-texture 3D frames in flight (192 active > legacy 64/128 caps) succeed
        // without artificial count backpressure on both native Vulkan and BrowserWebGpu.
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
}
