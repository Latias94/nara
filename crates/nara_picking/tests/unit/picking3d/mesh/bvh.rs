use super::*;
use nara_asset::model::MeshAttributes;

static GLOBAL_CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

fn mesh() -> MeshAsset {
    MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        [0, 1, 2].repeat(64),
        MeshAttributes::default(),
    )
    .unwrap()
}

#[test]
fn built_tree_retains_only_the_published_arrays() {
    let tree = MeshBvh::new(&mesh());
    assert_eq!(tree.nodes.capacity(), tree.nodes.len());
    assert_eq!(tree.triangles.capacity(), tree.triangles.len());
}

#[test]
fn panicking_initializer_removes_pending_entry_and_allows_retry() {
    let _serial = GLOBAL_CACHE_TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mesh = mesh();
    let key = mesh.geometry_identity().as_ptr() as usize;
    let failed = std::panic::catch_unwind(|| {
        acquire(mesh.geometry_identity(), || {
            panic!("injected BVH build failure")
        });
    });
    assert!(failed.is_err());
    assert!(!cache().pending.contains_key(&key));
    assert!(cache().trees.peek(key).is_none());
    assert!(prepare_mesh_bvh(&mesh));
    assert!(cache().trees.peek(key).is_some());
    assert!(!cache().pending.contains_key(&key));
}

fn pending(mesh: &MeshAsset) -> Arc<Build> {
    Arc::new(Build {
        owner: mesh.geometry_identity(),
        tree: OnceLock::new(),
    })
}

#[test]
fn stale_completion_cannot_remove_a_replacement_or_refresh_its_recency() {
    let first = mesh();
    let second = mesh();
    let key = first.geometry_identity().as_ptr() as usize;
    let other = second.geometry_identity().as_ptr() as usize;
    let stale = pending(&first);
    let stale_tree = Arc::new(MeshBvh::new(&first));
    // Simulate the fresh cache after a clear without resetting other tests' global state.
    let mut fresh = BvhCache::new(usize::MAX);
    let mut evicted = Vec::new();
    let replacement = pending(&first);
    fresh.pending.insert(key, replacement.clone());
    assert!(!fresh.remove_pending(key, &stale));
    assert!(fresh.publish(
        key,
        &replacement,
        &Arc::new(MeshBvh::new(&first)),
        &mut evicted
    ));
    let one_tree = fresh.trees.resident;
    let another = pending(&second);
    fresh.pending.insert(other, another.clone());
    assert!(fresh.publish(
        other,
        &another,
        &Arc::new(MeshBvh::new(&second)),
        &mut evicted
    ));
    assert!(!fresh.publish(key, &stale, &stale_tree, &mut evicted));
    assert_eq!(fresh.builds, 2);
    fresh.trees.set_budget(one_tree, &mut evicted);
    assert!(fresh.trees.peek(key).is_none());
    assert!(fresh.trees.peek(other).is_some());
}

#[test]
fn admission_charges_both_tree_and_geometry_control_blocks() {
    let mesh = mesh();
    let key = mesh.geometry_identity().as_ptr() as usize;
    let tree = Arc::new(MeshBvh::new(&mesh));
    let mut record = ByteLru::new(usize::MAX);
    let mut evicted = Vec::new();
    record.insert(
        key,
        Resident {
            owner: mesh.geometry_identity(),
            tree: tree.clone(),
        },
        0,
        &mut evicted,
    );
    let total = record.resident
        + size_of::<MeshBvh>()
        + 4 * size_of::<usize>()
        + tree.nodes.capacity() * size_of::<Node>()
        + tree.triangles.capacity() * size_of::<Triangle>();
    for budget in [total - 1, total] {
        let mut local = BvhCache::new(budget);
        let build = pending(&mesh);
        local.pending.insert(key, build.clone());
        assert_eq!(
            local.publish(key, &build, &tree, &mut evicted),
            budget == total
        );
        assert_eq!(
            local.trees.resident,
            if budget == total { total } else { 0 }
        );
    }
}

