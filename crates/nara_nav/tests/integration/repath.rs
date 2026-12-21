use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::{Vec2, Vec3};
use nara_ecs::Entity;
use nara_nav::{
    MotionMode, Nav2dPlugin, Nav3dPlugin, NavAgent2d, NavAgent3d, NavAreaId, NavAreaMask,
    NavMesh2dAsset, NavMesh2dQuery, NavMesh3dAsset, NavMesh3dQuery, NavPathStatus, NavQueryFilter,
    NavRepathConfig, TiledNavMesh3d,
};
use nara_scene::spatial::Transform;
use std::sync::Arc;

fn xyz(p: Vec2) -> Vec3 {
    Vec3::new(p.x, 0., p.y)
}

fn surfaces(app: &mut App, tiled: bool) {
    let vertices = [Vec2::ZERO, Vec2::X * 12., Vec2::splat(12.), Vec2::Y * 12.];
    let faces = vec![[0, 1, 2], [0, 2, 3]];
    let flat = NavMesh2dAsset::new(vertices.to_vec(), faces.clone()).unwrap();
    let spatial = NavMesh3dAsset::new(vertices.map(xyz).to_vec(), faces).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(NavMesh2dQuery::new(Arc::new(flat)).unwrap());
    if tiled {
        world.insert_resource(TiledNavMesh3d::from_mesh(Default::default(), &spatial).unwrap());
    } else {
        world.insert_resource(NavMesh3dQuery::new(Arc::new(spatial)).unwrap());
    }
}

// Run XY and XYZ side by side with externally driven poses and identical stable order.
fn fixture(count: usize, tiled: bool) -> (App, Vec<(Entity, Entity)>) {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin, Nav3dPlugin))
        .unwrap();
    populate(app, count, tiled)
}

fn populate(mut app: App, count: usize, tiled: bool) -> (App, Vec<(Entity, Entity)>) {
    surfaces(&mut app, tiled);
    let mut entities: Vec<_> = (0..count)
        .map(|_| {
            let world = app.world_mut().unwrap();
            let flat = world
                .spawn((
                    Transform::from_xy(1., 1.),
                    NavAgent2d::autonomous(Vec2::splat(6.))
                        .with_radius(0.)
                        .with_motion_mode(MotionMode::Velocity)
                        .with_auto_repath(false),
                ))
                .id();
            let spatial = world
                .spawn((
                    Transform::from_translation(xyz(Vec2::ONE)),
                    NavAgent3d::autonomous(xyz(Vec2::splat(6.)))
                        .with_radius(0.)
                        .with_motion_mode(MotionMode::Velocity)
                        .with_auto_repath(false),
                ))
                .id();
            (flat, spatial)
        })
        .collect();
    entities.sort_unstable();
    (app, entities)
}

fn step(app: &mut App) {
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
}

fn assert_path(app: &App, id: (Entity, Entity), expected: bool) {
    assert_eq!(
        app.world().get::<NavAgent2d>(id.0).unwrap().has_path(),
        expected
    );
    assert_eq!(
        app.world().get::<NavAgent3d>(id.1).unwrap().has_path(),
        expected
    );
}

#[test]
fn each_standalone_plugin_defaults_to_32_after_config_removal() {
    for spatial in [false, true] {
        let mut app = App::new();
        if spatial {
            app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
        } else {
            app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
        }
        let (mut app, ids) = populate(app, 33, false);
        app.world_mut()
            .unwrap()
            .remove_resource::<NavRepathConfig>();
        step(&mut app);
        for (index, id) in ids.into_iter().enumerate() {
            let served = if spatial {
                app.world().get::<NavAgent3d>(id.1).unwrap().has_path()
            } else {
                app.world().get::<NavAgent2d>(id.0).unwrap().has_path()
            };
            assert_eq!(served, index < 32);
        }
    }
}

