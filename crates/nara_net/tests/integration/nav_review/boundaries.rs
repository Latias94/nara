use std::{sync::Arc, time::Duration};

use nara_app::{App, CoreStage, FixedSimSet, FixedTime, Plugin};
use nara_asset::AssetPlugin;
use nara_ecs::{Component, Entity, IntoScheduleConfigs, World};
use nara_input::{ActionContext, ActionId, ActionValue, InputPlugin, InputSeatId, RecordedActions};
use nara_net::{
    NetError,
    rollback::{RollbackLocal, RollbackWorldRunner},
};

const SEAT: InputSeatId = InputSeatId::PRIMARY;
const STEP: Duration = Duration::from_millis(100);
const CONFIG: (Duration, reelback_core::RollbackConfig) = crate::scenario::setup(STEP, 1, 4, 0);

fn app_with_nav(plugin: impl Plugin) -> App {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, plugin)).unwrap();
    app
}

fn correction() -> RecordedActions {
    RecordedActions::from_parts(
        [(
            SEAT,
            ActionId::new("correction").unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        [],
        [],
    )
    .unwrap()
}

fn obstacle_reentry<O: Component + Copy, T: Component + Copy, V>(
    mut app: App,
    obstacle: Entity,
    reentry: (O, T),
    enable_agent: impl Fn(&mut World) + Send + Sync + 'static,
    velocity: impl Fn(&World) -> V,
    late: bool,
) -> (V, [u8; 32]) {
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            if world.resource::<FixedTime>().tick() == 1 {
                world.entity_mut(obstacle).remove::<O>();
            }
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            if world.resource::<FixedTime>().tick() == 2 {
                world.entity_mut(obstacle).insert(reentry);
                enable_agent(world);
            }
        })
        .before(FixedSimSet::NavPlan),
    )
    .unwrap();

    let mut session =
        crate::scenario::Scenario::start(CONFIG, RollbackWorldRunner::new(app).unwrap()).unwrap();
    session
        .confirm(SEAT, 1, RecordedActions::default())
        .unwrap();
    session.step().unwrap();
    assert!(session.app().world().get::<O>(obstacle).is_none());
    if !late {
        session.confirm(SEAT, 2, correction()).unwrap();
    }
    session.step().unwrap();
    if late {
        assert_eq!(session.confirm(SEAT, 2, correction()).unwrap(), Some(2));
    }
    let world = session.app().world();
    assert!(world.get::<O>(obstacle).is_some());
    (velocity(world), session.settled(2).unwrap())
}

#[cfg(feature = "nav-2d")]
mod two_d {
    use nara_core::Vec2;
    use nara_ecs::ChildOf;
    use nara_input::FixedActionState;
    use nara_nav::{Nav2dPlugin, NavAgent2d, NavMesh2dAsset, NavMesh2dQuery, NavObstacle2d};
    use nara_net::rollback::RollbackTracked;
    use nara_scene_data::spatial::{GlobalTransform, Transform};

    use super::*;

    fn app_with_mesh() -> App {
        let mut app = app_with_nav(Nav2dPlugin);
        let mesh = NavMesh2dAsset::new(
            vec![Vec2::ZERO, Vec2::X * 32.0, Vec2::Y * 32.0],
            vec![[0, 1, 2]],
        )
        .unwrap();
        app.insert_resource(NavMesh2dQuery::new(Arc::new(mesh)).unwrap())
            .unwrap();
        app
    }

    #[test]
    fn late_input_rewinds_moving_transform_only_ancestors_and_reparenting() {
        let run = |late: bool| {
            let mut app = app_with_mesh();
            let world = app.world_mut().unwrap();
            let start = world.spawn(Transform::from_xy(1.0, 2.0)).id();
            let other = world.spawn(Transform::from_xy(7.0, 2.0)).id();
            let middle = world.spawn(ChildOf(start)).id();
            let agent = world
                .spawn((
                    ChildOf(middle),
                    NavAgent2d::autonomous(Vec2::new(20.0, 2.0)).with_radius(0.0),
                ))
                .id();
            app.add_systems(
                CoreStage::FixedUpdate,
                (move |world: &mut World| {
                    world.get_mut::<Transform>(start).unwrap().translation.x += 1.0;
                    if !world
                        .resource::<FixedActionState>()
                        .for_seat(SEAT)
                        .pressed("correction")
                    {
                        world.entity_mut(agent).insert(ChildOf(other));
                    }
                })
                .in_set(FixedSimSet::GameplayIntent),
            )
            .unwrap();

            let mut session =
                crate::scenario::Scenario::start(CONFIG, RollbackWorldRunner::new(app).unwrap())
                    .unwrap();
            if !late {
                session.confirm(SEAT, 1, correction()).unwrap();
            }
            session.step().unwrap();
            if late {
                assert_eq!(
                    session
                        .app()
                        .world()
                        .get::<ChildOf>(agent)
                        .unwrap()
                        .parent(),
                    other
                );
                assert_eq!(session.confirm(SEAT, 1, correction()).unwrap(), Some(1));
            }
            let world = session.app().world();
            assert_eq!(world.get::<ChildOf>(agent).unwrap().parent(), middle);
            assert_eq!(world.get::<ChildOf>(middle).unwrap().parent(), start);
            assert_eq!(world.get::<Transform>(start).unwrap().translation.x, 2.0);
            session.settled(1).unwrap()
        };
        assert_eq!(run(false), run(true));
    }

