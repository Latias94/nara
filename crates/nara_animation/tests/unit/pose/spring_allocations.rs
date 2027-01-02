use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    time::Duration,
};

use nara_ecs::{IntoSystem, bevy_ecs::system::System as _};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use super::*;
use crate::pose::{capture_references, restore_procedural_pose};

thread_local! {
    static BYTES: Cell<Option<usize>> = const { Cell::new(None) };
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

// SAFETY: Allocation requests and their matching deallocations are forwarded to System.
#[expect(unsafe_code, reason = "test-only GlobalAlloc forwarding to System")]
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| {
            if let Some(counted) = count.get() {
                count.set(Some(counted.saturating_add(1)));
            }
        });
        let _ = BYTES.try_with(|bytes| {
            if let Some(n) = bytes.get() {
                bytes.set(Some(n.saturating_add(layout.size())));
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
    register_spatial(&mut world);
    world.init_resource::<PoseState>();
    world.insert_resource(VirtualTime {
        delta: Duration::from_millis(16),
        ..Default::default()
    });
    let root = world.spawn(Transform::IDENTITY).id();
    let tip = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(root)))
        .id();
    world.spawn((
        SpringCollider3d::Sphere {
            offset: Vec3::ZERO,
            radius: 0.4,
        },
        Transform::from_translation(Vec3::X),
    ));
    world.spawn(WorldWind3d::default());
    for strength in [1.0, 2.0] {
        world.spawn(LocalWindVolume3d::new(
            LocalWindKind::DirectionalGust {
                direction: Vec3::Z,
                strength,
            },
            Vec3::ZERO,
            2.0,
        ));
    }
    let actor = world.spawn_empty().id();
    world.spawn((
        ChildOf(actor),
        SpringBone3d {
            wind_sensitivity: 1.0,
            ..SpringBone3d::new([root, tip])
        },
    ));
    let mut bank = TimeScaleBank::default();
    bank.request(crate::HitStopRequest {
        channel: TimeScaleChannel::Actor,
        entity: Some(actor),
        scale: 0.75,
        duration_secs: 1.0,
        priority: 1,
    });
    world.insert_resource(bank);
    let mut system = IntoSystem::<(), (), _>::into_system(solve);
    system.initialize(&mut world);
    for _ in 0..8 {
        restore_procedural_pose(&mut world);
        capture_references(&mut world);
        world.run_system_cached(propagate_spatial).unwrap();
        system
            .run_without_applying_deferred((), &mut world)
            .unwrap();
    }
    assert_ne!(
        world.get::<Transform>(root).unwrap().rotation,
        Quat::IDENTITY
    );
    for _ in 0..16 {
        restore_procedural_pose(&mut world);
        capture_references(&mut world);
        world.run_system_cached(propagate_spatial).unwrap();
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
    register_spatial(&mut world);
    let host = world
        .spawn(Transform {
            scale: Vec3::new(12., 1., 0.5),
            ..Transform::IDENTITY
        })
        .id();
    let root = world.spawn((Transform::IDENTITY, ChildOf(host))).id();
    let tip = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(root)))
        .id();
    // The nearby capsule belongs to another character. Neither distant character
    // should reach the narrow phase even when the animated root is stretched.
    for x in [12., 500., -900.] {
        let other = world.spawn(Transform::from_xyz(x, 0., 0.)).id();
        world.spawn((
            ChildOf(other),
            SpringCollider3d::Capsule {
                start: Vec3::ZERO,
                end: Vec3::Y,
                radius: 0.3,
            },
        ));
    }
    world.run_system_cached(propagate_spatial).unwrap();
    let mut path = Vec::new();
    let mut colliders: Vec<_> = world
        .query::<(Entity, &SpringCollider3d, &GlobalTransform)>()
        .iter(&world)
        .map(|(id, shape, global)| {
            let origin = socket::precise_point(&world, id, Vec3::ZERO, &mut path).unwrap();
            let collider = ColliderWorld::from_world(origin, *shape, global).unwrap();
            (id, collider)
        })
        .collect();
    colliders.sort_unstable_by_key(|c| c.0);
    let collider_index: EntityHashMap<usize> = colliders
        .iter()
        .enumerate()
        .map(|(i, &(e, _))| (e, i))
        .collect();
    let frame = Frame {
        dt: 1. / 60.,
        time: 0.,
        wind: None,
        volumes: &[],
        colliders: &colliders,
        collider_index: &collider_index,
    };
    let mut spring = SpringBone3d::new([root, tip]);
    let mut work = ChainWork::default();
    simulate(
        &world,
        host,
        &spring,
        frame,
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

pub(in crate::pose) fn allocated_bytes(f: impl FnOnce()) -> usize {
    BYTES.with(|bytes| {
        bytes.set(Some(0));
        f();
        bytes.take().unwrap()
    })
}

#[test]
fn gershgorin_bounds_and_contacts_match_for_automatic_and_explicit_colliders() {
    use afterpose::{BoneId, spring_bone::SpringColliderConfig};
    use std::f32::consts::FRAC_PI_4;
    let mut world = World::new();
    register_spatial(&mut world);
    let root = world.spawn(Transform::IDENTITY).id();
    let tip = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(root)))
        .id();
    let id = world.spawn_empty().id();
    let mut shear = Affine3A::IDENTITY;
    shear.matrix3.y_axis.x = 1.2;
    let counterexample = Affine3A::from_scale(Vec3::new(1.6, 2., 1.))
        * Affine3A::from_quat(Quat::from_rotation_x(FRAC_PI_4));
    for linear in [
        counterexample,
        shear,
        Affine3A::from_scale(Vec3::new(-1., 2., 0.8)),
        Affine3A::from_scale(Vec3::new(1e-8, 2., 1.)),
    ] {
        for shape in [
            SpringCollider3d::Sphere {
                offset: Vec3::ZERO,
                radius: 1.,
            },
            SpringCollider3d::Capsule {
                start: Vec3::ZERO,
                end: Vec3::Y,
                radius: 1.,
            },
        ] {
            let global = GlobalTransform::from_affine(linear);
            let expected = SpringColliderConfig {
                bone: BoneId(0),
                shape: shape.to_afterpose_shape(),
            }
            .resolve(linear);
            let radius = match expected.shape {
                ColliderShape::Sphere { radius, .. } | ColliderShape::Capsule { radius, .. } => {
                    radius
                }
                _ => unreachable!(),
            };
            if linear == counterexample {
                assert!((radius - 2.).abs() < 1e-5);
            }
            // A point just inside the conservative radius must survive broadphase.
            let c = ColliderWorld::from_world([0.; 3], shape, &global).unwrap();
            assert!(c.bounds.intersects(collider::Bounds::chain(
                [-f64::from(radius) + 0.001, 0., 0.],
                0.,
                0.
            )));
            let colliders = [(
                id,
                ColliderWorld::from_world([2.8, 0.1, 0.], shape, &global).unwrap(),
            )];
            let collider_index: EntityHashMap<usize> = [(id, 0)].into_iter().collect();
            let frame = Frame {
                dt: 1. / 60.,
                time: 0.,
                wind: None,
                volumes: &[],
                colliders: &colliders,
                collider_index: &collider_index,
            };
            let mut spring = SpringBone3d {
                gravity: Vec3::ZERO,
                ..SpringBone3d::new([root, tip])
            };
            let mut work = ChainWork::default();
            simulate(
                &world,
                root,
                &spring,
                frame,
                &mut History::default(),
                &mut work,
            )
            .unwrap();
            assert_eq!(work.colliders.len(), 1);
            assert_eq!(work.colliders[0].world_transform.matrix3, linear.matrix3);
            let filtered = work.rotations[0];
            assert_ne!(filtered, Quat::IDENTITY);
            let resolved = work.resolved_colliders[0];
            spring.colliders.push(id.into());
            simulate(
                &world,
                root,
                &spring,
                frame,
                &mut History::default(),
                &mut work,
            )
            .unwrap();
            assert_eq!(work.resolved_colliders, [resolved]);
            assert_eq!(filtered, work.rotations[0]);
        }
    }
}
