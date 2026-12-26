use std::time::Instant;

use glam::{DAffine3, DVec3};
use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::{ChildOf, DetectChanges, Disabled, Entity, Schedule, World};
use nara_scene_data::spatial::{
    GlobalRenderOrder2d, GlobalTransform, InheritedVisibility, RenderOrder2d,
    SpatialAffineOverride, StaticTransform, Transform, Visibility, effective_sub_order_2d,
    has_valid_spatial_ancestry, propagate_dirty_entities, propagate_spatial, register_spatial,
};

fn run_propagate(world: &mut World, schedule: &mut Schedule) {
    schedule.run(world);
}

fn new_world_and_schedule() -> (World, Schedule) {
    let mut world = World::new();
    register_spatial(&mut world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    (world, schedule)
}

#[test]
fn cycle_detection_preserves_previous_results_and_recovers_when_repaired() {
    let (mut world, mut schedule) = new_world_and_schedule();
    let a = world
        .spawn((Transform::from_xyz(1.0, 0.0, 0.0), Visibility::Visible))
        .id();
    let b = world
        .spawn((
            ChildOf(a),
            Transform::from_xyz(2.0, 0.0, 0.0),
            Visibility::Inherited,
        ))
        .id();
    let c = world
        .spawn((
            ChildOf(b),
            Transform::from_xyz(3.0, 0.0, 0.0),
            Visibility::Inherited,
        ))
        .id();

    run_propagate(&mut world, &mut schedule);
    assert!(has_valid_spatial_ancestry(&world, a));
    assert!(has_valid_spatial_ancestry(&world, b));
    assert!(has_valid_spatial_ancestry(&world, c));
    assert_eq!(
        world.get::<GlobalTransform>(c).unwrap().translation(),
        Vec3::new(6.0, 0.0, 0.0)
    );

    // Introduce a cycle A -> B -> A while C hangs off B.
    world.entity_mut(a).insert(ChildOf(b));
    world.get_mut::<Transform>(a).unwrap().translation = Vec3::new(100.0, 0.0, 0.0);
    run_propagate(&mut world, &mut schedule);
    assert!(!has_valid_spatial_ancestry(&world, a));
    assert!(!has_valid_spatial_ancestry(&world, b));
    assert!(!has_valid_spatial_ancestry(&world, c));
    // Cyclic branches retain their last published results.
    assert_eq!(
        world.get::<GlobalTransform>(c).unwrap().translation(),
        Vec3::new(6.0, 0.0, 0.0)
    );

    // Repair the cycle by detaching A from B.
    world.entity_mut(a).remove::<ChildOf>();
    run_propagate(&mut world, &mut schedule);
    assert!(has_valid_spatial_ancestry(&world, a));
    assert!(has_valid_spatial_ancestry(&world, b));
    assert!(has_valid_spatial_ancestry(&world, c));
    assert_eq!(
        world.get::<GlobalTransform>(c).unwrap().translation(),
        Vec3::new(105.0, 0.0, 0.0)
    );
}

#[test]
fn child_propagation_uses_local_chain_instead_of_manual_parent_global_overwrite() {
    let (mut world, mut schedule) = new_world_and_schedule();
    let parent = world.spawn(Transform::from_xyz(1.0, 0.0, 0.0)).id();
    let child = world
        .spawn((ChildOf(parent), Transform::from_xyz(2.0, 0.0, 0.0)))
        .id();

    run_propagate(&mut world, &mut schedule);
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(3.0, 0.0, 0.0)
    );

    // Hand-overwrite parent GlobalTransform without editing parent Transform, then move child.
    *world.get_mut::<GlobalTransform>(parent).unwrap() =
        GlobalTransform::from_affine(Affine3A::from_translation(Vec3::new(99.0, 0.0, 0.0)));
    world.get_mut::<Transform>(child).unwrap().translation = Vec3::new(2.0, 5.0, 0.0);
    run_propagate(&mut world, &mut schedule);

    // Must compose from parent's local chain (x=1 + x=2 = 3), NEVER from x=99 (x=101).
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(3.0, 5.0, 0.0)
    );
}

