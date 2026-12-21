use std::f32::consts::FRAC_PI_2;
use std::time::Duration;

use nara_app::{App, CoreStage, FixedUpdateSet, StartupStage};
use nara_core::{Quat, Vec3};
use nara_ecs::{DetectChanges, prelude::*};

use nara_scene::spatial::{
    ChildOf, GlobalTransform, InheritedVisibility, RenderOrder2d, SpatialFixedSet, SpatialPlugin,
    SpatialSet, Transform, Visibility, effective_sub_order_2d, propagate_spatial, register_spatial,
};

fn schedule() -> Schedule {
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule
}

#[test]
fn optional_order_is_sparse_and_cleans_the_final_removed_component() {
    use nara_scene::spatial::GlobalRenderOrder2d;

    let mut world = World::new();
    register_spatial(&mut world);
    let root = world.spawn(Transform::from_xyz(0.0, 0.0, 100.0)).id();
    let relay = world.spawn(ChildOf(root)).id();
    let leaf = world
        .spawn((ChildOf(relay), Transform::from_xy(2.0, 3.0)))
        .id();
    let mut propagation = schedule();
    propagation.run(&mut world);
    assert_eq!(world.query::<&RenderOrder2d>().iter(&world).count(), 0);
    assert_eq!(
        world.query::<&GlobalRenderOrder2d>().iter(&world).count(),
        0
    );
    world.entity_mut(root).insert(RenderOrder2d {
        sub_order: 1.25,
        ..Default::default()
    });
    world.entity_mut(leaf).insert(RenderOrder2d {
        layer: 4,
        sub_order: 0.75,
        sort_group: Some(7),
        ..Default::default()
    });
    propagation.run(&mut world);
    assert_eq!(effective_sub_order_2d(&world, leaf), 2.0);
    assert_eq!(effective_sub_order_2d(&world, relay), 1.25);
    assert_eq!(world.get::<GlobalRenderOrder2d>(leaf).unwrap().layer, 4);
    assert_eq!(
        world.get::<GlobalRenderOrder2d>(leaf).unwrap().sort_group,
        Some(7)
    );
    assert!(world.get::<GlobalRenderOrder2d>(relay).is_none());
    world.entity_mut(root).remove::<RenderOrder2d>();
    propagation.run(&mut world);
    assert!(world.get::<GlobalRenderOrder2d>(root).is_none());
    assert_eq!(effective_sub_order_2d(&world, leaf), 0.75);
    world.entity_mut(leaf).remove::<RenderOrder2d>();
    propagation.run(&mut world);
    assert!(world.get::<GlobalRenderOrder2d>(leaf).is_none());
    assert_eq!(effective_sub_order_2d(&world, leaf), 0.0);
    assert_eq!(
        world.query::<&GlobalRenderOrder2d>().iter(&world).count(),
        0
    );
}

