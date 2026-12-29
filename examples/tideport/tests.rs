use nara::prelude::*;

use crate::{
    music::{TideportScoreState, score_state_for},
    save_state,
    scene_visuals::TransitRoutes,
    sim_lod::{self, RESIDENT_COUNT, ResidentEntities},
    simulation::{self, TideportSimulation},
    world::install_navigation,
};

#[test]
fn quality_switches_sun_filter_and_rain_preserves_stone_detail() {
    let mut world = level();
    let sunlight = ShadowFilterMode::Pcss {
        light_angular_radius: 0.009,
        pcss_penumbra_scale: 1.5,
    };
    assert_eq!(*world.resource::<ShadowFilterMode>(), sunlight);
    for (tier, expected) in RenderQualityTier::ALL.into_iter().zip([
        ShadowFilterMode::Pcf,
        ShadowFilterMode::Pcf,
        sunlight,
        sunlight,
    ]) {
        crate::world::apply_quality(&mut world, tier);
        assert_eq!(*world.resource::<RenderQualityTier>(), tier);
        assert_eq!(world.resource::<TideportSimulation>().quality_tier, tier);
        assert_eq!(*world.resource::<ShadowFilterMode>(), expected);
    }
    let mut stone = world.query::<(&MultiMesh3d, &StandardMaterial, &DetailLayer3d)>();
    for seconds in [0.0, 300.0] {
        crate::world::update_weather(&mut world, seconds);
        assert_eq!(stone.iter(&world).count(), 3);
        for (_, _, surface) in stone.iter(&world) {
            assert_eq!(surface.triplanar_scale, 0.35);
            assert!(surface.detail_normal_strength > 0.0);
        }
    }
}

#[test]
fn score_follows_simulation_time_in_both_directions() {
    use TideportScoreState::*;

    for (start, end, state, name, weights) in [
        (0.0, 300.0, Calm, "Calm", [0.80, 0.12, 0.04, 0.00]),
        (300.0, 500.0, Warning, "Warning", [0.65, 0.38, 0.20, 0.08]),
        (500.0, 630.0, Storm, "Storm", [0.45, 0.58, 0.55, 0.40]),
        (630.0, 720.0, Typhoon, "Typhoon", [0.32, 0.72, 0.85, 0.90]),
    ] {
        assert_eq!(score_state_for(start), state);
        assert_eq!(score_state_for(end - 0.001), state);
        assert_eq!(state.mix(), (name, weights));
    }
    assert_eq!(score_state_for(720.0), Typhoon);
    assert_eq!(score_state_for(0.0), Calm);
}

#[cfg(feature = "audio")]
#[test]
fn music_starts_silent_and_changes_mix_at_the_next_bar() {
    use std::time::Duration;

    use crate::music::{Playback, install};

    fn advance(app: &mut App, millis: u64) -> [f32; 4] {
        app.world_mut()
            .unwrap()
            .resource_mut::<AudioMixer>()
            .advance_mock(Duration::from_millis(millis));
        let deck = app.world().resource::<MusicDeck>();
        std::array::from_fn(|i| deck.stem_weight(i).unwrap())
    }

    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    install_navigation(app.world_mut().unwrap()).unwrap();
    install(&mut app).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<Playback>().music_muted);
    assert_eq!(advance(&mut app, 100), [0.0; 4]);
    let deck = app.world().resource::<MusicDeck>();
    assert_eq!(deck.clock().bpm(), 96.0);
    assert_eq!(deck.clock().beats_per_bar(), 4);
    assert_eq!(deck.stems().len(), 4);
    for stem in deck.stems() {
        let clips = app.world().resource::<Assets<AudioClip>>();
        assert_eq!(
            clips.get(stem.clip).unwrap().duration(),
            Duration::from_secs(10)
        );
    }

    app.world_mut()
        .unwrap()
        .resource_mut::<Playback>()
        .music_muted = false;
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut current = TideportScoreState::Calm.mix().1;
    assert_eq!(advance(&mut app, 400), current);
    for seconds in [300.0, 500.0, 630.0] {
        app.world_mut()
            .unwrap()
            .resource_mut::<TideportSimulation>()
            .sim_seconds = seconds;
        app.update_with_delta(Duration::ZERO).unwrap();
        // Start each cue within a bar, then render across its 1.25 s fade.
        assert_eq!(advance(&mut app, 500), current);
        current = score_state_for(seconds).mix().1;
        let remaining = app
            .world()
            .resource::<MusicDeck>()
            .clock()
            .seconds_until_next_bar();
        assert_eq!(
            advance(&mut app, (remaining * 1000.0).round() as u64 + 1300),
            current
        );
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<TideportSimulation>()
        .sim_seconds = 0.0;
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<Playback>()
        .music_muted = true;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(advance(&mut app, 3000), [0.0; 4]);
}

