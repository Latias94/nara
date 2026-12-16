use super::*;
use nara_asset::model::MeshAttributes;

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
    let replacement = pending(&first);
    fresh.pending.insert(key, replacement.clone());
    assert!(!fresh.remove_pending(key, &stale));
    assert!(fresh.publish(key, &replacement, &Arc::new(MeshBvh::new(&first))));
    let one_tree = fresh.trees.resident;
    let another = pending(&second);
    fresh.pending.insert(other, another.clone());
    assert!(fresh.publish(other, &another, &Arc::new(MeshBvh::new(&second))));
    assert!(!fresh.publish(key, &stale, &stale_tree));
    assert_eq!(fresh.builds, 2);
    fresh.trees.set_budget(one_tree);
    assert!(fresh.trees.peek(key).is_none());
    assert!(fresh.trees.peek(other).is_some());
}

#[test]
fn admission_charges_both_tree_and_geometry_control_blocks() {
    let mesh = mesh();
    let key = mesh.geometry_identity().as_ptr() as usize;
    let tree = Arc::new(MeshBvh::new(&mesh));
    let mut record = ByteLru::new(usize::MAX);
    record.insert(
        key,
        Resident {
            owner: mesh.geometry_identity(),
            tree: tree.clone(),
        },
        0,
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
        assert_eq!(local.publish(key, &build, &tree), budget == total);
        assert_eq!(
            local.trees.resident,
            if budget == total { total } else { 0 }
        );
    }
}
