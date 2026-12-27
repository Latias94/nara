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
    let request = || crate::prepare_tests::gpu::shared_gpu(None);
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

#[test]
fn dynamic_cache_prefers_idle_lru_and_preserves_live_entries_at_the_ceiling() {
    let mut cache = CacheEntries::new(2);
    cache.enable_growth(3);
    for k in 0..3 {
        cache.get_or_try_create(k, 1, || Ok(k)).unwrap();
    }
    assert_eq!(cache.resident(&0, 2), Some(0));
    cache.get_or_try_create(3, 2, || Ok(3)).unwrap();
    assert_eq!(cache.get(&1), None);
    assert_eq!(cache.resident(&2, 2), Some(2));
    assert!(matches!(
        cache.get_or_try_create(4, 2, || panic!("ceiling")),
        Err(WgpuRenderError::Capacity(_))
    ));
    for k in [0, 2, 3] {
        assert_eq!(cache.get(&k), Some(&k));
    }
    cache.get_or_try_create(4, 3, || Ok(4)).unwrap();
    assert_eq!(cache.get(&0), None);
}

#[test]
fn dynamic_cache_reranks_idle_entries_after_a_failed_upload() {
    let mut cache = CacheEntries::new(2);
    cache.enable_growth(4);
    for key in 0..2 {
        cache.get_or_try_create(key, 1, || Ok(key)).unwrap();
    }
    assert!(
        cache
            .get_or_try_create(2, 2, || Err(WgpuRenderError::TargetsBusy))
            .is_err()
    );
    assert_eq!(cache.get(&0), Some(&0));
    cache.get_or_try_create(2, 2, || Ok(2)).unwrap();
    assert_eq!(cache.get(&0), None);
    assert_eq!(cache.get(&1), Some(&1));
}

#[test]
fn dynamic_ceiling_can_shrink_below_soft_capacity_and_residency() {
    let mut cache = CacheEntries::new(4);
    for key in 0..3 {
        cache.get_or_try_create(key, 1, || Ok(key)).unwrap();
    }
    cache.enable_growth(1);
    assert_eq!((cache.soft, cache.capacity), (Some(1), 1));
    assert_eq!(cache.resident(&0, 2), Some(0));
    assert!(matches!(
        cache.get_or_try_create(3, 2, || panic!()),
        Err(WgpuRenderError::Capacity(_))
    ));
    cache.retain(|_, frame| frame == 2);
    assert!(matches!(
        cache.get_or_try_create(3, 2, || panic!()),
        Err(WgpuRenderError::Capacity(_))
    ));
    cache.get_or_try_create(3, 3, || Ok(3)).unwrap();
    assert_eq!(cache.entries.len(), 1);
    assert_eq!(cache.get(&0), None);
    cache.enable_growth(0);
    cache.clear();
    assert!(matches!(
        cache.get_or_try_create(1, 4, || panic!()),
        Err(WgpuRenderError::Capacity(_))
    ));
}

#[test]
fn binding_cache_prune_retains_pipelined_frames_in_flight_and_evicts_stale() {
    let mut cache = BindingCache::default();
    let mut creates = 0usize;
    let first = *cache.get_or_create(&"ring-slot-0", 10, || {
        creates += 1;
        100u32
    });
    assert_eq!((first, creates), (100, 1));

    // A 3-4 frame in-flight pipeline (e.g. DX12 AutoVsync) returns slot 0 on frame 13 or 14,
    // after begin_frame() has pruned.
    cache.prune(13);
    cache.prune(14);
    let hit = *cache.get_or_create(&"ring-slot-0", 14, || {
        creates += 1;
        200u32
    });
    assert_eq!((hit, creates), (100, 1));

    // Once unused for 5 frames, the stale binding is released.
    cache.prune(19);
    let recreated = *cache.get_or_create(&"ring-slot-0", 19, || {
        creates += 1;
        300u32
    });
    assert_eq!((recreated, creates), (300, 2));
}
