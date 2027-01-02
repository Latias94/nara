use super::*;
use nara_core::Vec3;

#[test]
fn standalone_schedule_registers_and_publishes_existing_hierarchies() {
    let mut world = World::new();
    let root = world
        .spawn((
            Transform::from_translation(Vec3::X),
            RenderOrder2d {
                sub_order: 3.,
                ..Default::default()
            },
        ))
        .id();
    let child = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(root)))
        .id();
    let mut schedule = nara_ecs::Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::X + Vec3::Y
    );
    assert_eq!(effective_sub_order_2d(&world, child), 3.);
}

#[test]
fn explicit_publication_cleans_only_orphans_in_requested_branches() {
    let mut world = World::new();
    register_spatial(&mut world);
    let parent = world.spawn_empty().id();
    let inside = world
        .spawn((ChildOf(parent), RenderOrder2d::default()))
        .id();
    let outside = world.spawn(RenderOrder2d::default()).id();
    world.run_system_cached(propagate_spatial).unwrap();
    for entity in [inside, outside] {
        world.entity_mut(entity).remove::<RenderOrder2d>();
    }
    propagate_dirty_entities(&mut world, &[parent]).unwrap();
    assert!(world.get::<GlobalRenderOrder2d>(inside).is_none());
    assert!(world.get::<GlobalRenderOrder2d>(outside).is_some());
    world.run_system_cached(propagate_spatial).unwrap();
    assert!(world.get::<GlobalRenderOrder2d>(outside).is_none());
}

#[test]
fn removing_final_order_skips_its_branch_and_cleans_the_orphan() {
    let mut world = World::new();
    let root = world
        .spawn(RenderOrder2d {
            sub_order: 10.0,
            ..Default::default()
        })
        .id();
    let mut leaf = root;
    for _ in 0..64 {
        leaf = world.spawn(ChildOf(leaf)).id();
    }
    register_spatial(&mut world);
    world.run_system_cached(propagate_spatial).unwrap();
    assert_eq!(effective_sub_order_2d(&world, leaf), 10.0);
    world.entity_mut(root).remove::<RenderOrder2d>();
    assert_eq!(world.resource::<ActiveRenderOrders>().0, 0);
    assert_eq!(effective_sub_order_2d(&world, leaf), 0.0);
    world.run_system_cached(propagate_spatial).unwrap();
    assert!(world.get::<GlobalRenderOrder2d>(root).is_none());
    assert_eq!(world.resource::<DirtySpatial>().branches_visited, 0);
}

#[test]
fn independent_passes_scan_only_columns_changed_since_shared_cursor() {
    let mut world = World::new();
    register_spatial(&mut world);
    let entities: Vec<_> = (0..128)
        .map(|_| world.spawn(Transform::IDENTITY).id())
        .collect();
    let mut post = nara_ecs::Schedule::default();
    post.add_systems(
        (
            propagate_spatial,
            (|dirty: Res<DirtySpatial>| assert_eq!(dirty.transform_rows_scanned, 128)),
            propagate_spatial,
            (|dirty: Res<DirtySpatial>| assert_eq!(dirty.transform_rows_scanned, 0)),
        )
            .chain(),
    );
    use nara_ecs::IntoScheduleConfigs as _;
    post.run(&mut world);
    world.get_mut::<Transform>(entities[0]).unwrap().translation = Vec3::X;
    post.run(&mut world);
    assert_eq!(
        world
            .get::<GlobalTransform>(entities[0])
            .unwrap()
            .translation(),
        Vec3::X
    );
}

#[test]
fn explicit_subtree_leaves_unrelated_edits_pending() {
    let mut world = World::new();
    register_spatial(&mut world);
    let root = world.spawn((Transform::IDENTITY, Visibility::Visible)).id();
    let child = world
        .spawn((Transform::from_translation(Vec3::Y), ChildOf(root)))
        .id();
    let other = world.spawn(Transform::IDENTITY).id();
    world.run_system_cached(propagate_spatial).unwrap();
    world.get_mut::<Transform>(root).unwrap().translation = Vec3::X;
    *world.get_mut::<Visibility>(root).unwrap() = Visibility::Hidden;
    world.get_mut::<Transform>(other).unwrap().translation = Vec3::Z;
    propagate_dirty_entities(&mut world, &[child, root, Entity::PLACEHOLDER]).unwrap();
    let position = |world: &World, id| world.get::<GlobalTransform>(id).unwrap().translation();
    assert_eq!(position(&world, child), Vec3::X + Vec3::Y);
    assert!(!world.get::<InheritedVisibility>(child).unwrap().get());
    assert_eq!(position(&world, other), Vec3::ZERO);
    world.run_system_cached(propagate_spatial).unwrap();
    assert_eq!(position(&world, other), Vec3::Z);
}