#[test]
fn all_spatial_handoffs_are_strictly_ordered_without_optional_consumers() {
    use nara_app::ScheduleAmbiguityPolicy;
    use nara_scene::spatial::SpatialExtractSet;
    use nara_scene::{FloatingOrigin3d, WorldOriginRebase};

    #[derive(Component)]
    struct StartupProbe;

    for order in [false, true] {
        let mut app = App::new();
        app.set_all_schedules_ambiguity_policy(ScheduleAmbiguityPolicy::Error)
            .unwrap();
        app.add_plugin(SpatialPlugin).unwrap();
        let anchor = app
            .world_mut()
            .unwrap()
            .spawn((FloatingOrigin3d, Transform::from_xyz(8000.0, 2.0, 0.0)))
            .id();
        if order {
            app.world_mut()
                .unwrap()
                .entity_mut(anchor)
                .insert(RenderOrder2d::default());
        }
        app.add_systems(
            StartupStage::Scene,
            (
                (|mut commands: Commands| {
                    commands.spawn((StartupProbe, Transform::from_xy(1.0, 2.0)));
                })
                .in_set(SpatialSet::StartupSetup),
                (|poses: Query<&GlobalTransform, With<StartupProbe>>| {
                    assert_eq!(
                        poses.single().unwrap().translation(),
                        Vec3::new(1.0, 2.0, 0.0)
                    );
                })
                .in_set(SpatialSet::StartupReady),
            ),
        )
        .unwrap();
        app.add_systems(
            CoreStage::Extract,
            (|_poses: Query<&GlobalTransform>| {}).in_set(SpatialExtractSet::PublishViews),
        )
        .unwrap();
        for report in [
            app.inspect_schedule(StartupStage::Scene),
            app.inspect_schedule(CoreStage::FixedUpdate),
            app.inspect_schedule(CoreStage::PostUpdate),
            app.inspect_schedule(CoreStage::Extract),
            app.inspect_schedule(WorldOriginRebase),
        ] {
            let report = report.unwrap();
            assert!(report.ambiguities.is_empty(), "{report:#?}");
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        app.step_fixed(Duration::from_millis(16)).unwrap();
        if order {
            app.world_mut()
                .unwrap()
                .entity_mut(anchor)
                .remove::<RenderOrder2d>();
            app.update_with_delta(Duration::ZERO).unwrap();
        }
    }
}

#[test]
fn model_affines_round_trip_orthogonal_signed_and_collapsed_scales() {
    use nara_core::{Affine3A, Quat, Vec3};

    let rotation = Quat::from_rotation_x(0.42) * Quat::from_rotation_y(-0.25);
    for scale in [
        Vec3::new(-2.0, 3.0, 0.7),
        Vec3::new(0.0, 2.0, -3.0),
        Vec3::NEG_Y,
        Vec3::ZERO,
    ] {
        let affine = Affine3A::from_scale_rotation_translation(scale, rotation, Vec3::ONE);
        let transform = nara_scene::spatial::Transform::try_from_affine(affine).unwrap();
        assert!(transform.affine().abs_diff_eq(affine, 1.0e-5));
    }
}

#[test]
fn looking_at_aims_local_negative_z_and_rejects_degenerate_bases() {
    use nara_core::Vec3;

    let eye = Vec3::new(5.0, 3.8, 5.8);
    let target = Vec3::new(0.0, 0.35, 0.0);
    let camera = nara_scene::spatial::Transform::from_translation(eye)
        .try_looking_at(target, 2.0 * Vec3::Y)
        .unwrap();
    assert_eq!(camera.translation, eye);
    assert_eq!(camera.scale, Vec3::ONE);
    assert!(camera.rotation.is_normalized());
    assert!((camera.rotation * Vec3::NEG_Z).abs_diff_eq((target - eye).normalize(), 1e-6));
    assert!((camera.rotation * Vec3::X).dot(Vec3::Y).abs() < 1e-6);

    // Extreme finite magnitudes avoid subnormal-squared panics and f32 length_squared overflow.
    for (tiny_or_huge, expected_dir) in [
        (Vec3::new(4.5e-23, 0.0, 0.0), Vec3::X),
        (Vec3::new(1.0e20, 0.0, 0.0), Vec3::X),
    ] {
        let pose = nara_scene::spatial::Transform::from_translation(Vec3::ZERO)
            .try_looking_at(tiny_or_huge, Vec3::Y)
            .unwrap();
        assert!(pose.rotation.is_normalized());
        assert!((pose.rotation * Vec3::NEG_Z).abs_diff_eq(expected_dir, 1e-6));
    }
    let tiny_up = nara_scene::spatial::Transform::from_translation(Vec3::ZERO)
        .try_looking_at(Vec3::NEG_Z, Vec3::new(0.0, 4.5e-23, 0.0))
        .unwrap();
    assert!(tiny_up.rotation.is_normalized());
    assert!((tiny_up.rotation * Vec3::NEG_Z).abs_diff_eq(Vec3::NEG_Z, 1e-6));

    for (origin, target, up) in [
        (eye, eye, Vec3::Y),
        (eye, eye + Vec3::Y, Vec3::Y),
        (eye, eye - Vec3::Y, Vec3::Y),
        (eye, eye + Vec3::new(1e-5, 1.0, 0.0), Vec3::Y),
        (eye, target, Vec3::ZERO),
        (Vec3::NAN, target, Vec3::Y),
        (eye, Vec3::INFINITY, Vec3::Y),
        (eye, target, Vec3::NEG_INFINITY),
    ] {
        assert!(
            nara_scene::spatial::Transform::from_translation(origin)
                .try_looking_at(target, up)
                .is_none()
        );
    }
}

#[test]
fn mixed_hierarchy_composes_unified_affines_and_updates_reparented_branches() {
    use nara_ecs::{bevy_ecs::schedule::LogLevel, bevy_ecs::schedule::ScheduleBuildSettings};

    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let strict = || ScheduleBuildSettings {
        ambiguity_detection: LogLevel::Error,
        ..Default::default()
    };
    app.set_schedule_build_settings(StartupStage::Scene, strict())
        .unwrap();
    app.set_schedule_build_settings(CoreStage::FixedUpdate, strict())
        .unwrap();
    app.set_schedule_build_settings(CoreStage::PostUpdate, strict())
        .unwrap();
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn((
            Transform {
                translation: Vec3::new(2.0, 3.0, 4.0),
                rotation: Quat::from_xyzw(0.0, 0.0, 1.0, 1.0),
                scale: Vec3::new(2.0, 3.0, -4.0),
            },
            Visibility::Hidden,
        ))
        .id();
    let relay = world
        .spawn((Transform::from_xy(2.0, 0.0), ChildOf(parent)))
        .id();
    let child = world
        .spawn((
            Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)),
            ChildOf(relay),
        ))
        .id();
    let other = world
        .spawn(Transform::from_translation(Vec3::Z * 20.0))
        .id();

    app.update_with_delta(Duration::ZERO).unwrap();
    let translation = |app: &App| {
        app.world()
            .get::<GlobalTransform>(child)
            .unwrap()
            .translation()
    };
    assert!(translation(&app).abs_diff_eq(Vec3::new(-4.0, 9.0, -8.0), 1e-5));
    assert!(!app.world().get::<InheritedVisibility>(child).unwrap().get());
    let tick = |app: &App| {
        app.world()
            .entity(other)
            .get_ref::<GlobalTransform>()
            .unwrap()
            .last_changed()
    };
    let initial_tick = tick(&app);
    app.world_mut()
        .unwrap()
        .entity_mut(relay)
        .insert(ChildOf(other));
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(translation(&app), Vec3::new(3.0, 2.0, 23.0));
    assert!(app.world().get::<InheritedVisibility>(child).unwrap().get());
    app.world_mut()
        .unwrap()
        .entity_mut(other)
        .remove::<Transform>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(translation(&app), Vec3::new(3.0, 2.0, 3.0));
    assert_ne!(tick(&app), initial_tick);
    let removed_tick = tick(&app);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(tick(&app), removed_tick);
}

