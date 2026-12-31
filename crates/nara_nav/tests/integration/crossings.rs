use std::sync::Arc;

use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::{Vec2, Vec3};
use nara_ecs::Entity;
use nara_nav::{
    MotionMode, Nav2dPlugin, Nav3dPlugin, NavAgent2d, NavAgent3d, NavAreaId, NavAreaMask,
    NavMesh2dAsset, NavMesh2dQuery, NavMesh3dAsset, NavMesh3dQuery, NavPathStatus, NavQueryFilter,
    OffMeshLink2d, OffMeshLink3d, OffMeshLinkId,
};
use nara_scene::spatial::Transform;

const ENTRY: Vec2 = Vec2::new(2., 1.);
const LANDING: Vec2 = Vec2::new(8., 1.);
const GOAL: Vec2 = Vec2::new(9., 1.);

fn xyz(p: Vec2) -> Vec3 {
    Vec3::new(p.x, 0., p.y)
}

// Run the same two banks in XY and XZ. The direct and backup links each have their own
// area, so the cooked XY graph can close them independently of the XZ runtime handles.
struct Crossing {
    app: App,
    agents: (Entity, Entity),
    bridges: [OffMeshLinkId; 2],
}

impl Crossing {
    fn new(mode: MotionMode) -> Self {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, Nav2dPlugin, Nav3dPlugin))
            .unwrap();
        let vertices = [0., 7.]
            .into_iter()
            .flat_map(|x| {
                [
                    Vec2::new(x, 0.),
                    Vec2::new(x + 3., 0.),
                    Vec2::new(x + 3., 4.),
                    Vec2::new(x, 4.),
                ]
            })
            .collect::<Vec<_>>();
        let faces = vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]];
        let areas = vec![NavAreaId(3), NavAreaId(3), NavAreaId(0), NavAreaId(0)];
        let links = [1, 2].map(|area| {
            let offset = Vec2::Y * (f32::from(area) - 1.) * 2.;
            OffMeshLink2d {
                start: ENTRY + offset,
                end: LANDING + offset,
                area: NavAreaId(area),
                tag: u32::from(area),
                bidirectional: false,
                cost_multiplier: 1.,
                max_snap_distance: 0.,
            }
        });
        let flat = NavMesh2dAsset::new(vertices.clone(), faces.clone())
            .unwrap()
            .with_navigation(areas.clone(), [1.; 64], links.to_vec())
            .unwrap();
        let mesh = NavMesh3dAsset::new(vertices.into_iter().map(xyz).collect(), faces)
            .unwrap()
            .with_areas(areas, [1.; 64])
            .unwrap();
        let mut spatial = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
        let bridges = links.map(|link| {
            spatial
                .add_off_mesh_link(
                    OffMeshLink3d {
                        start: xyz(link.start),
                        end: xyz(link.end),
                        area: link.area,
                        tag: link.tag,
                        bidirectional: false,
                        cost_multiplier: 1.,
                    },
                    0.,
                )
                .unwrap()
        });
        let world = app.world_mut().unwrap();
        world.insert_resource(NavMesh2dQuery::new(Arc::new(flat)).unwrap());
        world.insert_resource(spatial);
        let agents = (
            world
                .spawn((
                    Transform::from_translation(ENTRY.extend(0.0)),
                    NavAgent2d::autonomous(GOAL)
                        .with_speed(6.)
                        .with_acceleration(0.)
                        .with_radius(0.)
                        .with_arrival_distance(0.001)
                        .with_max_snap_distance(0.1)
                        .with_motion_mode(mode),
                ))
                .id(),
            world
                .spawn((
                    Transform::from_translation(xyz(ENTRY)),
                    NavAgent3d::autonomous(xyz(GOAL))
                        .with_speed(6.)
                        .with_acceleration(0.)
                        .with_radius(0.)
                        .with_max_snap_distance(0.1)
                        .with_motion_mode(mode),
                ))
                .id(),
        );
        Self {
            app,
            agents,
            bridges,
        }
    }

    fn step(&mut self, count: usize) {
        for _ in 0..count {
            self.app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
    }

    fn close(&mut self, index: usize) {
        let world = self.app.world_mut().unwrap();
        assert!(
            world
                .resource_mut::<NavMesh3dQuery>()
                .remove_off_mesh_link(self.bridges[index])
        );
        let mut nav = world.resource_mut::<NavMesh2dQuery>();
        let mut filter = nav.filter().clone();
        filter.area_mask.0 &= !(1 << (index + 1));
        nav.set_filter(filter);
    }

    fn teleport(&mut self, point: Vec2) {
        let world = self.app.world_mut().unwrap();
        world
            .get_mut::<Transform>(self.agents.0)
            .unwrap()
            .set_xy(point);
        world
            .get_mut::<Transform>(self.agents.1)
            .unwrap()
            .translation = xyz(point);
    }

    fn agents(&self) -> (&NavAgent2d, &NavAgent3d) {
        let world = self.app.world();
        (
            world.get(self.agents.0).unwrap(),
            world.get(self.agents.1).unwrap(),
        )
    }

    fn check(&self, status: NavPathStatus) {
        let (flat, spatial) = self.agents();
        assert_eq!(flat.path_status(), status);
        assert_eq!(spatial.path_status(), status);
    }
}

#[test]
fn removing_the_backup_during_retreat_keeps_the_original_safe_anchor() {
    let mut run = Crossing::new(MotionMode::Transform);
    run.step(25);
    run.close(0);
    run.step(2);
    run.check(NavPathStatus::Following);
    let (flat, spatial) = run.agents();
    assert!(flat.velocity().x < 0. && spatial.velocity().x < 0.);
    run.close(1);
    run.step(1);
    run.check(NavPathStatus::Partial);
    let (flat, spatial) = run.agents();
    assert_eq!(flat.remaining()[0], ENTRY);
    assert_eq!(spatial.remaining()[0], xyz(ENTRY));
    assert!(flat.velocity().x < 0. && spatial.velocity().x < 0.);
    run.step(65);
    let (flat, spatial) = run.agents();
    assert!(flat.is_finished() && spatial.is_finished());
    run.check(NavPathStatus::Partial);
}

#[test]
fn confirmed_velocity_landing_precedes_link_removal() {
    let mut run = Crossing::new(MotionMode::Velocity);
    run.step(1);
    let (flat, spatial) = run.agents();
    assert_eq!(flat.remaining()[0], LANDING);
    assert_eq!(spatial.remaining()[0], xyz(LANDING));
    run.teleport(LANDING);
    run.close(0);
    run.step(1);
    let (flat, spatial) = run.agents();
    assert_eq!(flat.remaining(), &[GOAL]);
    assert_eq!(spatial.remaining(), &[xyz(GOAL)]);
    assert!(flat.velocity().x > 0. && spatial.velocity().x > 0.);
}

#[test]
fn velocity_controller_at_takeoff_can_choose_a_cheaper_crossing() {
    let mut run = Crossing::new(MotionMode::Velocity);
    run.step(1);
    let (flat, spatial) = run.agents();
    assert_eq!(flat.remaining()[0], LANDING);
    assert_eq!(spatial.remaining()[0], xyz(LANDING));
    let world = run.app.world_mut().unwrap();
    let mut filter = NavQueryFilter::default();
    filter.set_area_cost(NavAreaId(1), 50.).unwrap();
    world
        .resource_mut::<NavMesh2dQuery>()
        .set_filter(filter.clone());
    world.resource_mut::<NavMesh3dQuery>().set_filter(filter);
    run.step(1);
    let (flat, spatial) = run.agents();
    assert!(flat.remaining().contains(&(ENTRY + 2. * Vec2::Y)));
    assert!(spatial.remaining().contains(&xyz(ENTRY + 2. * Vec2::Y)));
}