    #[test]
    fn a_nonlocal_navigation_child_cannot_depend_on_a_local_ancestor() {
        let mut app = app_with_nav(Nav2dPlugin);
        let world = app.world_mut().unwrap();
        let root = world.spawn((RollbackLocal, Transform::IDENTITY)).id();
        let middle = world.spawn(ChildOf(root)).id();
        world.spawn((ChildOf(middle), NavAgent2d::default()));
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        assert!(
            matches!(runner.capture_checkpoint(), Err(NetError::InvalidConfig(message)) if message.contains("RollbackLocal ancestor"))
        );
    }

    #[test]
    fn digest_distinguishes_obstacle_flags_padding_and_geometry_before_a_tick() {
        let mut app = app_with_nav(Nav2dPlugin);
        let base = NavObstacle2d::rectangle(Vec2::ONE);
        let entity = app.world_mut().unwrap().spawn(base).id();
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        let mut digests = Vec::new();
        for obstacle in [
            base,
            base.with_avoid(false),
            base.with_carve(true),
            base.with_padding(0.25),
            NavObstacle2d::rectangle(Vec2::new(1., 2.)),
            NavObstacle2d::polygon(&[Vec2::ZERO, Vec2::X, Vec2::Y]).unwrap(),
            NavObstacle2d::polygon(&[Vec2::ZERO, Vec2::X, Vec2::Y * 2.]).unwrap(),
        ] {
            runner
                .app_mut()
                .world_mut()
                .unwrap()
                .entity_mut(entity)
                .insert(obstacle);
            let digest = runner.canonical_digest().unwrap();
            assert!(
                !digests.contains(&digest),
                "indistinguishable obstacle {obstacle:?}"
            );
            digests.push(digest);
        }
    }

    #[test]
    fn digest_distinguishes_parents_with_identical_spatial_state() {
        let mut app = app_with_nav(Nav2dPlugin);
        let world = app.world_mut().unwrap();
        let first = world.spawn((RollbackTracked, Transform::IDENTITY)).id();
        let second = world.spawn((RollbackTracked, Transform::IDENTITY)).id();
        let agent = world.spawn((ChildOf(first), NavAgent2d::default())).id();
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        let before = runner.canonical_digest().unwrap();
        runner
            .app_mut()
            .world_mut()
            .unwrap()
            .entity_mut(agent)
            .insert(ChildOf(second));
        assert_ne!(runner.canonical_digest().unwrap(), before);
    }

    #[test]
    fn restoring_an_agent_preserves_absent_required_transforms() {
        let mut app = app_with_nav(Nav2dPlugin);
        let world = app.world_mut().unwrap();
        let entity = world
            .spawn(NavAgent2d::default())
            .remove::<(Transform, GlobalTransform)>()
            .id();
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        let checkpoint = runner.capture_checkpoint().unwrap();
        let digest = runner.canonical_digest().unwrap();
        runner
            .app_mut()
            .world_mut()
            .unwrap()
            .entity_mut(entity)
            .remove::<NavAgent2d>();
        runner.restore_checkpoint(&checkpoint).unwrap();
        let world = runner.app().world();
        assert!(world.get::<NavAgent2d>(entity).is_some());
        assert!(world.get::<Transform>(entity).is_none());
        assert!(world.get::<GlobalTransform>(entity).is_none());
        assert_eq!(runner.canonical_digest().unwrap(), digest);
    }

    #[test]
    fn local_navigation_obstacles_are_rejected_before_steering() {
        let mut runner = RollbackWorldRunner::new(app_with_nav(Nav2dPlugin)).unwrap();
        runner
            .app_mut()
            .world_mut()
            .unwrap()
            .spawn((RollbackLocal, NavObstacle2d::default()));
        assert!(
            matches!(runner.step(STEP, RecordedActions::default()), Err(NetError::InvalidConfig(message)) if message.contains("navigation"))
        );
        assert_eq!(runner.tick().unwrap(), 0);
    }