#[test]
fn required_components_compose_affine_depth_and_visibility_through_a_bare_node() {
    let mut world = World::new();
    let root = world
        .spawn((
            Transform {
                translation: Vec3::new(10.0, 4.0, 0.0),
                rotation: Quat::from_rotation_z(FRAC_PI_2),
                scale: Vec3::new(2.0, 3.0, 1.0),
            },
            RenderOrder2d {
                sub_order: 5.0,
                ..Default::default()
            },
            Visibility::Hidden,
        ))
        .id();
    let group = world.spawn(ChildOf(root)).id();
    let child = world
        .spawn((
            Transform {
                scale: Vec3::new(0.5, 2.0, 1.0),
                ..Transform::from_xy(1.0, 2.0)
            },
            RenderOrder2d {
                sub_order: -2.0,
                ..Default::default()
            },
            ChildOf(group),
        ))
        .id();
    let override_visibility = world.spawn((Visibility::Visible, ChildOf(child))).id();

    assert_eq!(
        world.get::<GlobalTransform>(child),
        Some(&GlobalTransform::IDENTITY)
    );
    assert!(world.get::<Visibility>(child).is_none());
    assert!(world.get::<InheritedVisibility>(child).is_some());

    register_spatial(&mut world);
    schedule().run(&mut world);

    let global = world.get::<GlobalTransform>(child).unwrap();
    assert!(
        global
            .translation()
            .abs_diff_eq(Vec3::new(4.0, 6.0, 0.0), 1e-5)
    );
    assert!(
        global
            .matrix()
            .transform_point3(Vec3::X)
            .abs_diff_eq(Vec3::new(4.0, 7.0, 0.0), 1e-5)
    );
    assert_eq!(effective_sub_order_2d(&world, child), 3.0);
    assert_eq!(
        world.get::<InheritedVisibility>(child),
        Some(&InheritedVisibility::HIDDEN)
    );
    assert!(
        world
            .get::<InheritedVisibility>(override_visibility)
            .unwrap()
            .get()
    );
    assert!(world.get::<GlobalTransform>(group).is_none());
}

#[test]
fn same_frame_reparent_and_detach_update_a_bare_branch_and_respect_linked_despawn() {
    let mut world = World::new();
    register_spatial(&mut world);
    let mut schedule = schedule();
    let old_parent = world.spawn(Transform::from_xy(3.0, 0.0)).id();
    let new_parent = world
        .spawn((Transform::from_xy(20.0, 0.0), Visibility::Hidden))
        .id();
    let group = world.spawn(ChildOf(old_parent)).id();
    let child = world
        .spawn((Transform::from_xy(2.0, 0.0), ChildOf(group)))
        .id();
    schedule.run(&mut world);

    world.entity_mut(group).insert(ChildOf(new_parent));
    world.entity_mut(group).insert(ChildOf(old_parent));
    world.entity_mut(group).insert(ChildOf(new_parent));
    assert!(world.despawn(old_parent));
    world.clear_trackers();
    world.clear_trackers();
    schedule.run(&mut world);

    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(22.0, 0.0, 0.0)
    );
    assert!(!world.get::<InheritedVisibility>(child).unwrap().get());

    world.entity_mut(group).remove::<ChildOf>();
    world.clear_trackers();
    world.clear_trackers();
    schedule.run(&mut world);
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(2.0, 0.0, 0.0)
    );
    assert!(world.get::<InheritedVisibility>(child).unwrap().get());

    assert!(world.despawn(group));
    schedule.run(&mut world);
    assert!(world.get_entity(child).is_err());
    assert!(world.get_entity(new_parent).is_ok());
}