#[test]
fn teleport_to_valid_ground_releases_an_unprojectable_retreat_anchor() {
    let mut run = Crossing::new(MotionMode::Transform);
    run.step(25);
    run.close(0);
    let world = run.app.world_mut().unwrap();
    let mask = NavAreaMask::from_area(NavAreaId(0));
    world.get_mut::<NavAgent2d>(run.agents.0).unwrap().area_mask = mask;
    world.get_mut::<NavAgent3d>(run.agents.1).unwrap().area_mask = mask;
    run.step(2);
    run.check(NavPathStatus::WaitingForSurface);
    run.teleport(LANDING);
    // Initial requests outrank the retry. The deferred step must not forget the teleport.
    for _ in 0..32 {
        run.app.world_mut().unwrap().spawn((
            Transform::from_translation(LANDING.extend(0.0)),
            NavAgent2d::autonomous(GOAL).with_radius(0.),
        ));
        run.app.world_mut().unwrap().spawn((
            Transform::from_translation(xyz(LANDING)),
            NavAgent3d::autonomous(xyz(GOAL)).with_radius(0.),
        ));
    }
    run.step(1);
    run.check(NavPathStatus::Pending);
    run.step(1);
    run.check(NavPathStatus::Following);
    let (flat, spatial) = run.agents();
    assert!(flat.velocity().x > 0. && spatial.velocity().x > 0.);
    run.step(30);
    run.check(NavPathStatus::Arrived);
}

use nara_nav::{NavRepathConfig, NavStepMetrics2d, NavStepMetrics3d, OffMeshLinkPolicy::*};

impl Crossing {
    fn direct_2d(&self) -> OffMeshLinkId {
        let q = self.app.world().resource::<NavMesh2dQuery>();
        q.find_path(ENTRY, GOAL, q.filter()).unwrap().links()[0].id
    }
    fn policy(&mut self, flat: OffMeshLinkId, p: nara_nav::OffMeshLinkPolicy) {
        let w = self.app.world_mut().unwrap();
        assert!(
            w.resource_mut::<NavMesh2dQuery>()
                .set_off_mesh_link_policy(flat, p)
        );
        assert!(
            w.resource_mut::<NavMesh3dQuery>()
                .set_off_mesh_link_policy(self.bridges[0], p)
        );
        assert_eq!(
            w.resource::<NavMesh2dQuery>().off_mesh_link_policy(flat),
            Some(p)
        );
        assert_eq!(
            w.resource::<NavMesh3dQuery>()
                .off_mesh_link_policy(self.bridges[0]),
            Some(p)
        );
    }
    fn positions(&self, id: (Entity, Entity)) -> (Vec2, Vec3) {
        let world = self.app.world();
        (
            world.get::<Transform>(id.0).unwrap().xy(),
            world.get::<Transform>(id.1).unwrap().translation,
        )
    }
}

#[test]
fn drain_admits_only_committed_crossings_and_preserves_local_traffic() {
    let mut run = Crossing::new(MotionMode::Transform);
    let flat = run.direct_2d();
    let w = run.app.world_mut().unwrap();
    assert!(
        !w.resource_mut::<NavMesh3dQuery>()
            .set_off_mesh_link_policy(flat, Closed)
    );
    assert!(
        !w.resource_mut::<NavMesh2dQuery>()
            .set_off_mesh_link_policy(run.bridges[0], Closed)
    );
    let [local, a, b] = [Vec2::new(2.8, 1.), GOAL, GOAL].map(|goal| {
        let start = Vec2::new(0.2, 1.);
        (
            w.spawn((
                Transform::from_translation(start.extend(0.0)),
                NavAgent2d::autonomous(goal)
                    .with_radius(0.)
                    .with_speed(1.)
                    .with_arrival_distance(0.),
            ))
            .id(),
            w.spawn((
                Transform::from_translation(xyz(start)),
                NavAgent3d::autonomous(xyz(goal))
                    .with_radius(0.)
                    .with_speed(1.),
            ))
            .id(),
        )
    });
    run.step(15);
    let link = run.agents().1.active_off_mesh_link().unwrap();
    assert_eq!(
        (link.id, link.start, link.end, link.tag, link.area),
        (run.bridges[0], xyz(ENTRY), xyz(LANDING), 1, NavAreaId(1))
    );
    assert!((link.progress - 0.25).abs() < 1e-5);
    assert_eq!(run.agents().0.active_off_mesh_link().unwrap().id, flat);
    run.app
        .world_mut()
        .unwrap()
        .insert_resource(NavRepathConfig::new(1));
    run.policy(flat, DrainOnly);
    assert_ne!(run.direct_2d(), flat);
    let q = run.app.world().resource::<NavMesh3dQuery>();
    assert_eq!(
        q.find_path(xyz(ENTRY), xyz(GOAL), 0.1).unwrap().links()[0].id,
        run.bridges[1]
    );
    for tick in 0..46 {
        let before = run.positions(local);
        let active = run.positions(run.agents);
        run.step(1);
        let next = run.positions(local);
        let now = run.positions(run.agents);
        assert!(next.0.x > before.0.x && next.1.x > before.1.x);
        assert!(now.0.x > active.0.x && now.1.x > active.1.x);
        let world = run.app.world();
        let searches = usize::from(tick < 2);
        assert_eq!(
            world.resource::<NavStepMetrics2d>().searches_performed,
            searches
        );
        assert_eq!(
            world.resource::<NavStepMetrics3d>().searches_performed,
            searches
        );
        if tick == 1 {
            for id in [a, b] {
                assert!(
                    world
                        .get::<NavAgent2d>(id.0)
                        .unwrap()
                        .remaining()
                        .contains(&(ENTRY + 2. * Vec2::Y))
                );
                assert!(
                    world
                        .get::<NavAgent3d>(id.1)
                        .unwrap()
                        .remaining()
                        .contains(&xyz(ENTRY + 2. * Vec2::Y))
                );
            }
        }
    }
    assert!(run.agents().0.active_off_mesh_link().is_none());
    assert!(run.agents().1.active_off_mesh_link().is_none());
    run.policy(flat, Closed);
    run.step(1);
    let world = run.app.world();
    assert_eq!(world.resource::<NavStepMetrics2d>().searches_performed, 0);
    assert_eq!(world.resource::<NavStepMetrics3d>().searches_performed, 0);
    assert_ne!(run.direct_2d(), flat);
    run.policy(flat, Open);
    assert_eq!(run.direct_2d(), flat);
    assert_eq!(
        run.app
            .world()
            .resource::<NavMesh3dQuery>()
            .find_path(xyz(ENTRY), xyz(GOAL), 0.)
            .unwrap()
            .links()[0]
            .id,
        run.bridges[0]
    );
    let walkers = [local, a, b];
    let before = walkers.map(|id| run.positions(id));
    run.step(1);
    let world = run.app.world();
    assert_eq!(world.resource::<NavStepMetrics2d>().searches_performed, 1);
    assert_eq!(world.resource::<NavStepMetrics3d>().searches_performed, 1);
    for (id, previous) in walkers.into_iter().zip(before) {
        let current = run.positions(id);
        assert!(current.0.x > previous.0.x && current.1.x > previous.1.x);
        assert!(world.get::<NavAgent2d>(id.0).unwrap().has_path());
        assert!(world.get::<NavAgent3d>(id.1).unwrap().has_path());
    }
}

