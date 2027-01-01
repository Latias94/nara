use nara_core::Vec2;

use super::*;
use crate::RepathBudget;
use crate::{NavMesh3dAsset, NavMeshTile3d, NavTileCoord};
use nara_ecs::Entity;

fn insert_flat_tile(nav: &mut TiledNavMesh3d, coord: NavTileCoord) {
    let bounds = nav.config().tile_bounds(coord).unwrap();
    let mesh = NavMesh3dAsset::new(
        [
            bounds.min,
            Vec2::new(bounds.max.x, bounds.min.y),
            bounds.max,
            Vec2::new(bounds.min.x, bounds.max.y),
        ]
        .map(|point| Vec3::new(point.x, 0.0, point.y))
        .to_vec(),
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap();
    nav.insert_tile(coord, NavMeshTile3d::new(mesh)).unwrap();
}

#[test]
fn deferred_tiled_search_replaces_waiting_for_surface() {
    use crate::NavPathStatus;
    let mut nav = TiledNavMesh3d::default();
    let start = Vec3::new(1.0, 0.0, 2.0);
    let goal = Vec3::new(5.0, 0.0, 3.0);
    let mut agent = NavAgent3d::autonomous(goal);
    let mut budget = RepathBudget::default();
    let plan = |agent: &mut NavAgent3d, nav: &TiledNavMesh3d, budget: &mut RepathBudget| {
        agent.update_tiled_plan(
            nav,
            &NavQueryFilter::default(),
            start,
            goal.as_dvec3(),
            &mut budget.request(Entity::PLACEHOLDER),
        );
    };
    budget.begin_tick(1, Default::default());
    plan(&mut agent, &nav, &mut budget);
    assert_eq!(agent.path_status(), NavPathStatus::WaitingForSurface);
    insert_flat_tile(&mut nav, NavTileCoord::new(0, 0));
    budget.begin_tick(2, Default::default());
    while budget.request(Entity::PLACEHOLDER).take() {}
    plan(&mut agent, &nav, &mut budget);
    assert_eq!(agent.path_status(), NavPathStatus::Pending);
    budget.begin_tick(3, Default::default());
    plan(&mut agent, &nav, &mut budget);
    assert_eq!(agent.path_status(), NavPathStatus::Following);
}

#[test]
fn retreat_after_large_rebase_projects_the_precise_thin_platform_anchor() {
    use crate::{NavAreaId, NavPathStatus, OffMeshLink3d};
    let mut vertices = Vec::new();
    for x in [1.25, 17.25] {
        vertices.extend([
            Vec3::new(x, 0., 0.),
            Vec3::new(x + 0.25, 0., 0.),
            Vec3::new(x + 0.25, 0., 4.),
            Vec3::new(x, 0., 4.),
        ]);
    }
    let asset =
        NavMesh3dAsset::new(vertices, vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]]).unwrap();
    let mut nav = NavMesh3dQuery::new(Arc::new(asset)).unwrap();
    let bridge = |z| OffMeshLink3d {
        start: Vec3::new(1.375, 0., z),
        end: Vec3::new(17.375, 0., z),
        area: NavAreaId(0),
        cost_multiplier: 1.,
        bidirectional: false,
        tag: 0,
    };
    let direct = nav.add_off_mesh_link(bridge(1.), 0.).unwrap();
    nav.add_off_mesh_link(bridge(3.), 0.).unwrap();
    let mut agent = NavAgent3d::autonomous(bridge(1.).end).with_max_snap_distance(0.01);
    let mut budget = RepathBudget::default();
    let prepare =
        |agent: &mut NavAgent3d, nav: &NavMesh3dQuery, position, budget: &mut RepathBudget| {
            agent.prepare(
                nav,
                None,
                nav.filter(),
                position,
                0.05,
                &mut budget.request(Entity::PLACEHOLDER),
            )
        };
    budget.begin_tick(1, Default::default());
    let start = bridge(1.).start;
    assert_eq!(
        prepare(&mut agent, &nav, start, &mut budget)
            .unwrap()
            .travel,
        Travel::Link
    );
    let mid = agent.advance(start, 8.);
    let mut saved = NavAgent3d::autonomous(bridge(1.).end).with_max_snap_distance(0.01);
    saved
        .resume_off_mesh_link_snapshot_on_query(&nav, agent.off_mesh_link_snapshot().unwrap())
        .unwrap();
    let delta = Vec3::X * 100_000_000.;
    agent.translate_origin(delta);
    saved.translate_origin(delta);
    nav.set_source_to_local(delta.as_dvec3());
    let exit = bridge(1.).end.as_dvec3() + delta.as_dvec3();
    let snapshot = saved.off_mesh_link_snapshot().unwrap();
    let mut landing = NavAgent3d::default();
    let pose = landing
        .resume_off_mesh_link_on_query(&nav, snapshot.link)
        .unwrap();
    assert_eq!(landing.precise_position(pose), snapshot.position);
    landing
        .resume_off_mesh_link_snapshot_on_query(&nav, snapshot)
        .unwrap();
    assert_eq!(landing.off_mesh_link_snapshot(), Some(snapshot));
    let next = landing.advance_with_query(&nav, mid + delta, 4.);
    assert_eq!(landing.active_off_mesh_link().unwrap().progress, 0.75);
    assert_eq!(landing.next_waypoint(), Some(exit));
    let end = landing.advance_with_query(&nav, next, 4.);
    assert_eq!(landing.precise_position(end), exit);
    assert!(landing.active_off_mesh_link().is_none());
    assert!(nav.remove_off_mesh_link(direct));
    let anchor = start.as_dvec3() + delta.as_dvec3();
    assert!(!nav.can_project_start(anchor.as_vec3().as_dvec3(), 0.01, nav.filter()));
    budget.begin_tick(2, Default::default());
    let restored_retreat = prepare(&mut saved, &nav, mid + delta, &mut budget).unwrap();
    assert_eq!(restored_retreat.target, anchor);
    assert_eq!(saved.retreat.unwrap().anchor, anchor);
    let retreat = prepare(&mut agent, &nav, mid + delta, &mut budget).unwrap();
    assert_eq!(agent.path_status(), NavPathStatus::Following);
    assert_eq!(retreat.target, anchor);
    assert!(retreat.preferred.x < 0.);
    assert_eq!(agent.retreat.unwrap().anchor, anchor);
    agent.commit_travel(anchor, None);
    assert!(agent.retreat.is_none());
}