#[test]
fn fixed_and_frame_passes_observe_edits_and_removal_without_rewriting_clean_outputs() {
    #[derive(Component)]
    struct OtherArchetype;

    let mut world = World::new();
    register_spatial(&mut world);
    let mut fixed = schedule();
    let mut post_update = schedule();
    let parent = world.spawn(Transform::from_xy(4.0, 0.0)).id();
    let child = world
        .spawn((Transform::from_xy(1.0, 0.0), ChildOf(parent)))
        .id();
    let unrelated = world.spawn(Transform::from_xy(99.0, 0.0)).id();
    fixed.run(&mut world);
    let global_tick = |world: &World, entity: Entity| {
        world
            .entity(entity)
            .get_ref::<GlobalTransform>()
            .unwrap()
            .last_changed()
    };
    let untouched_since = global_tick(&world, unrelated);

    world.get_mut::<Transform>(parent).unwrap().translation.x = 7.0;
    world.entity_mut(parent).insert(Visibility::Hidden);
    world.get_mut::<Transform>(child).unwrap().translation.x = 2.0;
    world.entity_mut(parent).insert(OtherArchetype);
    post_update.run(&mut world);
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(9.0, 0.0, 0.0)
    );
    assert!(!world.get::<InheritedVisibility>(child).unwrap().get());

    let settled_since = global_tick(&world, child);
    fixed.run(&mut world);
    post_update.run(&mut world);
    assert_eq!(global_tick(&world, child), settled_since);
    assert_eq!(global_tick(&world, unrelated), untouched_since);

    world.entity_mut(parent).remove::<(Transform, Visibility)>();
    fixed.run(&mut world);
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(2.0, 0.0, 0.0)
    );
    assert!(world.get::<InheritedVisibility>(child).unwrap().get());
    let removed_since = global_tick(&world, child);
    post_update.run(&mut world);
    assert_eq!(global_tick(&world, child), removed_since);
}

#[test]
fn cyclic_branch_is_recomputed_after_detaching_the_cycle() {
    let mut world = World::new();
    register_spatial(&mut world);
    let mut schedule = schedule();
    let parent = world.spawn(Transform::from_xy(3.0, 0.0)).id();
    let child = world
        .spawn((Transform::from_xy(2.0, 0.0), ChildOf(parent)))
        .id();
    schedule.run(&mut world);

    world.entity_mut(parent).insert(ChildOf(child));
    world.get_mut::<Transform>(child).unwrap().translation.x = 8.0;
    schedule.run(&mut world);
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(5.0, 0.0, 0.0)
    );

    world.entity_mut(parent).remove::<ChildOf>();
    schedule.run(&mut world);
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(11.0, 0.0, 0.0)
    );
}

#[test]
fn plugin_propagates_startup_and_both_fixed_boundaries() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(Transform::from_xy(1.0, 0.0))
        .id();
    app.add_systems(
        StartupStage::Tooling,
        move |globals: Query<&GlobalTransform>| {
            assert_eq!(globals.get(entity).unwrap().translation(), Vec3::X);
        },
    )
    .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (
            (move |mut commands: Commands| {
                commands.entity(entity).insert(Transform::from_xy(2.0, 0.0));
            })
            .in_set(FixedUpdateSet::Prepare),
            (move |mut commands: Commands, globals: Query<&GlobalTransform>| {
                assert_eq!(globals.get(entity).unwrap().translation().x, 2.0);
                commands.entity(entity).insert(Transform::from_xy(3.0, 0.0));
            })
            .in_set(FixedUpdateSet::Simulate),
            (move |globals: Query<&GlobalTransform>| {
                assert_eq!(globals.get(entity).unwrap().translation().x, 3.0);
            })
            .in_set(FixedUpdateSet::Finalize)
            .after(SpatialFixedSet::Propagate),
        ),
    )
    .unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
}

#[test]
fn post_update_systems_observe_deferred_parent_and_visibility_edits() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_xy(3.0, 0.0)).id();
    let child = world.spawn(Transform::from_xy(2.0, 0.0)).id();

    app.add_systems(
        CoreStage::PostUpdate,
        (
            (move |mut commands: Commands| {
                commands.entity(parent).insert(Visibility::Hidden);
                commands.entity(child).insert(ChildOf(parent));
            })
            .before(SpatialSet::SpatialPropagateInitial),
            (move |spatial: Query<(&GlobalTransform, &InheritedVisibility)>| {
                let (global, visibility) = spatial.get(child).unwrap();
                assert_eq!(global.translation(), Vec3::new(5.0, 0.0, 0.0));
                assert!(!visibility.get());
            })
            .after(SpatialSet::SpatialPropagateInitial),
        ),
    )
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
}
