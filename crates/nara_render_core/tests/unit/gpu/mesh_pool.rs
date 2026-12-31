use super::*;

#[test]
fn pool_coalesces_both_sides_of_a_freed_span() {
    let mut spans = FreeList::new(12);
    let a = spans.take(0, 4);
    let b = spans.take(0, 4);
    spans.free(a..a + 4);
    spans.free(b..b + 4);
    assert_eq!(spans.0.len(), 1);
    assert_eq!(spans.0[0], 0..12);
}

#[test]
fn a_full_index_arena_never_reserves_vertices() {
    let mut page = Page::new(PageCapacity {
        vertices: 12,
        indices: 6,
    });
    let a = page.allocate(0, 4, 6).unwrap();
    assert_eq!(page.allocate(0, 2, 3), None);
    page.free(a);
    let b = page.allocate(0, 12, 6).unwrap();
    assert_eq!((b.base_vertex, b.first_index), (0, 0));
}

#[test]
fn a_full_page_spills_and_eviction_recovers_the_original_offsets() {
    let capacity = PageCapacity {
        vertices: 8,
        indices: 24,
    };
    let mut pages = Vec::new();
    let a = allocate_page(&mut pages, capacity, (5, 12), 2, u64::MAX)
        .unwrap()
        .unwrap();
    let b = allocate_page(&mut pages, capacity, (5, 12), 2, u64::MAX)
        .unwrap()
        .unwrap();
    assert_eq!((a.page_id, b.page_id), (0, 1));
    assert!(
        allocate_page(&mut pages, capacity, (5, 12), 2, u64::MAX)
            .unwrap()
            .is_none()
    );
    assert_eq!(pages.len(), 2);
    assert!(
        pages
            .iter()
            .flatten()
            .all(|p| p.buffers.is_none() && p.live == 1)
    );
    let first = pages[0].as_mut().unwrap();
    first.free(a);
    assert_eq!(first.live, 0);
    let reused = allocate_page(&mut pages, capacity, (5, 12), 2, u64::MAX)
        .unwrap()
        .unwrap();
    assert_eq!(reused, a);
    assert_eq!(pages.len(), 2);
}

#[test]
fn the_geometry_pool_honors_both_page_and_byte_budgets() {
    let capacity = PageCapacity::new(&wgpu::Limits::default());
    let bytes = capacity.bytes();
    assert_eq!(capacity.page_budget(10, bytes - 1), 0);
    assert_eq!(capacity.page_budget(10, bytes * 2), 2);
    assert_eq!(capacity.page_budget(1, bytes * 2), 1);
    assert_eq!(capacity.page_budget(DEFAULT_MAX_PAGES, u64::MAX), 64);
    assert_eq!(
        capacity.page_budget(DEFAULT_MAX_PAGES, DEFAULT_MAX_BYTES),
        42
    );
    let tiny = PageCapacity::new(&wgpu::Limits {
        max_buffer_size: 0,
        ..Default::default()
    });
    assert_eq!(tiny.page_budget(DEFAULT_MAX_PAGES, u64::MAX), 0);

    // Desktop budgets > 384 MiB scale above the 64-page default, while Wasm budgets clamp down.
    let mut pool = MeshPool::default();
    pool.set_budget(capacity, Some(512 * 1024 * 1024));
    assert_eq!(pool.page_limit, Some((512 * 1024 * 1024 / bytes) as usize));
    pool.set_budget(capacity, Some(128 * 1024 * 1024));
    assert_eq!(pool.page_limit, Some((128 * 1024 * 1024 / bytes) as usize));
    pool.set_budget(capacity, Some(64 * 1024 * 1024));
    assert_eq!(pool.page_limit, Some((64 * 1024 * 1024 / bytes) as usize));
}

#[test]
fn tier_pages_obey_geometry_buffer_limits() {
    let limits = wgpu::Limits {
        max_storage_buffer_binding_size: 1024,
        ..Default::default()
    };
    let check = |limits: &wgpu::Limits, tier, vertex_bytes: u64, index_bytes: u64| {
        let cap = PageCapacity::for_tier(limits, tier);
        assert_eq!(u64::from(cap.vertices), vertex_bytes / VERTEX_STRIDE);
        assert_eq!(u64::from(cap.indices), index_bytes / INDEX_STRIDE);
    };
    for tier in [
        PlatformTier::WasmStandard,
        PlatformTier::WasmConstrained,
        PlatformTier::MinimalTest,
    ] {
        check(&limits, tier, 4 << 20, 2 << 20);
    }
    check(&limits, PlatformTier::Desktop, 32 << 20, 16 << 20);
    check(
        &wgpu::Limits {
            max_buffer_size: 8 << 20,
            ..limits
        },
        PlatformTier::Desktop,
        8 << 20,
        8 << 20,
    );
}

#[test]
fn reservations_identify_shared_pages_and_honor_small_desktop_budgets() {
    use nara_core::Vec3;
    let triangle = || {
        MeshKey(Arc::new(
            MeshAsset::new(
                vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                vec![0, 1, 2],
                Default::default(),
            )
            .unwrap(),
        ))
    };
    let mut pool = MeshPool::default();
    let small = PageCapacity {
        vertices: 6,
        indices: 6,
    };
    let keys = [triangle(), triangle(), triangle()];
    for (key, page) in keys.iter().zip([0, 0, 1]) {
        assert!(pool.admit(key, small, 1).unwrap());
        assert_eq!(pool.resident_page_id(key), Some(page));
    }
    let desktop = PageCapacity::for_tier(&wgpu::Limits::default(), PlatformTier::Desktop);
    for bytes in [12 << 20, 1 << 20, DEFAULT_MAX_BYTES] {
        pool.set_budget(desktop, Some(bytes));
        assert_eq!(
            pool.resident_page_id(&keys[0]).is_some(),
            bytes == DEFAULT_MAX_BYTES
        );
        assert!(pool.admit(&keys[0], desktop, 2).unwrap());
        let reserved: u64 = pool
            .pages
            .iter()
            .flatten()
            .map(|page| page.capacity.bytes())
            .sum();
        assert!(reserved > 0 && reserved <= bytes);
    }
    pool.set_budget(desktop, Some(0));
    assert!(!pool.admit(&keys[0], desktop, 3).unwrap());
}

#[test]
fn desktop_slabs_grow_geometrically_and_respect_remaining_bytes() {
    let cap = PageCapacity::for_tier(&wgpu::Limits::default(), PlatformTier::Desktop);
    let mut pages = Vec::new();
    let mut counts = (3, 3);
    for (i, mib) in [6, 12, 24, 48, 10].into_iter().enumerate() {
        let a = allocate_page(&mut pages, cap, counts, 8, 100 << 20)
            .unwrap()
            .unwrap();
        assert_eq!(a.page_id, i);
        let page = pages[i].as_mut().unwrap();
        assert!(page.capacity.bytes().abs_diff(mib << 20) < 5 * VERTEX_STRIDE);
        let remaining = page.capacity.indices - a.index_count;
        page.allocate(i, 1, remaining).unwrap();
        counts = (1, 3);
    }
    assert!(
        allocate_page(&mut pages, cap, (100, 3), 8, 100 << 20)
            .unwrap()
            .is_none()
    );
    let large = PageCapacity {
        vertices: cap.vertices,
        indices: 3,
    };
    assert_eq!(cap.slab(0, large, 48 << 20), Some(cap));
    assert_eq!(cap.slab(0, large, large.bytes()), Some(large));
    assert_eq!(cap.slab(0, large, large.bytes() - 1), None);
}