#[test]
fn changing_policy_between_planners_affects_both_on_the_next_tick() {
    use nara_ecs::{IntoScheduleConfigs, ResMut};
    use nara_nav::{Nav2dUpdateSet, Nav3dUpdateSet};
    let (mut app, ids) = fixture(36, false);
    app.add_systems(
        nara_app::CoreStage::FixedUpdate,
        (|mut policy: ResMut<NavRepathConfig>| *policy = NavRepathConfig::new(2))
            .after(Nav2dUpdateSet)
            .before(Nav3dUpdateSet),
    )
    .unwrap();
    for count in [32, 34, 36] {
        step(&mut app);
        for (index, &id) in ids.iter().enumerate() {
            assert_path(&app, id, index < count);
        }
    }
}

#[test]
fn configured_repath_throughput_matches_both_fixed_tick_queues() {
    for (limit, ticks) in [(32, 32), (256, 4)] {
        let (mut app, ids) = fixture(1024, false);
        if limit != 32 {
            app.world_mut()
                .unwrap()
                .insert_resource(NavRepathConfig::new(limit));
        }
        for tick in 1..=ticks {
            step(&mut app);
            for (index, &id) in ids.iter().enumerate() {
                assert_path(&app, id, index < tick * limit);
            }
        }
    }
    let (mut app, ids) = fixture(2, false);
    app.world_mut()
        .unwrap()
        .resource_mut::<NavRepathConfig>()
        .searches_per_tick = 0;
    step(&mut app);
    assert_path(&app, ids[0], true);
    assert_path(&app, ids[1], false);
}

#[test]
fn zero_acceleration_reaches_the_same_speed_in_both_dimensions_from_rest() {
    let (mut app, ids) = fixture(1, false);
    let id = ids[0];
    let world = app.world_mut().unwrap();
    let mut xy = world.get_mut::<NavAgent2d>(id.0).unwrap();
    xy.speed = 4.0;
    xy.acceleration = 0.0;
    assert_eq!(xy.path_status(), NavPathStatus::Pending);
    let mut xz = world.get_mut::<NavAgent3d>(id.1).unwrap();
    xz.speed = 4.0;
    xz.acceleration = 0.0;
    xz.stopping_distance = 0.0;
    assert_eq!(xz.path_status(), NavPathStatus::Pending);
    step(&mut app);
    let xy = app.world().get::<NavAgent2d>(id.0).unwrap();
    let xz = app.world().get::<NavAgent3d>(id.1).unwrap();
    assert_eq!(xy.path_status(), NavPathStatus::Following);
    assert_eq!(xz.path_status(), NavPathStatus::Following);
    assert!((xy.velocity().length() - 4.0).abs() < 1e-5);
    assert!(xyz(xy.velocity()).abs_diff_eq(xz.velocity(), 1e-5));
}