fn v1_snapshot_fixture() -> save_state::TideportSnapshot {
    let mut residents = sim_lod::initial_residents();
    residents[0].position = residents[0].destination;
    residents[0].route_progress = 1.0;
    residents[0].state = sim_lod::ResidentState::Evacuated.as_u8();
    residents[1].route_progress = 0.25;
    residents[1].position = residents[1]
        .origin
        .lerp(residents[1].destination, residents[1].route_progress);
    residents[2].destination = residents[2].origin;
    residents[2].route_progress = 0.0;
    save_state::TideportSnapshot {
        sim_seconds: 555.0,
        time_scale: 1.5,
        camera_preset: 2,
        tide_height: 555.0 / 720.0,
        bridge_target: 1.0,
        lift_progress: 0.625,
        quality_tier: RenderQualityTier::Medium,
        train_spline_distance: 48.0,
        train_status: simulation::TRAIN_WAITING,
        ferry_spline_distance: 62.75,
        boarding: None,
        ferry_status: simulation::FERRY_SAILING,
        evacuated: 1,
        stranded: 0,
        lod_focus_bank: 1,
        lod_accumulator: 0.125,
        promotions: 256,
        demotions: 128,
        residents: SnapshotRecords::from_sorted(residents).unwrap(),
    }
}

#[test]
fn v1_snapshot_round_trips_and_validates_restored_state() {
    use nara::save::{MemorySaveBackend, SaveOperationId};

    assert_eq!(
        save_state::TideportSnapshot::type_schema()
            .unwrap()
            .version
            .0,
        1
    );

    let fixture = v1_snapshot_fixture();
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    assert_eq!(save_state::load_level(&store).unwrap(), None);

    let key = SaveSlotKey::new("level1").unwrap();
    let bytes = SaveStore::<MemorySaveBackend>::encode_snapshot(&fixture).unwrap();
    nara::tasks::block_on(store.import_async(&key, None, SaveOperationId(1), bytes.clone()))
        .unwrap();
    let loaded = save_state::load_level(&store).unwrap().unwrap();
    assert_eq!(loaded, fixture);
    assert_eq!(loaded.residents.len(), RESIDENT_COUNT);
    assert_eq!(
        nara::tasks::block_on(store.export_async(&key)).unwrap(),
        Some(bytes)
    );

    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut world = level();
        let mut invalid_clock = loaded.clone();
        invalid_clock.time_scale = 0.0;
        assert!(save_state::restore_world(&mut world, invalid_clock).is_err());

        let mut invalid_accumulator = loaded.clone();
        invalid_accumulator.lod_accumulator = f32::NAN;
        assert!(save_state::restore_world(&mut world, invalid_accumulator).is_err());

        let mut invalid_residents = loaded.residents.clone().into_vec();
        invalid_residents[1].route_progress = 1.5;
        let mut invalid_route = loaded.clone();
        invalid_route.residents = SnapshotRecords::from_sorted(invalid_residents).unwrap();
        assert!(save_state::restore_world(&mut world, invalid_route).is_err());

        let expected_origin_pos = loaded.residents[1].position;
        let expected_arrived = loaded.residents[0];
        save_state::restore_world(&mut world, loaded).unwrap();
        {
            let sim = world.resource::<TideportSimulation>();
            assert_eq!(sim.sim_seconds, fixture.sim_seconds);
            assert_eq!(sim.time_scale, fixture.time_scale);
            assert_eq!(sim.camera_preset, fixture.camera_preset);
            assert_eq!(sim.quality_tier, fixture.quality_tier);
            assert_eq!(sim.lod_accumulator, fixture.lod_accumulator);
        }
        simulation::update_residents(&mut world, 1.0);
        let residents = &world.resource::<TideportSimulation>().residents;
        let route = residents[1].destination - residents[1].origin;
        let next = expected_origin_pos + route / 180.0;
        assert!(residents[1].position.distance(next) < 1e-4);
        assert_eq!(residents[0], expected_arrived);
    }
}

#[test]
fn incompatible_snapshot_versions_and_layouts_are_rejected_without_mutating_slot() {
    use nara::save::{MemorySaveBackend, SaveOperationId};

    #[derive(Clone, Debug, Schema)]
    #[schema(crate = "nara_reflect", id = "tideport.Level1Snapshot", version = 2)]
    struct RetiredV2Snapshot {
        sim_seconds: f32,
    }

    #[derive(Clone, Debug, Schema)]
    #[schema(crate = "nara_reflect", id = "tideport.Level1Snapshot", version = 1)]
    struct MismatchedV1Snapshot {
        sim_seconds: f32,
    }

    let key = SaveSlotKey::new("level1").unwrap();

    let store_v2 = SaveStore::with_backend(MemorySaveBackend::default());
    let v2_bytes =
        SaveStore::<MemorySaveBackend>::encode_snapshot(&RetiredV2Snapshot { sim_seconds: 12.0 })
            .unwrap();
    nara::tasks::block_on(store_v2.import_async(&key, None, SaveOperationId(1), v2_bytes.clone()))
        .unwrap();
    assert!(matches!(
        save_state::load_level(&store_v2),
        Err(SaveError::SchemaVersionMismatch {
            expected: 1,
            found: 2,
            ..
        })
    ));
    assert_eq!(
        nara::tasks::block_on(store_v2.export_async(&key)).unwrap(),
        Some(v2_bytes)
    );

    let store_bad_v1 = SaveStore::with_backend(MemorySaveBackend::default());
    let bad_v1_bytes = SaveStore::<MemorySaveBackend>::encode_snapshot(&MismatchedV1Snapshot {
        sim_seconds: 12.0,
    })
    .unwrap();
    nara::tasks::block_on(store_bad_v1.import_async(
        &key,
        None,
        SaveOperationId(2),
        bad_v1_bytes.clone(),
    ))
    .unwrap();
    assert!(matches!(
        save_state::load_level(&store_bad_v1),
        Err(SaveError::SchemaHashMismatch { .. })
    ));
    assert_eq!(
        nara::tasks::block_on(store_bad_v1.export_async(&key)).unwrap(),
        Some(bad_v1_bytes)
    );
}

