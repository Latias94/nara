use std::time::Duration;

use nara_ecs::{IntoSystem, bevy_ecs::system::System as _};
use nara_scene::spatial::{propagate_spatial, register_spatial};

use super::*;
use crate::pose::{capture_references, restore_procedural_pose};

#[test]
fn p1_5_narrow_feasible_cone_interior_converges_and_is_not_overwritten_by_rim() {
    let n = Vec3::new(1.0, 1.0, 0.0).normalize();
    let external = [ExternalSpringCollider {
        shape: ColliderShape::HalfSpacePlane {
            offset: n * 0.9,
            normal: n,
        },
        world_transform: Affine3A::IDENTITY,
    }];
    let mut resolved = Vec::new();
    resolve_external_colliders(&external, &mut resolved);

    let dir = enforce_cone_and_contact(
        Vec3::X,
        Vec3::X,
        FRAC_PI_2,
        Affine3A::IDENTITY,
        1.0,
        0.0,
        &resolved,
    );
    assert!(dir.is_finite());
    let angle = unit_angle_between(dir, Vec3::X);
    assert!(
        angle <= FRAC_PI_2 + 1e-4,
        "refined direction {dir:?} exceeded PI/2 cone: angle={angle}"
    );
    let clearance = min_collider_clearance(dir, 0.0, &resolved);
    assert!(
        clearance >= -1e-4,
        "narrow feasible cone interior must clear plane (dot >= 0.9), got dir={dir:?}, dot={}, clearance={clearance}",
        dir.dot(n)
    );
    // Verify we found the optimal interior contact (~0.9446 alignment with +X)
    // rather than snapping to the infeasible cone rim (dot 0.707107).
    assert!(
        dir.x > 0.9,
        "expected interior solution close to +X, got {dir:?}"
    );
}