#[test]
fn drain_rejects_a_velocity_controller_still_at_takeoff() {
    let mut run = Crossing::new(MotionMode::Velocity);
    let id = run.direct_2d();
    run.step(1);
    assert_eq!(run.agents().0.active_off_mesh_link(), None);
    assert_eq!(run.agents().1.active_off_mesh_link(), None);
    run.policy(id, DrainOnly);
    run.step(1);
    assert!(run.agents().0.remaining().contains(&(ENTRY + 2. * Vec2::Y)));
    assert!(
        run.agents()
            .1
            .remaining()
            .contains(&xyz(ENTRY + 2. * Vec2::Y))
    );
}

#[test]
fn closed_interrupts_a_live_crossing_and_retreats_to_the_entry() {
    let mut run = Crossing::new(MotionMode::Transform);
    let id = run.direct_2d();
    run.step(25);
    run.policy(id, Closed);
    run.step(1);
    let (a, b) = run.agents();
    assert!(a.active_off_mesh_link().is_none() && b.active_off_mesh_link().is_none());
    assert!(a.velocity().x < 0. && b.velocity().x < 0.);
}

#[test]
fn fresh_app_rebinds_saved_direction_and_matches_uninterrupted_motion() {
    for precise in [false, true] {
        let mut live = Crossing::new(MotionMode::Transform);
        let mut loaded = Crossing::new(MotionMode::Transform);
        for run in [&mut live, &mut loaded] {
            if precise {
                let world = run.app.world_mut().unwrap();
                world
                    .get_mut::<NavAgent2d>(run.agents.0)
                    .unwrap()
                    .acceleration = 9.;
                world
                    .get_mut::<NavAgent3d>(run.agents.1)
                    .unwrap()
                    .acceleration = 9.;
            }
        }
        live.step(23);
        let (a, b) = live.agents();
        let flat = a.active_off_mesh_link().unwrap();
        let spatial = b.active_off_mesh_link().unwrap();
        let new_id = loaded.direct_2d();
        loaded.policy(new_id, DrainOnly);
        let w = loaded.app.world_mut().unwrap();
        let mut x = w.get_mut::<NavAgent2d>(loaded.agents.0).unwrap();
        let from = if precise {
            x.resume_off_mesh_link_snapshot(a.off_mesh_link_snapshot().unwrap())
        } else {
            x.resume_off_mesh_link(flat)
        }
        .unwrap();
        assert_eq!(x.active_off_mesh_link(), Some(flat));
        for progress in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
            let mut bad = flat;
            bad.progress = progress;
            assert!(x.resume_off_mesh_link(bad).is_err());
            assert_eq!(x.active_off_mesh_link(), Some(flat));
        }
        let mut y = w.get_mut::<NavAgent3d>(loaded.agents.1).unwrap();
        let from3 = if precise {
            y.resume_off_mesh_link_snapshot(b.off_mesh_link_snapshot().unwrap())
        } else {
            y.resume_off_mesh_link(spatial)
        }
        .unwrap();
        let mut bad = spatial;
        bad.progress = f32::NAN;
        assert!(y.resume_off_mesh_link(bad).is_err());
        w.get_mut::<Transform>(loaded.agents.0)
            .unwrap()
            .set_xy(from);
        w.get_mut::<Transform>(loaded.agents.1).unwrap().translation = from3;
        for tick in 0..100 {
            live.step(1);
            loaded.step(1);
            let expected = live.positions(live.agents);
            let actual = loaded.positions(loaded.agents);
            if precise {
                assert_eq!(actual, expected);
            } else {
                assert!(
                    actual.0.distance(expected.0) < 2e-6 && actual.1.distance(expected.1) < 2e-6
                );
            }
            if tick == 0 {
                assert_eq!(loaded.agents().0.active_off_mesh_link().unwrap().id, new_id);
                assert_eq!(
                    loaded.agents().1.active_off_mesh_link().unwrap().id,
                    loaded.bridges[0]
                );
            }
        }
        loaded.check(NavPathStatus::Arrived);
    }
}

#[cfg(feature = "rollback")]
#[test]
fn checkpoints_preserve_policy_and_crossing_but_ignore_metrics() {
    use nara_input::replay::CanonicalDigest;
    use nara_nav::rollback::{NavCheckpoint2d, NavCheckpoint3d};
    fn digest(run: &Crossing) -> [u8; 32] {
        let world = run.app.world();
        let mut d = CanonicalDigest::new("nav.crossing");
        NavCheckpoint2d::write_digest(world, |_| Some(0), &mut d).unwrap();
        NavCheckpoint3d::write_digest(world, |_| Some(0), &mut d).unwrap();
        let (a, b) = run.agents();
        a.write_checkpoint_digest(world.get_resource(), &mut d)
            .unwrap();
        b.write_checkpoint_digest(world.get_resource(), world.get_resource(), &mut d)
            .unwrap();
        d.finish()
    }
    for policy in [DrainOnly, Closed] {
        let mut run = Crossing::new(MotionMode::Transform);
        let id = run.direct_2d();
        run.step(20);
        run.policy(id, policy);
        let saved = digest(&run);
        let clock = run.app.capture_fixed_clock().unwrap();
        let world = run.app.world();
        let xy = NavCheckpoint2d::capture(world, |_| true);
        let spatial = NavCheckpoint3d::capture(world, |_| true);
        let row = (
            *world.get::<Transform>(run.agents.0).unwrap(),
            *world.get::<Transform>(run.agents.1).unwrap(),
            run.agents().0.clone(),
            run.agents().1.clone(),
        );
        run.policy(id, if policy == Closed { DrainOnly } else { Closed });
        assert_ne!(digest(&run), saved);
        run.policy(id, policy);
        // Both publications remain observable even when the policy is undone.
        let after_undo = digest(&run);
        assert_ne!(after_undo, saved);
        let replay = |run: &mut Crossing| {
            (0..50)
                .map(|_| {
                    run.step(1);
                    (digest(run), run.positions(run.agents))
                })
                .collect::<Vec<_>>()
        };
        let expected = replay(&mut run);
        run.policy(id, Open);
        run.app.restore_fixed_clock(clock).unwrap();
        let world = run.app.world_mut().unwrap();
        xy.restore(world);
        spatial.restore(world);
        world.entity_mut(run.agents.0).insert((row.0, row.2));
        world.entity_mut(run.agents.1).insert((row.1, row.3));
        world.resource_mut::<NavStepMetrics2d>().avoidance_us = u64::MAX;
        world.resource_mut::<NavStepMetrics2d>().submitted_agents = usize::MAX;
        world.resource_mut::<NavStepMetrics2d>().owner_solves = usize::MAX;
        world.resource_mut::<NavStepMetrics3d>().submitted_neighbors = usize::MAX;
        world.resource_mut::<NavStepMetrics3d>().retries = usize::MAX;
        world.resource_mut::<NavStepMetrics3d>().searches_performed = usize::MAX;
        assert_eq!(digest(&run), saved);
        run.policy(id, if policy == Closed { DrainOnly } else { Closed });
        run.policy(id, policy);
        assert_eq!(digest(&run), after_undo);
        assert_eq!(replay(&mut run), expected);
        let mut other = Crossing::new(MotionMode::Transform);
        let other_id = other.direct_2d();
        other.step(20);
        other.policy(other_id, policy);
        assert_eq!(digest(&other), saved);
    }
}

