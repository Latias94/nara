
use super::*;

#[test]
fn eviction_uses_frame_then_sequence_and_both_hit_paths_refresh_it() {
    let mut cache = CacheEntries::new(3);
    for (key, frame) in [('a', 1), ('b', 2), ('c', 2)] {
        cache.get_or_try_create(key, frame, || Ok(key)).unwrap();
    }

    assert_eq!(cache.resident(&'a', 1), Some('a'));
    assert_eq!(cache.get_or_try_create('b', 2, || Ok('!')).unwrap(), 'b');
    cache.get_or_try_create('d', 2, || Ok('d')).unwrap();
    assert_eq!(cache.get(&'a'), None);

    cache.get_or_try_create('e', 2, || Ok('e')).unwrap();
    assert_eq!(cache.get(&'c'), None);
    assert_eq!(cache.resident(&'b', 2), Some('b'));
    cache.get_or_try_create('f', 2, || Ok('f')).unwrap();
    assert_eq!(cache.get(&'d'), None);
    assert_eq!(cache.get(&'b'), Some(&'b'));
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn white_fallback_outlives_asset_eviction_and_checks_the_device_on_hits() {
    let request = || {
        GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap()
    };
    let gpu = request();
    let other = request();
    let [red, green] = [[255, 0, 0, 255], [0, 255, 0, 255]].map(|pixel| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixel.to_vec(),
        )
        .unwrap()
    });

    for capacity in [0, 1] {
        let mut cache = GpuImageCache::new(&gpu, "nara_image_cache_test", capacity);
        let mut work = WgpuNativeWorkStats::default();
        let white = cache.white_view(&gpu, &mut work, 1).unwrap();
        cache.view(&gpu, &mut work, &red, 1).unwrap();
        let asset = cache.view(&gpu, &mut work, &green, 1).unwrap();
        assert_eq!(cache.resident_view(Some(red.content_hash())), None);
        assert_eq!(
            cache.resident_view(Some(green.content_hash())),
            (capacity == 1).then_some(&asset),
        );
        let uploaded = work;
        assert!(matches!(
            cache.view(&other, &mut work, &green, 2),
            Err(WgpuRenderError::Validation(_))
        ));
        assert!(matches!(
            cache.white_view(&other, &mut work, 2),
            Err(WgpuRenderError::Validation(_))
        ));
        cache.retain(|_, _| false);
        assert_eq!(cache.resident_view(Some(green.content_hash())), None);
        assert_eq!(cache.resident_view(None), Some(&white));
        assert_eq!(cache.white_view(&gpu, &mut work, 100).unwrap(), white);
        assert_eq!(work, uploaded);

        cache.view(&gpu, &mut work, &green, 100).unwrap();
        cache.clear();
        assert_eq!(cache.resident_view(Some(green.content_hash())), None);
        assert_eq!(cache.resident_view(None), None);
        assert_ne!(cache.white_view(&gpu, &mut work, 101).unwrap(), white);
    }
}
