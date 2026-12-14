//! Night Relay-style fixed navigation and a host-updated follow camera in the same world.
#![cfg(all(feature = "rollback", feature = "nav-2d", feature = "physics-2d"))]

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use nara_app::{App, CoreStage, FixedSimSet, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::Vec2;
use nara_ecs::{Component, IntoScheduleConfigs, World};
use nara_input::{
    ActionContext, ActionId, ActionValue, FixedActionState, InputPlugin, InputSeatId,
    RecordedActions,
};
use nara_nav::{
    Nav2dPlugin, NavAgent2d, NavAreaId, NavMesh2dAsset, NavMesh2dQuery, NavObstacle2d,
    OffMeshLink2d,
};
use nara_net::{
    NetTick,
    rollback::{RollbackConfig, RollbackLocal, RollbackSession, RollbackWorldRunner},
};
use nara_physics2d::prelude::Physics2dPlugin;
use nara_scene_data::spatial::Transform2d;

const SEAT: InputSeatId = InputSeatId::PRIMARY;
const TICKS: u64 = 115;
const START: Vec2 = Vec2::new(0.5, 2.);
const GOAL: Vec2 = Vec2::new(8.5, 2.);
const SECOND_GOAL: Vec2 = Vec2::new(7., 3.);

#[derive(Component)]
struct LocalCamera;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Gameplay {
    position: [u32; 2],
    velocity: [u32; 2],
    waypoints: usize,
    arrived: bool,
}

fn course() -> NavMesh2dQuery {
    let mesh = NavMesh2dAsset::new(
        [
            (-1., 0.),
            (4., 0.),
            (4., 4.),
            (-1., 4.),
            (5., 0.),
            (10., 0.),
            (10., 4.),
            (5., 4.),
        ]
        .into_iter()
        .map(|(x, y)| Vec2::new(x, y))
        .collect(),
        vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]],
    )
    .unwrap()
    .with_navigation(
        vec![NavAreaId(0); 4],
        [1.; 64],
        vec![OffMeshLink2d {
            start: Vec2::new(3.5, 2.),
            end: Vec2::new(5.5, 2.),
            bidirectional: true,
            area: NavAreaId(0),
            tag: 17,
            cost_multiplier: 1.,
            max_snap_distance: 0.,
        }],
    )
    .unwrap();
    NavMesh2dQuery::new(Arc::new(mesh)).unwrap()
}

