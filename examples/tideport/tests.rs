use nara::prelude::*;

use crate::{
    save_state,
    scene_visuals::TransitRoutes,
    sim_lod::{self, ResidentEntities, RESIDENT_COUNT},
    simulation::{self, TideportSimulation},
    world::BridgeNavLink,
};

#[test]
fn mid_bridge_save_load_preserves_all_state() {
    let simulation = simulation::create_mid_bridge_state();
    let snapshot = save_state::snapshot(&simulation);
    let restored = save_state::memory_round_trip(&snapshot).expect("memory NSAV round trip");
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
    world.insert_resource(BridgeNavLink(link));
    world.insert_resource(TideportSimulation::default());
    world.insert_resource(ResidentEntities::default());
    world.insert_resource(NavStepMetrics3d::default());
    let train = Spline3d::try_catmull_rom(
        [Vec3::ZERO, Vec3::X * 20.0],
        CatmullRomKind::Chordal,
        false,
    )
    .expect("train spline");
    let ferry = Spline3d::try_catmull_rom(
        [Vec3::ZERO, Vec3::Z * 20.0],
        CatmullRomKind::Chordal,
        false,
    )
    .expect("ferry spline");
    world.insert_resource(TransitRoutes { train, ferry });
    {
        let mut simulation = world.resource_mut::<TideportSimulation>();
        simulation.sim_seconds = 560.0;
        simulation.lift_progress = 0.5;
    }
    simulation::apply_bridge_policy(&mut world, simulation::BRIDGE_RAISED);
    assert_eq!(
        world
            .resource::<NavMesh3dQuery>()
            .off_mesh_link_policy(link),
        Some(OffMeshLinkPolicy::Closed)
    );
    simulation::update_transit(&mut world, 1.0, 1.0);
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
    simulation::apply_bridge_policy(&mut world, simulation::BRIDGE_LOWERED);
    assert_eq!(
        world
            .resource::<NavMesh3dQuery>()
            .off_mesh_link_policy(link),
        Some(OffMeshLinkPolicy::Open)
    );
}

#[test]
fn sim_lod_migration_preserves_coordinates_and_count() {
    let mut world = World::new();
    world.insert_resource(TideportSimulation::default());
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
