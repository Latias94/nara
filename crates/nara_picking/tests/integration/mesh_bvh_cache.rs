use std::sync::{Arc, Barrier, Mutex, MutexGuard};

use nara_asset::model::{MeshAsset, MeshAttributes};
use nara_core::{Ray3d, Vec3};
use nara_ecs::{Schedule, World, bevy_ecs::system::SystemState};
use nara_picking::{
    Pickable3d, RayPick3d, RayPickQuery3d, clear_mesh_bvh_cache, mesh_bvh_cache_stats,
    prepare_mesh_bvh, set_mesh_bvh_cache_budget_bytes,
};
use nara_render_data_3d::{Mesh3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

// A dedicated binary isolates global cache assertions from other picking tests. Also serialize
// these cases when libtest runs them in one process instead of nextest's separate processes.
fn reset() -> MutexGuard<'static, ()> {
    static GUARD: Mutex<()> = Mutex::new(());
    let guard = GUARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    clear_mesh_bvh_cache();
    set_mesh_bvh_cache_budget_bytes(64 * 1024 * 1024);
    guard
}

fn grid(side: u32) -> Arc<MeshAsset> {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for y in 0..=side {
        for x in 0..=side {
            let a = vertices.len() as u32;
            let b = a + side + 1;
            vertices.push(Vec3::new(x as f32, y as f32, 1.0));
            if x < side && y < side {
                indices.extend([a, a + 1, b, b, a + 1, b + 1]);
            }
        }
    }
    Arc::new(MeshAsset::new(vertices, indices, MeshAttributes::default()).unwrap())
}

fn scene(meshes: &[Arc<MeshAsset>]) -> World {
    let mut world = World::new();
    register_spatial(&mut world);
    for mesh in meshes {
        world.spawn((
            Mesh3d::from_mesh(Arc::clone(mesh)),
            Transform::IDENTITY,
            Pickable3d::Triangles,
        ));
    }
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);
    world
}

fn pick(world: &mut World) {
    let ray = Ray3d::new(Vec3::new(0.25, 0.25, 0.0), Vec3::Z).unwrap();
    let hit = SystemState::<RayPickQuery3d>::new(world)
        .get(world)
        .unwrap()
        .cast(ray, RayPick3d::default())
        .unwrap();
    assert_eq!(hit.distance, 1.0);
    assert_eq!(hit.instance_index, None);
}

#[test]
fn tight_budget_keeps_a_prepared_tree_hot_across_casts() {
    let _guard = reset();
    // 1,058 triangles split into 323 nodes. A 512-node allocation exceeds 28 KiB.
    let mesh = grid(23);
    set_mesh_bvh_cache_budget_bytes(28 * 1024);
    assert!(prepare_mesh_bvh(&mesh));
    let mut world = scene(&[mesh]);
    for _ in 0..3 {
        pick(&mut world);
    }
    let stats = mesh_bvh_cache_stats();
    assert_eq!((stats.entry_count, stats.builds, stats.hits), (1, 1, 3));
    assert_eq!(stats.over_budget_builds, 0);
    assert_eq!(stats.last_over_budget_bytes, None);
}

#[test]
fn oversized_preparation_reports_the_exact_admission_budget() {
    let _guard = reset();
    let mesh = grid(23);
    set_mesh_bvh_cache_budget_bytes(1024);
    assert!(!prepare_mesh_bvh(&mesh));
    let stats = mesh_bvh_cache_stats();
    assert_eq!(
        (stats.over_budget_builds, stats.entry_count, stats.evictions),
        (1, 0, 0)
    );
    let required = stats.last_over_budget_bytes.unwrap();
    assert!(required > stats.budget_bytes);
    set_mesh_bvh_cache_budget_bytes(required);
    assert!(prepare_mesh_bvh(&mesh));
    assert_eq!(mesh_bvh_cache_stats().resident_bytes, required);
}

#[test]
fn zero_budget_builds_once_per_cast_for_overlapping_instances() {
    let _guard = reset();
    set_mesh_bvh_cache_budget_bytes(0);
    let mut world = World::new();
    register_spatial(&mut world);
    let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 128]).unwrap();
    world.spawn((
        MultiMesh3d::from_mesh(grid(8), instances),
        Pickable3d::Triangles,
    ));
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);
    let mut state = SystemState::<RayPickQuery3d>::new(&mut world);
    let picker = state.get(&world).unwrap();
    let options = RayPick3d::default();
    let miss = Ray3d::new(Vec3::NEG_X, Vec3::Z).unwrap();
    assert!(picker.cast(miss, options).is_none());
    assert_eq!(mesh_bvh_cache_stats().builds, 0);
    let ray = Ray3d::new(Vec3::new(0.25, 0.25, 0.0), Vec3::Z).unwrap();
    for _ in 0..2 {
        let before = mesh_bvh_cache_stats();
        let hit = picker.cast(ray, options).unwrap();
        assert_eq!((hit.instance_index, hit.distance), (Some(0), 1.0));
        let after = mesh_bvh_cache_stats();
        assert_eq!(after.builds - before.builds, 1);
        assert_eq!((after.entry_count, after.resident_bytes), (0, 0));
    }
}