#[test]
fn a_later_draining_span_cannot_pull_an_agent_off_its_current_span() {
    let mut run = Crossing::new(MotionMode::Transform);
    let vertices: Vec<_> = [0., 7., 14.]
        .into_iter()
        .flat_map(|x| {
            [
                Vec2::new(x, 0.),
                Vec2::new(x + 3., 0.),
                Vec2::new(x + 3., 4.),
                Vec2::new(x, 4.),
            ]
        })
        .collect();
    let faces = vec![
        [0, 1, 2],
        [0, 2, 3],
        [4, 5, 6],
        [4, 6, 7],
        [8, 9, 10],
        [8, 10, 11],
    ];
    let links = [0., 7.].map(|x| OffMeshLink2d {
        start: ENTRY + Vec2::X * x,
        end: LANDING + Vec2::X * x,
        bidirectional: true,
        tag: 0,
        area: NavAreaId(0),
        cost_multiplier: 1.,
        max_snap_distance: 0.,
    });
    let xy = NavMesh2dAsset::new(vertices.clone(), faces.clone())
        .unwrap()
        .with_navigation(vec![NavAreaId(0); 6], [1.; 64], links.to_vec())
        .unwrap();
    let mesh = NavMesh3dAsset::new(vertices.into_iter().map(xyz).collect(), faces).unwrap();
    let mut spatial = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    for link in links {
        spatial
            .add_off_mesh_link(
                OffMeshLink3d {
                    start: xyz(link.start),
                    end: xyz(link.end),
                    bidirectional: true,
                    area: link.area,
                    tag: 0,
                    cost_multiplier: 1.,
                },
                0.,
            )
            .unwrap();
    }
    let mut flat = NavMesh2dQuery::new(Arc::new(xy)).unwrap();
    // Travel both links in reverse, making registration order differ from traversal order.
    let later = flat.off_mesh_link_ids()[0];
    run.bridges[0] = spatial.off_mesh_link_ids()[0];
    let w = run.app.world_mut().unwrap();
    assert!(flat.set_off_mesh_link_policy(later, Open));
    w.insert_resource(flat);
    w.insert_resource(spatial);
    w.get_mut::<NavAgent2d>(run.agents.0)
        .unwrap()
        .set_destination(ENTRY);
    w.get_mut::<NavAgent3d>(run.agents.1)
        .unwrap()
        .set_destination(xyz(ENTRY));
    run.teleport(links[1].end);
    run.step(20);
    run.policy(later, DrainOnly);
    run.step(1);
    assert_eq!(
        run.agents().0.active_off_mesh_link().unwrap().start,
        links[1].end
    );
    assert_eq!(
        run.agents().1.active_off_mesh_link().unwrap().end,
        xyz(links[1].start)
    );
    run.step(45);
    run.check(NavPathStatus::Partial);
    assert!(run.positions(run.agents).0.x >= 7. && run.positions(run.agents).1.x >= 7.);
    run.policy(later, Open);
    run.step(110);
    run.check(NavPathStatus::Arrived);
}

#[test]
fn resume_rejects_closed_links_on_a_new_query() {
    let mut run = Crossing::new(MotionMode::Transform);
    run.step(20);
    let mut load = Crossing::new(MotionMode::Transform);
    let flat = load.direct_2d();
    load.policy(flat, Closed);
    let w = load.app.world_mut().unwrap();
    w.get_mut::<NavAgent2d>(load.agents.0)
        .unwrap()
        .resume_off_mesh_link(run.agents().0.active_off_mesh_link().unwrap())
        .unwrap();
    w.get_mut::<NavAgent3d>(load.agents.1)
        .unwrap()
        .resume_off_mesh_link(run.agents().1.active_off_mesh_link().unwrap())
        .unwrap();
    load.step(1);
    assert!(load.agents().0.active_off_mesh_link().is_none());
    assert!(load.agents().1.active_off_mesh_link().is_none());
    assert!(load.agents().0.velocity().x < 0. && load.agents().1.velocity().x < 0.);
}

#[test]
fn entry_tolerance_does_not_commit_a_crossing() {
    let mut run = Crossing::new(MotionMode::Transform);
    let id = run.direct_2d();
    // One ULP above 2.1. The precise first step ends at 2.000000141,
    // inside the waypoint tolerance but still on the approach segment.
    run.teleport(Vec2::new(2.1_f32.next_up(), 1.));
    run.step(1);
    let (a, b) = run.agents();
    assert_eq!(a.remaining()[0], LANDING);
    assert_eq!(b.remaining()[0], xyz(LANDING));
    assert_eq!(a.active_off_mesh_link(), None);
    assert_eq!(b.active_off_mesh_link(), None);
    run.policy(id, DrainOnly);
    run.step(1);
    let (a, b) = run.agents();
    assert!(a.remaining().contains(&(ENTRY + Vec2::Y * 2.)));
    assert!(b.remaining().contains(&xyz(ENTRY + Vec2::Y * 2.)));
    assert_eq!(a.active_off_mesh_link(), None);
    assert_eq!(b.active_off_mesh_link(), None);
}

#[test]
fn velocity_entry_requires_a_confirmed_step_along_the_span() {
    for (position, committed) in [
        (Vec2::new(2.0_f32.next_up(), 1.), false),
        (ENTRY + Vec2::new(0.1, 0.1), false),
        (ENTRY + Vec2::X * 0.1, true),
    ] {
        let mut run = Crossing::new(MotionMode::Velocity);
        let id = run.direct_2d();
        run.step(1);
        run.teleport(position);
        run.policy(id, DrainOnly);
        run.step(1);
        let (a, b) = run.agents();
        assert_eq!(a.active_off_mesh_link().is_some(), committed);
        assert_eq!(b.active_off_mesh_link().is_some(), committed);
        if committed {
            assert_eq!(a.remaining()[0], LANDING);
            assert_eq!(b.remaining()[0], xyz(LANDING));
        }
    }
}

#[test]
fn contradictory_snapshot_cannot_replace_an_existing_crossing() {
    let mut run = Crossing::new(MotionMode::Transform);
    run.step(30);
    let (a, b) = run.agents();
    let (mut a, mut b) = (a.clone(), b.clone());
    let xy = a.off_mesh_link_snapshot().unwrap();
    let spatial = b.off_mesh_link_snapshot().unwrap();
    for position in [ENTRY, Vec2::new(5., 1.2)] {
        let mut bad = xy;
        bad.link.progress = 0.5;
        bad.position = position.as_dvec2();
        assert_eq!(
            a.resume_off_mesh_link_snapshot(bad),
            Err(nara_nav::NavQueryError::InvalidLinkPosition)
        );
        let mut bad = spatial;
        bad.link.progress = 0.5;
        bad.position = xyz(position).as_dvec3();
        assert_eq!(
            b.resume_off_mesh_link_snapshot(bad),
            Err(nara_nav::NavQueryError::InvalidLinkPosition)
        );
        assert_eq!(a.off_mesh_link_snapshot(), Some(xy));
        assert_eq!(b.off_mesh_link_snapshot(), Some(spatial));
    }
}