#[test]
fn p1_6_resolved_colliders_match_afterpose_scale_and_inverse_transpose_plane_normals() {
    // 1) Scaled InsideSphere: local r=1, uniform scale=2 -> world radius 2.0.
    //    And non-uniform scale=(3, 2, 4) -> min-stretch world radius 2.0.
    let mut resolved = Vec::new();
    resolve_external_colliders(
        &[ExternalSpringCollider {
            shape: ColliderShape::Sphere {
                offset: Vec3::ZERO,
                radius: 1.0,
                inside: true,
            },
            world_transform: Affine3A::from_scale(Vec3::splat(2.0)),
        }],
        &mut resolved,
    );
    assert_eq!(resolved.len(), 1);
    let clear_inside = min_collider_clearance(Vec3::new(1.5, 0.0, 0.0), 0.0, &resolved);
    assert!(
        (clear_inside - 0.5).abs() < 1e-5,
        "uniform 2x InsideSphere clearance at x=1.5 should be +0.5, got {clear_inside}"
    );

    resolve_external_colliders(
        &[ExternalSpringCollider {
            shape: ColliderShape::Sphere {
                offset: Vec3::ZERO,
                radius: 1.0,
                inside: true,
            },
            world_transform: Affine3A::from_scale(Vec3::new(3.0, 2.0, 4.0)),
        }],
        &mut resolved,
    );
    let clear_nonuniform = min_collider_clearance(Vec3::new(1.5, 0.0, 0.0), 0.0, &resolved);
    assert!(
        (clear_nonuniform - 0.5).abs() < 1e-5,
        "non-uniform (3,2,4) InsideSphere min-stretch radius=2.0 clearance at x=1.5 should be +0.5, got {clear_nonuniform}"
    );

    // 2) Scaled InsideCapsule: local head=(0,-1,0), tail=(0,1,0), r=0.5, scale=(2,3,2)
    //    -> world segment (0,-3,0)..(0,3,0), min-stretch radius = 0.5 * 2 = 1.0.
    resolve_external_colliders(
        &[ExternalSpringCollider {
            shape: ColliderShape::Capsule {
                head: Vec3::new(0.0, -1.0, 0.0),
                tail: Vec3::new(0.0, 1.0, 0.0),
                radius: 0.5,
                inside: true,
            },
            world_transform: Affine3A::from_scale(Vec3::new(2.0, 3.0, 2.0)),
        }],
        &mut resolved,
    );
    let cap_clear = min_collider_clearance(Vec3::new(0.75, 2.5, 0.0), 0.0, &resolved);
    assert!(
        (cap_clear - 0.25).abs() < 1e-5,
        "scaled InsideCapsule clearance at (0.75, 2.5, 0) should be +0.25, got {cap_clear}"
    );

    // 3) Non-uniformly scaled oblique HalfSpacePlane:
    //    Local plane x + y = 0 (normal = (1, 1, 0).normalize()).
    //    Under scale (2, 1, 1), point (2, -1, 0) lies ON the transformed plane
    //    (inverse of (2, -1, 0) is (1, -1, 0) where x + y = 0!).
    //    The true world normal is (M^-1)^T * (1, 1, 0) = (0.5, 1.0, 0.0).normalize().
    //    Wrong matrix3 * normal = (2, 1, 0).normalize() would falsely give dot > 0 at (2, -1, 0)!
    let local_n = Vec3::new(1.0, 1.0, 0.0).normalize();
    resolve_external_colliders(
        &[ExternalSpringCollider {
            shape: ColliderShape::HalfSpacePlane {
                offset: Vec3::ZERO,
                normal: local_n,
            },
            world_transform: Affine3A::from_scale(Vec3::new(2.0, 1.0, 1.0)),
        }],
        &mut resolved,
    );
    assert_eq!(resolved.len(), 1);
    let on_plane = min_collider_clearance(Vec3::new(2.0, -1.0, 0.0), 0.0, &resolved);
    assert!(
        on_plane.abs() < 1e-5,
        "point (2,-1,0) lies exactly on scale(2,1,1)-transformed x+y=0 plane, got clearance={on_plane}"
    );
    let expected_n = Vec3::new(0.5, 1.0, 0.0).normalize();
    let probe = Vec3::new(1.0, 0.0, 0.0);
    let probe_clear = min_collider_clearance(probe, 0.0, &resolved);
    assert!(
        (probe_clear - probe.dot(expected_n)).abs() < 1e-5,
        "expected inverse-transpose plane clearance {}, got {probe_clear}",
        probe.dot(expected_n)
    );

    // 4) Singular transform on HalfSpacePlane must be skipped cleanly without NaN.
    resolve_external_colliders(
        &[ExternalSpringCollider {
            shape: ColliderShape::HalfSpacePlane {
                offset: Vec3::ZERO,
                normal: Vec3::Y,
            },
            world_transform: Affine3A::from_scale(Vec3::new(1.0, 0.0, 1.0)),
        }],
        &mut resolved,
    );
    assert!(
        resolved.is_empty(),
        "singular HalfSpacePlane transform should be skipped safely"
    );
}

#[test]
fn p2_2_collinear_sphere_center_and_capsule_axis_escape_laterally() {
    // Sphere center coincides with bone tip (1, 0, 0), max_angle = PI.
    let mut resolved = Vec::new();
    resolve_external_colliders(
        &[ExternalSpringCollider {
            shape: ColliderShape::Sphere {
                offset: Vec3::X,
                radius: 0.5,
                inside: false,
            },
            world_transform: Affine3A::IDENTITY,
        }],
        &mut resolved,
    );
    let escaped = enforce_cone_and_contact(
        Vec3::X,
        Vec3::X,
        PI,
        Affine3A::IDENTITY,
        1.0,
        0.0,
        &resolved,
    );
    assert!(escaped.is_finite());
    let clearance = min_collider_clearance(escaped, 0.0, &resolved);
    assert!(
        clearance >= -1e-4,
        "coincident sphere center must escape laterally, got dir={escaped:?}, clearance={clearance}"
    );

    // Capsule axis coincides with bone tip (1, 0, 0), max_angle = PI.
    resolve_external_colliders(
        &[ExternalSpringCollider {
            shape: ColliderShape::Capsule {
                head: Vec3::new(1.0, -1.0, 0.0),
                tail: Vec3::new(1.0, 1.0, 0.0),
                radius: 0.4,
                inside: false,
            },
            world_transform: Affine3A::IDENTITY,
        }],
        &mut resolved,
    );
    let escaped_cap = enforce_cone_and_contact(
        Vec3::X,
        Vec3::X,
        PI,
        Affine3A::IDENTITY,
        1.0,
        0.0,
        &resolved,
    );
    assert!(escaped_cap.is_finite());
    let cap_clearance = min_collider_clearance(escaped_cap, 0.0, &resolved);
    assert!(
        cap_clearance >= -1e-4,
        "coincident capsule axis must escape laterally, got dir={escaped_cap:?}, clearance={cap_clearance}"
    );
}