#[test]
fn oversized_trees_are_reused_across_interleaved_meshes_only_within_one_cast() {
    let _guard = reset();
    set_mesh_bvh_cache_budget_bytes(1);
    let first = grid(8);
    let clone = Arc::new(first.as_ref().clone());
    let mut world = scene(&[first, grid(8), clone]);
    for _ in 0..2 {
        let before = mesh_bvh_cache_stats();
        pick(&mut world);
        let after = mesh_bvh_cache_stats();
        assert_eq!(after.builds - before.builds, 2);
        assert_eq!((after.resident_bytes, after.entry_count), (0, 0));
    }
}

#[test]
fn overlapping_33_grids_of_2048_triangles_stay_hot() {
    let _guard = reset();
    let meshes: Vec<_> = (0..33).map(|_| grid(32)).collect();
    let mut world = scene(&meshes);
    pick(&mut world);
    let cold = mesh_bvh_cache_stats();
    assert_eq!((cold.misses, cold.builds, cold.entry_count), (33, 33, 33));
    for _ in 0..3 {
        pick(&mut world);
    }
    let warm = mesh_bvh_cache_stats();
    assert_eq!(warm.hits - cold.hits, 99);
    assert_eq!(
        (
            warm.misses - cold.misses,
            warm.builds - cold.builds,
            warm.evictions
        ),
        (0, 0, 0)
    );
    eprintln!("33 grids cold {cold:?}, warm {warm:?}");
}

#[test]
fn worker_prebuild_is_reused_by_first_interactive_pick() {
    let _guard = reset();
    let mesh = grid(32);
    let clone = mesh.as_ref().clone();
    std::thread::spawn(move || assert!(prepare_mesh_bvh(&clone)))
        .join()
        .unwrap();
    let before = mesh_bvh_cache_stats();
    assert_eq!((before.misses, before.builds), (1, 1));
    pick(&mut scene(&[mesh]));
    let after = mesh_bvh_cache_stats();
    assert_eq!(
        (
            after.hits - before.hits,
            after.misses - before.misses,
            after.builds - before.builds
        ),
        (1, 0, 0)
    );
    eprintln!("prebuilt {before:?}, picked {after:?}");
}

#[test]
fn concurrent_prepares_share_one_build() {
    let _guard = reset();
    let mesh = grid(32);
    let barrier = Barrier::new(8);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                barrier.wait();
                assert!(prepare_mesh_bvh(&mesh));
            });
        }
    });
    let stats = mesh_bvh_cache_stats();
    assert_eq!(
        (stats.hits, stats.misses, stats.builds, stats.entry_count),
        (7, 1, 1, 1)
    );
}

#[test]
fn byte_budget_evicts_least_recently_used_and_bypasses_oversized_trees() {
    let _guard = reset();
    set_mesh_bvh_cache_budget_bytes(512 * 1024);
    assert!(!prepare_mesh_bvh(&grid(1)));
    assert_eq!(mesh_bvh_cache_stats().builds, 0);
    let first = grid(32);
    assert!(prepare_mesh_bvh(&first));
    let bytes = mesh_bvh_cache_stats().resident_bytes;
    let capacity = 512 * 1024 / bytes;
    assert!(capacity >= 2);
    let rest: Vec<_> = (0..capacity).map(|_| grid(32)).collect();
    for mesh in &rest[..capacity - 1] {
        assert!(prepare_mesh_bvh(mesh));
    }
    assert!(prepare_mesh_bvh(&first));
    assert!(prepare_mesh_bvh(&rest[capacity - 1]));
    let full = mesh_bvh_cache_stats();
    assert_eq!(
        (full.evictions, full.entry_count, full.resident_bytes),
        (1, capacity, capacity * bytes)
    );
    assert!(full.resident_bytes <= full.budget_bytes);
    assert!(prepare_mesh_bvh(&first));
    assert_eq!(mesh_bvh_cache_stats().hits, full.hits + 1);
    assert!(prepare_mesh_bvh(&rest[0]));
    let replaced = mesh_bvh_cache_stats();
    assert_eq!((replaced.evictions, replaced.misses), (2, full.misses + 1));
    eprintln!("512 KiB first eviction {full:?}, LRU re-request {replaced:?}");
    set_mesh_bvh_cache_budget_bytes(bytes);
    let single = mesh_bvh_cache_stats();
    assert_eq!((single.resident_bytes, single.entry_count), (bytes, 1));
    let large = grid(64);
    assert!(!prepare_mesh_bvh(&large));
    pick(&mut scene(&[large]));
    assert_eq!(mesh_bvh_cache_stats().evictions, single.evictions);
    assert!(prepare_mesh_bvh(&rest[0]));
    assert_eq!(mesh_bvh_cache_stats().hits, single.hits + 1);
    set_mesh_bvh_cache_budget_bytes(0);
    assert_eq!(mesh_bvh_cache_stats().resident_bytes, 0);
    clear_mesh_bvh_cache();
    let empty = mesh_bvh_cache_stats();
    assert_eq!(
        (
            empty.budget_bytes,
            empty.builds,
            empty.evictions,
            empty.hits,
            empty.misses
        ),
        (0, 0, 0, 0, 0)
    );
}

#[test]
fn one_tree_budget_builds_each_interleaved_geometry_once() {
    let _guard = reset();
    set_mesh_bvh_cache_budget_bytes(28 * 1024);
    let (a, b) = (grid(23), grid(23));
    let mut world = scene(&[a.clone(), b.clone(), a, b]);
    pick(&mut world);
    let stats = mesh_bvh_cache_stats();
    assert_eq!(
        (stats.entry_count, stats.builds, stats.evictions),
        (1, 2, 1)
    );
}
