use std::sync::Arc;

use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::Vec2;
#[cfg(feature = "rollback")]
use nara_nav::rollback::NavCheckpoint2d;
use nara_nav::{
    MotionMode, Nav2dPlugin, NavAgent2d, NavMesh2dAsset, NavMesh2dQuery, NavObstacle2d,
    NavPathStatus, NavRepathConfig, NavStepMetrics2d,
};
use nara_scene::spatial::Transform2d;

#[test]
fn moving_obstacles_leave_no_history_after_replanning_64_routes() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let mesh = NavMesh2dAsset::new(
        vec![
            Vec2::ZERO,
            Vec2::X * 16.0,
            Vec2::new(16.0, 256.0),
            Vec2::Y * 256.0,
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(NavMesh2dQuery::new(Arc::new(mesh)).unwrap());
    world.insert_resource(NavRepathConfig::new(64));

    for _ in 0..4 {
        // External motion keeps the start points fixed while avoidance changes the velocities.
        let world = app.world_mut().unwrap();
        let agents: Vec<_> = (0..64)
            .map(|lane| {
                let y = 2.0 + 4.0 * lane as f32;
                let goal = Vec2::new(14.0, y);
                let mut agent = NavAgent2d::autonomous(goal)
                    .with_motion_mode(MotionMode::Velocity)
                    .with_speed(2.0)
                    .with_radius(0.25);
                agent.neighbor_distance = 3.0;
                let id = world.spawn((Transform2d::from_xy(2.0, y), agent)).id();
                (id, goal)
            })
            .collect();
        let obstacle = world
            .spawn((
                NavObstacle2d::default().with_radius(0.5),
                Transform2d::from_xy(3.0, 2.0),
            ))
            .id();

        for phase in 0..3 {
            let world = app.world_mut().unwrap();
            if phase == 1 {
                world
                    .entity_mut(obstacle)
                    .insert(Transform2d::from_xy(3.0, 6.0));
            } else if phase == 2 {
                assert!(world.despawn(obstacle));
            }
            for &(id, _) in &agents {
                world.get_mut::<NavAgent2d>(id).unwrap().request_repath();
            }
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let world = app.world();
            let metrics = world.resource::<NavStepMetrics2d>();
            assert_eq!(metrics.active_agents, agents.len());
            assert_eq!(metrics.searches_performed, agents.len());
            for &(id, goal) in &agents {
                let agent = world.get::<NavAgent2d>(id).unwrap();
                assert_eq!(agent.path_status(), NavPathStatus::Following);
                assert_eq!(agent.remaining().last(), Some(&goal));
                assert!(agent.remaining().iter().all(|p| p.is_finite()));
                assert!(agent.velocity().is_finite());
                if phase == 2 {
                    assert!((agent.velocity().x - 2.0).abs() < 0.001);
                }
            }
            let first = world.get::<NavAgent2d>(agents[0].0).unwrap();
            if phase == 0 {
                assert!(first.velocity().x < first.desired_velocity().x);
            } else if phase == 1 {
                assert!((first.velocity().x - 2.0).abs() < 0.001);
            }
        }
        let world = app.world_mut().unwrap();
        assert!(world.get_entity(obstacle).is_err());
        #[cfg(feature = "rollback")]
        assert!(NavCheckpoint2d::history_entities(world).all(|e| e != obstacle));
        for &(id, _) in &agents {
            assert!(world.despawn(id));
        }
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let world = app.world();
        assert_eq!(world.resource::<NavStepMetrics2d>().active_agents, 0);
        assert!(agents.iter().all(|&(id, _)| world.get_entity(id).is_err()));
        #[cfg(feature = "rollback")]
        assert_eq!(NavCheckpoint2d::history_entities(world).count(), 0);
    }
}