#[test]
fn ancestor_visibility_and_render_order_changes_propagate_through_clean_middle_node() {
    let (mut world, mut schedule) = new_world_and_schedule();
    let a = world
        .spawn((
            StaticTransform,
            Transform::from_xyz(1.0, 0.0, 0.0),
            Visibility::Visible,
            RenderOrder2d {
                layer: 1,
                sub_order: 10.0,
                ..Default::default()
            },
        ))
        .id();
    let b = world
        .spawn((
            StaticTransform,
            ChildOf(a),
            Transform::from_xyz(2.0, 0.0, 0.0),
            Visibility::Inherited,
            RenderOrder2d {
                layer: 1,
                sub_order: 5.0,
                ..Default::default()
            },
        ))
        .id();
    let c = world
        .spawn((
            ChildOf(b),
            Transform::from_xyz(3.0, 0.0, 0.0),
            Visibility::Inherited,
            RenderOrder2d {
                layer: 1,
                sub_order: 2.0,
                ..Default::default()
            },
        ))
        .id();

    run_propagate(&mut world, &mut schedule);
    assert!(world.get::<InheritedVisibility>(c).unwrap().get());
    assert_eq!(world.get::<GlobalRenderOrder2d>(c).unwrap().sub_order, 17.0);

    // Mutate ancestor A visibility & render order and move leaf C in the same frame while B is untouched.
    *world.get_mut::<Visibility>(a).unwrap() = Visibility::Hidden;
    world.get_mut::<RenderOrder2d>(a).unwrap().sub_order = 40.0;
    world.get_mut::<Transform>(c).unwrap().translation = Vec3::new(7.0, 0.0, 0.0);

    run_propagate(&mut world, &mut schedule);
    assert!(!world.get::<InheritedVisibility>(b).unwrap().get());
    assert!(!world.get::<InheritedVisibility>(c).unwrap().get());
    assert_eq!(world.get::<GlobalRenderOrder2d>(c).unwrap().sub_order, 47.0);
    assert_eq!(effective_sub_order_2d(&world, c), 47.0);
    assert_eq!(
        world.get::<GlobalTransform>(c).unwrap().translation(),
        Vec3::new(10.0, 0.0, 0.0)
    );
}

#[test]
fn explicit_propagate_dirty_entities_resolves_pending_ancestor_edits_without_consuming_cursor() {
    let (mut world, mut schedule) = new_world_and_schedule();
    let a = world
        .spawn((
            StaticTransform,
            Transform::from_xyz(1.0, 0.0, 0.0),
            Visibility::Visible,
            RenderOrder2d {
                sub_order: 3.0,
                ..Default::default()
            },
        ))
        .id();
    let b = world
        .spawn((
            StaticTransform,
            ChildOf(a),
            Transform::from_xyz(2.0, 0.0, 0.0),
            Visibility::Inherited,
        ))
        .id();
    let c = world
        .spawn((
            ChildOf(b),
            Transform::from_xyz(4.0, 0.0, 0.0),
            Visibility::Inherited,
            RenderOrder2d {
                sub_order: 1.0,
                ..Default::default()
            },
        ))
        .id();
    let unrelated = world.spawn(Transform::from_xyz(0.0, 0.0, 0.0)).id();

    run_propagate(&mut world, &mut schedule);

    // Edit A (with StaticTransform!) and unrelated without running propagate_spatial.
    world.get_mut::<Transform>(a).unwrap().translation = Vec3::new(20.0, 0.0, 0.0);
    *world.get_mut::<Visibility>(a).unwrap() = Visibility::Hidden;
    world.get_mut::<RenderOrder2d>(a).unwrap().sub_order = 15.0;
    world.get_mut::<Transform>(unrelated).unwrap().translation = Vec3::new(0.0, 9.0, 0.0);

    // Explicit propagation on leaf C must resolve pending live inputs on ancestor A!
    propagate_dirty_entities(&mut world, &[c]).unwrap();
    assert_eq!(
        world.get::<GlobalTransform>(c).unwrap().translation(),
        Vec3::new(26.0, 0.0, 0.0)
    );
    assert!(!world.get::<InheritedVisibility>(c).unwrap().get());
    assert_eq!(world.get::<GlobalRenderOrder2d>(c).unwrap().sub_order, 16.0);
    // Unrelated edit remains pending until normal propagation.
    assert_eq!(
        world
            .get::<GlobalTransform>(unrelated)
            .unwrap()
            .translation(),
        Vec3::ZERO
    );

    run_propagate(&mut world, &mut schedule);
    assert_eq!(
        world
            .get::<GlobalTransform>(unrelated)
            .unwrap()
            .translation(),
        Vec3::new(0.0, 9.0, 0.0)
    );
}