#[test]
fn static_transform_partitions_table_scans_and_supports_live_edits_and_migration() {
    use super::super::StaticTransform;

    let mut world = World::new();
    register_spatial(&mut world);
    let statics: Vec<_> = (0..512)
        .map(|i| {
            world
                .spawn((StaticTransform, Transform::from_xyz(i as f32, 0.0, 0.0)))
                .id()
        })
        .collect();
    let dynamics: Vec<_> = (0..64)
        .map(|i| world.spawn(Transform::from_xyz(0.0, i as f32, 0.0)).id())
        .collect();

    let mut schedule = nara_ecs::Schedule::default();
    schedule.add_systems(propagate_spatial);

    // First scan touches both static and dynamic tables.
    schedule.run(&mut world);
    assert_eq!(world.resource::<DirtySpatial>().transform_rows_scanned, 576);
    assert_eq!(world.resource::<DirtySpatial>().flat_roots_updated, 576);

    // Idle repeat scan scans zero rows.
    schedule.run(&mut world);
    assert_eq!(world.resource::<DirtySpatial>().transform_rows_scanned, 0);
    assert_eq!(world.resource::<DirtySpatial>().flat_roots_updated, 0);

    // Mutating one dynamic row scans only the 64-row dynamic table, never the 512 static rows.
    world.get_mut::<Transform>(dynamics[0]).unwrap().translation = Vec3::new(0.0, 99.0, 0.0);
    schedule.run(&mut world);
    assert_eq!(world.resource::<DirtySpatial>().transform_rows_scanned, 64);
    assert_eq!(world.resource::<DirtySpatial>().flat_roots_updated, 1);
    assert_eq!(
        world
            .get::<GlobalTransform>(dynamics[0])
            .unwrap()
            .translation(),
        Vec3::new(0.0, 99.0, 0.0)
    );

    // Editing a static entity directly still propagates cleanly.
    world.get_mut::<Transform>(statics[7]).unwrap().translation = Vec3::new(77.0, 1.0, 2.0);
    schedule.run(&mut world);
    assert_eq!(world.resource::<DirtySpatial>().transform_rows_scanned, 512);
    assert_eq!(
        world
            .get::<GlobalTransform>(statics[7])
            .unwrap()
            .translation(),
        Vec3::new(77.0, 1.0, 2.0)
    );

    // Mutating Transform and migrating StaticTransform BEFORE propagate must not lose the edit.
    world.get_mut::<Transform>(dynamics[1]).unwrap().translation = Vec3::new(3.0, 4.0, 5.0);
    world.entity_mut(dynamics[1]).insert(StaticTransform);
    world.get_mut::<Transform>(statics[2]).unwrap().translation = Vec3::new(6.0, 7.0, 8.0);
    world.entity_mut(statics[2]).remove::<StaticTransform>();
    schedule.run(&mut world);
    assert_eq!(
        world
            .get::<GlobalTransform>(dynamics[1])
            .unwrap()
            .translation(),
        Vec3::new(3.0, 4.0, 5.0)
    );
    assert_eq!(
        world
            .get::<GlobalTransform>(statics[2])
            .unwrap()
            .translation(),
        Vec3::new(6.0, 7.0, 8.0)
    );
}