#[test]
fn embedded_pivot_does_not_deflect_a_clear_two_link_chain() {
    let mut world = World::new();
    register_spatial(&mut world);
    world.init_resource::<PoseState>();
    world.insert_resource(VirtualTime {
        delta: Duration::from_millis(16),
        ..Default::default()
    });
    let root = world.spawn(Transform::IDENTITY).id();
    let mid = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(root)))
        .id();
    let tip = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(mid)))
        .id();
    let sphere = world
        .spawn((
            Transform::from_translation(Vec3::X * 0.2),
            SpringCollider3d::Sphere {
                offset: Vec3::ZERO,
                radius: 0.25,
            },
        ))
        .id();
    let mut chain = SpringBone3d::new([root, mid, tip]);
    chain.colliders = vec![sphere.into()];
    chain.gravity = Vec3::ZERO;
    chain.radius = 0.05;
    chain.max_angle = 0.5;
    world.spawn(chain);
    let mut system = IntoSystem::<(), (), _>::into_system(solve);
    system.initialize(&mut world);
    for _ in 0..8 {
        restore_procedural_pose(&mut world);
        capture_references(&mut world);
        world.run_system_cached(propagate_spatial).unwrap();
        system
            .run_without_applying_deferred((), &mut world)
            .unwrap();
        world.run_system_cached(propagate_spatial).unwrap();
        for (entity, y) in [(mid, 1.), (tip, 2.)] {
            let p = world.get::<GlobalTransform>(entity).unwrap().translation();
            assert!(
                p.abs_diff_eq(Vec3::Y * y, 1e-5),
                "unexpected pivot correction {p:?}"
            );
        }
    }
}

#[test]
fn p2_3_intermediate_relay_rotation_and_nonuniform_scale_preserve_collider_clearance() {
    let mut world = World::new();
    register_spatial(&mut world);
    world.init_resource::<PoseState>();
    world.insert_resource(VirtualTime {
        delta: Duration::from_millis(16),
        ..Default::default()
    });

    // Multi-link spring chain: root -> relay (rot_y(90 deg) + scale(2, 1, 1)) -> mid -> tip.
    // At rest:
    //   root at (0, 0, 0)
    //   relay at local (1, 0, 0), rot_y(+PI/2), scale(2, 1, 1)
    //   mid at relay-local (0, 0, 0) => world (1, 0, 0)
    //   tip at mid-local (1, 0, 0) => relay scales to (2, 0, 0) then rot_y(+PI/2) => (0, 0, -2)
    //   so rest world tip is at (1, 0, -2)!
    let root = world.spawn(Transform::IDENTITY).id();
    let relay = world
        .spawn((
            Transform {
                translation: Vec3::X,
                rotation: Quat::from_rotation_y(FRAC_PI_2),
                scale: Vec3::new(2.0, 1.0, 1.0),
            },
            ChildOf(root),
        ))
        .id();
    let mid = world.spawn((Transform::IDENTITY, ChildOf(relay))).id();
    let tip = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(mid)))
        .id();

    // Place a world half-space plane requiring z >= -1.0 (which the rest tip at z = -2.0
    // deeply penetrates!). If the relay's 90 deg rotation & 2x scale were dropped, the
    // solver would place tip near (2, 0, 0) where z = 0 >= -1.0 and leave it unpushed!
    let plane = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, -1.0)),
            SpringCollider3d::Plane {
                offset: Vec3::ZERO,
                normal: Vec3::Z,
            },
        ))
        .id();

    let mut spring = SpringBone3d::new([root, mid, tip]);
    spring.gravity = Vec3::new(0.0, 0.0, -15.0);
    spring.stiffness = 0.2;
    spring.radius = 0.05;
    spring.colliders = vec![plane.into()];
    world.spawn(spring);

    let mut system = IntoSystem::<(), (), _>::into_system(solve);
    system.initialize(&mut world);

    for _ in 0..10 {
        restore_procedural_pose(&mut world);
        capture_references(&mut world);
        world.run_system_cached(propagate_spatial).unwrap();
        system
            .run_without_applying_deferred((), &mut world)
            .unwrap();
        world.run_system_cached(propagate_spatial).unwrap();
    }

    let tip_world = world.get::<GlobalTransform>(tip).unwrap().translation();
    let mid_world = world.get::<GlobalTransform>(mid).unwrap().translation();
    // Plane requires z >= -1.0 + hit_radius (0.05) = -0.95.
    assert!(
        tip_world.z >= -0.95 - 1e-3,
        "tip through rotated+nonuniformly-scaled relay violated world plane z >= -0.95: tip={tip_world:?}, mid={mid_world:?}"
    );
    assert!(
        tip_world.is_finite() && mid_world.is_finite(),
        "transforms must remain finite"
    );
}

