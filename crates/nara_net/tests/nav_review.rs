//! The review's one-tick acceleration reproduction and the feature-off startup guard.
#![cfg(feature = "rollback")]

#[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
#[path = "nav_review/boundaries.rs"]
mod boundaries;

#[cfg(any(not(feature = "nav-2d"), not(feature = "nav-3d")))]
mod guard {
    use nara_app::{App, Plugin};
    use nara_asset::AssetPlugin;
    use nara_ecs::Resource;
    use nara_input::InputPlugin;
    use nara_net::{NetError, rollback::RollbackWorldRunner};

    #[cfg(not(feature = "nav-2d"))]
    #[test]
    fn uncheckpointed_2d_navigation_is_reported_at_startup() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, nara_nav::Nav2dPlugin))
            .unwrap();
        assert!(matches!(
            RollbackWorldRunner::new(app),
            Err(NetError::UnsupportedRollbackResource("NavSteeringState2d"))
        ));
    }

    #[cfg(not(feature = "nav-3d"))]
    #[test]
    fn uncheckpointed_3d_navigation_is_reported_at_startup() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, nara_nav::Nav3dPlugin))
            .unwrap();
        assert!(matches!(
            RollbackWorldRunner::new(app),
            Err(NetError::UnsupportedRollbackResource("NavSteeringState3d"))
        ));
    }

    fn assert_generic_registration_refused<R: Resource + Clone + PartialEq>(
        plugin: impl Plugin + Clone,
        requirement: &'static str,
    ) {
        for custom in [false, true] {
            let mut app = App::new();
            app.add_plugins((AssetPlugin, InputPlugin, plugin.clone()))
                .unwrap();
            let result = RollbackWorldRunner::new_with(app, |runner| {
                if custom {
                    runner.register_resource_checkpoint(
                        "steering",
                        R::clone,
                        |world, state| world.insert_resource(state.clone()),
                        |_, _| Ok(()),
                    )?;
                } else {
                    runner.register_resource::<R>("steering", |_, _| Ok(()))?;
                }
                Ok(())
            });
            assert!(
                matches!(result, Err(NetError::UnsupportedRollbackResource(name)) if name == requirement)
            );
        }
    }

    #[cfg(not(feature = "nav-2d"))]
    #[test]
    fn generic_resource_registration_does_not_satisfy_2d_navigation() {
        assert_generic_registration_refused::<nara_nav::NavSteeringState2d>(
            nara_nav::Nav2dPlugin,
            "NavSteeringState2d",
        );
    }

    #[cfg(not(feature = "nav-3d"))]
    #[test]
    fn generic_resource_registration_does_not_satisfy_standalone_or_tiled_3d_navigation() {
        assert_generic_registration_refused::<nara_nav::NavSteeringState3d>(
            nara_nav::Nav3dPlugin,
            "NavSteeringState3d",
        );
        assert_generic_registration_refused::<nara_nav::NavSteeringState3d>(
            nara_nav::TiledNavMesh3dPlugin::default().with_deterministic_bakes(true),
            "NavSteeringState3d",
        );
    }
}

#[cfg(feature = "nav-2d")]
mod two_d {
    use std::{sync::Arc, time::Duration};

    use nara_app::App;
    use nara_asset::{AssetPlugin, AssetServer, Assets};
    use nara_core::Vec2;
    use nara_ecs::Mut;
    use nara_input::{
        ActionContext, ActionId, ActionValue, InputPlugin, InputSeatId, RecordedActions,
    };
    use nara_nav::{Nav2dPlugin, NavAgent2d, NavMesh2dAsset, NavMesh2dQuery};
    use nara_net::{
        NetTick,
        rollback::{RollbackConfig, RollbackSession, RollbackWorldRunner},
    };
    use nara_scene_data::spatial::Transform2d;

    const SEAT: InputSeatId = InputSeatId::PRIMARY;
    const STEP: Duration = Duration::from_millis(100);

    fn mesh(size: f32) -> NavMesh2dAsset {
        NavMesh2dAsset::new(
            vec![Vec2::ZERO, Vec2::X * size, Vec2::Y * size],
            vec![[0, 1, 2]],
        )
        .unwrap()
    }

    fn action() -> RecordedActions {
        RecordedActions::from_parts(
            [(
                SEAT,
                ActionId::new("unused").unwrap(),
                ActionContext::gameplay(),
                ActionValue::pressed(),
            )],
            [],
            [],
        )
        .unwrap()
    }