#[test]
fn query_resume_is_atomic_and_deferred_mismatch_never_seeks_a_claimed_anchor() {
    use nara_nav::NavQueryError;
    let mut live = Crossing::new(MotionMode::Transform);
    live.step(20);
    let (a, b) = live.agents();
    let (mut a, mut b) = (a.clone(), b.clone());
    let xy = a.off_mesh_link_snapshot().unwrap();
    let spatial = b.off_mesh_link_snapshot().unwrap();
    // In the same query, a valid handle for the other bridge is a mismatch.
    let w = live.app.world();
    let mut wrong_xy = xy;
    wrong_xy.link.id = w.resource::<NavMesh2dQuery>().off_mesh_link_ids()[1];
    let mut wrong_spatial = spatial;
    wrong_spatial.link.id = live.bridges[1];
    assert_eq!(
        a.resume_off_mesh_link_snapshot_on_query(w.resource(), wrong_xy),
        Err(NavQueryError::UnmatchedLink)
    );
    assert_eq!(
        b.resume_off_mesh_link_snapshot_on_query(w.resource(), wrong_spatial),
        Err(NavQueryError::UnmatchedLink)
    );
    for wrong_tag in [true, false] {
        let mut load = Crossing::new(MotionMode::Transform);
        let w = load.app.world();
        let mut flat = xy.link;
        let mut link = spatial.link;
        if wrong_tag {
            flat.tag += 10;
            link.tag += 10;
        } else {
            flat.start = GOAL;
            link.start = xyz(GOAL);
        }
        assert_eq!(
            a.resume_off_mesh_link_on_query(w.resource(), flat),
            Err(NavQueryError::UnmatchedLink)
        );
        assert_eq!(
            b.resume_off_mesh_link_on_query(w.resource(), link),
            Err(NavQueryError::UnmatchedLink)
        );
        assert_eq!(a.off_mesh_link_snapshot(), Some(xy));
        assert_eq!(b.off_mesh_link_snapshot(), Some(spatial));
        assert_eq!(a.destination(), Some(GOAL));
        assert_eq!(b.destination(), Some(xyz(GOAL)));
        let w = load.app.world_mut().unwrap();
        w.get_mut::<NavAgent2d>(load.agents.0)
            .unwrap()
            .resume_off_mesh_link(flat)
            .unwrap();
        w.get_mut::<NavAgent3d>(load.agents.1)
            .unwrap()
            .resume_off_mesh_link(link)
            .unwrap();
        load.step(3);
        load.check(NavPathStatus::Invalidated);
        assert_eq!(load.positions(load.agents), (ENTRY, xyz(ENTRY)));
        assert!(load.agents().0.remaining().is_empty() && load.agents().1.remaining().is_empty());
    }
    let mut load = Crossing::new(MotionMode::Transform);
    let id = load.direct_2d();
    load.policy(id, Closed);
    let w = load.app.world();
    assert_eq!(
        a.resume_off_mesh_link_snapshot_on_query(w.resource(), xy),
        Err(NavQueryError::LinkUnavailable)
    );
    assert_eq!(
        b.resume_off_mesh_link_snapshot_on_query(w.resource(), spatial),
        Err(NavQueryError::LinkUnavailable)
    );
    assert_eq!(a.off_mesh_link_snapshot(), Some(xy));
    assert_eq!(b.off_mesh_link_snapshot(), Some(spatial));
    load.policy(id, DrainOnly);
    let w = load.app.world();
    a.resume_off_mesh_link_snapshot_on_query(w.resource(), xy)
        .unwrap();
    b.resume_off_mesh_link_snapshot_on_query(w.resource(), spatial)
        .unwrap();
    assert_eq!(a.active_off_mesh_link().unwrap().id, id);
    assert_eq!(b.active_off_mesh_link().unwrap().id, load.bridges[0]);
}

#[test]
fn manual_advance_observes_live_policy_and_snapshots_each_step() {
    let mut run = Crossing::new(MotionMode::Manual);
    let id = run.direct_2d();
    let w = run.app.world();
    let q = w.resource::<NavMesh2dQuery>();
    let start = ENTRY - Vec2::X;
    let mut a = NavAgent2d::default().with_motion_mode(MotionMode::Manual);
    let mut b = NavAgent3d::default().with_motion_mode(MotionMode::Manual);
    a.follow_path(q.find_path(start, GOAL, q.filter()).unwrap());
    b.follow_path(
        w.resource::<NavMesh3dQuery>()
            .find_path(xyz(start), xyz(GOAL), 0.)
            .unwrap(),
    );
    run.policy(id, DrainOnly);
    let w = run.app.world();
    assert_eq!(a.advance_with_query(w.resource(), start, 20.), ENTRY);
    assert_eq!(
        b.advance_xz_with_query(w.resource(), xyz(start), 20., 0.),
        xyz(ENTRY)
    );
    assert!(a.active_off_mesh_link().is_none() && b.active_off_mesh_link().is_none());
    run.policy(id, Open);
    let w = run.app.world();
    let x = a.advance_with_query(w.resource(), ENTRY, 1.);
    let y = b.advance_with_query(w.resource(), xyz(ENTRY), 1.);
    let mut restored_a = NavAgent2d::default().with_motion_mode(MotionMode::Manual);
    let mut restored_b = NavAgent3d::default().with_motion_mode(MotionMode::Manual);
    restored_a
        .resume_off_mesh_link_snapshot(a.off_mesh_link_snapshot().unwrap())
        .unwrap();
    restored_b
        .resume_off_mesh_link_snapshot(b.off_mesh_link_snapshot().unwrap())
        .unwrap();
    let x = restored_a.advance(x, 1.);
    let y = restored_b.advance(y, 1.);
    assert_eq!(
        restored_a.off_mesh_link_snapshot().unwrap().position,
        x.as_dvec2()
    );
    assert_eq!(
        restored_b.off_mesh_link_snapshot().unwrap().position,
        y.as_dvec3()
    );
    run.policy(id, Closed);
    let w = run.app.world();
    assert_eq!(restored_a.advance_with_query(w.resource(), x, 10.), x);
    assert_eq!(restored_b.advance_with_query(w.resource(), y, 10.), y);
    run.policy(id, DrainOnly);
    let w = run.app.world();
    assert_eq!(restored_a.advance_with_query(w.resource(), x, 10.), LANDING);
    assert_eq!(
        restored_b.advance_xz_with_query(w.resource(), y, 10., 0.),
        xyz(LANDING)
    );
    assert!(restored_a.is_finished() && restored_b.is_finished());
    assert_eq!(restored_a.destination(), None);
    assert_eq!(restored_b.destination(), None);
}

#[test]
fn resume_endpoints_are_uncommitted_or_landed_in_both_motion_modes() {
    let mut source = Crossing::new(MotionMode::Transform);
    source.step(12);
    let mut a = source.agents().0.active_off_mesh_link().unwrap();
    let mut b = source.agents().1.active_off_mesh_link().unwrap();
    for mode in [MotionMode::Transform, MotionMode::Velocity] {
        for progress in [0., 1.] {
            a.progress = progress;
            b.progress = progress;
            let mut run = Crossing::new(mode);
            let id = run.direct_2d();
            let w = run.app.world_mut().unwrap();
            let xy = w
                .get_mut::<NavAgent2d>(run.agents.0)
                .unwrap()
                .resume_off_mesh_link(a)
                .unwrap();
            let spatial = w
                .get_mut::<NavAgent3d>(run.agents.1)
                .unwrap()
                .resume_off_mesh_link(b)
                .unwrap();
            assert_eq!(xyz(xy), spatial);
            run.teleport(xy);
            assert!(
                run.agents().0.active_off_mesh_link().is_none()
                    && run.agents().1.active_off_mesh_link().is_none()
            );
            run.policy(id, if progress == 0. { DrainOnly } else { Closed });
            run.step(1);
            let (flat, spatial) = run.agents();
            assert!(
                flat.active_off_mesh_link().is_none() && spatial.active_off_mesh_link().is_none()
            );
            if progress == 0. {
                assert!(flat.remaining().contains(&(ENTRY + 2. * Vec2::Y)));
                assert!(spatial.remaining().contains(&xyz(ENTRY + 2. * Vec2::Y)));
            } else {
                assert!(flat.velocity().x > 0. && spatial.velocity().x > 0.);
                assert_eq!(flat.remaining(), &[GOAL]);
                assert_eq!(spatial.remaining(), &[xyz(GOAL)]);
            }
        }
    }
}