#[test]
fn area_cost_edits_keep_valid_routes_moving_until_admission_in_all_planners() {
    for tiled in [false, true] {
        let (mut app, ids) = fixture(96, tiled);
        // A short central strip and two longer lanes. The pulled path must leave the strip
        // when its area becomes expensive, even though all faces remain traversable.
        let vertices: Vec<_> = (0..=4)
            .flat_map(|y| (0..=8).map(move |x| Vec2::new(x as f32, y as f32)))
            .collect();
        let mut faces = Vec::new();
        let mut areas = Vec::new();
        for y in 0..4 {
            for x in 0..8 {
                let a = y * 9 + x;
                faces.extend([[a, a + 1, a + 10], [a, a + 10, a + 9]]);
                areas.extend([NavAreaId(u8::from(y == 1)); 2]);
            }
        }
        let flat = NavMesh2dAsset::new(vertices.clone(), faces.clone())
            .unwrap()
            .with_navigation(areas.clone(), [1.; 64], vec![])
            .unwrap();
        let spatial = NavMesh3dAsset::new(vertices.into_iter().map(xyz).collect(), faces)
            .unwrap()
            .with_areas(areas, [1.; 64])
            .unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(NavMesh2dQuery::new(Arc::new(flat)).unwrap());
        if tiled {
            world.insert_resource(TiledNavMesh3d::from_mesh(Default::default(), &spatial).unwrap());
        } else {
            world.insert_resource(NavMesh3dQuery::new(Arc::new(spatial)).unwrap());
        }
        let start = Vec2::new(0.5, 1.5);
        let goal = Vec2::new(7.5, 1.5);
        for &id in &ids {
            world.get_mut::<Transform>(id.0).unwrap().set_xy(start);
            world.get_mut::<Transform>(id.1).unwrap().translation = xyz(start);
            let mut flat = world.get_mut::<NavAgent2d>(id.0).unwrap();
            flat.set_destination(goal);
            flat.auto_repath = true;
            let mut spatial = world.get_mut::<NavAgent3d>(id.1).unwrap();
            spatial.set_destination(xyz(goal));
            spatial.auto_repath = true;
        }
        for _ in 0..3 {
            step(&mut app);
        }
        for &id in &ids {
            assert_eq!(
                app.world().get::<NavAgent2d>(id.0).unwrap().remaining(),
                &[goal]
            );
            assert_eq!(
                app.world().get::<NavAgent3d>(id.1).unwrap().remaining(),
                &[xyz(goal)]
            );
        }
        let world = app.world_mut().unwrap();
        let mut filter = NavQueryFilter::default();
        filter.set_area_cost(NavAreaId(1), 50.).unwrap();
        world
            .resource_mut::<NavMesh2dQuery>()
            .set_filter(filter.clone());
        if tiled {
            world.resource_mut::<TiledNavMesh3d>().set_filter(filter);
        } else {
            world.resource_mut::<NavMesh3dQuery>().set_filter(filter);
        }
        for expected in [32, 64, 96] {
            step(&mut app);
            let mut switched = [0, 0];
            for &id in &ids {
                let flat = app.world().get::<NavAgent2d>(id.0).unwrap();
                let spatial = app.world().get::<NavAgent3d>(id.1).unwrap();
                assert_eq!(flat.path_status(), NavPathStatus::Following);
                assert_eq!(spatial.path_status(), NavPathStatus::Following);
                assert!(flat.velocity().length() > 0. && spatial.velocity().length() > 0.);
                switched[0] += usize::from(flat.remaining().iter().any(|p| p.y != start.y));
                switched[1] += usize::from(spatial.remaining().iter().any(|p| p.z != start.y));
            }
            assert_eq!(switched, [expected; 2], "tiled={tiled}");
        }
        // A policy edit can close an existing corridor even when the surface stamp is unchanged.
        for &id in &ids {
            let world = app.world_mut().unwrap();
            world.get_mut::<NavAgent2d>(id.0).unwrap().area_mask = NavAreaMask::NONE;
            world.get_mut::<NavAgent3d>(id.1).unwrap().area_mask = NavAreaMask::NONE;
        }
        step(&mut app);
        for &id in &ids {
            assert_path(&app, id, false);
        }
    }
}

#[test]
fn tightening_snap_rejects_old_projected_goals_and_starts_in_all_planners() {
    for tiled in [false, true] {
        for start_outside in [false, true] {
            let (mut app, ids) = fixture(1, tiled);
            let id = ids[0];
            let world = app.world_mut().unwrap();
            let outside = Vec2::new(-0.4, 3.);
            if start_outside {
                world.get_mut::<Transform>(id.0).unwrap().set_xy(outside);
                world.get_mut::<Transform>(id.1).unwrap().translation = xyz(outside);
            } else {
                world
                    .get_mut::<NavAgent2d>(id.0)
                    .unwrap()
                    .set_destination(outside);
                world
                    .get_mut::<NavAgent3d>(id.1)
                    .unwrap()
                    .set_destination(xyz(outside));
            }
            step(&mut app);
            assert_path(&app, id, true);
            let world = app.world_mut().unwrap();
            world.get_mut::<NavAgent2d>(id.0).unwrap().max_snap_distance = 0.05;
            world.get_mut::<NavAgent3d>(id.1).unwrap().max_snap_distance = 0.05;
            step(&mut app);
            let flat = app.world().get::<NavAgent2d>(id.0).unwrap().path_status();
            let spatial = app.world().get::<NavAgent3d>(id.1).unwrap().path_status();
            if start_outside {
                assert_eq!([flat, spatial], [NavPathStatus::WaitingForSurface; 2]);
            } else {
                assert_eq!(flat, NavPathStatus::Partial);
                assert_eq!(
                    spatial,
                    if tiled {
                        NavPathStatus::Unreachable
                    } else {
                        NavPathStatus::Partial
                    }
                );
            }
        }
    }
}