    #[test]
    fn static_mesh_digest_survives_checkpoints_and_tracks_replacement() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, Nav2dPlugin))
            .unwrap();
        app.insert_resource(NavMesh2dQuery::new(Arc::new(mesh(100.))).unwrap())
            .unwrap();
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        let original = runner.canonical_digest().unwrap();
        let saved = runner.capture_checkpoint().unwrap();
        assert_eq!(runner.canonical_digest().unwrap(), original);
        runner
            .app_mut()
            .world_mut()
            .unwrap()
            .insert_resource(NavMesh2dQuery::new(Arc::new(mesh(200.))).unwrap());
        assert_ne!(runner.canonical_digest().unwrap(), original);
        runner.restore_checkpoint(&saved).unwrap();
        assert_eq!(runner.canonical_digest().unwrap(), original);
    }

    fn run(late: bool, acceleration: f32) -> (u32, u32, [u8; 32]) {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, Nav2dPlugin))
            .unwrap();
        app.insert_resource(NavMesh2dQuery::new(Arc::new(mesh(100.))).unwrap())
            .unwrap();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform2d::from_xy(1., 1.),
                NavAgent2d::autonomous(Vec2::new(80., 1.))
                    .with_acceleration(acceleration)
                    .with_speed(10.)
                    .with_radius(0.),
            ))
            .id();
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        runner.register_component::<Transform2d>().unwrap();
        let config = RollbackConfig {
            fixed_dt: STEP,
            max_rollback_ticks: 8,
            input_delay_ticks: 0,
            seat_count: 1,
        };
        let mut session = RollbackSession::new(config, runner).unwrap();
        if !late {
            session.submit_input(SEAT, NetTick(1), action()).unwrap();
        }
        session.advance().unwrap();
        if late {
            assert_eq!(
                session.submit_input(SEAT, NetTick(1), action()).unwrap(),
                Some(NetTick(1))
            );
        }
        let world = session.app().world();
        (
            world
                .get::<Transform2d>(entity)
                .unwrap()
                .translation
                .x
                .to_bits(),
            world
                .get::<NavAgent2d>(entity)
                .unwrap()
                .velocity()
                .x
                .to_bits(),
            session
                .digest_record(NetTick(1))
                .unwrap()
                .confirmed
                .unwrap(),
        )
    }

    #[test]
    fn control_agent_at_max_speed() {
        let on_time = run(false, 500.);
        assert_eq!(
            (on_time.0, on_time.1),
            (2.0_f32.to_bits(), 10.0_f32.to_bits())
        );
        assert_eq!(run(true, 500.), on_time);
    }

    #[test]
    fn accelerating_agent_replayed_once() {
        let on_time = run(false, 10.);
        assert_eq!(
            (on_time.0, on_time.1),
            (1.1_f32.to_bits(), 1.0_f32.to_bits())
        );
        assert_eq!(run(true, 10.), on_time);
    }

    #[test]
    fn rollback_holds_a_bound_query_version_across_asset_publication() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, Nav2dPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let handle = world.resource_scope(|world, mut assets: Mut<Assets<NavMesh2dAsset>>| {
            assets
                .add(&mut world.resource_mut::<AssetServer>(), mesh(100.))
                .unwrap()
        });
        world.resource_mut::<NavMesh2dQuery>().bind_handle(handle);
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        let checkpoint = runner.capture_checkpoint().unwrap();
        let initial = runner.canonical_digest().unwrap();
        let world = runner.app_mut().world_mut().unwrap();
        assert_eq!(world.resource::<NavMesh2dQuery>().mesh(), Some(&mesh(100.)));
        world
            .resource_mut::<Assets<NavMesh2dAsset>>()
            .insert(handle, mesh(40.));
        runner.step(STEP, RecordedActions::default()).unwrap();
        assert_eq!(
            runner.app().world().resource::<NavMesh2dQuery>().mesh(),
            Some(&mesh(100.))
        );

        runner
            .app_mut()
            .insert_resource(NavMesh2dQuery::new(Arc::new(mesh(40.))).unwrap())
            .unwrap();
        runner.restore_checkpoint(&checkpoint).unwrap();
        assert_eq!(runner.canonical_digest().unwrap(), initial);
        assert_eq!(
            runner.app().world().resource::<NavMesh2dQuery>().mesh(),
            Some(&mesh(100.))
        );
    }
}
