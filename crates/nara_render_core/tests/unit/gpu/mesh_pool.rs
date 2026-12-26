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
    let a = allocate_page(&mut pages, capacity, (5, 12), 2)
        .unwrap()
        .unwrap();
    let b = allocate_page(&mut pages, capacity, (5, 12), 2)
        .unwrap()
        .unwrap();
    assert_eq!((a.page_id, b.page_id), (0, 1));
    assert!(
        allocate_page(&mut pages, capacity, (5, 12), 2)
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
    let reused = allocate_page(&mut pages, capacity, (5, 12), 2)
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