fn recorded(tick: u64) -> RecordedActions {
    let action = match tick {
        5 | 16 | 77 => "replan",
        67 => "retarget",
        _ => return RecordedActions::default(),
    };
    RecordedActions::from_parts(
        [(
            SEAT,
            ActionId::new(action).unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        [],
        [],
    )
    .unwrap()
}

fn run(delay: u64) -> Vec<(Gameplay, [u8; 32])> {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, Physics2dPlugin, Nav2dPlugin))
        .unwrap();
    app.insert_resource(course()).unwrap();
    let world = app.world_mut().unwrap();
    // Different allocations and positions for presentation on each peer.
    for index in 0..delay {
        world.spawn((
            LocalCamera,
            RollbackLocal,
            Transform2d::from_xy(index as f32, 40.),
        ));
    }
    let camera = world
        .spawn((LocalCamera, RollbackLocal, Transform2d::from_xy(0., 40.)))
        .id();
    let actor = world
        .spawn((
            Transform2d::from_translation(START),
            NavAgent2d::autonomous(GOAL)
                .with_speed(3.)
                .with_acceleration(7.)
                .with_radius(0.28)
                .with_arrival_distance(0.002),
        ))
        .id();
    let obstacle = world
        .spawn((
            Transform2d::from_xy(2., 2.06),
            NavObstacle2d::default().with_radius(0.29),
        ))
        .id();

    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            let fixed = world.resource::<FixedActionState>().for_seat(SEAT);
            let replan = fixed.pressed("replan");
            let retarget = fixed.pressed("retarget");
            let tick = world.resource::<FixedTime>().tick();
            if replan || retarget {
                let mut agent = world.get_mut::<NavAgent2d>(actor).unwrap();
                if replan {
                    agent.request_repath();
                }
                if retarget {
                    agent.set_destination(SECOND_GOAL);
                }
            }
            let y = if tick <= 18 {
                2.06 + tick as f32 * 0.009
            } else {
                3.65
            };
            world
                .get_mut::<Transform2d>(obstacle)
                .unwrap()
                .translation
                .y = y;
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();

    let samples = Arc::new(Mutex::new(BTreeMap::new()));
    let probe = Arc::clone(&samples);
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            let agent = world.get::<NavAgent2d>(actor).unwrap();
            probe.lock().unwrap().insert(
                world.resource::<FixedTime>().tick(),
                Gameplay {
                    position: world
                        .get::<Transform2d>(actor)
                        .unwrap()
                        .translation
                        .to_array()
                        .map(f32::to_bits),
                    velocity: agent.velocity().to_array().map(f32::to_bits),
                    waypoints: agent.remaining().len(),
                    arrived: agent.is_finished(),
                },
            );
        })
        .in_set(FixedSimSet::TransformCommit),
    )
    .unwrap();

    let mut runner = RollbackWorldRunner::new(app).unwrap();
    // An explicit broad registration must still honor the local marker.
    runner.register_component::<Transform2d>().unwrap();
    let config = RollbackConfig {
        fixed_dt: Duration::from_millis(100),
        max_rollback_ticks: 12,
        input_delay_ticks: 0,
        seat_count: 1,
    };
    let mut session = RollbackSession::new(config, runner).unwrap();
    let mut confirmed = Vec::new();
    let mut corrections = 0;
    let mut collect = |session: &RollbackSession, tick| {
        assert_eq!(session.confirmed_through(), NetTick(tick));
        confirmed.push((
            samples.lock().unwrap()[&tick],
            session
                .digest_record(NetTick(tick))
                .unwrap()
                .confirmed
                .unwrap(),
        ));
    };
    for tick in 1..=TICKS {
        if delay == 0 {
            session
                .submit_input(SEAT, NetTick(tick), recorded(tick))
                .unwrap();
        }
        session.advance().unwrap();
        let camera_x = (delay * 1000 + tick) as f32;
        let camera_pose = Transform2d::from_xy(camera_x, 40.);
        let world = session.app_mut().world_mut().unwrap();
        world.entity_mut(camera).insert(camera_pose);
        let added = world
            .spawn((LocalCamera, RollbackLocal, Transform2d::from_xy(24., 40.)))
            .id();
        if tick > delay {
            let at = tick - delay;
            if delay > 0 {
                corrections += usize::from(
                    session
                        .submit_input(SEAT, NetTick(at), recorded(at))
                        .unwrap()
                        .is_some(),
                );
            }
            collect(&session, at);
        }
        let world = session.app_mut().world_mut().unwrap();
        assert_eq!(world.get::<Transform2d>(camera), Some(&camera_pose));
        assert_eq!(
            world.get::<Transform2d>(added),
            Some(&Transform2d::from_xy(24., 40.))
        );
        assert!(world.despawn(added));
    }
    for tick in TICKS - delay + 1..=TICKS {
        corrections += usize::from(
            session
                .submit_input(SEAT, NetTick(tick), recorded(tick))
                .unwrap()
                .is_some(),
        );
        collect(&session, tick);
    }
    assert_eq!(
        session
            .app()
            .world()
            .get::<Transform2d>(camera)
            .unwrap()
            .translation
            .x,
        (delay * 1000 + TICKS) as f32
    );
    if delay > 0 {
        assert!(
            corrections >= 4,
            "delay {delay}, replayed {corrections} times"
        );
    }
    confirmed
}

#[test]
fn confirmed_navigation_and_camera_isolation_match_for_every_delay() {
    let expected = run(0);
    let poses: Vec<_> = expected
        .iter()
        .map(|(sample, _)| Vec2::from_array(sample.position.map(f32::from_bits)))
        .collect();
    assert!(
        poses.iter().any(|pose| (4. ..5.).contains(&pose.x)),
        "cross the off-mesh waypoints"
    );
    assert!(
        poses
            .iter()
            .any(|pose| pose.x < 2.5 && (pose.y - START.y).abs() > 0.05),
        "avoid the moving obstacle"
    );
    assert!(expected.iter().any(|(sample, _)| sample.arrived
        && Vec2::from_array(sample.position.map(f32::from_bits)).distance(GOAL) < 0.01));
    assert!(poses.last().unwrap().distance(SECOND_GOAL) < 0.01);
    for delay in [1, 4, 8] {
        let actual = run(delay);
        assert_eq!(actual.len(), expected.len());
        for (index, (expected, actual)) in expected.iter().zip(&actual).enumerate() {
            assert_eq!(
                actual,
                expected,
                "delay {delay}, confirmed tick {}",
                index + 1
            );
        }
    }
}