#[test]
fn rebased_waypoints_retain_sub_vec3_progress() {
    let mesh = NavMesh3dAsset::new(vec![Vec3::ZERO, Vec3::X, Vec3::Z], vec![[0, 1, 2]]).unwrap();
    let nav = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let mut agent = NavAgent3d::default();
    agent.follow_path(nav.find_path(Vec3::ZERO, Vec3::X, 0.0).unwrap());
    let delta = Vec3::splat(100_000_000.0);
    agent.translate_origin(delta);
    agent.consume_waypoints(delta.as_dvec3());
    assert_eq!(agent.remaining(), &[delta]);
    assert_eq!(agent.advance(delta, 0.25), delta);
    assert_eq!(agent.remaining_distance(delta), 0.75);
    assert_eq!(agent.advance_xz(delta, 0.25, 0.0), delta);
    assert_eq!(agent.remaining_distance(delta), 0.5);
    assert_eq!(agent.advance(delta, 0.5), delta);
    assert!(agent.is_finished());
}

#[test]
fn signed_zero_snap_distance_preserves_existing_plans_and_search_budget() {
    let mut tiled = TiledNavMesh3d::default();
    let coord = NavTileCoord::new(0, 0);
    insert_flat_tile(&mut tiled, coord);
    let query = NavMesh3dQuery::new(Arc::new(tiled.tile(coord).unwrap().mesh().clone())).unwrap();
    let start = Vec3::new(1.0, 0.0, 2.0);
    let goal = Vec3::new(5.0, 0.0, 3.0);
    let filter = NavQueryFilter::default();

    for grid in [None, Some(&tiled)] {
        let mut agent = NavAgent3d::autonomous(goal);
        let mut budget = RepathBudget::default();
        let plan = |agent: &mut NavAgent3d, budget: &mut RepathBudget| {
            if let Some(grid) = grid {
                agent.update_tiled_plan(
                    grid,
                    &filter,
                    start,
                    goal.as_dvec3(),
                    &mut budget.request(Entity::PLACEHOLDER),
                );
            } else {
                agent.update_plan(
                    &query,
                    &filter,
                    start,
                    goal.as_dvec3(),
                    &mut budget.request(Entity::PLACEHOLDER),
                );
            }
        };
        agent.max_snap_distance = 0.0;
        budget.begin_tick(1, Default::default());
        plan(&mut agent, &mut budget);
        assert!(agent.has_path());
        #[cfg(feature = "rollback")]
        let saved = agent.clone();

        agent.max_snap_distance = -0.0;
        budget.begin_tick(2, Default::default());
        let before = budget.attempts;
        plan(&mut agent, &mut budget);
        assert_eq!(budget.attempts, before);
        #[cfg(feature = "rollback")]
        {
            let digest = |agent: &NavAgent3d| {
                let mut digest = nara_input::replay::CanonicalDigest::new("signed-zero-snap");
                agent
                    .write_checkpoint_digest(Some(&query), grid, &mut digest)
                    .unwrap();
                digest.finish()
            };
            assert!(agent.checkpoint_eq(&saved));
            assert_eq!(digest(&agent), digest(&saved));
        }
    }
}