#[test]
fn explicit_repath_after_teleport_cannot_keep_a_stale_arrival_or_active_route() {
    for tiled in [false, true] {
        for arrived in [true, false] {
            let (mut app, ids) = fixture(1, tiled);
            let id = ids[0];
            step(&mut app);
            if arrived {
                let world = app.world_mut().unwrap();
                world
                    .get_mut::<Transform>(id.0)
                    .unwrap()
                    .set_xy(Vec2::splat(6.));
                world.get_mut::<Transform>(id.1).unwrap().translation = xyz(Vec2::splat(6.));
                step(&mut app);
                assert_eq!(
                    app.world().get::<NavAgent2d>(id.0).unwrap().path_status(),
                    NavPathStatus::Arrived
                );
                assert_eq!(
                    app.world().get::<NavAgent3d>(id.1).unwrap().path_status(),
                    NavPathStatus::Arrived
                );
            }
            let world = app.world_mut().unwrap();
            world
                .get_mut::<Transform>(id.0)
                .unwrap()
                .set_xy(Vec2::splat(100.));
            world.get_mut::<Transform>(id.1).unwrap().translation = xyz(Vec2::splat(100.));
            world.get_mut::<NavAgent2d>(id.0).unwrap().request_repath();
            world.get_mut::<NavAgent3d>(id.1).unwrap().request_repath();
            step(&mut app);
            assert_path(&app, id, false);
            assert_eq!(
                app.world().get::<NavAgent2d>(id.0).unwrap().path_status(),
                NavPathStatus::WaitingForSurface
            );
            assert_eq!(
                app.world().get::<NavAgent3d>(id.1).unwrap().path_status(),
                NavPathStatus::WaitingForSurface
            );
        }
    }
}

#[test]
fn planar_default_filter_revision_stops_closed_routes_and_keeps_cost_only_edits() {
    let (mut app, ids) = fixture(1, false);
    let id = ids[0];
    step(&mut app);
    let status = |app: &App| app.world().get::<NavAgent2d>(id.0).unwrap().path_status();
    let mut filter = NavQueryFilter::default();
    filter.set_area_cost(nara_nav::NavAreaId(0), 2.0).unwrap();
    let install = |app: &mut App, filter| {
        app.world_mut()
            .unwrap()
            .resource_mut::<NavMesh2dQuery>()
            .set_filter(filter)
    };
    install(&mut app, filter.clone());
    step(&mut app);
    assert_eq!(status(&app), NavPathStatus::Following);
    filter.area_mask = NavAreaMask::NONE;
    install(&mut app, filter);
    step(&mut app);
    assert_eq!(status(&app), NavPathStatus::Invalidated);
    app.world_mut()
        .unwrap()
        .get_mut::<NavAgent2d>(id.0)
        .unwrap()
        .request_repath();
    step(&mut app);
    assert_eq!(status(&app), NavPathStatus::WaitingForSurface);
    install(&mut app, NavQueryFilter::default());
    step(&mut app);
    assert_eq!(status(&app), NavPathStatus::Following);
}