#[test]
fn p2_4_zero_cone_locks_tightly_and_micro_contact_correction_writes_back() {
    // 1) max_angle = 0.0 must reject a 0.003 rad deflection (where cos(0.003) = 0.9999955
    //    previously slipped past `cos_lim - 1e-5`!).
    let deflected = Quat::from_rotation_z(0.003) * Vec3::X;
    let locked =
        enforce_cone_and_contact(deflected, Vec3::X, 0.0, Affine3A::IDENTITY, 1.0, 0.0, &[]);
    assert!(
        unit_angle_between(locked, Vec3::X) <= 1e-6,
        "max_angle=0.0 must lock tightly to rest_dir without 0.003 rad drift, got angle={}",
        unit_angle_between(locked, Vec3::X)
    );

    // 2) Tiny cone limit (0.001 rad) must also clamp a 0.003 rad deflection accurately.
    let tight =
        enforce_cone_and_contact(deflected, Vec3::X, 0.001, Affine3A::IDENTITY, 1.0, 0.0, &[]);
    let tight_angle = unit_angle_between(tight, Vec3::X);
    assert!(
        (tight_angle - 0.001).abs() < 1e-5,
        "expected 0.001 rad cone clamp, got {tight_angle}"
    );

    // 3) Micro contact correction (~2e-4 rad, where dot = 1 - 2e-8 > 1 - 1e-7) must be
    //    written back to the joint rotation in `simulate` rather than dropped!
    let mut world = World::new();
    register_spatial(&mut world);
    let root = world.spawn(Transform::IDENTITY).id();
    let tip = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(root)))
        .id();
    // Plane at y = 2e-4 requires tip.y >= 2e-4 (~0.0002 rad upward lift from +X).
    let plane = world
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 2e-4, 0.0)),
            SpringCollider3d::Plane {
                offset: Vec3::ZERO,
                normal: Vec3::Y,
            },
        ))
        .id();
    world.run_system_cached(propagate_spatial).unwrap();
    let mut path = Vec::new();
    let origin = socket::precise_point(&world, plane, Vec3::ZERO, &mut path).unwrap();
    let global = world.get::<GlobalTransform>(plane).unwrap();
    let shape = *world.get::<SpringCollider3d>(plane).unwrap();
    let colliders = [(
        plane,
        ColliderWorld::from_world(origin, shape, global).unwrap(),
    )];
    let collider_index: EntityHashMap<usize> = [(plane, 0)].into_iter().collect();
    let frame = Frame {
        dt: 1.0 / 120.0,
        time: 0.0,
        wind: None,
        volumes: &[],
        colliders: &colliders,
        collider_index: &collider_index,
    };
    let mut spring = SpringBone3d::new([root, tip]);
    spring.gravity = Vec3::ZERO;
    spring.stiffness = 1.0;
    spring.colliders = vec![plane.into()];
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
    let solved_tip = work.rotations[0] * Vec3::X;
    assert!(
        solved_tip.y >= 2e-4 - 1e-5,
        "micro contact lift of 2e-4 rad must write back into rotation, got tip={solved_tip:?}"
    );
}