#[test]
fn unreachable_agents_spend_search_budget_only_when_relevant_tiles_change() {
    let mut nav = TiledNavMesh3d::default();
    insert_flat_tile(&mut nav, NavTileCoord::new(0, 0));
    insert_flat_tile(&mut nav, NavTileCoord::new(2, 0));
    let start = Vec3::new(5.0, 0.0, 8.0);
    let goal = Vec3::new(35.0, 0.0, 8.0);
    let mut agent = NavAgent3d::autonomous(goal);
    let filter = NavQueryFilter::default();
    let mut budget = RepathBudget::default();
    budget.begin_tick(1, Default::default());
    let before = budget.attempts;
    agent.update_tiled_plan(
        &nav,
        &filter,
        start,
        goal.as_dvec3(),
        &mut budget.request(Entity::PLACEHOLDER),
    );
    assert!(agent.is_unreachable());
    assert_eq!(budget.attempts, before + 1);

    for tick in 2..=5 {
        budget.begin_tick(tick, Default::default());
        insert_flat_tile(&mut nav, NavTileCoord::new(200, tick as i32));
        agent.update_tiled_plan(
            &nav,
            &filter,
            start,
            goal.as_dvec3(),
            &mut budget.request(Entity::PLACEHOLDER),
        );
        assert!(agent.is_unreachable());
        assert_eq!(budget.attempts, before);
    }
    insert_flat_tile(&mut nav, NavTileCoord::new(1, 0));
    agent.update_tiled_plan(
        &nav,
        &filter,
        start,
        goal.as_dvec3(),
        &mut budget.request(Entity::PLACEHOLDER),
    );
    assert!(agent.has_path());
    assert_eq!(budget.attempts, before + 1);
}

fn bridge(z: f32) -> crate::OffMeshLink3d {
    crate::OffMeshLink3d {
        start: Vec3::new(24., 0., z),
        end: Vec3::new(52., 0., z),
        bidirectional: false,
        cost_multiplier: 1.,
        tag: 7,
        area: crate::NavAreaId(1),
    }
}

fn islands() -> TiledNavMesh3d {
    let mut grid = TiledNavMesh3d::default();
    for x in [0, 1, 3, 5] {
        insert_flat_tile(&mut grid, NavTileCoord::new(x, 0));
    }
    grid
}

#[test]
fn portal_and_directed_jump_share_a_corridor_and_respect_filters() {
    let mut grid = islands();
    let jump = bridge(4.);
    let id = grid.add_off_mesh_link(jump, 0.).unwrap();
    assert_eq!(
        grid.add_off_mesh_link(jump, 0.),
        Err(crate::NavQueryError::DuplicateLink)
    );
    let start = Vec3::new(2., 0., 4.);
    let path = grid.find_path(start, jump.end, 0.).unwrap();
    assert_eq!(
        path.tile_corridor()
            .iter()
            .map(|t| t.coord.x)
            .collect::<Vec<_>>(),
        [0, 1, 3]
    );
    let marker = path.links()[0];
    assert_eq!((marker.id, marker.tag), (id, 7));
    assert_eq!(
        path.points()[marker.start_index..=marker.start_index + 1],
        [jump.start, jump.end]
    );
    assert!(grid.find_path(jump.end, start, 0.).is_none());
    let mut filter = NavQueryFilter::default();
    filter.area_mask.0 &= crate::NavAreaMask::from_area(crate::NavAreaId(0)).0;
    assert!(
        grid.find_path_with_filter(start, jump.end, 0., &filter)
            .is_none()
    );
    let mut agent = NavAgent3d::default();
    agent.follow_path(path);
    assert_eq!(agent.advance_with_tiled(&grid, start, 100.), jump.end);
    assert!(agent.is_finished());
}