#[test]
fn flat_root_affine_override_set_if_neq_and_static_transform_reparent_are_exact() {
    let (mut world, mut schedule) = new_world_and_schedule();
    let exact_override = DAffine3::from_translation(DVec3::new(12.5, -3.25, 8.0));
    let flat = world
        .spawn((
            StaticTransform,
            Transform::from_xyz(1.0, 2.0, 3.0),
            SpatialAffineOverride(exact_override),
        ))
        .id();
    let disabled_flat = world
        .spawn((
            StaticTransform,
            Transform::from_xyz(-4.0, 5.0, -6.0),
            Disabled,
        ))
        .id();
    let parent = world
        .spawn((StaticTransform, Transform::from_xyz(10.0, 0.0, 0.0)))
        .id();

    run_propagate(&mut world, &mut schedule);
    assert_eq!(
        world.get::<GlobalTransform>(flat).unwrap().translation(),
        Vec3::new(12.5, -3.25, 8.0)
    );
    assert_eq!(
        world
            .get::<GlobalTransform>(disabled_flat)
            .unwrap()
            .translation(),
        Vec3::new(-4.0, 5.0, -6.0)
    );

    // No-op Transform mutation on a plain flat root must not fire change detection on GlobalTransform.
    let plain = world.spawn(Transform::from_xyz(3.0, 4.0, 5.0)).id();
    run_propagate(&mut world, &mut schedule);
    let tick_before = world
        .entity(plain)
        .get_ref::<GlobalTransform>()
        .unwrap()
        .last_changed();
    let copy = *world.get::<Transform>(plain).unwrap();
    *world.get_mut::<Transform>(plain).unwrap() = copy;
    run_propagate(&mut world, &mut schedule);
    assert_eq!(
        world
            .entity(plain)
            .get_ref::<GlobalTransform>()
            .unwrap()
            .last_changed(),
        tick_before
    );

    // Remove override, remove StaticTransform, and reparent under a StaticTransform parent.
    world.entity_mut(flat).remove::<SpatialAffineOverride>();
    world.entity_mut(flat).remove::<StaticTransform>();
    world.entity_mut(flat).insert(ChildOf(parent));
    run_propagate(&mut world, &mut schedule);
    assert_eq!(
        world.get::<GlobalTransform>(flat).unwrap().translation(),
        Vec3::new(11.0, 2.0, 3.0)
    );

    // Move StaticTransform parent: child must follow.
    world.get_mut::<Transform>(parent).unwrap().translation = Vec3::new(30.0, 0.0, 0.0);
    run_propagate(&mut world, &mut schedule);
    assert_eq!(
        world.get::<GlobalTransform>(flat).unwrap().translation(),
        Vec3::new(31.0, 2.0, 3.0)
    );
}

