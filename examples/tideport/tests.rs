use nara::prelude::*;

use crate::{
    save_state,
    scene_visuals::TransitRoutes,
    sim_lod::{self, RESIDENT_COUNT, ResidentEntities},
    simulation::{self, TideportSimulation},
    world::install_navigation,
};

#[test]
fn mid_bridge_save_load_preserves_all_state() {
    let mut world = World::new();
    install_navigation(&mut world).unwrap();
    let mut simulation = world.resource_mut::<TideportSimulation>();
    simulation.sim_seconds = 560.0;
    simulation.bridge.target_closed = true;
    simulation.bridge.set_progress(0.5);
    simulation.train.distance = 17.25;
    simulation.ferry.distance = 8.75;
    let snapshot = save_state::snapshot(&simulation).unwrap();
    let restored = round_trip_typed_snapshot(&snapshot).expect("memory NSAV round trip");
    assert_eq!(restored, snapshot);
    assert_eq!(restored.residents.len(), RESIDENT_COUNT);
    assert_eq!(restored.lift_progress, 0.5);
    assert_eq!(restored.train_spline_distance, 17.25);
    assert_eq!(restored.ferry_spline_distance, 8.75);
}

#[test]
fn drawbridge_policy_interlocks_transit_and_nav_link() {
    let mesh = NavMesh3dAsset::new(
        vec![Vec3::ZERO, Vec3::X * 8.0, Vec3::Z * 8.0],
        vec![[0, 1, 2]],
    )
    .expect("nav mesh");
    let mut query = NavMesh3dQuery::new(std::sync::Arc::new(mesh)).expect("nav query");
    let link = query
        .add_off_mesh_link(
            OffMeshLink3d {
                start: Vec3::new(1.0, 0.0, 1.0),
                end: Vec3::new(2.0, 0.0, 2.0),
                bidirectional: true,
                cost_multiplier: 1.0,
                area: NavAreaId(0),
                tag: 51,
            },
            0.5,
        )
        .expect("drawbridge link");
    let mut world = World::new();
    world.insert_resource(query);
    world.insert_resource(TideportSimulation::new(link));
    world.insert_resource(ResidentEntities::default());
    world.insert_resource(NavStepMetrics3d::default());
    let train =
        Spline3d::try_catmull_rom([Vec3::ZERO, Vec3::X * 20.0], CatmullRomKind::Chordal, false)
            .expect("train spline");
    let ferry =
        Spline3d::try_catmull_rom([Vec3::ZERO, Vec3::Z * 20.0], CatmullRomKind::Chordal, false)
            .expect("ferry spline");
    world.insert_resource(TransitRoutes { train, ferry });
    {
        let mut simulation = world.resource_mut::<TideportSimulation>();
        simulation.sim_seconds = 560.0;
        simulation.bridge.target_closed = true;
    }
    simulation::step_bridge(&mut world, 0.4);
    assert_eq!(
        world
            .resource::<NavMesh3dQuery>()
            .off_mesh_link_policy(link),
        Some(OffMeshLinkPolicy::DrainOnly)
    );
    simulation::step_bridge(&mut world, 1.6);
    assert_eq!(
        world
            .resource::<NavMesh3dQuery>()
            .off_mesh_link_policy(link),
        Some(OffMeshLinkPolicy::Closed)
    );
    simulation::update_transit(&mut world, 1.0);
    assert_eq!(
        world.resource::<TideportSimulation>().train_status,
        simulation::TRAIN_WAITING
    );
    assert_eq!(
        world.resource::<TideportSimulation>().ferry_status,
        simulation::FERRY_WAITING
    );
    simulation::update_residents(&mut world, 1.0);
    assert_eq!(world.resource::<TideportSimulation>().local_bank_stalls, 0);
    simulation::step_bridge(&mut world, 4.0);
    simulation::update_transit(&mut world, 1.0);
    {
        let mut simulation = world.resource_mut::<TideportSimulation>();
        assert_eq!(simulation.train.distance, 0.0);
        assert_eq!(simulation.ferry.distance, 4.5);
        simulation.bridge.target_closed = false;
    }
    simulation::step_bridge(&mut world, 5.0);
    simulation::update_transit(&mut world, 1.0);
    let simulation = world.resource::<TideportSimulation>();
    assert_eq!(simulation.train.distance, 8.0);
    assert_eq!(simulation.ferry.distance, 4.5);
    assert_eq!(
        world
            .resource::<NavMesh3dQuery>()
            .off_mesh_link_policy(link),
        Some(OffMeshLinkPolicy::Open)
    );
}