#[test]
fn unrelated_edits_do_not_spend_repath_budget_and_unload_retires_only_incident_links() {
    use crate::OffMeshLinkPolicy::Closed;
    let mut grid = islands();
    let jump = bridge(4.);
    let id = grid.add_off_mesh_link(jump, 0.).unwrap();
    let other = crate::OffMeshLink3d {
        start: Vec3::new(2., 0., 4.),
        end: Vec3::new(85., 0., 4.),
        ..jump
    };
    let unused = grid.add_off_mesh_link(other, 0.).unwrap();
    let mut agent = NavAgent3d::autonomous(jump.end);
    let mut budget = RepathBudget::default();
    let query = NavMesh3dQuery::default();
    for tick in 1..=3 {
        if tick == 2 {
            assert!(grid.set_off_mesh_link_policy(unused, Closed));
        }
        if tick == 3 {
            assert!(grid.remove_off_mesh_link(unused));
        }
        budget.begin_tick(tick, Default::default());
        let step = agent
            .prepare(
                &query,
                Some(&grid),
                grid.filter(),
                jump.start,
                0.05,
                &mut budget.request(Entity::PLACEHOLDER),
            )
            .unwrap();
        assert_eq!(step.travel, Travel::Link);
        assert_eq!(budget.attempts, usize::from(tick == 1));
    }
    let unaffected = grid.add_off_mesh_link(other, 0.).unwrap();
    let route = grid.find_path(other.start, other.end, 0.).unwrap();
    grid.remove_tile(NavTileCoord::new(3, 0)).unwrap();
    assert_eq!(grid.off_mesh_link_policy(id), None);
    assert_eq!(grid.off_mesh_link_ids(), [unaffected]);
    assert!(grid.is_path_current(&route));
    assert!(!grid.is_path_current(agent.path.as_ref().unwrap()));
}

#[test]
fn draining_steering_lands_while_new_queries_use_a_detour() {
    use crate::OffMeshLinkPolicy::DrainOnly;
    let mut grid = islands();
    let jump = bridge(4.);
    let id = grid.add_off_mesh_link(jump, 0.).unwrap();
    let detour = grid.add_off_mesh_link(bridge(10.), 0.).unwrap();
    let mut agent = NavAgent3d::autonomous(jump.end);
    let mut budget = RepathBudget::default();
    let query = NavMesh3dQuery::default();
    budget.begin_tick(1, Default::default());
    agent
        .prepare(
            &query,
            Some(&grid),
            grid.filter(),
            jump.start,
            0.05,
            &mut budget.request(Entity::PLACEHOLDER),
        )
        .unwrap();
    let mid = jump.start.lerp(jump.end, 0.5);
    agent.commit_travel(mid.as_dvec3(), None);
    let snapshot = agent.off_mesh_link_snapshot().unwrap();
    assert!(grid.set_off_mesh_link_policy(id, DrainOnly));
    assert_eq!(
        grid.find_path(jump.start, jump.end, 0.).unwrap().links()[0].id,
        detour
    );
    let mut resumed = NavAgent3d::autonomous(jump.end);
    assert_eq!(
        resumed
            .resume_off_mesh_link_snapshot_on_tiled(&grid, snapshot)
            .unwrap(),
        mid
    );
    assert_eq!(resumed.advance_with_tiled(&grid, mid, 20.), jump.end);
    budget.begin_tick(2, Default::default());
    let step = agent
        .prepare(
            &query,
            Some(&grid),
            grid.filter(),
            mid,
            0.05,
            &mut budget.request(Entity::PLACEHOLDER),
        )
        .unwrap();
    assert_eq!(step.travel, Travel::Link);
    assert_eq!(budget.attempts, 0);
    agent.commit_travel(jump.end.as_dvec3(), None);
    assert!(agent.active_off_mesh_link().is_none());
    assert!(agent.is_finished());
}