#[test]
fn flat_root_fast_lane_preserves_set_if_neq_summary_tick_affine_override_and_disabled() {
    use glam::DAffine3;
    use nara_ecs::Disabled;

    let mut world = World::new();
    register_spatial(&mut world);
    let plain = world.spawn(Transform::from_xyz(1.0, 2.0, 3.0)).id();
    let disabled = world
        .spawn((Transform::from_xyz(4.0, 5.0, 6.0), Disabled))
        .id();
    let exact_override = DAffine3::from_translation(glam::DVec3::new(100.0, 200.0, 300.0));
    let overridden = world
        .spawn((
            Transform::from_xyz(1.0, 0.0, 0.0),
            SpatialAffineOverride(exact_override),
        ))
        .id();

    let mut schedule = nara_ecs::Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);

    assert_eq!(
        world.get::<GlobalTransform>(plain).unwrap().translation(),
        Vec3::new(1.0, 2.0, 3.0)
    );
    assert_eq!(
        world
            .get::<GlobalTransform>(disabled)
            .unwrap()
            .translation(),
        Vec3::new(4.0, 5.0, 6.0)
    );
    assert_eq!(
        world
            .get::<GlobalTransform>(overridden)
            .unwrap()
            .translation(),
        Vec3::new(100.0, 200.0, 300.0)
    );

    let global_id = world.component_id::<GlobalTransform>().unwrap();
    let plain_table = world.entity(plain).location().table_id;
    let tick_before = world
        .entity(plain)
        .get_ref::<GlobalTransform>()
        .unwrap()
        .last_changed();
    let summary_before = world.storages().tables[plain_table]
        .get_summary_tick(global_id)
        .unwrap()
        .get();

    // Touch Transform without changing its value: set_if_neq must not bump row or summary tick.
    let same = *world.get::<Transform>(plain).unwrap();
    *world.get_mut::<Transform>(plain).unwrap() = same;
    schedule.run(&mut world);
    assert_eq!(
        world
            .entity(plain)
            .get_ref::<GlobalTransform>()
            .unwrap()
            .last_changed(),
        tick_before
    );
    assert_eq!(
        world.storages().tables[plain_table]
            .get_summary_tick(global_id)
            .unwrap()
            .get(),
        summary_before
    );

    // Actual value change MUST advance both the row tick and the table summary_tick.
    world.get_mut::<Transform>(plain).unwrap().translation = Vec3::new(9.0, 8.0, 7.0);
    schedule.run(&mut world);
    let now = world.read_change_tick();
    assert!(
        world
            .entity(plain)
            .get_ref::<GlobalTransform>()
            .unwrap()
            .last_changed()
            .is_newer_than(tick_before, now)
    );
    assert!(
        world.storages().tables[plain_table]
            .get_summary_tick(global_id)
            .unwrap()
            .get()
            .is_newer_than(summary_before, now)
    );

    // Removing SpatialAffineOverride must fall back to Transform cleanly.
    world
        .entity_mut(overridden)
        .remove::<SpatialAffineOverride>();
    schedule.run(&mut world);
    assert_eq!(
        world
            .get::<GlobalTransform>(overridden)
            .unwrap()
            .translation(),
        Vec3::new(1.0, 0.0, 0.0)
    );
}