#[test]
fn committed_crossing_holds_the_drawbridge_until_departure() {
    let mut world = World::new();
    install_navigation(&mut world).unwrap();
    let link = world.resource::<TideportSimulation>().bridge.link;
    let mut agent = NavAgent3d::autonomous(Vec3::X * 60.0);
    agent
        .resume_off_mesh_link(ActiveOffMeshLink3d {
            id: link,
            start: Vec3::X * crate::world::CHANNEL_LEFT,
            end: Vec3::X * crate::world::CHANNEL_RIGHT,
            progress: 0.5,
            tag: 51,
            area: NavAreaId(0),
        })
        .unwrap();
    let entity = world.spawn(agent).id();
    world.insert_resource(ResidentEntities {
        entities: vec![Some(entity)],
    });
    world
        .resource_mut::<TideportSimulation>()
        .bridge
        .target_closed = true;
    simulation::step_bridge(&mut world, 10.0);
    let bridge = world.resource::<TideportSimulation>().bridge;
    assert_eq!(bridge.policy(), OffMeshLinkPolicy::DrainOnly);
    assert_eq!(bridge.progress(), 0.05);
    let _ = world.despawn(entity);
    simulation::step_bridge(&mut world, 10.0);
    assert_eq!(
        world
            .resource::<NavMesh3dQuery>()
            .off_mesh_link_policy(link),
        Some(OffMeshLinkPolicy::Closed)
    );
}

#[test]
fn sim_lod_migration_preserves_coordinates_and_count() {
    let mut world = World::new();
    install_navigation(&mut world).unwrap();
    world.insert_resource(ResidentEntities::default());
    sim_lod::spawn_initial_live_residents(&mut world).expect("live residents");
    let before = world.resource::<TideportSimulation>().residents.clone();
    sim_lod::reconcile_for_focus(&mut world, 1);
    sim_lod::reconcile_for_focus(&mut world, 0);
    let simulation = world.resource::<TideportSimulation>();
    assert_eq!(simulation.residents.len(), RESIDENT_COUNT);
    assert_eq!(simulation.residents, before);
    assert!(simulation.promotions > 0);
    assert!(simulation.demotions > 0);
}