#[test]
fn planar_filter_can_close_an_area_already_traversed_on_the_current_segment() {
    use nara_nav::NavAreaId;

    let (mut app, ids) = fixture(1, false);
    let id = ids[0];
    let mesh = NavMesh2dAsset::new(
        vec![
            Vec2::ZERO,
            Vec2::X * 12.0,
            Vec2::splat(12.0),
            Vec2::Y * 12.0,
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap()
    .with_navigation(vec![NavAreaId(0), NavAreaId(1)], [1.0; 64], Vec::new())
    .unwrap();
    let start = Vec2::new(1.0, 2.0);
    let goal = Vec2::new(10.0, 2.0);
    let world = app.world_mut().unwrap();
    world.insert_resource(NavMesh2dQuery::new(Arc::new(mesh)).unwrap());
    world.get_mut::<Transform>(id.0).unwrap().set_xy(start);
    world
        .get_mut::<NavAgent2d>(id.0)
        .unwrap()
        .set_destination(goal);
    step(&mut app);
    let agent = app.world().get::<NavAgent2d>(id.0).unwrap();
    assert_eq!(agent.remaining(), &[goal]);

    let world = app.world_mut().unwrap();
    world
        .get_mut::<Transform>(id.0)
        .unwrap()
        .set_xy(Vec2::new(4.0, 2.0));
    let mut filter = NavQueryFilter::default();
    filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
    world.resource_mut::<NavMesh2dQuery>().set_filter(filter);
    step(&mut app);
    let agent = app.world().get::<NavAgent2d>(id.0).unwrap();
    assert_eq!(agent.path_status(), NavPathStatus::Following);
    assert!(agent.velocity().x > 0.0);
}

#[test]
fn disabled_auto_repath_honors_policy_and_explicit_requests_but_stops_on_surface_loss() {
    for tiled in [false, true] {
        let (mut app, entities) = fixture(1, tiled);
        let id = entities[0];
        step(&mut app);
        assert_path(&app, id, true);
        for action in 0..4 {
            surfaces(&mut app, tiled);
            step(&mut app);
            step(&mut app);
            assert_path(&app, id, false);
            let world = app.world_mut().unwrap();
            let mut flat = world.get_mut::<NavAgent2d>(id.0).unwrap();
            match action {
                0 => flat.area_mask = NavAreaMask(1),
                1 => flat.max_snap_distance = 0.125,
                2 => flat.request_repath(),
                _ => flat.set_destination(Vec2::splat(7.)),
            }
            let mut spatial = world.get_mut::<NavAgent3d>(id.1).unwrap();
            match action {
                0 => spatial.area_mask = NavAreaMask(1),
                1 => spatial.max_snap_distance = 0.125,
                2 => spatial.request_repath(),
                _ => spatial.set_destination(xyz(Vec2::splat(7.))),
            }
            step(&mut app);
            assert_path(&app, id, true);
        }
    }
}

#[test]
fn losing_the_last_surface_does_not_turn_an_invalid_route_into_a_new_request() {
    for tiled in [false, true] {
        let (mut app, ids) = fixture(1, tiled);
        step(&mut app);
        assert_path(&app, ids[0], true);
        let world = app.world_mut().unwrap();
        world.insert_resource(NavMesh2dQuery::default());
        world.insert_resource(NavMesh3dQuery::default());
        world.remove_resource::<TiledNavMesh3d>();
        step(&mut app);
        assert_path(&app, ids[0], false);
        surfaces(&mut app, tiled);
        step(&mut app);
        assert_path(&app, ids[0], false);
    }
}

fn track(app: &mut App, entities: &[(Entity, Entity)], tick: usize) -> Vec<bool> {
    let goal = Vec2::new(6. + (tick % 32) as f32 * 0.125, 3.);
    let position = Vec2::new(1.0 + (tick % 32) as f32 * 0.0625, 1.0);
    let world = app.world_mut().unwrap();
    for &id in entities {
        world.get_mut::<Transform>(id.0).unwrap().set_xy(position);
        world.get_mut::<Transform>(id.1).unwrap().translation = xyz(position);
        let mut flat = world.get_mut::<NavAgent2d>(id.0).unwrap();
        flat.set_destination(Vec2::splat(5.));
        flat.set_destination(goal);
        let mut spatial = world.get_mut::<NavAgent3d>(id.1).unwrap();
        spatial.set_destination(xyz(Vec2::splat(5.)));
        spatial.set_destination(xyz(goal));
    }
    step(app);
    let served: Vec<_> = entities
        .iter()
        .map(|&id| {
            let flat = app.world().get::<NavAgent2d>(id.0).unwrap();
            let spatial = app.world().get::<NavAgent3d>(id.1).unwrap();
            assert_eq!(flat.has_path(), spatial.has_path());
            if flat.has_path() {
                assert_eq!(flat.remaining().last(), Some(&goal));
                assert_eq!(spatial.remaining().last(), Some(&xyz(goal)));
            } else {
                assert_eq!(flat.path_status(), NavPathStatus::Pending);
                assert_eq!(spatial.path_status(), NavPathStatus::Pending);
            }
            flat.has_path()
        })
        .collect();
    assert_eq!(
        served.iter().filter(|&&s| s).count(),
        app.world().resource::<NavRepathConfig>().searches_per_tick
    );
    served
}

#[test]
fn first_search_precedes_repeat_requests_and_deferred_agents_keep_their_place() {
    for tiled in [false, true] {
        let (mut app, ids) = fixture(33, tiled);
        let newcomer = ids[32];
        let toggle = |app: &mut App, enabled| {
            let world = app.world_mut().unwrap();
            world.get_mut::<NavAgent2d>(newcomer.0).unwrap().enabled = enabled;
            world.get_mut::<NavAgent3d>(newcomer.1).unwrap().enabled = enabled;
        };
        toggle(&mut app, false);
        step(&mut app);
        toggle(&mut app, true);
        let served = track(&mut app, &ids, 1);
        assert!(served[32]);
        assert!(served[..31].iter().all(|&v| v));
        assert!(!served[31]);
        assert!(track(&mut app, &ids, 2)[31]);
    }
}

#[test]
fn moving_targets_are_coalesced_and_served_in_every_budget_window() {
    for tiled in [false, true] {
        for count in [33_usize, 64, 97] {
            let (mut app, ids) = fixture(count, tiled);
            let trace: Vec<_> = (0..count).map(|tick| track(&mut app, &ids, tick)).collect();
            for index in 0..count {
                assert_eq!(
                    trace.iter().filter(|tick| tick[index]).count(),
                    32,
                    "agent {index}/{count}, tiled={tiled}"
                );
            }
            for window in trace.windows(count.div_ceil(32)) {
                for i in 0..count {
                    assert!(
                        window.iter().any(|tick| tick[i]),
                        "agent {i}/{count}, tiled={tiled}"
                    );
                }
            }
        }
    }
}

#[cfg(feature = "rollback")]
mod rollback {
    use super::*;
    use nara_input::replay::CanonicalDigest;
    use nara_nav::rollback::{NavCheckpoint2d, NavCheckpoint3d};

    fn digest(app: &App, ids: &[(Entity, Entity)]) -> [u8; 32] {
        let world = app.world();
        let mut digest = CanonicalDigest::new("nav.scheduler");
        let ordinal = |e| {
            ids.iter()
                .position(|&(flat, spatial)| flat == e || spatial == e)
                .map(|i| i as u64)
        };
        NavCheckpoint2d::write_digest(world, ordinal, &mut digest).unwrap();
        NavCheckpoint3d::write_digest(world, ordinal, &mut digest).unwrap();
        for &id in ids {
            world
                .get::<NavAgent2d>(id.0)
                .unwrap()
                .write_checkpoint_digest(world.get_resource(), &mut digest)
                .unwrap();
            world
                .get::<NavAgent3d>(id.1)
                .unwrap()
                .write_checkpoint_digest(world.get_resource(), world.get_resource(), &mut digest)
                .unwrap();
        }
        digest.finish()
    }

    #[test]
    fn restoring_absent_config_discards_the_abandoned_ticks_latched_policy() {
        let (mut app, ids) = fixture(33, false);
        app.world_mut()
            .unwrap()
            .remove_resource::<NavRepathConfig>();
        let clock = app.capture_fixed_clock().unwrap();
        let xy = NavCheckpoint2d::capture(app.world(), |_| true);
        let xyz = NavCheckpoint3d::capture(app.world(), |_| true);
        let before = digest(&app, &ids);
        let first = ids[0];
        let agents = (
            app.world().get::<NavAgent2d>(first.0).unwrap().clone(),
            app.world().get::<NavAgent3d>(first.1).unwrap().clone(),
        );
        app.world_mut()
            .unwrap()
            .insert_resource(NavRepathConfig::new(1));
        step(&mut app);
        assert_path(&app, first, true);
        assert_path(&app, ids[1], false);
        app.restore_fixed_clock(clock).unwrap();
        let world = app.world_mut().unwrap();
        xy.restore(world);
        xyz.restore(world);
        for &id in &ids {
            world.entity_mut(id.0).insert(agents.0.clone());
            world.entity_mut(id.1).insert(agents.1.clone());
        }
        assert!(!world.contains_resource::<NavRepathConfig>());
        assert_eq!(digest(&app, &ids), before);
        step(&mut app);
        for (index, &id) in ids.iter().enumerate() {
            assert_path(&app, id, index < 32);
        }
    }

    #[test]
    fn restore_under_pressure_replays_identical_service_and_digest_bytes() {
        for tiled in [false, true] {
            for (count, limit) in [(33, 32), (64, 32), (64, 17)] {
                let (mut app, ids) = fixture(count, tiled);
                app.world_mut()
                    .unwrap()
                    .insert_resource(NavRepathConfig::new(limit));
                track(&mut app, &ids, 0);
                let clock = app.capture_fixed_clock().unwrap();
                let xy = NavCheckpoint2d::capture(app.world(), |_| true);
                let xyz = NavCheckpoint3d::capture(app.world(), |_| true);
                let agents: Vec<_> = ids
                    .iter()
                    .map(|&id| {
                        (
                            id,
                            *app.world().get::<Transform>(id.0).unwrap(),
                            *app.world().get::<Transform>(id.1).unwrap(),
                            app.world().get::<NavAgent2d>(id.0).unwrap().clone(),
                            app.world().get::<NavAgent3d>(id.1).unwrap().clone(),
                        )
                    })
                    .collect();
                let saved = digest(&app, &ids);
                let replay = |app: &mut App| {
                    (1..6)
                        .map(|tick| (track(app, &ids, tick), digest(app, &ids)))
                        .collect::<Vec<_>>()
                };
                let expected = replay(&mut app);
                app.restore_fixed_clock(clock).unwrap();
                let world = app.world_mut().unwrap();
                for (id, xy_pose, xyz_pose, flat, spatial) in agents {
                    world.entity_mut(id.0).insert((xy_pose, flat));
                    world.entity_mut(id.1).insert((xyz_pose, spatial));
                }
                world.insert_resource(NavRepathConfig::new(1));
                xy.restore(world);
                xyz.restore(world);
                assert_eq!(digest(&app, &ids), saved);
                assert_eq!(replay(&mut app), expected);
            }
        }
    }
}

#[test]
fn off_surface_starts_share_the_projection_budget_with_valid_requests() {
    for tiled in [false, true] {
        let (mut app, entities) = fixture(65, tiled);
        let world = app.world_mut().unwrap();
        for &id in &entities[..64] {
            world
                .get_mut::<Transform>(id.0)
                .unwrap()
                .set_xy(Vec2::splat(-100.));
            world.get_mut::<Transform>(id.1).unwrap().translation = xyz(Vec2::splat(-100.));
        }
        for expected in [false, false, true] {
            step(&mut app);
            assert_path(&app, entities[64], expected);
        }
    }
}