#[test]
fn parallel_and_sequential_propagation_are_bit_identical_at_scale() {
    use super::super::StaticTransform;
    use nara_core::Quat;

    fn build_world() -> (World, Vec<Entity>, Vec<Entity>, Vec<Entity>) {
        let mut world = World::new();
        register_spatial(&mut world);
        let mut flat_dynamic = Vec::with_capacity(6_000);
        let mut flat_static = Vec::with_capacity(4_000);
        let mut hierarchy = Vec::with_capacity(1_536);

        for i in 0..6_000usize {
            let t = Transform::from_xyz(i as f32 * 0.25, (i % 17) as f32, -(i as f32) * 0.1)
                .with_rotation(Quat::from_rotation_y((i as f32) * 0.013))
                .with_scale(Vec3::new(1.0, 1.0 + (i % 5) as f32 * 0.1, 1.0));
            let e = if i % 7 == 0 {
                world.spawn((t, Visibility::Hidden)).id()
            } else {
                world.spawn(t).id()
            };
            flat_dynamic.push(e);
        }
        for i in 0..4_000usize {
            let t = Transform::from_xyz(-(i as f32), 2.0, i as f32 * 0.5);
            flat_static.push(world.spawn((StaticTransform, t)).id());
        }
        for i in 0..512usize {
            let root = world
                .spawn((
                    Transform::from_xyz(i as f32 * 2.0, 1.0, -3.0)
                        .with_rotation(Quat::from_rotation_z((i as f32) * 0.02)),
                    if i % 5 == 0 {
                        Visibility::Hidden
                    } else {
                        Visibility::Visible
                    },
                    RenderOrder2d {
                        layer: (i % 3) as i32,
                        sub_order: (i as f32) * 0.5,
                        ..Default::default()
                    },
                ))
                .id();
            let mid = world
                .spawn((
                    ChildOf(root),
                    Transform::from_xyz(0.5, -1.5, 0.25).with_rotation(Quat::from_rotation_x(0.3)),
                    Visibility::Inherited,
                    RenderOrder2d {
                        layer: 1,
                        sub_order: 2.0,
                        ..Default::default()
                    },
                ))
                .id();
            let leaf = world
                .spawn((
                    ChildOf(mid),
                    Transform::from_xyz(0.0, 0.75, 1.25).with_scale(Vec3::splat(1.5)),
                    Visibility::Inherited,
                    RenderOrder2d {
                        layer: 1,
                        sub_order: 0.25,
                        ..Default::default()
                    },
                ))
                .id();
            hierarchy.extend([root, mid, leaf]);
        }
        (world, flat_dynamic, flat_static, hierarchy)
    }

    let (mut seq_world, seq_dyn, seq_stat, seq_hier) = build_world();
    let (mut par_world, par_dyn, par_stat, par_hier) = build_world();

    let mut seq_sched = nara_ecs::Schedule::default();
    seq_sched.add_systems(|spatial: SpatialPropagation| {
        propagate_spatial_inner(spatial, false);
    });
    let mut par_sched = nara_ecs::Schedule::default();
    par_sched.add_systems(propagate_spatial);

    let assert_worlds_bit_identical = |a: &World, b: &World, ea: &[Entity], eb: &[Entity]| {
        assert_eq!(ea.len(), eb.len());
        for (&lhs, &rhs) in ea.iter().zip(eb.iter()) {
            let ga = a
                .get::<GlobalTransform>(lhs)
                .unwrap()
                .affine()
                .to_cols_array();
            let gb = b
                .get::<GlobalTransform>(rhs)
                .unwrap()
                .affine()
                .to_cols_array();
            assert_eq!(ga.map(f32::to_bits), gb.map(f32::to_bits));
            assert_eq!(
                a.get::<InheritedVisibility>(lhs).copied(),
                b.get::<InheritedVisibility>(rhs).copied()
            );
            assert_eq!(
                a.get::<GlobalRenderOrder2d>(lhs).copied(),
                b.get::<GlobalRenderOrder2d>(rhs).copied()
            );
        }
    };

    // Pass 1: cold propagation.
    let t0 = std::time::Instant::now();
    seq_sched.run(&mut seq_world);
    let seq_cold = t0.elapsed();
    let t1 = std::time::Instant::now();
    par_sched.run(&mut par_world);
    let par_cold = t1.elapsed();
    assert_worlds_bit_identical(&seq_world, &par_world, &seq_dyn, &par_dyn);
    assert_worlds_bit_identical(&seq_world, &par_world, &seq_stat, &par_stat);
    assert_worlds_bit_identical(&seq_world, &par_world, &seq_hier, &par_hier);

    // Pass 2: mutate every dynamic flat root and every hierarchy root.
    for (&s, &p) in seq_dyn.iter().zip(&par_dyn) {
        seq_world.get_mut::<Transform>(s).unwrap().translation.x += 1.25;
        par_world.get_mut::<Transform>(p).unwrap().translation.x += 1.25;
    }
    for i in (0..seq_hier.len()).step_by(3) {
        seq_world
            .get_mut::<Transform>(seq_hier[i])
            .unwrap()
            .translation
            .y -= 2.5;
        par_world
            .get_mut::<Transform>(par_hier[i])
            .unwrap()
            .translation
            .y -= 2.5;
        seq_world
            .get_mut::<RenderOrder2d>(seq_hier[i])
            .unwrap()
            .sub_order += 3.0;
        par_world
            .get_mut::<RenderOrder2d>(par_hier[i])
            .unwrap()
            .sub_order += 3.0;
    }
    let t2 = std::time::Instant::now();
    seq_sched.run(&mut seq_world);
    let seq_dyn_elapsed = t2.elapsed();
    let t3 = std::time::Instant::now();
    par_sched.run(&mut par_world);
    let par_dyn_elapsed = t3.elapsed();
    assert_worlds_bit_identical(&seq_world, &par_world, &seq_dyn, &par_dyn);
    assert_worlds_bit_identical(&seq_world, &par_world, &seq_stat, &par_stat);
    assert_worlds_bit_identical(&seq_world, &par_world, &seq_hier, &par_hier);
    eprintln!(
        "propagation_parity(11.5k): cold seq={seq_cold:?} par={par_cold:?}; dyn_move seq={seq_dyn_elapsed:?} par={par_dyn_elapsed:?}"
    );
}