#[cfg(any(unix, windows))]
#[test]
fn loaded_save_rejects_a_concurrent_write() {
    use nara::save::MemorySaveBackend;

    let backend = MemorySaveBackend::default();
    let writer = SaveStore::with_backend(backend.clone());
    let reader = SaveStore::with_backend(backend);
    writer.save("level1", &v1_snapshot_fixture()).unwrap();
    let loaded = save_state::load_level(&reader).unwrap().unwrap();
    let mut newer = loaded.clone();
    newer.sim_seconds += 1.0;
    let receipt = writer.save("level1", &newer).unwrap();
    assert!(matches!(
        reader.overwrite("level1", &loaded),
        Err(SaveError::Conflict { current_revision: Some(r) }) if r == receipt.revision
    ));
    assert_eq!(save_state::load_level(&reader).unwrap(), Some(newer));
}

#[test]
fn full_twelve_minute_replay_is_bit_deterministic() {
    use nara::save::MemorySaveBackend;

    fn replay() -> save_state::TideportSnapshot {
        const HZ: u32 = 60;
        let mut world = World::new();
        world.insert_resource(ResidentEntities::default());
        install_navigation(&mut world).unwrap();
        crate::scene_visuals::install_routes(&mut world).unwrap();
        // Keep both resident tiers in the roster, without spawning presentation
        // entities or running a render pass for each gameplay tick.
        let toggles = [300, 500, 540, 555].map(|seconds| seconds * HZ);
        for tick in 0..720 * HZ {
            if toggles.contains(&tick) {
                let mut state = world.resource_mut::<TideportSimulation>();
                state.bridge.target_closed = !state.bridge.target_closed;
            }
            simulation::step_gameplay(&mut world, 1.0 / HZ as f32, (tick + 1) as f32 / HZ as f32);
        }
        save_state::snapshot(world.resource::<TideportSimulation>()).unwrap()
    }

    let first = replay();
    let second = replay();
    assert_eq!(first.sim_seconds, 720.0);
    assert_eq!(first.tide_height, 1.0);
    assert_eq!(first.residents.len(), 512);
    assert_eq!(first.evacuated, 512);
    assert_eq!(first.stranded, 0);
    assert_eq!(first.train_status, simulation::TRAIN_ARRIVED);
    assert!(first.ferry_spline_distance > 0.0);
    assert_eq!(first, second);
    assert_eq!(
        SaveStore::<MemorySaveBackend>::encode_snapshot(&first).unwrap(),
        SaveStore::<MemorySaveBackend>::encode_snapshot(&second).unwrap()
    );
}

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
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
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