#[test]
fn resume_accepts_oblique_waypoint_entry_residual_and_rejects_excess_drift() {
    use glam::DVec3;
    use nara_nav::{ActiveOffMeshLink3d, NavQueryError, OffMeshLinkSnapshot};

    let run = Crossing::new(MotionMode::Transform);
    let start = Vec3::new(-14., 0., 0.);
    let end = Vec3::new(14., 0., 0.);
    let make = |progress, position| OffMeshLinkSnapshot {
        launch: start.as_dvec3(),
        traversal_kind: nara_nav::NavTraversalKind::Linear,
        link: ActiveOffMeshLink3d {
            id: run.bridges[0],
            start,
            end,
            progress,
            tag: 0,
            area: NavAreaId::default(),
        },
        position,
        velocity: Vec3::new(4., 0., 0.),
        after_exit: 10.,
    };
    let mut agent = NavAgent3d::default();
    // Exact residual observed when entering from within the 1e-4 waypoint arrival epsilon.
    let valid = make(
        0.365_357_04,
        DVec3::new(-3.770_002_952_061_936_3, 0., 0.000_025_209_015_497_088_935),
    );
    assert!(agent.resume_off_mesh_link_snapshot(valid).is_ok());

    // Lateral drift well outside the shrinking waypoint envelope is still rejected.
    let too_far = make(0.5, DVec3::new(0., 0., 0.001));
    assert_eq!(
        agent.resume_off_mesh_link_snapshot(too_far),
        Err(NavQueryError::InvalidLinkPosition)
    );

    // At landing (progress == 1.0), entry slack has shrunk to zero.
    let landed_off_axis = make(1., DVec3::new(14., 0., 0.0001));
    assert_eq!(
        agent.resume_off_mesh_link_snapshot(landed_off_axis),
        Err(NavQueryError::InvalidLinkPosition)
    );
}

#[test]
fn retargeting_preserves_committed_crossing_across_open_drain_closed_and_controls() {
    for (tick, drain, change) in [
        (30, false, true),
        (30, true, true),
        (30, true, false),
        (65, true, true),
        (0, false, true),
    ] {
        let mut run = Crossing::new(MotionMode::Transform);
        let flat = run.direct_2d();
        run.step(tick);
        if drain {
            run.policy(flat, DrainOnly);
        }
        let goal = if change { Vec2::new(9., 2.) } else { GOAL };
        let world = run.app.world_mut().unwrap();
        world
            .get_mut::<NavAgent2d>(run.agents.0)
            .unwrap()
            .set_destination(goal);
        world
            .get_mut::<NavAgent3d>(run.agents.1)
            .unwrap()
            .set_destination(xyz(goal));
        if tick == 30 {
            assert!(run.agents().0.active_off_mesh_link().is_some());
            assert!(run.agents().1.active_off_mesh_link().is_some());
        }
        run.step(180);
        let after = run.positions(run.agents);
        assert!(
            after.0.distance(goal) < 0.01 && after.1.distance(xyz(goal)) < 0.01,
            "tick={tick} drain={drain} change={change} after={after:?}"
        );
    }

    // Closed bridge: retargeting to the near bank retreats on tick 1 and arrives.
    let mut closed = Crossing::new(MotionMode::Transform);
    let flat = closed.direct_2d();
    closed.step(30);
    closed.policy(flat, Closed);
    let near = Vec2::new(1., 1.);
    {
        let world = closed.app.world_mut().unwrap();
        world
            .get_mut::<NavAgent2d>(closed.agents.0)
            .unwrap()
            .set_destination(near);
        world
            .get_mut::<NavAgent3d>(closed.agents.1)
            .unwrap()
            .set_destination(xyz(near));
    }
    closed.step(1);
    let first = closed.positions(closed.agents);
    assert!(first.0.x < 5. && first.1.x < 5., "first={first:?}");
    closed.step(179);
    let final_pos = closed.positions(closed.agents);
    assert!(final_pos.0.distance(near) < 0.01 && final_pos.1.distance(xyz(near)) < 0.01);
}

#[test]
fn resumed_crossing_preserves_2d_remaining_distance_and_pre_step_retargets() {
    let mut live = Crossing::new(MotionMode::Transform);
    live.step(30);
    let (p2, p3) = live.positions(live.agents);
    let (a, b) = live.agents();
    let before = (a.remaining_distance(p2), b.remaining_distance(p3));
    let snap2 = a.off_mesh_link_snapshot().unwrap();
    let snap3 = b.off_mesh_link_snapshot().unwrap();

    let mut fresh = Crossing::new(MotionMode::Transform);
    let flat = fresh.direct_2d();
    fresh.policy(flat, DrainOnly);
    let (from2, from3) = {
        let world = fresh.app.world_mut().unwrap();
        let x = world
            .get_mut::<NavAgent2d>(fresh.agents.0)
            .unwrap()
            .resume_off_mesh_link_snapshot(snap2)
            .unwrap();
        let y = world
            .get_mut::<NavAgent3d>(fresh.agents.1)
            .unwrap()
            .resume_off_mesh_link_snapshot(snap3)
            .unwrap();
        world
            .get_mut::<Transform>(fresh.agents.0)
            .unwrap()
            .set_xy(x);
        world
            .get_mut::<Transform>(fresh.agents.1)
            .unwrap()
            .translation = y;
        (x, y)
    };
    let (c, d) = fresh.agents();
    let after = (c.remaining_distance(from2), d.remaining_distance(from3));
    assert!((before.0 - after.0).abs() < 1e-5, "{before:?} vs {after:?}");
    assert!((before.1 - after.1).abs() < 1e-5, "{before:?} vs {after:?}");

    let final_goal = Vec2::new(9., 2.5);
    for goal in [Vec2::new(9., 2.), final_goal] {
        let world = fresh.app.world_mut().unwrap();
        world
            .get_mut::<NavAgent2d>(fresh.agents.0)
            .unwrap()
            .set_destination(goal);
        world
            .get_mut::<NavAgent3d>(fresh.agents.1)
            .unwrap()
            .set_destination(xyz(goal));
    }
    fresh.step(180);
    let landed = fresh.positions(fresh.agents);
    assert!(landed.0.distance(final_goal) < 0.01 && landed.1.distance(xyz(final_goal)) < 0.01);
}