#[cfg(feature = "rollback")]
#[test]
fn tiled_checkpoint_restores_draining_agent_and_canonical_digest() {
    use crate::{OffMeshLinkPolicy::DrainOnly, rollback::NavCheckpoint3d};
    use nara_ecs::World;
    use nara_input::replay::CanonicalDigest;
    let mut grid = islands();
    let jump = bridge(4.);
    let id = grid.add_off_mesh_link(jump, 0.).unwrap();
    let mut agent = NavAgent3d::default();
    agent.follow_path(grid.find_path(jump.start, jump.end, 0.).unwrap());
    let mid = agent.advance_with_tiled(&grid, jump.start, 14.);
    assert!(grid.set_off_mesh_link_policy(id, DrainOnly));
    let mut world = World::new();
    world.insert_resource(grid);
    let digest = |world: &World, agent: &NavAgent3d| {
        let mut d = CanonicalDigest::new("tiled-crossing");
        NavCheckpoint3d::write_digest(world, |_| None, &mut d).unwrap();
        agent
            .write_checkpoint_digest(None, world.get_resource(), &mut d)
            .unwrap();
        d.finish()
    };
    let before = digest(&world, &agent);
    let checkpoint = NavCheckpoint3d::capture(&world, |_| true);
    let mut restored = agent.clone();
    let expected = agent.advance_with_tiled(world.resource(), mid, 5.);
    assert!(
        world
            .resource_mut::<TiledNavMesh3d>()
            .remove_off_mesh_link(id)
    );
    assert_ne!(before, digest(&world, &restored));
    checkpoint.restore(&mut world);
    assert_eq!(before, digest(&world, &restored));
    assert_eq!(
        world.resource::<TiledNavMesh3d>().off_mesh_link_policy(id),
        Some(DrainOnly)
    );
    assert_eq!(
        restored.advance_with_tiled(world.resource(), mid, 5.),
        expected
    );
    assert_eq!(
        agent.off_mesh_link_snapshot(),
        restored.off_mesh_link_snapshot()
    );
    assert!(agent.checkpoint_eq(&restored));
}

#[cfg(feature = "rollback")]
#[test]
fn fixed_step_rewind_reproduces_portal_jump_and_landing() {
    use crate::{OffMeshLinkPolicy, TiledNavMesh3dPlugin, rollback::NavCheckpoint3d};
    use nara_app::App;
    use nara_scene::spatial::Transform;
    use std::time::Duration;

    let mut grid = islands();
    let jump = bridge(4.);
    let id = grid.add_off_mesh_link(jump, 0.).unwrap();
    let mut app = App::new();
    app.insert_resource(grid).unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default().with_deterministic_bakes(true))
        .unwrap();
    let goal = Vec3::new(60., 0., 4.);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(Vec3::new(8., 0., 4.)),
            NavAgent3d::autonomous(goal)
                .with_radius(0.)
                .with_speed(20.)
                .with_acceleration(0.),
        ))
        .id();
    let step = Duration::from_millis(50);
    let agent = |app: &App| app.world().get::<NavAgent3d>(entity).unwrap().clone();
    let pose = |app: &App| *app.world().get::<Transform>(entity).unwrap();
    for _ in 0..60 {
        app.step_fixed(step).unwrap();
        if agent(&app).active_off_mesh_link().is_some() {
            break;
        }
    }
    let saved = agent(&app);
    assert_eq!(saved.active_off_mesh_link().unwrap().id, id);
    let transform = pose(&app);
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<TiledNavMesh3d>()
            .set_off_mesh_link_policy(id, OffMeshLinkPolicy::DrainOnly)
    );
    let clock = app.capture_fixed_timeline().unwrap();
    let checkpoint = NavCheckpoint3d::capture(app.world(), |_| true);
    app.step_fixed(step).unwrap();
    let expected = agent(&app);
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<TiledNavMesh3d>()
            .remove_off_mesh_link(id)
    );
    app.restore_fixed_timeline(&clock).unwrap();
    let world = app.world_mut().unwrap();
    checkpoint.restore(world);
    *world.get_mut::<NavAgent3d>(entity).unwrap() = saved;
    *world.get_mut::<Transform>(entity).unwrap() = transform;
    app.step_fixed(step).unwrap();
    assert!(expected.checkpoint_eq(&agent(&app)));
    for _ in 0..60 {
        if agent(&app).active_off_mesh_link().is_none() {
            break;
        }
        app.step_fixed(step).unwrap();
    }
    assert!(agent(&app).active_off_mesh_link().is_none());
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<TiledNavMesh3d>()
            .remove_off_mesh_link(id)
    );
    app.step_fixed(step).unwrap();
    assert_eq!(
        app.world()
            .resource::<crate::NavStepMetrics3d>()
            .searches_performed,
        0
    );
    assert!(pose(&app).translation.x > jump.end.x);
}

