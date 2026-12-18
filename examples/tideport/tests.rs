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