#[test]
fn live_updates_leave_abstracted_slots_clean_between_schedule_ticks() {
    use crate::scene_visuals::resident_instance;

    let mut world = World::new();
    install_navigation(&mut world).unwrap();
    world.insert_resource(ResidentEntities::default());
    let simulation = world.resource::<TideportSimulation>();
    let mut batch = MultiMesh3dInstances::new(
        simulation
            .residents
            .iter()
            .map(resident_instance)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let before = batch.revision();
    simulation::update_residents(&mut world, 1.0);
    let simulation = world.resource::<TideportSimulation>();
    let instances = || simulation.residents.iter().map(resident_instance);
    assert_eq!(
        batch.sync_slots(0, instances()),
        Ok(sim_lod::ACTIVE_RESIDENT_COUNT)
    );
    assert_eq!(
        batch.dirty_range_since(before),
        0..sim_lod::ACTIVE_RESIDENT_COUNT
    );
    let after = batch.revision();
    assert_eq!(batch.sync_slots(0, instances()), Ok(0));
    assert_eq!(batch.revision(), after);
    assert!(batch.dirty_spans_since(after).is_empty());
}

#[test]
fn tideport_schedules_have_no_ambiguities() {
    // Install the example's real schedules, including HUD projection and actions,
    // without unrelated engine plugin schedules.
    let mut app = App::new();
    crate::install_app(&mut app, RenderTarget::PrimaryWindow, true).unwrap();
    let fixed = app.check_schedule_ambiguities_in(FixedUpdate);
    let presentation = app.check_schedule_ambiguities_in(Update);
    assert!(fixed.is_empty(), "{fixed:#?}");
    assert!(presentation.is_empty(), "{presentation:#?}");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn dynamic_resolution_is_opt_in_with_bounded_frame_budget() {
    let parse = |args: &[&str]| {
        let Some(crate::CliMode::Bench { resolution, .. }) =
            crate::parse_args(args.iter().map(Into::into)).unwrap()
        else {
            panic!("expected benchmark")
        };
        resolution
    };
    assert!(!parse(&["--bench"]).enabled);
    let low = parse(&["--bench", "--target-fps", "0"]);
    assert!(!low.enabled);
    assert_eq!(low.target_frame_time_ms, 50.);
    let default = parse(&["--bench", "--dyn-res"]);
    assert!(default.enabled);
    assert_eq!(default.target_frame_time_ms, 1000. / 60.);
    let high = parse(&["--bench", "--dyn-res", "--target-fps", "999"]);
    assert_eq!(high.target_frame_time_ms, 1000. / 240.);
    let mut controller = DynamicResolutionController::default();
    controller.record_gpu_frame_ms(&high, 9.);
    assert_eq!(controller.scaled_extent(1600, 900), (1520, 854));
}

fn level() -> World {
    let mut world = World::new();
    world.insert_resource(ResidentEntities::default());
    let handles = crate::world::spawn_world(&mut world, RenderTarget::PrimaryWindow).unwrap();
    crate::scene_visuals::spawn(&mut world, &handles).unwrap();
    sim_lod::spawn_initial_live_residents(&mut world).unwrap();
    world
}

#[test]
fn bascule_tips_meet_and_rise_symmetrically_beside_the_ferry() {
    let mut world = level();
    let handles = *world.resource::<crate::scene_visuals::SceneVisuals>();
    for progress in [0., 0.5, 1.] {
        world
            .resource_mut::<TideportSimulation>()
            .bridge
            .set_progress(progress);
        crate::scene_visuals::sync(&mut world);
        let [west, east] = handles.bridge.map(|entity| {
            let pose = world.get::<Transform3d>(entity).unwrap();
            pose.translation + pose.rotation * Vec3::X * -pose.translation.x
        });
        assert_eq!(west.x, -east.x);
        assert_eq!(west.y, east.y);
        if progress == 0. {
            assert_eq!(west, Vec3::new(0., 1.8, 0.));
        } else {
            assert!(west.y > 1.8 && west.x < 0.);
        }
        if progress == 1. {
            assert!(east.x > 3.11 && east.y > 16.);
        }
    }
    let [a, b, c] = handles
        .train
        .map(|entity| world.get::<Transform3d>(entity).unwrap().translation.x);
    assert!(a - b > 8.9 && b - c > 8.9);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn level_one_settlement_matches_a_fresh_world_restored_mid_lift() {
    fn play(world: &mut World, seconds: std::ops::Range<u32>) {
        for second in seconds {
            // Defer the first sailing, lift two seconds before the train, then
            // keep the channel clear until the ferry has docked.
            world
                .resource_mut::<TideportSimulation>()
                .bridge
                .target_closed = (538..572).contains(&second);
            for _ in 0..4 {
                simulation::step(world, 0.25);
            }
            let sim = world.resource::<TideportSimulation>();
            assert_eq!(sim.sim_seconds, (second + 1) as f32);
            assert_eq!(sim.local_bank_stalls, 0);
            match second + 1 {
                299 | 300 => {
                    let weather = world.resource::<crate::world::TideportWorld>();
                    let visibility = world.get::<Visibility>(weather.rain).unwrap();
                    assert_eq!(
                        *visibility,
                        if second + 1 == 300 {
                            Visibility::Visible
                        } else {
                            Visibility::Hidden
                        }
                    );
                }
                500 => assert_eq!(sim.ferry_status, simulation::FERRY_WAITING),
                540 => {
                    assert!(
                        sim.bridge.target_closed
                            && sim.bridge.progress() > 0.
                            && sim.bridge.progress() < 1.
                    );
                    assert_eq!(sim.train_status, simulation::TRAIN_WAITING);
                }
                555 => {
                    assert_eq!(sim.bridge.progress(), 1.);
                    assert_eq!(sim.train.distance, simulation::TRAIN_HOLD_DISTANCE);
                    assert_eq!(sim.train_status, simulation::TRAIN_WAITING);
                    assert_eq!(sim.ferry_status, simulation::FERRY_SAILING);
                    assert!((sim.ferry.distance - 62.).abs() < 2.);
                }
                572 => assert_eq!(sim.ferry_status, simulation::FERRY_ARRIVED),
                580 => assert_eq!(sim.train_status, simulation::TRAIN_CROSSING),
                _ => {}
            }
        }
    }
    let mut uninterrupted = level();
    play(&mut uninterrupted, 0..720);
    let expected = uninterrupted.resource::<TideportSimulation>();
    assert_eq!(expected.train_status, simulation::TRAIN_ARRIVED);
    assert_eq!(expected.ferry_status, simulation::FERRY_ARRIVED);
    assert_eq!(expected.bridge.progress(), 0.);
    assert!(expected.evacuated > 0 && expected.evacuated + expected.stranded <= 512);
    assert_eq!(expected.residents.len(), 512);

    let mut split = level();
    play(&mut split, 0..540);
    let snapshot = save_state::snapshot(split.resource::<TideportSimulation>()).unwrap();
    let decoded = round_trip_typed_snapshot(&snapshot).unwrap();
    drop(split);
    let mut resumed = level();
    save_state::restore_world(&mut resumed, decoded).unwrap();
    assert_eq!(
        save_state::snapshot(resumed.resource::<TideportSimulation>()).unwrap(),
        snapshot
    );
    play(&mut resumed, 540..720);
    let actual = resumed.resource::<TideportSimulation>();
    assert_eq!(actual.residents, expected.residents);
    assert_eq!(
        save_state::snapshot(actual).unwrap(),
        save_state::snapshot(expected).unwrap()
    );
}