#[cfg(feature = "rollback")]
#[test]
fn tiled_external_reverse_crossing_replays_the_same_landing() {
    use crate::{NavLinkAnchor, NavTraversalKind, OffMeshLinkPolicy, rollback::NavCheckpoint3d};
    use nara_ecs::World;
    let mut world = World::new();
    let mut grid = islands();
    let spec = crate::OffMeshLink3d {
        bidirectional: true,
        ..bridge(4.)
    };
    let id = grid.add_off_mesh_link(spec, 0.).unwrap();
    grid.set_off_mesh_link_kind(id, NavTraversalKind::External);
    grid.set_off_mesh_link_anchors(
        id,
        NavLinkAnchor::EntityLocal {
            entity: Entity::PLACEHOLDER,
            offset: Vec3::ZERO,
        },
        NavLinkAnchor::World(spec.end),
    );
    grid.update_link_anchors(|_, _| Some(spec.start));
    let route = grid.find_path(spec.end, spec.start, 0.).unwrap();
    let mut agent = NavAgent3d::default();
    agent.follow_path(route.clone());
    assert_eq!(agent.advance_with_tiled(&grid, spec.end, 100.), spec.end);
    let mid = spec.start.lerp(spec.end, 0.5) + Vec3::Y * 3.;
    assert_eq!(
        agent.submit_traversal_progress_on_tiled(&grid, id, 0.3, mid),
        Ok(mid)
    );
    grid.set_off_mesh_link_policy(id, OffMeshLinkPolicy::DrainOnly);
    world.insert_resource(grid);
    let saved = NavCheckpoint3d::capture(&world, |_| true);
    let run = |world: &mut World| {
        let mut grid = world.resource_mut::<TiledNavMesh3d>();
        let mut rider = agent.clone();
        let exit = spec.start + Vec3::Z;
        assert!(grid.update_link_anchors(|_, _| Some(exit)));
        assert!(!grid.is_path_current(&route));
        assert_eq!(rider.advance_with_tiled(&grid, mid, 5.), mid);
        let request = rider.traversal_request().unwrap();
        assert_eq!(
            (request.start, request.end, request.progress),
            (spec.end, exit, 0.3)
        );
        assert_eq!(
            rider.submit_traversal_progress_on_tiled(&grid, id, 1., mid),
            Ok(exit)
        );
        assert!(rider.is_finished());
        (request, grid.off_mesh_link_revision(id))
    };
    let expected = run(&mut world);
    assert!(
        world
            .resource_mut::<TiledNavMesh3d>()
            .remove_off_mesh_link(id)
    );
    saved.restore(&mut world);
    assert_eq!(run(&mut world), expected);
}

#[test]
fn equal_cost_bidirectional_links_use_registration_order_and_gate_policy() {
    use crate::{NavQueryError, OffMeshLink3d, OffMeshLinkController3d, OffMeshLinkPolicy};
    let mut grid = islands();
    let jump = OffMeshLink3d {
        bidirectional: true,
        ..bridge(4.)
    };
    let first = grid.add_off_mesh_link(jump, 0.).unwrap();
    let second = grid
        .add_off_mesh_link(OffMeshLink3d { tag: 8, ..jump }, 0.)
        .unwrap();
    let reverse = grid.find_path(jump.end, jump.start, 0.).unwrap();
    assert_eq!(reverse.links()[0].id, first);
    let mut agent = NavAgent3d::default();
    agent.follow_path(reverse);
    let mid = agent.advance_with_tiled(&grid, jump.end, 14.);
    let saved = agent.off_mesh_link_snapshot().unwrap();
    let mut gate = OffMeshLinkController3d::new(first);
    gate.set_progress(1.);
    assert!(gate.sync_tiled(&mut grid));
    assert!(!gate.sync_tiled(&mut grid));
    assert_eq!(
        grid.off_mesh_link_policy(first),
        Some(OffMeshLinkPolicy::Closed)
    );
    assert_eq!(
        grid.find_path(jump.end, jump.start, 0.).unwrap().links()[0].id,
        second
    );
    assert_eq!(agent.advance_with_tiled(&grid, mid, 4.), mid);
    assert_eq!(
        agent.resume_off_mesh_link_snapshot_on_tiled(&grid, saved),
        Err(NavQueryError::LinkUnavailable)
    );
    assert_eq!(agent.off_mesh_link_snapshot(), Some(saved));
    gate.set_progress(0.);
    assert!(gate.sync_tiled(&mut grid));
    assert_eq!(agent.advance_with_tiled(&grid, mid, 20.), jump.start);
}