#[test]
fn global_bvh_cache_drops_trees_outside_lock_on_eviction_budget_zero_and_clear() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ProbeGuard;
    impl Drop for ProbeGuard {
        fn drop(&mut self) {
            let _ = BVH_DROP_PROBE.try_with(|slot| {
                *slot.borrow_mut() = None;
            });
            set_mesh_bvh_cache_budget_bytes(64 * 1024 * 1024);
            clear_mesh_bvh_cache();
        }
    }

    let _serial = GLOBAL_CACHE_TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    clear_mesh_bvh_cache();
    set_mesh_bvh_cache_budget_bytes(64 * 1024 * 1024);
    let drops = Arc::new(AtomicUsize::new(0));
    let drops_probe = Arc::clone(&drops);
    BVH_DROP_PROBE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            assert!(
                CACHE.try_lock().is_ok(),
                "MeshBvh dropped while global BVH cache mutex was held"
            );
            drops_probe.fetch_add(1, Ordering::Relaxed);
        }));
    });
    let _guard = ProbeGuard;

    let first = mesh();
    let second = mesh();
    assert!(prepare_mesh_bvh(&first));
    let single_bytes = mesh_bvh_cache_stats().resident_bytes;
    set_mesh_bvh_cache_budget_bytes(single_bytes);
    assert_eq!(drops.load(Ordering::Relaxed), 0);

    // Insert eviction path.
    assert!(prepare_mesh_bvh(&second));
    assert_eq!(drops.load(Ordering::Relaxed), 1);

    // set_budget(0) path.
    set_mesh_bvh_cache_budget_bytes(0);
    assert_eq!(drops.load(Ordering::Relaxed), 2);

    // clear_mesh_bvh_cache path.
    set_mesh_bvh_cache_budget_bytes(64 * 1024 * 1024);
    assert!(prepare_mesh_bvh(&first));
    assert!(prepare_mesh_bvh(&second));
    clear_mesh_bvh_cache();
    assert_eq!(drops.load(Ordering::Relaxed), 4);
}

#[test]
fn query_bvhs_keeps_first_eight_meshes_inline_and_caps_pinned_entries() {
    let _serial = GLOBAL_CACHE_TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let meshes: Vec<_> = (0..66).map(|_| mesh()).collect();
    let mut query = QueryBvhs::default();
    let mut visited = 0usize;
    for m in &meshes[..8] {
        query.visit(m, [0.25, 0.25, -1.0], [0.0, 0.0, 1.0], 10.0, |_, _, _| {
            visited += 1;
        });
    }
    assert_eq!(query.inline_len, 8);
    assert!(query.overflow.is_none());
    assert!(visited > 0);

    // Re-visiting an inline mesh must reuse the inline slot with no overflow allocation.
    query.visit(
        &meshes[3],
        [0.25, 0.25, -1.0],
        [0.0, 0.0, 1.0],
        10.0,
        |_, _, _| {},
    );
    assert_eq!(query.inline_len, 8);
    assert!(query.overflow.is_none());

    // Distinct meshes 9..=64 spill into overflow; 65+ fall back to linear traversal.
    for m in &meshes[8..64] {
        query.visit(m, [0.25, 0.25, -1.0], [0.0, 0.0, 1.0], 10.0, |_, _, _| {});
    }
    assert_eq!(query.len(), 64);
    assert_eq!(query.overflow.as_ref().map(HashMap::len), Some(56));

    let mut fallback_tris = 0usize;
    query.visit(
        &meshes[64],
        [0.25, 0.25, -1.0],
        [0.0, 0.0, 1.0],
        10.0,
        |_, _, _| {
            fallback_tris += 1;
        },
    );
    assert_eq!(fallback_tris, 64);
    assert_eq!(query.len(), 64);
}
