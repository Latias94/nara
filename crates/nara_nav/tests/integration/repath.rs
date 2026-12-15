use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::{Vec2, Vec3};
use nara_ecs::Entity;
use nara_nav::{
    MotionMode, Nav2dPlugin, Nav3dPlugin, NavAgent2d, NavAgent3d, NavAreaMask, NavMesh2dAsset,
    NavMesh2dQuery, NavMesh3dAsset, NavMesh3dQuery, TiledNavMesh3d,
};
use nara_scene::spatial::{Transform2d, Transform3d};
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
fn fixture(count: usize, tiled: bool) -> (App, Vec<Entity>) {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin, Nav3dPlugin))
        .unwrap();
    surfaces(&mut app, tiled);
    let mut entities: Vec<_> = (0..count)
        .map(|_| {
            app.world_mut()
                .unwrap()
                .spawn((
                    Transform2d::from_translation(Vec2::ONE),
                    Transform3d::from_translation(xyz(Vec2::ONE)),
                    NavAgent2d::autonomous(Vec2::splat(6.))
                        .with_radius(0.)
                        .with_motion_mode(MotionMode::Velocity)
                        .with_auto_repath(false),
                    NavAgent3d::autonomous(xyz(Vec2::splat(6.)))
                        .with_radius(0.)
                        .with_motion_mode(MotionMode::Velocity)
                        .with_auto_repath(false),
                ))
                .id()
        })
        .collect();
    entities.sort_unstable();
    (app, entities)
}

fn step(app: &mut App) {
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
}

fn assert_path(app: &App, id: Entity, expected: bool) {
    assert_eq!(
        app.world().get::<NavAgent2d>(id).unwrap().has_path(),
        expected
    );
    assert_eq!(
        app.world().get::<NavAgent3d>(id).unwrap().has_path(),
        expected
    );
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
            let mut flat = world.get_mut::<NavAgent2d>(id).unwrap();
            match action {
                0 => flat.area_mask = NavAreaMask(1),
                1 => flat.max_snap_distance = 0.125,
                2 => flat.request_repath(),
                _ => flat.set_destination(Vec2::splat(7.)),
            }
            let mut spatial = world.get_mut::<NavAgent3d>(id).unwrap();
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

fn track(app: &mut App, entities: &[Entity], tick: usize) -> Vec<bool> {
    let goal = Vec2::new(6. + (tick % 32) as f32 * 0.125, 3.);
    let position = Vec2::new(1.0 + (tick % 32) as f32 * 0.0625, 1.0);
    let world = app.world_mut().unwrap();
    for &id in entities {
        world.get_mut::<Transform2d>(id).unwrap().translation = position;
        world.get_mut::<Transform3d>(id).unwrap().translation = xyz(position);
        let mut flat = world.get_mut::<NavAgent2d>(id).unwrap();
        flat.set_destination(Vec2::splat(5.));
        flat.set_destination(goal);
        let mut spatial = world.get_mut::<NavAgent3d>(id).unwrap();
        spatial.set_destination(xyz(Vec2::splat(5.)));
        spatial.set_destination(xyz(goal));
    }
    step(app);
    let served: Vec<_> = entities
        .iter()
        .map(|&id| {
            let flat = app.world().get::<NavAgent2d>(id).unwrap();
            let spatial = app.world().get::<NavAgent3d>(id).unwrap();
            assert_eq!(flat.has_path(), spatial.has_path());
            if flat.has_path() {
                assert_eq!(flat.remaining().last(), Some(&goal));
                assert_eq!(spatial.remaining().last(), Some(&xyz(goal)));
            }
            flat.has_path()
        })
        .collect();
    assert_eq!(served.iter().filter(|&&s| s).count(), 32);
    served
}

#[test]
fn first_search_precedes_repeat_requests_and_deferred_agents_keep_their_place() {
    for tiled in [false, true] {
        let (mut app, ids) = fixture(33, tiled);
        let newcomer = ids[32];
        let toggle = |app: &mut App, enabled| {
            let world = app.world_mut().unwrap();
            world.get_mut::<NavAgent2d>(newcomer).unwrap().enabled = enabled;
            world.get_mut::<NavAgent3d>(newcomer).unwrap().enabled = enabled;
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

    fn digest(app: &App, ids: &[Entity]) -> [u8; 32] {
        let world = app.world();
        let mut digest = CanonicalDigest::new("nav.scheduler");
        let ordinal = |e| ids.iter().position(|&id| id == e).map(|i| i as u64);
        NavCheckpoint2d::write_digest(world, ordinal, &mut digest).unwrap();
        NavCheckpoint3d::write_digest(world, ordinal, &mut digest).unwrap();
        for &id in ids {
            world
                .get::<NavAgent2d>(id)
                .unwrap()
                .write_checkpoint_digest(world.get_resource(), &mut digest)
                .unwrap();
            world
                .get::<NavAgent3d>(id)
                .unwrap()
                .write_checkpoint_digest(world.get_resource(), world.get_resource(), &mut digest)
                .unwrap();
        }
        digest.finish()
    }

    #[test]
    fn restore_under_pressure_replays_identical_service_and_digest_bytes() {
        for tiled in [false, true] {
            for count in [33, 64] {
                let (mut app, ids) = fixture(count, tiled);
                track(&mut app, &ids, 0);
                let clock = app.capture_fixed_clock().unwrap();
                let xy = NavCheckpoint2d::capture(app.world(), |_| true);
                let xyz = NavCheckpoint3d::capture(app.world(), |_| true);
                let agents: Vec<_> = ids
                    .iter()
                    .map(|&id| {
                        (
                            id,
                            *app.world().get::<Transform2d>(id).unwrap(),
                            *app.world().get::<Transform3d>(id).unwrap(),
                            app.world().get::<NavAgent2d>(id).unwrap().clone(),
                            app.world().get::<NavAgent3d>(id).unwrap().clone(),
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
                    world
                        .entity_mut(id)
                        .insert((xy_pose, xyz_pose, flat, spatial));
                }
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
            world.get_mut::<Transform2d>(id).unwrap().translation = Vec2::splat(-100.);
            world.get_mut::<Transform3d>(id).unwrap().translation = xyz(Vec2::splat(-100.));
        }
        for expected in [false, false, true] {
            step(&mut app);
            assert_path(&app, entities[64], expected);
        }
    }
}