#[test]
fn velocity_mode_mid_crossing_retarget_keeps_crossing_until_landing() {
    let mut run = Crossing::new(MotionMode::Velocity);
    let flat = run.direct_2d();
    run.step(1);
    run.teleport(ENTRY + Vec2::X * 0.5);
    run.step(1);
    run.policy(flat, DrainOnly);
    let goal = Vec2::new(9., 3.);
    {
        let world = run.app.world_mut().unwrap();
        world
            .get_mut::<NavAgent2d>(run.agents.0)
            .unwrap()
            .set_destination(goal);
        world
            .get_mut::<NavAgent3d>(run.agents.1)
            .unwrap()
            .set_destination(xyz(goal));
    }
    let (a, b) = run.agents();
    assert!(a.active_off_mesh_link().is_some());
    assert!(b.active_off_mesh_link().is_some());
    assert_eq!(a.remaining()[0], LANDING);
    assert_eq!(b.remaining()[0], xyz(LANDING));
    // Re-entering on the far bank triggers a fresh plan to the new destination.
    run.teleport(LANDING);
    run.step(1);
    let (a, b) = run.agents();
    assert!(a.active_off_mesh_link().is_none());
    assert!(b.active_off_mesh_link().is_none());
    assert_eq!(a.remaining().last().copied(), Some(goal));
    assert_eq!(b.remaining().last().copied(), Some(xyz(goal)));
}

#[test]
fn moving_link_conflict_only_rejects_conflicting_links_in_standalone_and_tiled_queries() {
    use nara_nav::{NavLinkAnchor::World, NavTileConfig, OffMeshLinkPolicy, TiledNavMesh3d};

    let vertices: Vec<_> = [0., 7.]
        .into_iter()
        .flat_map(|x| {
            [
                Vec3::new(x, 0., 0.),
                Vec3::new(x + 3., 0., 0.),
                Vec3::new(x + 3., 0., 16.),
                Vec3::new(x, 0., 16.),
            ]
        })
        .collect();
    let faces = vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]];
    let mesh = NavMesh3dAsset::new(vertices, faces).unwrap();
    let dock = |z: f32| OffMeshLink3d {
        start: Vec3::new(2., 0., z),
        end: Vec3::new(8., 0., z),
        bidirectional: false,
        cost_multiplier: 1.,
        area: NavAreaId(0),
        tag: 1,
    };

    // Standalone NavMesh3dQuery: mixed valid + conflicting move, plus chain conflict.
    {
        let mut nav = NavMesh3dQuery::new(Arc::new(mesh.clone())).unwrap();
        let valid = nav.add_off_mesh_link(dock(1.), 0.).unwrap();
        let follower = nav.add_off_mesh_link(dock(4.), 0.).unwrap();
        let blocked = nav.add_off_mesh_link(dock(7.), 0.).unwrap();
        let occupied = nav.add_off_mesh_link(dock(10.), 0.).unwrap();
        nav.set_off_mesh_link_policy(occupied, OffMeshLinkPolicy::Closed);

        // `valid` moves 1 -> 2 (free), `follower` tries 4 -> 7 (`blocked`'s old dock),
        // `blocked` tries 7 -> 10 (`occupied`'s dock -> DuplicateLink).
        let target_valid = dock(2.);
        let target_follower = dock(7.);
        let target_blocked = dock(10.);
        nav.set_off_mesh_link_anchors(valid, World(target_valid.start), World(target_valid.end));
        nav.set_off_mesh_link_anchors(
            follower,
            World(target_follower.start),
            World(target_follower.end),
        );
        nav.set_off_mesh_link_anchors(
            blocked,
            World(target_blocked.start),
            World(target_blocked.end),
        );
        assert!(nav.update_link_anchors(|_, _| None));

        // The unrelated valid link must stay ready and route at its new dock (z = 2).
        let route = nav
            .find_path(target_valid.start, target_valid.end, 0.)
            .expect("valid moving link must remain routable");
        assert_eq!(route.links()[0].id, valid);
        assert_eq!(route.points(), &[target_valid.start, target_valid.end]);

        // Only the conflicting chain links are unavailable; removing `occupied` lets both recover.
        assert_eq!(
            nav.find_path(target_blocked.start, target_blocked.end, 0.)
                .unwrap()
                .links()[0]
                .id,
            valid
        );
        assert!(nav.remove_off_mesh_link(occupied));
        assert!(nav.update_link_anchors(|_, _| None));
        assert_eq!(
            nav.find_path(target_follower.start, target_follower.end, 0.)
                .unwrap()
                .links()[0]
                .id,
            follower
        );
        assert_eq!(
            nav.find_path(target_blocked.start, target_blocked.end, 0.)
                .unwrap()
                .links()[0]
                .id,
            blocked
        );
    }

    // TiledNavMesh3d: identical mixed valid + conflicting move and chain conflict isolation.
    {
        let mut grid = TiledNavMesh3d::from_mesh(
            NavTileConfig {
                tile_size: 8.0,
                tile_border: 0.0,
                origin: Vec2::ZERO,
                ..Default::default()
            },
            &mesh,
        )
        .unwrap();
        let valid = grid.add_off_mesh_link(dock(1.), 0.).unwrap();
        let follower = grid.add_off_mesh_link(dock(4.), 0.).unwrap();
        let blocked = grid.add_off_mesh_link(dock(7.), 0.).unwrap();
        let occupied = grid.add_off_mesh_link(dock(10.), 0.).unwrap();
        grid.set_off_mesh_link_policy(occupied, OffMeshLinkPolicy::Closed);

        let target_valid = dock(2.);
        let target_follower = dock(7.);
        let target_blocked = dock(10.);
        grid.set_off_mesh_link_anchors(valid, World(target_valid.start), World(target_valid.end));
        grid.set_off_mesh_link_anchors(
            follower,
            World(target_follower.start),
            World(target_follower.end),
        );
        grid.set_off_mesh_link_anchors(
            blocked,
            World(target_blocked.start),
            World(target_blocked.end),
        );
        assert!(grid.update_link_anchors(|_, _| None));

        // The valid moving link must commit cleanly on the tiled mesh too.
        let route = grid
            .find_path(target_valid.start, target_valid.end, 0.)
            .expect("valid moving tiled link must remain routable");
        assert_eq!(route.links()[0].id, valid);
        assert_eq!(route.points(), &[target_valid.start, target_valid.end]);

        // Conflicting links stay unavailable until the stationary blocker is removed.
        assert_eq!(
            grid.find_path(target_blocked.start, target_blocked.end, 0.)
                .unwrap()
                .links()[0]
                .id,
            valid
        );
        assert!(grid.remove_off_mesh_link(occupied));
        assert!(grid.update_link_anchors(|_, _| None));
        assert_eq!(
            grid.find_path(target_follower.start, target_follower.end, 0.)
                .unwrap()
                .links()[0]
                .id,
            follower
        );
        assert_eq!(
            grid.find_path(target_blocked.start, target_blocked.end, 0.)
                .unwrap()
                .links()[0]
                .id,
            blocked
        );
    }
}

