use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    time::Duration,
};

use nara_ecs::{IntoSystem, bevy_ecs::system::System as _};
use nara_scene::spatial::{propagate_spatial_3d, register_spatial_3d};

use super::*;
use crate::pose::{capture_references, restore_procedural_pose};

thread_local! {
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

// SAFETY: Allocation requests and their matching deallocations are forwarded to System.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| {
            if let Some(counted) = count.get() {
                count.set(Some(counted.saturating_add(1)));
            }
        });
        // SAFETY: The caller supplies a valid allocation layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: The pointer and layout came from System above.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[test]
fn spring_stage_reuses_storage_for_wind_collision_and_pose_writeback() {
    let mut world = World::new();
    register_spatial_3d(&mut world);
    world.init_resource::<PoseState>();
    world.insert_resource(VirtualTime {
        delta: Duration::from_millis(16),
        ..Default::default()
    });
    let root = world.spawn(Transform3d::IDENTITY).id();
    let tip = world
        .spawn((Transform3d::from_translation(Vec3::X), ChildOf(root)))
        .id();
    world.spawn((
        SpringCollider3d::Sphere {
            offset: Vec3::ZERO,
            radius: 0.4,
        },
        Transform3d::from_translation(Vec3::X),
    ));
    world.spawn(WorldWind3d::default());
    world.spawn(SpringBone3d {
        wind_sensitivity: 1.0,
        ..SpringBone3d::new([root, tip])
    });
    let mut system = IntoSystem::<(), (), _>::into_system(solve);
    system.initialize(&mut world);
    for _ in 0..8 {
        restore_procedural_pose(&mut world);
        capture_references(&mut world);
        world.run_system_cached(propagate_spatial_3d).unwrap();
        system
            .run_without_applying_deferred((), &mut world)
            .unwrap();
    }
    assert_ne!(
        world.get::<Transform3d>(root).unwrap().rotation,
        Quat::IDENTITY
    );
    for _ in 0..16 {
        restore_procedural_pose(&mut world);
        capture_references(&mut world);
        world.run_system_cached(propagate_spatial_3d).unwrap();
        ALLOCATIONS.with(|count| {
            count.set(Some(0));
            let result = system.run_without_applying_deferred((), &mut world);
            let observed = count.take();
            result.unwrap();
            assert_eq!(observed, Some(0));
        });
    }
}
#[test]
fn broadphase_keeps_cross_character_contacts_under_nonuniform_scale() {
    let mut world = World::new();
    register_spatial_3d(&mut world);
    let host = world
        .spawn(Transform3d {
            scale: Vec3::new(12., 1., 0.5),
            ..Transform3d::IDENTITY
        })
        .id();
    let root = world.spawn((Transform3d::IDENTITY, ChildOf(host))).id();
    let tip = world
        .spawn((Transform3d::from_translation(Vec3::X), ChildOf(root)))
        .id();
    // The nearby capsule belongs to another character. Neither distant character
    // should reach the narrow phase even when the animated root is stretched.
    for x in [12., 500., -900.] {
        let other = world.spawn(Transform3d::from_xyz(x, 0., 0.)).id();
        world.spawn((
            ChildOf(other),
            SpringCollider3d::Capsule {
                start: Vec3::ZERO,
                end: Vec3::Y,
                radius: 0.3,
            },
        ));
    }
    world.run_system_cached(propagate_spatial_3d).unwrap();
    let sockets = SocketPoses::default();
    let mut path = Vec::new();
    let mut colliders: Vec<_> = world
        .query::<(Entity, &SpringCollider3d, &GlobalTransform3d)>()
        .iter(&world)
        .map(|(id, shape, global)| {
            let origin = sockets
                .precise_point(&world, id, Vec3::ZERO, &mut path)
                .unwrap();
            let collider = Collider::from_world(origin, *shape, global).unwrap();
            (id, collider, Bounds::collider(collider))
        })
        .collect();
    colliders.sort_unstable_by_key(|c| c.0);
    let frame = Frame {
        dt: 1. / 60.,
        time: 0.,
        wind: None,
        colliders: &colliders,
    };
    let mut spring = SpringBone3d::new([root, tip]);
    let mut work = ChainWork::default();
    simulate(
        &world,
        host,
        &spring,
        frame,
        &sockets,
        &mut History::default(),
        &mut work,
    )
    .unwrap();
    assert_eq!(work.colliders.len(), 1);
    let filtered = work.rotations[0];
    assert_ne!(filtered, Quat::IDENTITY);
    spring.colliders = colliders.iter().map(|c| c.0.into()).collect();
    simulate(
        &world,
        host,
        &spring,
        frame,
        &sockets,
        &mut History::default(),
        &mut work,
    )
    .unwrap();
    assert_eq!(work.colliders.len(), 3);
    assert_eq!(
        filtered.to_array().map(f32::to_bits),
        work.rotations[0].to_array().map(f32::to_bits)
    );
}