#[test]
fn large_scale_mixed_static_dynamic_spatial_propagation_matches_reference_bit_for_bit() {
    const STATIC_FLAT: usize = 20_000;
    const DYNAMIC_FLAT: usize = 5_000;
    const HIERARCHY_ROOTS: usize = 1_000; // 3 entities each = 3,000 hierarchical entities (28,000 total)

    let (mut world, mut schedule) = new_world_and_schedule();

    let mut static_entities = Vec::with_capacity(STATIC_FLAT);
    let mut static_expected = Vec::with_capacity(STATIC_FLAT);
    for i in 0..STATIC_FLAT {
        let t = Transform::from_xyz(
            (i % 200) as f32 * 1.5,
            (i / 200) as f32 * 0.5,
            -((i % 97) as f32 + 1.0),
        )
        .with_rotation(Quat::from_rotation_y((i as f32) * 0.007))
        .with_scale(Vec3::new(1.0, 1.0 + (i % 3) as f32 * 0.25, 1.0));
        static_entities.push(world.spawn((StaticTransform, t)).id());
        static_expected.push(GlobalTransform::from_transform(t));
    }

    let mut dynamic_entities = Vec::with_capacity(DYNAMIC_FLAT);
    let mut dynamic_transforms = Vec::with_capacity(DYNAMIC_FLAT);
    for i in 0..DYNAMIC_FLAT {
        let t = Transform::from_xyz(i as f32 * 0.125, -2.0, (i % 64) as f32 * 0.5)
            .with_rotation(Quat::from_rotation_x((i as f32) * 0.011))
            .with_scale(Vec3::splat(0.75 + (i % 4) as f32 * 0.25));
        let entity = if i % 10 == 0 {
            world.spawn((t, Visibility::Hidden)).id()
        } else {
            world.spawn(t).id()
        };
        dynamic_entities.push(entity);
        dynamic_transforms.push(t);
    }

    let mut chains: Vec<[Entity; 3]> = Vec::with_capacity(HIERARCHY_ROOTS);
    let mut chain_locals: Vec<[Transform; 3]> = Vec::with_capacity(HIERARCHY_ROOTS);
    for i in 0..HIERARCHY_ROOTS {
        let t0 = Transform::from_xyz(i as f32 * 2.0, 3.0, -5.0)
            .with_rotation(Quat::from_rotation_z((i as f32) * 0.019));
        let t1 = Transform::from_xyz(0.5, 1.25, -0.75)
            .with_rotation(Quat::from_rotation_y(0.4))
            .with_scale(Vec3::new(1.2, 0.8, 1.5));
        let t2 = Transform::from_xyz(-0.25, 0.5, 2.0);
        let root = world
            .spawn((
                t0,
                if i % 8 == 0 {
                    Visibility::Hidden
                } else {
                    Visibility::Visible
                },
                RenderOrder2d {
                    layer: (i % 4) as i32,
                    sub_order: i as f32,
                    ..Default::default()
                },
            ))
            .id();
        let mid = world
            .spawn((
                ChildOf(root),
                t1,
                Visibility::Inherited,
                RenderOrder2d {
                    layer: 1,
                    sub_order: 1.5,
                    ..Default::default()
                },
            ))
            .id();
        let leaf = world
            .spawn((
                ChildOf(mid),
                t2,
                Visibility::Inherited,
                RenderOrder2d {
                    layer: 2,
                    sub_order: 0.25,
                    ..Default::default()
                },
            ))
            .id();
        chains.push([root, mid, leaf]);
        chain_locals.push([t0, t1, t2]);
    }

    let assert_bits_eq = |actual: GlobalTransform, expected: GlobalTransform| {
        assert_eq!(
            actual.affine().to_cols_array().map(f32::to_bits),
            expected.affine().to_cols_array().map(f32::to_bits)
        );
    };

    // 1. First cold scan.
    let t_cold = Instant::now();
    run_propagate(&mut world, &mut schedule);
    let cold_elapsed = t_cold.elapsed();

    for (&e, &expected) in static_entities.iter().zip(&static_expected) {
        assert_bits_eq(*world.get::<GlobalTransform>(e).unwrap(), expected);
    }
    for (i, (&e, &local)) in dynamic_entities.iter().zip(&dynamic_transforms).enumerate() {
        assert_bits_eq(
            *world.get::<GlobalTransform>(e).unwrap(),
            GlobalTransform::from_transform(local),
        );
        assert_eq!(
            world.get::<InheritedVisibility>(e).unwrap().get(),
            i % 10 != 0
        );
    }
    for (i, (&[r, m, l], &[t0, t1, t2])) in chains.iter().zip(&chain_locals).enumerate() {
        let g0 = Affine3A::IDENTITY * t0.affine();
        let g1 = g0 * t1.affine();
        let g2 = g1 * t2.affine();
        assert_bits_eq(
            *world.get::<GlobalTransform>(r).unwrap(),
            GlobalTransform::from_affine(g0),
        );
        assert_bits_eq(
            *world.get::<GlobalTransform>(m).unwrap(),
            GlobalTransform::from_affine(g1),
        );
        assert_bits_eq(
            *world.get::<GlobalTransform>(l).unwrap(),
            GlobalTransform::from_affine(g2),
        );
        assert_eq!(
            world.get::<InheritedVisibility>(l).unwrap().get(),
            i % 8 != 0
        );
        assert_eq!(
            world.get::<GlobalRenderOrder2d>(l).unwrap().sub_order,
            i as f32 + 1.75
        );
    }

    // 2. Idle repeat scan: zero change ticks bumped.
    let sample_static_tick = world
        .entity(static_entities[0])
        .get_ref::<GlobalTransform>()
        .unwrap()
        .last_changed();
    let sample_dyn_tick = world
        .entity(dynamic_entities[0])
        .get_ref::<GlobalTransform>()
        .unwrap()
        .last_changed();
    let t_idle = Instant::now();
    run_propagate(&mut world, &mut schedule);
    let idle_elapsed = t_idle.elapsed();
    assert_eq!(
        world
            .entity(static_entities[0])
            .get_ref::<GlobalTransform>()
            .unwrap()
            .last_changed(),
        sample_static_tick
    );
    assert_eq!(
        world
            .entity(dynamic_entities[0])
            .get_ref::<GlobalTransform>()
            .unwrap()
            .last_changed(),
        sample_dyn_tick
    );

    // 3. Single-row dynamic edit: static table remains untouched.
    dynamic_transforms[0].translation += Vec3::new(10.0, -5.0, 2.0);
    *world.get_mut::<Transform>(dynamic_entities[0]).unwrap() = dynamic_transforms[0];
    let t_single = Instant::now();
    run_propagate(&mut world, &mut schedule);
    let single_elapsed = t_single.elapsed();
    assert_bits_eq(
        *world.get::<GlobalTransform>(dynamic_entities[0]).unwrap(),
        GlobalTransform::from_transform(dynamic_transforms[0]),
    );
    assert_eq!(
        world
            .entity(static_entities[0])
            .get_ref::<GlobalTransform>()
            .unwrap()
            .last_changed(),
        sample_static_tick
    );

    // 4. Full dynamic update (all 5,000 flat dynamic + all 1,000 hierarchy roots).
    for (i, &e) in dynamic_entities.iter().enumerate() {
        dynamic_transforms[i].translation.x += 3.25;
        dynamic_transforms[i].rotation = Quat::from_rotation_y((i as f32) * 0.02 + 0.5);
        *world.get_mut::<Transform>(e).unwrap() = dynamic_transforms[i];
    }
    for (i, &[root, _, _]) in chains.iter().enumerate() {
        chain_locals[i][0].translation += Vec3::new(-1.0, 2.5, 0.75);
        *world.get_mut::<Transform>(root).unwrap() = chain_locals[i][0];
    }
    let t_full = Instant::now();
    run_propagate(&mut world, &mut schedule);
    let full_elapsed = t_full.elapsed();

    for (&e, &local) in dynamic_entities.iter().zip(&dynamic_transforms) {
        assert_bits_eq(
            *world.get::<GlobalTransform>(e).unwrap(),
            GlobalTransform::from_transform(local),
        );
    }
    for (&[r, m, l], &[t0, t1, t2]) in chains.iter().zip(&chain_locals) {
        let g0 = Affine3A::IDENTITY * t0.affine();
        let g1 = g0 * t1.affine();
        let g2 = g1 * t2.affine();
        assert_bits_eq(
            *world.get::<GlobalTransform>(r).unwrap(),
            GlobalTransform::from_affine(g0),
        );
        assert_bits_eq(
            *world.get::<GlobalTransform>(m).unwrap(),
            GlobalTransform::from_affine(g1),
        );
        assert_bits_eq(
            *world.get::<GlobalTransform>(l).unwrap(),
            GlobalTransform::from_affine(g2),
        );
    }

    eprintln!(
        "spatial_scaling(28k: 20k static + 5k dynamic + 3k hier): cold={:?} idle={:?} single_edit={:?} full_dynamic={:?}",
        cold_elapsed, idle_elapsed, single_elapsed, full_elapsed
    );
}