#[test]
fn dangling_parent_marks_subtree_invalid_preserves_globals_and_recovers() {
    use nara_ecs::bevy_ecs::relationship::RelationshipHookMode;

    let mut world = World::new();
    register_spatial(&mut world);

    let valid_parent = world.spawn(Transform::from_xyz(10.0, 0.0, 0.0)).id();
    let new_parent = world.spawn(Transform::from_xyz(100.0, 0.0, 0.0)).id();
    let child = world
        .spawn((ChildOf(valid_parent), Transform::from_xyz(2.0, 3.0, 0.0)))
        .id();
    let grandchild = world
        .spawn((ChildOf(child), Transform::from_xyz(0.0, 4.0, 5.0)))
        .id();
    let leaf = world
        .spawn((ChildOf(valid_parent), Transform::from_xyz(1.0, 2.0, 3.0)))
        .id();
    let dead_parent = world.spawn_empty().id();
    world.despawn(dead_parent);

    let mut schedule = nara_ecs::Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);

    let assert_invariant = |world: &World, entities: &[Entity]| {
        let mut buf = Vec::new();
        for &entity in entities {
            assert_eq!(
                has_valid_spatial_ancestry(world, entity),
                hierarchy_into(world, entity, &mut buf),
                "has_valid_spatial_ancestry diverged from hierarchy_into for {entity:?}"
            );
        }
    };

    let all = [
        valid_parent,
        new_parent,
        child,
        grandchild,
        leaf,
        dead_parent,
    ];
    assert_invariant(&world, &all);
    assert!(has_valid_spatial_ancestry(&world, child));
    assert!(has_valid_spatial_ancestry(&world, grandchild));
    assert!(has_valid_spatial_ancestry(&world, leaf));
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(12.0, 3.0, 0.0)
    );
    assert_eq!(
        world
            .get::<GlobalTransform>(grandchild)
            .unwrap()
            .translation(),
        Vec3::new(12.0, 7.0, 5.0)
    );
    assert_eq!(
        world.get::<GlobalTransform>(leaf).unwrap().translation(),
        Vec3::new(11.0, 2.0, 3.0)
    );

    // Point both child (with grandchild) and leaf at the despawned parent (bypassing Bevy's
    // relationship cleanup hook as happens on deserialized/rollback edges) and edit their locals.
    world.entity_mut(child).remove::<ChildOf>();
    world
        .entity_mut(child)
        .insert_with_relationship_hook_mode(ChildOf(dead_parent), RelationshipHookMode::Skip);
    assert_eq!(
        world.get::<ChildOf>(child).map(ChildOf::parent),
        Some(dead_parent)
    );
    world.get_mut::<Transform>(child).unwrap().translation = Vec3::new(99.0, 99.0, 99.0);
    world.entity_mut(leaf).remove::<ChildOf>();
    world
        .entity_mut(leaf)
        .insert_with_relationship_hook_mode(ChildOf(dead_parent), RelationshipHookMode::Skip);
    assert_eq!(
        world.get::<ChildOf>(leaf).map(ChildOf::parent),
        Some(dead_parent)
    );
    world.get_mut::<Transform>(leaf).unwrap().translation = Vec3::new(50.0, 60.0, 70.0);

    schedule.run(&mut world);
    assert_invariant(&world, &all);
    assert!(!has_valid_spatial_ancestry(&world, child));
    assert!(!has_valid_spatial_ancestry(&world, grandchild));
    assert!(!has_valid_spatial_ancestry(&world, leaf));
    assert!(has_valid_spatial_ancestry(&world, valid_parent));
    // Subtree keeps prior GlobalTransforms instead of teleporting to origin.
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(12.0, 3.0, 0.0)
    );
    assert_eq!(
        world
            .get::<GlobalTransform>(grandchild)
            .unwrap()
            .translation(),
        Vec3::new(12.0, 7.0, 5.0)
    );
    assert_eq!(
        world.get::<GlobalTransform>(leaf).unwrap().translation(),
        Vec3::new(11.0, 2.0, 3.0)
    );

    // Reparenting child to a valid parent restores validity and propagates the subtree.
    world.entity_mut(child).insert(ChildOf(new_parent));
    // Detaching leaf (now a flat root) restores validity and propagates as a root.
    world.entity_mut(leaf).remove::<ChildOf>();

    schedule.run(&mut world);
    assert_invariant(&world, &all);
    assert!(has_valid_spatial_ancestry(&world, child));
    assert!(has_valid_spatial_ancestry(&world, grandchild));
    assert!(has_valid_spatial_ancestry(&world, leaf));
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(199.0, 99.0, 99.0)
    );
    assert_eq!(
        world
            .get::<GlobalTransform>(grandchild)
            .unwrap()
            .translation(),
        Vec3::new(199.0, 103.0, 104.0)
    );
    assert_eq!(
        world.get::<GlobalTransform>(leaf).unwrap().translation(),
        Vec3::new(50.0, 60.0, 70.0)
    );

    // Break child again, then recover by removing ChildOf instead of reparenting.
    world.entity_mut(child).remove::<ChildOf>();
    world
        .entity_mut(child)
        .insert_with_relationship_hook_mode(ChildOf(dead_parent), RelationshipHookMode::Skip);
    assert_eq!(
        world.get::<ChildOf>(child).map(ChildOf::parent),
        Some(dead_parent)
    );
    schedule.run(&mut world);
    assert_invariant(&world, &all);
    assert!(!has_valid_spatial_ancestry(&world, child));
    assert!(!has_valid_spatial_ancestry(&world, grandchild));
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(199.0, 99.0, 99.0)
    );

    world.entity_mut(child).remove::<ChildOf>();
    schedule.run(&mut world);
    assert_invariant(&world, &all);
    assert!(has_valid_spatial_ancestry(&world, child));
    assert!(has_valid_spatial_ancestry(&world, grandchild));
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(99.0, 99.0, 99.0)
    );
    assert_eq!(
        world
            .get::<GlobalTransform>(grandchild)
            .unwrap()
            .translation(),
        Vec3::new(99.0, 103.0, 104.0)
    );
}