#[cfg(not(target_arch = "wasm32"))]
fn restored_level(source: &World) -> World {
    let snapshot = save_state::snapshot(source.resource::<TideportSimulation>()).unwrap();
    let mut restored = level();
    save_state::restore_world(&mut restored, round_trip_typed_snapshot(&snapshot).unwrap())
        .unwrap();
    assert_eq!(
        save_state::snapshot(restored.resource::<TideportSimulation>()).unwrap(),
        snapshot
    );
    restored
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn restore_between_lod_ticks_keeps_exact_continuation() {
    let mut a = level();
    for _ in 0..5 {
        simulation::step(&mut a, 0.25);
    }
    assert_eq!(a.resource::<TideportSimulation>().lod_accumulator, 1.25);
    let mut b = restored_level(&a);
    for tick in 1..=8 {
        simulation::step(&mut a, 0.25);
        simulation::step(&mut b, 0.25);
        let a = a.resource::<TideportSimulation>();
        let b = b.resource::<TideportSimulation>();
        assert_eq!(a.lod_accumulator, b.lod_accumulator);
        assert_eq!(a.residents, b.residents, "tick {tick} after restore");
    }
}

#[test]
fn evacuated_residents_reach_destination_within_tolerance() {
    let mut world = level();
    for _ in 0..182 * 4 {
        simulation::step(&mut world, 0.25);
    }
    let sim = world.resource::<TideportSimulation>();
    assert_eq!(sim.evacuated as usize, RESIDENT_COUNT);
    for tier in [sim_lod::TIER_LIVE, sim_lod::TIER_ABSTRACTED] {
        let mut count = 0;
        for resident in sim.residents.iter().filter(|r| r.tier == tier) {
            count += 1;
            assert_eq!(resident.state, sim_lod::ResidentState::Evacuated.as_u8());
            assert_eq!(
                resident.position, resident.destination,
                "resident {}",
                resident.id
            );
        }
        assert_eq!(count, RESIDENT_COUNT / 2);
    }
}

const CROSSER: usize = 259;

fn occupied_level() -> World {
    let mut world = level();
    sim_lod::reconcile_for_focus(&mut world, 2);
    let entity = world.resource::<ResidentEntities>().entities[CROSSER].unwrap();
    let link = world.resource::<TideportSimulation>().bridge.link;
    let pose = world
        .get_mut::<NavAgent3d>(entity)
        .unwrap()
        .resume_off_mesh_link(ActiveOffMeshLink3d {
            id: link,
            start: Vec3::X * crate::world::CHANNEL_RIGHT,
            end: Vec3::X * crate::world::CHANNEL_LEFT,
            progress: 0.5,
            tag: 51,
            area: NavAreaId(0),
        })
        .unwrap();
    world.get_mut::<Transform>(entity).unwrap().translation = pose;
    world
        .resource_mut::<TideportSimulation>()
        .bridge
        .target_closed = true;
    world
}

fn assert_draining(world: &World) {
    let sim = world.resource::<TideportSimulation>();
    assert_eq!(sim.bridge.policy(), OffMeshLinkPolicy::DrainOnly);
    assert_eq!(sim.bridge.progress(), 0.05);
    assert_eq!(
        world
            .resource::<NavMesh3dQuery>()
            .off_mesh_link_policy(sim.bridge.link),
        Some(OffMeshLinkPolicy::DrainOnly)
    );
    let entity = world.resource::<ResidentEntities>().entities[CROSSER].unwrap();
    let span = sim.residents[CROSSER].crossing.unwrap();
    assert_eq!(span.progress, 0.5);
    assert_eq!(
        world
            .get::<NavAgent3d>(entity)
            .unwrap()
            .active_off_mesh_link(),
        Some(span.on_bridge(sim.bridge.link))
    );
    assert_eq!(
        world.get::<Transform>(entity).unwrap().translation,
        span.start.midpoint(span.end)
    );
}

fn check_drain_continuation(a: &mut World, b: &mut World) {
    for _ in 0..40 {
        simulation::step_bridge(a, 0.25);
        simulation::step_bridge(b, 0.25);
        assert_draining(a);
        assert_draining(b);
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn occupied_bridge_holds_drain_only_across_nsav_restore() {
    let mut a = occupied_level();
    simulation::step_bridge(&mut a, 10.0);
    assert_draining(&a);
    // No full simulation tick or world snapshot to mask a missed bridge sync.
    let mut b = restored_level(&a);
    assert_draining(&b);
    check_drain_continuation(&mut a, &mut b);

    // A file save can run after navigation but before the next bridge tick.
    let entity = a.resource::<ResidentEntities>().entities[CROSSER].unwrap();
    let mut agent = a.get_mut::<NavAgent3d>(entity).unwrap();
    let mut span = agent.active_off_mesh_link().unwrap();
    span.progress = 0.75;
    agent.resume_off_mesh_link(span).unwrap();
    let saved = save_state::snapshot_world(&mut a).unwrap();
    assert_eq!(saved.residents[CROSSER].crossing.unwrap().progress, 0.75);
}

#[test]
fn occupied_bridge_holds_drain_only_across_camera_lod_round_trip() {
    let mut a = occupied_level();
    let mut b = occupied_level();
    simulation::step_bridge(&mut a, 10.0);
    simulation::step_bridge(&mut b, 10.0);
    let pinned = b.resource::<ResidentEntities>().entities[CROSSER];
    for focus in [0, 2] {
        sim_lod::reconcile_for_focus(&mut b, focus);
        assert_eq!(b.resource::<ResidentEntities>().entities[CROSSER], pinned);
        assert_draining(&b);
    }
    check_drain_continuation(&mut a, &mut b);

    // Once the crossing ends the pin must expire even without another camera change.
    sim_lod::reconcile_for_focus(&mut b, 0);
    b.get_mut::<NavAgent3d>(pinned.unwrap()).unwrap().stop();
    simulation::step_bridge(&mut b, 10.0);
    assert!(b.resource::<ResidentEntities>().entities[CROSSER].is_none());
    assert_eq!(
        b.resource::<TideportSimulation>().bridge.policy(),
        OffMeshLinkPolicy::Closed
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn multi_cutpoint_save_restore_determinism() {
    fn advance(world: &mut World) {
        let seconds = world.resource::<TideportSimulation>().sim_seconds;
        world
            .resource_mut::<TideportSimulation>()
            .bridge
            .target_closed = (538.0..572.0).contains(&seconds);
        simulation::step(world, 0.25);
    }

    let mut a = level();
    for (seconds, preset) in [(1.25, 1), (37.75, 4), (541.25, 1), (602.50, 4)] {
        while a.resource::<TideportSimulation>().sim_seconds < seconds {
            advance(&mut a);
        }
        a.resource_mut::<TideportSimulation>().camera_preset = preset;
        crate::scene_visuals::update_camera(&mut a);
        let mut b = restored_level(&a);
        for tick in 1..=8 {
            for world in [&mut a, &mut b] {
                if tick == 3 {
                    world.resource_mut::<TideportSimulation>().camera_preset = 5 - preset;
                }
                crate::scene_visuals::update_camera(world);
                advance(world);
            }
            let a = a.resource::<TideportSimulation>();
            let b = b.resource::<TideportSimulation>();
            assert_eq!(a.bridge.policy(), b.bridge.policy());
            assert_eq!(
                save_state::snapshot(a).unwrap(),
                save_state::snapshot(b).unwrap(),
                "cut at {seconds}s, tick {tick}"
            );
        }
    }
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
            let pose = world.get::<Transform>(entity).unwrap();
            pose.translation + pose.rotation * Vec3::X * -pose.translation.x
        });
        assert_eq!(west.x, -east.x);
        assert_eq!(west.y, east.y);
        if progress == 0. {
            assert_eq!(west, Vec3::new(0., crate::world::BRIDGE_Y, 0.));
        } else {
            assert!(west.y > crate::world::BRIDGE_Y && west.x < 0.);
        }
        if progress == 1. {
            assert!(east.x > 3.11 && east.y > 16.);
        }
    }
    let [a, b, c] = handles
        .train
        .map(|entity| world.get::<Transform>(entity).unwrap().translation.x);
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

#[test]
fn residents_never_walk_diagonally_across_water_or_bridge_piers() {
    let mut world = World::new();
    world.insert_resource(ResidentEntities::default());
    install_navigation(&mut world).unwrap();
    crate::scene_visuals::install_routes(&mut world).unwrap();

    // Verify every navmesh vertex sits on dry land and strictly excludes the canal water.
    for &vertex in world
        .resource::<NavMesh3dQuery>()
        .mesh()
        .expect("navmesh asset")
        .vertices()
    {
        assert!(
            vertex.x.abs() >= crate::world::NAV_SEAWALL_X - 1e-4,
            "navmesh vertex {vertex:?} encroaches on seawall/water"
        );
        assert!(
            crate::world::is_on_dry_land(vertex.x, vertex.z),
            "navmesh vertex {vertex:?} lies outside dry island footprint"
        );
    }

    const STEPS_PER_SECOND: u32 = 4;
    let mut observed_bridge_queue = false;
    let mut observed_bridge_crossing = false;
    for tick in 0..720 * STEPS_PER_SECOND {
        let seconds = tick as f32 / STEPS_PER_SECOND as f32;
        // Close the drawbridge mid-evacuation (30..105 s) to force real bridge queueing,
        // and again during the ferry sailing window (538..572 s).
        world
            .resource_mut::<TideportSimulation>()
            .bridge
            .target_closed = (30.0..105.0).contains(&seconds) || (538.0..572.0).contains(&seconds);
        simulation::step_gameplay(
            &mut world,
            1.0 / STEPS_PER_SECOND as f32,
            (tick + 1) as f32 / STEPS_PER_SECOND as f32,
        );
        let sim = world.resource::<TideportSimulation>();
        for resident in &sim.residents {
            let x = resident.position.x.abs();
            let z = resident.position.z.abs();
            if x < crate::world::CHANNEL_RIGHT {
                assert!(
                    (simulation::BRIDGE_WALKWAY_MIN_Z..=simulation::BRIDGE_WALKWAY_MAX_Z)
                        .contains(&z),
                    "resident {} strayed outside bridge walkway corridor at {:?} (t = {:.2}s)",
                    resident.id,
                    resident.position,
                    sim.sim_seconds
                );
                assert!(
                    sim.bridge.progress() <= 0.10,
                    "resident {} entered raised drawbridge gap (progress = {:.2}) at {:?} (t = {:.2}s)",
                    resident.id,
                    sim.bridge.progress(),
                    resident.position,
                    sim.sim_seconds
                );
                observed_bridge_crossing = true;
            } else if x < simulation::BRIDGE_ENTRY_X {
                assert!(
                    (simulation::BRIDGE_WALKWAY_MIN_Z..=simulation::BRIDGE_WALKWAY_MAX_Z)
                        .contains(&z),
                    "resident {} cut diagonally across bridge ramp at {:?} (t = {:.2}s)",
                    resident.id,
                    resident.position,
                    sim.sim_seconds
                );
            } else {
                assert!(
                    crate::world::is_on_dry_land(resident.position.x, resident.position.z),
                    "resident {} stepped off dry land into harbor water at {:?} (t = {:.2}s)",
                    resident.id,
                    resident.position,
                    sim.sim_seconds
                );
            }
            if sim.bridge.policy() == OffMeshLinkPolicy::Closed
                && simulation::crosses_channel(resident.origin, resident.destination)
                && (23.5..=29.2).contains(&x)
                && (1.5..=5.6).contains(&z)
            {
                observed_bridge_queue = true;
            }
        }
    }
    let sim = world.resource::<TideportSimulation>();
    assert!(
        observed_bridge_crossing,
        "expected cross-bank residents to use bridge deck"
    );
    assert!(
        observed_bridge_queue,
        "expected residents to queue at bridge approach plaza while raised"
    );
    assert_eq!(sim.evacuated as usize, RESIDENT_COUNT);
    assert_eq!(sim.stranded, 0);
}

#[test]
fn storm_surge_floods_lower_piers_without_submerging_land() {
    let calm_water = crate::world::water_level(0.0);
    let storm_water = crate::world::water_level(1.0);
    let max_wave_amplitude = crate::world::wave_amplitude(1.0);
    let max_crest = crate::world::max_water_crest_y();
    assert!(
        calm_water < crate::world::LOWER_PIER_Y,
        "calm tide ({calm_water}) must leave lower wooden piers dry ({})",
        crate::world::LOWER_PIER_Y
    );
    assert!(
        storm_water > crate::world::LOWER_PIER_Y,
        "storm surge ({storm_water}) must flood lower wooden piers ({})",
        crate::world::LOWER_PIER_Y
    );
    assert!(
        storm_water + max_wave_amplitude < crate::world::LAND,
        "storm peak ({} + {}) must remain below island land ({})",
        storm_water,
        max_wave_amplitude,
        crate::world::LAND
    );
    for &(surface, elevation) in crate::world::dry_land_elevations() {
        assert!(
            elevation >= max_crest + crate::world::DRY_QUAY_CLEARANCE_MIN,
            "dry surface {surface} ({elevation:.3} m) lacks {:.2} m clearance above peak crest ({max_crest:.3} m)",
            crate::world::DRY_QUAY_CLEARANCE_MIN
        );
    }
    let mut peak_water = WaterPreset3d::CoastalHarbor.water();
    peak_water.wave_amplitude = max_wave_amplitude;
    let peak_sampler = crate::world::harbor_water_sampler(&peak_water, 1.0);
    assert!(
        peak_sampler.max_crest_height() + crate::world::DRY_QUAY_CLEARANCE_MIN
            <= crate::world::LAND + 1e-4,
        "sampler peak crest ({:.3} m) must stay strictly below dry quay ({:.3} m)",
        peak_sampler.max_crest_height(),
        crate::world::LAND
    );
    assert!(crate::world::BRIDGE_Y > crate::world::LAND);
    assert!(crate::world::RAIL_SPLINE_Y > crate::world::BRIDGE_Y);
}

#[test]
fn buoyant_vessels_reflection_rig_and_camera_tour_stay_coherent() {
    let mut world = level();
    let handles = *world.resource::<crate::world::TideportWorld>();
    let visuals = *world.resource::<crate::scene_visuals::SceneVisuals>();

    let rig = world
        .get::<WaterPlanarReflectionRig3d>(handles.reflection_rig)
        .expect("planar reflection rig");
    assert_eq!(
        rig.refresh_policy(),
        PlanarReflectionRefreshPolicy::EveryNFrames(2)
    );
    assert!((rig.plane_origin.y - crate::world::SEA_LEVEL).abs() < 1e-5);

    let calm_boat_y = world
        .get::<Transform>(visuals.moored_boats[1].entity)
        .unwrap()
        .translation
        .y;
    let calm_buoy_y = world
        .get::<Transform>(visuals.channel_buoys[1].entity)
        .unwrap()
        .translation
        .y;

    {
        let mut sim = world.resource_mut::<TideportSimulation>();
        sim.sim_seconds = 540.0;
        sim.tide_height = 540.0 / 720.0;
    }
    crate::world::update_weather(&mut world, 540.0);
    crate::scene_visuals::sync(&mut world);

    let rig_after = world
        .get::<WaterPlanarReflectionRig3d>(handles.reflection_rig)
        .unwrap();
    assert!((rig_after.plane_origin.y - crate::world::water_level(0.75)).abs() < 1e-4);

    let surge_boat = world
        .get::<Transform>(visuals.moored_boats[1].entity)
        .unwrap();
    let surge_buoy = world
        .get::<Transform>(visuals.channel_buoys[1].entity)
        .unwrap();
    assert!(
        surge_boat.translation.y > calm_boat_y + 0.8,
        "moored boat should rise with storm surge: calm={calm_boat_y}, surge={}",
        surge_boat.translation.y
    );
    assert!(
        surge_buoy.translation.y > calm_buoy_y + 0.8,
        "channel buoy should rise with storm surge: calm={calm_buoy_y}, surge={}",
        surge_buoy.translation.y
    );
    assert!(surge_boat.rotation.is_normalized() && surge_buoy.rotation.is_normalized());

    // All four camera presets must have distinct viewpoints and non-empty tour captions.
    let mut positions = Vec::new();
    for preset in 1_u8..=4 {
        let (title, subtitle) = crate::hud::camera_tour_copy(preset);
        assert!(!title.is_empty() && !subtitle.is_empty());
        world.resource_mut::<TideportSimulation>().camera_preset = preset;
        crate::scene_visuals::update_camera(&mut world);
        let pose = *world.get::<Transform>(handles.camera).unwrap();
        assert!(pose.translation.is_finite());
        assert!(pose.translation.y > crate::world::max_water_crest_y());
        positions.push(pose.translation);
    }
    for i in 0..positions.len() {
        for j in (i + 1)..positions.len() {
            assert!(
                positions[i].distance(positions[j]) > 5.0,
                "camera presets {} and {} overlap: {:?} vs {:?}",
                i + 1,
                j + 1,
                positions[i],
                positions[j]
            );
        }
    }
}

fn ferry_app() -> crate::DemoResult<App> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    crate::install_app(&mut app, RenderTarget::PrimaryWindow, false)?;
    let mut state = app.world_mut()?.resource_mut::<TideportSimulation>();
    state.bridge.target_closed = true;
    state.bridge.set_progress(1.);
    state.sim_seconds = 492.;
    Ok(app)
}

fn deck_positions(world: &World) -> [Vec3; 4] {
    let handles = world.resource::<crate::scene_visuals::SceneVisuals>();
    let ship = world.get::<Transform>(handles.ferry).unwrap();
    world.resource::<crate::ferry::Ferry>().riders.map(|e| {
        let a = world.get::<NavAgent3d>(e).unwrap();
        assert_eq!(
            a.corridor_surfaces().next().unwrap().island,
            crate::ferry::SHIP
        );
        let p = world.get::<Transform>(e).unwrap().translation;
        assert!(
            world
                .resource::<NavMesh3dQuery>()
                .project(p, 0.001)
                .is_some()
        );
        ship.rotation.inverse() * (p - ship.translation)
    })
}

#[test]
fn gangplank_drains_committed_agents_and_closed_deck_carries_them() -> crate::DemoResult {
    use crate::ferry::*;
    use OffMeshLinkPolicy::*;
    let mut app = ferry_app()?;
    let ferry = *app.world().resource::<Ferry>();
    let mut transitions = Vec::new();
    let mut crossed = [false; 4];
    let mut seats = None;
    let mut occupied_drain = false;
    let mut sequence = app
        .world()
        .resource::<NavMesh3dQuery>()
        .publications()
        .back()
        .unwrap()
        .1;
    for _ in 0..260 {
        app.step_fixed(std::time::Duration::from_millis(100))?;
        let world = app.world();
        let nav = world.resource::<NavMesh3dQuery>();
        for publication in nav.publications().iter().filter(|p| p.1 > sequence) {
            assert_eq!(publication.0, world.resource::<FixedTime>().tick());
        }
        sequence = nav.publications().back().unwrap().1;
        let policy = nav.off_mesh_link_policy(ferry.plank).unwrap();
        assert_eq!(
            *world.get::<Visibility>(ferry.ramp).unwrap() == Visibility::Visible,
            policy != Closed
        );
        if Some(&policy) != transitions.last() {
            transitions.push(policy);
        }
        for (i, entity) in ferry.riders.into_iter().enumerate() {
            let a = world.get::<NavAgent3d>(entity).unwrap();
            if let Some(span) = a.active_off_mesh_link() {
                assert_eq!(span.id, ferry.plank);
                assert_ne!(policy, Closed);
                if !crossed[i] {
                    assert_eq!(policy, Open);
                }
                crossed[i] = true;
                occupied_drain |= policy == DrainOnly;
            }
        }
        if world.resource::<TideportSimulation>().ferry.distance > 6. {
            assert_eq!(policy, Closed);
            let positions = deck_positions(world);
            let initial = *seats.get_or_insert(positions);
            for (p, q) in positions.into_iter().zip(initial) {
                assert!(p.distance(q) < 0.001, "{p:?} {q:?}");
            }
        }
    }
    assert_eq!(transitions, [Closed, Open, DrainOnly, Closed]);
    assert!(occupied_drain && crossed.into_iter().all(|x| x));
    assert!(app.world().resource::<TideportSimulation>().ferry.distance > 40.);
    let mut nav = app.world_mut()?.resource_mut::<NavMesh3dQuery>();
    let rev = nav.view().pose_revision();
    let mut jitter = nav.view().island(SHIP).unwrap().pose;
    jitter.translation.x += 0.0005;
    jitter.yaw_rad += 0.00005;
    assert_eq!(nav.set_island_pose(SHIP, jitter), Ok(false));
    assert_eq!(rev, nav.view().pose_revision());
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ferry_nsav_restores_boarding_and_sailing_in_fresh_queries() -> crate::DemoResult {
    use crate::ferry::*;
    use OffMeshLinkPolicy::*;
    let mut app = ferry_app()?;
    for (expected, minimum) in [(Open, 0.), (DrainOnly, 0.), (Closed, 10.)] {
        let ferry = *app.world().resource::<Ferry>();
        for _ in 0..220 {
            app.step_fixed(std::time::Duration::from_millis(100))?;
            let w = app.world();
            if w.resource::<NavMesh3dQuery>()
                .off_mesh_link_policy(ferry.plank)
                == Some(expected)
                && w.resource::<TideportSimulation>().ferry.distance >= minimum
                && (expected == Closed
                    || ferry.riders.iter().any(|&e| {
                        w.get::<NavAgent3d>(e)
                            .unwrap()
                            .active_off_mesh_link()
                            .is_some()
                    }))
            {
                break;
            }
        }
        let snapshot = save_state::snapshot_world(app.world_mut()?)?;
        assert!(snapshot.ferry_spline_distance >= minimum);
        if expected != Closed {
            assert!(ferry.riders.iter().any(|&e| {
                app.world()
                    .get::<NavAgent3d>(e)
                    .unwrap()
                    .active_off_mesh_link()
                    .is_some()
            }));
        }
        let nav = app.world().resource::<NavMesh3dQuery>();
        assert_eq!(nav.off_mesh_link_policy(ferry.plank), Some(expected));
        let pose = nav.view().island(SHIP).unwrap().pose;
        let dwell = nav.gangplank_dwell_remaining(ferry.plank);
        let mut loaded = ferry_app()?;
        save_state::restore_world(loaded.world_mut()?, round_trip_typed_snapshot(&snapshot)?)?;
        let w = loaded.world();
        let restored = w.resource::<Ferry>();
        let nav = w.resource::<NavMesh3dQuery>();
        assert_eq!(nav.view().island(SHIP).unwrap().pose, pose);
        assert_eq!(nav.off_mesh_link_policy(restored.plank), Some(expected));
        assert_eq!(nav.gangplank_dwell_remaining(restored.plank), dwell);
        for (old, new) in ferry.riders.into_iter().zip(restored.riders) {
            let prev = app
                .world()
                .get::<NavAgent3d>(old)
                .unwrap()
                .active_off_mesh_link();
            let next = w.get::<NavAgent3d>(new).unwrap().active_off_mesh_link();
            assert_eq!(prev.map(|s| s.progress), next.map(|s| s.progress));
            if let Some(span) = next {
                assert_eq!(span.id, restored.plank);
            }
            let p = app.world().get::<Transform>(old).unwrap().translation;
            let q = w.get::<Transform>(new).unwrap().translation;
            assert!(p.distance(q) < 0.002, "{expected:?} {p:?} {q:?}");
        }
        if expected == Closed {
            for _ in 0..15 {
                for target in [&mut app, &mut loaded] {
                    target.step_fixed(std::time::Duration::from_millis(100))?;
                }
                let read = |w: &World| {
                    let sim = w.resource::<TideportSimulation>();
                    (
                        sim.ferry.distance,
                        sim.ferry.paused,
                        sim.ferry_status,
                        w.resource::<NavMesh3dQuery>()
                            .view()
                            .island(SHIP)
                            .unwrap()
                            .pose,
                    )
                };
                assert_eq!(read(app.world()), read(loaded.world()));
                for (a, b) in deck_positions(app.world())
                    .into_iter()
                    .zip(deck_positions(loaded.world()))
                {
                    assert!(a.distance(b) < 0.001);
                }
            }
        }
        app = loaded;
    }
    let seats = deck_positions(app.world());
    for _ in 0..30 {
        app.step_fixed(std::time::Duration::from_millis(100))?;
    }
    for (p, q) in seats.into_iter().zip(deck_positions(app.world())) {
        assert!(p.distance(q) < 0.001, "{p:?} {q:?}");
    }
    Ok(())
}

#[test]
fn fast_forward_keeps_the_last_evacuee_on_board() -> crate::DemoResult {
    let mut app = ferry_app()?;
    app.world_mut()?
        .resource_mut::<TideportSimulation>()
        .time_scale = 8.;
    for _ in 0..280 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP)?;
    }
    let world = app.world();
    assert_eq!(
        world.resource::<TideportSimulation>().ferry_status,
        simulation::FERRY_ARRIVED
    );
    deck_positions(world);
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn invalid_ferry_save_leaves_the_live_level_intact() -> crate::DemoResult {
    let mut app = ferry_app()?;
    let w = app.world_mut()?;
    let initial = save_state::snapshot_world(w)?;
    let roster = w.resource::<ResidentEntities>().entities.clone();
    let pose = w
        .resource::<NavMesh3dQuery>()
        .view()
        .island(crate::ferry::SHIP)
        .unwrap()
        .pose;
    let sequence = w
        .resource::<NavMesh3dQuery>()
        .publications()
        .back()
        .unwrap()
        .1;
    for zero_progress in [true, false] {
        let mut invalid = initial.clone();
        invalid.ferry_spline_distance = 10.;
        let saved = invalid.boarding.as_mut().unwrap();
        saved.invalid_passenger(zero_progress);
        assert_eq!(saved.validate().is_err(), zero_progress);
        assert!(save_state::restore_world(w, invalid).is_err());
        assert_eq!(roster, w.resource::<ResidentEntities>().entities);
        assert_eq!(initial, save_state::snapshot_world(w)?);
        let nav = w.resource::<NavMesh3dQuery>();
        assert_eq!(sequence, nav.publications().back().unwrap().1);
        assert_eq!(pose, nav.view().island(crate::ferry::SHIP).unwrap().pose);
    }
    Ok(())
}
