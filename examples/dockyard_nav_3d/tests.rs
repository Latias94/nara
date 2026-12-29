use super::*;
#[test]
fn dockyard_schedules_have_no_ambiguities() -> DemoResult {
    let mut y = sim::Yard::new()?;
    let mut shell = App::new();
    install(&mut shell)?;
    for app in [&mut shell, &mut y.app] {
        for stage in [Update, FixedUpdate, PostUpdate] {
            let report = app.inspect_schedule(stage)?;
            assert_eq!(
                report.health,
                nara::app::ScheduleHealth::Clean,
                "{report:#?}"
            );
        }
    }
    Scene::build(shell.world_mut()?, RenderTarget::PrimaryWindow)?;
    shell.step_fixed(STEP)?;
    present(shell.world_mut()?);
    assert_eq!(shell.world().non_send::<Yard>().tick(), 1);
    Ok(())
}
#[test]
fn baryx_dropped_crate_carves_exact_rotated_obb() -> DemoResult {
    proofs::cargo()
}
#[test]
fn hazard_area_override_reprices_without_topology_rebuild_and_syncs_flowfield() -> DemoResult {
    proofs::hazard()
}
#[test]
fn doorway_orca_crowd_splices_corridors_without_repath_thrash() -> DemoResult {
    proofs::doorway()
}
#[test]
fn ferry_nav_island_gangplank_open_drain_closed_and_sails_passengers() -> DemoResult {
    proofs::ferry()
}
#[test]
fn sixty_tick_cow_rollback_replays_bit_identical_world_digest() -> DemoResult {
    let mut y = proofs::rollback()?;
    y.rollback()?;
    let mut mid_drop = Yard::new()?;
    mid_drop.drop_or_reset()?;
    mid_drop.state.ferry.cycle();
    for _ in 0..16 {
        mid_drop.step()?;
    }
    mid_drop.rollback()?;
    Ok(())
}