#[test]
fn active_render_orders_saturates_on_zero_remove_and_rebuilds_on_restore() {
    use nara_ecs::Disabled;

    let mut world = World::new();
    register_spatial(&mut world);

    let active = world
        .spawn(RenderOrder2d {
            layer: 2,
            sub_order: 4.0,
            ..Default::default()
        })
        .id();
    let child = world.spawn(ChildOf(active)).id();
    let disabled = world
        .spawn((
            Disabled,
            RenderOrder2d {
                layer: 3,
                sub_order: 7.0,
                ..Default::default()
            },
        ))
        .id();
    let removable = world.spawn(RenderOrder2d::default()).id();
    assert_eq!(world.resource::<ActiveRenderOrders>().0, 3);

    // Manually zeroing the counter before removal must saturate at 0 instead of underflowing.
    world.resource_mut::<ActiveRenderOrders>().0 = 0;
    world.entity_mut(removable).remove::<RenderOrder2d>();
    assert_eq!(world.resource::<ActiveRenderOrders>().0, 0);

    // Modify a live RenderOrder2d while ActiveRenderOrders is out of sync, then restore.
    world.get_mut::<RenderOrder2d>(active).unwrap().sub_order = 12.5;
    restore_spatial(&mut world).unwrap();
    assert_eq!(world.resource::<ActiveRenderOrders>().0, 2);
    assert_eq!(effective_sub_order_2d(&world, child), 12.5);
    assert_eq!(
        world
            .get::<GlobalRenderOrder2d>(disabled)
            .unwrap()
            .sub_order,
        7.0
    );

    // Overshot counter must also be rebuilt down to the exact count on restore.
    world.resource_mut::<ActiveRenderOrders>().0 = 99;
    restore_spatial(&mut world).unwrap();
    assert_eq!(world.resource::<ActiveRenderOrders>().0, 2);
}