#[test]
fn tiled_link_swaps_are_atomic_and_source_anchors_survive_rebase() {
    use crate::NavLinkAnchor::World;
    let mut grid = islands();
    let first = bridge(4.002);
    let second = bridge(10.002);
    let a = grid.add_off_mesh_link(first, 0.).unwrap();
    let b = grid.add_off_mesh_link(second, 0.).unwrap();
    for (id, spec) in [(a, second), (b, first)] {
        grid.set_off_mesh_link_anchors(id, World(spec.start), World(spec.end));
    }
    assert!(grid.update_link_anchors(|_, _| None));
    for delta in [DVec3::Z * 16_777_216., DVec3::ZERO] {
        grid.set_source_to_local(delta);
        assert!(!grid.update_link_anchors(|_, _| None));
    }
    for (id, spec) in [(a, second), (b, first)] {
        assert_eq!(
            grid.find_path(spec.start, spec.end, 0.).unwrap().links()[0].id,
            id
        );
    }
}

#[test]
fn tiled_linear_uses_live_landing_and_preserves_explicit_corridor() {
    use crate::NavLinkAnchor::World;
    let mut grid = islands();
    let jump = bridge(4.);
    let id = grid.add_off_mesh_link(jump, 0.).unwrap();
    grid.set_off_mesh_link_anchors(id, World(jump.start), World(jump.end));
    grid.update_link_anchors(|_, _| None);
    let goal = jump.end + Vec3::X * 5.;
    let path = grid.find_path(jump.start, goal, 0.).unwrap();
    let mut manual = NavAgent3d::default();
    manual.follow_path(path.clone());
    let mid = manual.advance_with_tiled(&grid, jump.start, 10.);
    let mut fixed = manual.clone();
    let cursor = fixed.landing_cursor().unwrap();
    fixed.commit_travel(jump.end.as_dvec3(), None);
    assert_eq!(fixed.corridor, cursor);
    assert_eq!(fixed.remaining(), [goal]);
    assert_eq!(manual.advance_with_tiled(&grid, mid, 30.), goal);
    assert_eq!(manual.corridor, cursor);
    let mut shifted = NavAgent3d::default();
    shifted.follow_path(path);
    assert_eq!(shifted.advance_with_tiled(&grid, jump.start, 10.), mid);
    let live = jump.end + Vec3::Z;
    grid.set_off_mesh_link_anchors(id, World(jump.start), World(live));
    grid.update_link_anchors(|_, _| None);
    assert_eq!(shifted.advance_with_tiled(&grid, mid, 30.), live);
    assert_eq!(shifted.path_status(), crate::NavPathStatus::Invalidated);
}

#[test]
fn closed_external_tiled_crossing_can_cancel_at_grounded_launch() {
    let mut grid = islands();
    let jump = bridge(4.);
    let id = grid.add_off_mesh_link(jump, 0.).unwrap();
    grid.set_off_mesh_link_kind(id, crate::NavTraversalKind::Jump);
    let mut agent = NavAgent3d::default();
    agent.follow_path(grid.find_path(jump.start, jump.end, 0.).unwrap());
    assert_eq!(agent.advance_with_tiled(&grid, jump.start, 1.), jump.start);
    let apex = jump.start.midpoint(jump.end) + Vec3::Y * 5.;
    agent
        .submit_traversal_progress_on_tiled(&grid, id, 0.5, apex)
        .unwrap();
    grid.set_off_mesh_link_policy(id, crate::OffMeshLinkPolicy::Closed);
    let mut budget = RepathBudget::default();
    assert!(
        agent
            .prepare(
                &NavMesh3dQuery::default(),
                Some(&grid),
                grid.filter(),
                apex,
                0.05,
                &mut budget.request(Entity::PLACEHOLDER)
            )
            .is_none()
    );
    assert_eq!(agent.cancel_traversal(), Some(jump.start));
}