    #[test]
    fn temporarily_removed_2d_obstacle_keeps_its_velocity_history() {
        let run = |initial_x, late| {
            let mut app = app_with_mesh();
            let world = app.world_mut().unwrap();
            let mut agent = NavAgent2d::autonomous(Vec2::new(15.0, 2.0))
                .with_speed(3.0)
                .with_radius(0.4);
            agent.enabled = false;
            let actor = world.spawn((agent, Transform::from_xy(1.0, 2.0))).id();
            let shape = NavObstacle2d::default().with_radius(0.4);
            let obstacle = world
                .spawn((shape, Transform::from_xy(initial_x, 2.1)))
                .id();
            obstacle_reentry(
                app,
                obstacle,
                (shape, Transform::from_xy(2.5, 2.1)),
                move |world| world.get_mut::<NavAgent2d>(actor).unwrap().enabled = true,
                |world| world.get::<NavAgent2d>(actor).unwrap().velocity(),
                late,
            )
        };
        let on_time = run(3.0, false);
        assert_ne!(on_time.0, run(2.5, false).0);
        assert_eq!(on_time, run(3.0, true));
    }
}

#[cfg(feature = "nav-3d")]
mod three_d {
    use nara_core::Vec3;
    use nara_nav::{Nav3dPlugin, NavAgent3d, NavMesh3dAsset, NavMesh3dQuery, NavObstacle3d};
    use nara_scene_data::spatial::{
        FloatingOrigin3d, FloatingOriginSettings3d, GlobalTransform, SpatialPlugin, Transform,
        WorldOriginOffset3d,
    };

    use super::*;

    #[derive(Component)]
    struct LocalCamera;

    #[test]
    fn late_input_replays_a_rebase_without_double_shifting_host_camera_roots() {
        let run = |late: bool| {
            let mut app = app_with_nav(Nav3dPlugin);
            app.add_plugins(SpatialPlugin).unwrap();
            let world = app.world_mut().unwrap();
            let anchor = world
                .spawn((FloatingOrigin3d, Transform::from_xyz(2048.0, 0.0, 0.0)))
                .id();
            let cameras = [
                world
                    .spawn((
                        LocalCamera,
                        RollbackLocal,
                        Transform::from_xyz(10.0, 0.0, 0.0),
                    ))
                    .id(),
                world
                    .spawn((LocalCamera, Transform::from_xyz(10.0, 0.0, 0.0)))
                    .id(),
            ];
            let runner = RollbackWorldRunner::new(app).unwrap();
            let mut session = crate::scenario::Scenario::start(CONFIG, runner).unwrap();
            assert_eq!(session.fixed_tick(), 0);
            if !late {
                session.confirm(SEAT, 1, correction()).unwrap();
            }
            session.step().unwrap();
            let assert_camera_pose = |world: &World, expected| {
                for camera in cameras {
                    let local = world.get::<Transform>(camera).unwrap().translation;
                    let global = world.get::<GlobalTransform>(camera).unwrap().translation();
                    assert_eq!(local.x, expected);
                    assert_eq!(global, local);
                    assert_eq!(
                        world
                            .resource::<WorldOriginOffset3d>()
                            .local_to_world_f64(local),
                        [10.0, 0.0, 0.0]
                    );
                }
            };
            assert_camera_pose(session.app().world(), -2038.0);
            if late {
                session
                    .app_mut()
                    .world_mut()
                    .unwrap()
                    .resource_mut::<FloatingOriginSettings3d>()
                    .enabled = false;
                assert_eq!(session.confirm(SEAT, 1, correction()).unwrap(), Some(1));
            }
            let world = session.app().world();
            assert_camera_pose(world, -2038.0);
            assert_eq!(world.resource::<WorldOriginOffset3d>().generation, 1);
            assert_eq!(
                world.get::<Transform>(anchor).unwrap().translation,
                Vec3::ZERO
            );
            session.settled(1).unwrap()
        };
        assert_eq!(run(false), run(true));
    }

    #[test]
    fn temporarily_removed_3d_obstacle_keeps_its_velocity_history() {
        let run = |initial_x, late| {
            let mut app = app_with_nav(Nav3dPlugin);
            let mesh = NavMesh3dAsset::new(
                vec![Vec3::ZERO, Vec3::X * 32.0, Vec3::Z * 32.0],
                vec![[0, 1, 2]],
            )
            .unwrap();
            app.insert_resource(NavMesh3dQuery::new(Arc::new(mesh)).unwrap())
                .unwrap();
            let world = app.world_mut().unwrap();
            let mut agent = NavAgent3d::autonomous(Vec3::new(15.0, 0.0, 2.0))
                .with_speed(3.0)
                .with_radius(0.4);
            agent.enabled = false;
            let actor = world
                .spawn((agent, Transform::from_xyz(1.0, 0.0, 2.0)))
                .id();
            let shape = NavObstacle3d::cylinder(0.4, 2.0);
            let obstacle = world
                .spawn((shape, Transform::from_xyz(initial_x, 0.0, 2.1)))
                .id();
            obstacle_reentry(
                app,
                obstacle,
                (shape, Transform::from_xyz(2.5, 0.0, 2.1)),
                move |world| world.get_mut::<NavAgent3d>(actor).unwrap().enabled = true,
                |world| world.get::<NavAgent3d>(actor).unwrap().velocity(),
                late,
            )
        };
        let on_time = run(3.0, false);
        assert_ne!(on_time.0, run(2.5, false).0);
        assert_eq!(on_time, run(3.0, true));
    }
}