#[test]
fn moving_link_batch_resolves_swap_cycle_with_spoiler_across_id_permutations() {
    use nara_nav::{NavLinkAnchor::World, NavTileConfig, TiledNavMesh3d};

    let vertices: Vec<_> = [0., 6.]
        .into_iter()
        .flat_map(|x| {
            [
                Vec3::new(x, 0., 0.),
                Vec3::new(x + 3., 0., 0.),
                Vec3::new(x + 3., 0., 16.),
                Vec3::new(x, 0., 16.),
            ]
        })
        .collect();
    let faces = vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]];
    let mesh = NavMesh3dAsset::new(vertices, faces).unwrap();
    let dock = |z: f32| OffMeshLink3d {
        start: Vec3::new(2., 0., z),
        end: Vec3::new(8., 0., z),
        bidirectional: false,
        cost_multiplier: 1.,
        area: NavAreaId(0),
        tag: 1,
    };

    // Counterexample: A (1 -> 3), B (2 -> 3), C (3 -> 2).
    // Test all 6 creation orders so BTreeMap<OffMeshLinkId, _> iterates every ID permutation.
    let roles = [(1.0_f32, 3.0_f32), (2.0_f32, 3.0_f32), (3.0_f32, 2.0_f32)];
    let permutations = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];

    for perm in permutations {
        // Standalone NavMesh3dQuery
        {
            let mut nav = NavMesh3dQuery::new(Arc::new(mesh.clone())).unwrap();
            let mut role_ids = [None; 3];
            for role_idx in perm {
                let id = nav.add_off_mesh_link(dock(roles[role_idx].0), 0.).unwrap();
                role_ids[role_idx] = Some(id);
            }
            let [a, b, c] = role_ids.map(Option::unwrap);
            for (id, &(_, target_z)) in [a, b, c].into_iter().zip(&roles) {
                let target = dock(target_z);
                nav.set_off_mesh_link_anchors(id, World(target.start), World(target.end));
            }
            assert!(nav.update_link_anchors(|_, _| None), "nav perm={perm:?}");

            // B (2 -> 3) and C (3 -> 2) must commit as an atomic swap.
            let at_3 = dock(3.0);
            let at_2 = dock(2.0);
            let at_1 = dock(1.0);
            assert_eq!(
                nav.find_path(at_3.start, at_3.end, 0.).unwrap().links()[0].id,
                b,
                "nav perm={perm:?}: B must occupy dock 3"
            );
            assert_eq!(
                nav.find_path(at_2.start, at_2.end, 0.).unwrap().links()[0].id,
                c,
                "nav perm={perm:?}: C must occupy dock 2"
            );
            // A (1 -> 3) is the sole rejected link and must not be routable at dock 1.
            assert_ne!(
                nav.find_path(at_1.start, at_1.end, 0.).unwrap().links()[0].id,
                a,
                "nav perm={perm:?}: conflicting spoiler A must stay unavailable"
            );
        }

        // TiledNavMesh3d
        {
            let mut grid = TiledNavMesh3d::from_mesh(
                NavTileConfig {
                    tile_size: 8.0,
                    tile_border: 0.0,
                    origin: Vec2::ZERO,
                    ..Default::default()
                },
                &mesh,
            )
            .unwrap();
            let mut role_ids = [None; 3];
            for role_idx in perm {
                let id = grid.add_off_mesh_link(dock(roles[role_idx].0), 0.).unwrap();
                role_ids[role_idx] = Some(id);
            }
            let [a, b, c] = role_ids.map(Option::unwrap);
            for (id, &(_, target_z)) in [a, b, c].into_iter().zip(&roles) {
                let target = dock(target_z);
                grid.set_off_mesh_link_anchors(id, World(target.start), World(target.end));
            }
            assert!(grid.update_link_anchors(|_, _| None), "tiled perm={perm:?}");

            let at_3 = dock(3.0);
            let at_2 = dock(2.0);
            let at_1 = dock(1.0);
            assert_eq!(
                grid.find_path(at_3.start, at_3.end, 0.).unwrap().links()[0].id,
                b,
                "tiled perm={perm:?}: B must occupy dock 3"
            );
            assert_eq!(
                grid.find_path(at_2.start, at_2.end, 0.).unwrap().links()[0].id,
                c,
                "tiled perm={perm:?}: C must occupy dock 2"
            );
            assert_ne!(
                grid.find_path(at_1.start, at_1.end, 0.).unwrap().links()[0].id,
                a,
                "tiled perm={perm:?}: conflicting spoiler A must stay unavailable"
            );
        }
    }
}

#[cfg(feature = "rollback")]
#[test]
fn detached_retargeted_and_installed_crossings_round_trip_in_both_dimensions() {
    use nara_nav::{NavLinkAnchor::World, portable::*};
    fn round_trip(run: &mut Crossing) {
        let ids = [run.agents.0, run.agents.1];
        let world = run.app.world_mut().unwrap();
        let xy = export_2d(world, &ids).unwrap();
        let xz = export_3d(world, &ids).unwrap();
        import_2d(world, &ids, &xy, Default::default()).unwrap();
        import_3d(world, &ids, &xz, Default::default()).unwrap();
        assert_eq!(export_2d(world, &ids).unwrap(), xy);
        assert_eq!(export_3d(world, &ids).unwrap(), xz);
    }
    for moving in [false, true] {
        let mut run = Crossing::new(MotionMode::Transform);
        if moving {
            let flat = run.direct_2d();
            let world = run.app.world_mut().unwrap();
            assert!(
                world
                    .resource_mut::<NavMesh2dQuery>()
                    .set_off_mesh_link_anchors(flat, World(ENTRY), World(LANDING))
            );
            assert!(
                world
                    .resource_mut::<NavMesh3dQuery>()
                    .set_off_mesh_link_anchors(
                        run.bridges[0],
                        World(xyz(ENTRY)),
                        World(xyz(LANDING))
                    )
            );
        }
        run.teleport(Vec2::ONE);
        run.step(30);
        let (a, b) = run.agents();
        let xy = a.off_mesh_link_snapshot().unwrap();
        let xz = b.off_mesh_link_snapshot().unwrap();
        assert!(xy.link.progress > 0. && xz.link.progress > 0.);
        round_trip(&mut run);
        let world = run.app.world_mut().unwrap();
        world
            .get_mut::<NavAgent2d>(run.agents.0)
            .unwrap()
            .set_destination(GOAL + Vec2::Y);
        world
            .get_mut::<NavAgent3d>(run.agents.1)
            .unwrap()
            .set_destination(xyz(GOAL + Vec2::Y));
        round_trip(&mut run);
        let world = run.app.world_mut().unwrap();
        world
            .get_mut::<NavAgent2d>(run.agents.0)
            .unwrap()
            .resume_off_mesh_link_snapshot(xy)
            .unwrap();
        world
            .get_mut::<NavAgent3d>(run.agents.1)
            .unwrap()
            .resume_off_mesh_link_snapshot(xz)
            .unwrap();
        round_trip(&mut run);
    }
}

#[test]
fn coincident_live_exit_keeps_steering_finite() {
    use nara_nav::NavLinkAnchor::World;
    let mut run = Crossing::new(MotionMode::Transform);
    let id = run.direct_2d();
    let world = run.app.world_mut().unwrap();
    assert!(
        world
            .resource_mut::<NavMesh2dQuery>()
            .set_off_mesh_link_anchors(id, World(ENTRY), World(LANDING))
    );
    run.step(30);
    assert!(run.agents().0.active_off_mesh_link().unwrap().progress > 0.);
    let world = run.app.world_mut().unwrap();
    let landing = Vec2::new(7.5, 1.);
    world
        .get_mut::<Transform>(run.agents.0)
        .unwrap()
        .set_xy(landing);
    assert!(
        world
            .resource_mut::<NavMesh2dQuery>()
            .set_off_mesh_link_anchors(id, World(ENTRY), World(landing))
    );
    run.step(1);
    let agent = run.agents().0;
    assert!(agent.velocity().is_finite() && agent.desired_velocity().is_finite());
    #[cfg(feature = "rollback")]
    {
        let mut digest = nara_input::replay::CanonicalDigest::new("live exit");
        agent
            .write_checkpoint_digest(
                Some(run.app.world().resource::<NavMesh2dQuery>()),
                &mut digest,
            )
            .unwrap();
        nara_nav::portable::export_2d(run.app.world(), &[run.agents.0, run.agents.1]).unwrap();
    }
}
