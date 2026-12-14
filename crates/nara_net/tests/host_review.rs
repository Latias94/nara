//! Physics checkpoints share the world with host-owned cameras and opt-in pooled entities.
#![cfg(all(
    feature = "rollback",
    any(feature = "physics-2d", feature = "physics-3d")
))]

use std::{fmt::Debug, time::Duration};

use nara_app::{App, CoreStage, FixedSimSet, FixedTime, Plugin};
use nara_ecs::{Component, IntoScheduleConfigs, World, bevy_ecs::entity_disabling::Disabled};
use nara_input::{
    ActionContext, ActionId, ActionValue, FixedActionState, InputPlugin, InputSeatId,
    RecordedActions,
};
use nara_net::{
    NetTick,
    prelude::{
        RollbackConfig, RollbackLocal, RollbackSession, RollbackTracked, RollbackWorldRunner,
    },
};
use nara_reflect::Schema;

#[derive(Component)]
struct LocalCamera;

const SEAT: InputSeatId = InputSeatId::PRIMARY;
const CONFIG: RollbackConfig = RollbackConfig {
    fixed_dt: Duration::from_millis(16),
    max_rollback_ticks: 6,
    input_delay_ticks: 0,
    seat_count: 1,
};

fn action(name: &str) -> RecordedActions {
    RecordedActions::from_parts(
        [(
            SEAT,
            ActionId::new(name).unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        [],
        [],
    )
    .unwrap()
}

fn camera_run<
    T: Component + Schema + Clone + PartialEq + Debug,
    G: Component + PartialEq + Debug,
>(
    physics: Option<impl Plugin>,
    pose: impl Fn(f32) -> T,
    global_pose: impl Fn(T) -> G,
    explicit: bool,
    late: bool,
) -> [u8; 32] {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    if let Some(physics) = physics {
        app.add_plugin(physics).unwrap();
    }
    let world = app.world_mut().unwrap();
    let existing = world
        .spawn((LocalCamera, pose(3.), global_pose(pose(3.))))
        .id();
    let retired = world.spawn((LocalCamera, pose(7.))).id();
    if explicit {
        world
            .entity_mut(existing)
            .insert((RollbackLocal, RollbackTracked));
        world.entity_mut(retired).insert(RollbackLocal);
    }
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    if explicit {
        runner.register_component::<T>().unwrap();
    }
    let mut session = RollbackSession::new(CONFIG, runner).unwrap();
    if !late {
        session
            .submit_input(SEAT, NetTick(1), action("unused"))
            .unwrap();
    }
    session.advance().unwrap();
    let world = session.app_mut().world_mut().unwrap();
    world
        .entity_mut(existing)
        .insert((pose(42.), global_pose(pose(42.))));
    let mut added = world.spawn((LocalCamera, pose(24.), global_pose(pose(24.))));
    if explicit {
        added.insert(RollbackLocal);
    }
    let added = added.id();
    assert!(world.despawn(retired));
    if late {
        assert_eq!(
            session
                .submit_input(SEAT, NetTick(1), action("unused"))
                .unwrap(),
            Some(NetTick(1))
        );
    }
    assert_eq!(session.confirmed_through(), NetTick(1));
    let world = session.app().world();
    assert_eq!(world.get::<T>(existing), Some(&pose(42.)));
    assert_eq!(world.get::<T>(added), Some(&pose(24.)));
    assert_eq!(world.get::<G>(existing), Some(&global_pose(pose(42.))));
    assert_eq!(world.get::<G>(added), Some(&global_pose(pose(24.))));
    session
        .digest_record(NetTick(1))
        .unwrap()
        .confirmed
        .unwrap()
}

fn restore_disabled_body<T: Component + PartialEq + Debug, C: Component>(
    physics: impl Plugin,
    pose: impl Fn(f32) -> T,
    collider: C,
) {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    app.add_plugin(physics).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Disabled, pose(3.), collider))
        .id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    let before = runner.capture_checkpoint().unwrap();
    let initial = runner.canonical_digest().unwrap();
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>()
        .insert(pose(12.));
    assert_ne!(runner.canonical_digest().unwrap(), initial);
    runner
        .step(CONFIG.fixed_dt, RecordedActions::default())
        .unwrap();
    runner.restore_checkpoint(&before).unwrap();
    let world = runner.app().world();
    assert!(world.get::<Disabled>(entity).is_some());
    assert!(world.get::<C>(entity).is_some());
    assert_eq!(world.get::<T>(entity), Some(&pose(3.)));
    assert_eq!(runner.canonical_digest().unwrap(), initial);
}

fn tracked_run<T: Component + Clone + PartialEq + Debug, C: Component>(
    physics: impl Plugin,
    pose: fn(f32) -> T,
    collider: fn() -> C,
) {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    app.add_plugin(physics).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((RollbackTracked, pose(3.)))
        .id();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            if world.resource::<FixedTime>().tick() == 2
                && !world
                    .resource::<FixedActionState>()
                    .for_seat(SEAT)
                    .pressed("keep")
            {
                world.entity_mut(entity).insert((pose(9.), collider()));
            }
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    let before = runner.capture_checkpoint().unwrap();
    let digest = runner.canonical_digest().unwrap();
    runner
        .step(CONFIG.fixed_dt, RecordedActions::default())
        .unwrap();
    runner
        .step(CONFIG.fixed_dt, RecordedActions::default())
        .unwrap();
    assert!(runner.app().world().get::<C>(entity).is_some());
    runner.restore_checkpoint(&before).unwrap();
    assert!(runner.app().world().get::<C>(entity).is_none());
    assert_eq!(runner.app().world().get::<T>(entity), Some(&pose(3.)));
    assert_eq!(runner.canonical_digest().unwrap(), digest);

    let mut session = RollbackSession::new(CONFIG, runner).unwrap();
    session
        .submit_input(SEAT, NetTick(1), RecordedActions::default())
        .unwrap();
    session.advance().unwrap();
    session.advance().unwrap();
    assert!(session.app().world().get::<C>(entity).is_some());
    assert_eq!(
        session
            .submit_input(SEAT, NetTick(2), action("keep"))
            .unwrap(),
        Some(NetTick(2))
    );
    assert!(session.app().world().get::<C>(entity).is_none());
    assert_eq!(session.app().world().get::<T>(entity), Some(&pose(3.)));
}

fn globally_registered_transform<T: Component + Schema + Clone + PartialEq + Debug>(
    physics: impl Plugin,
    pose: impl Fn(f32) -> T,
) {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    app.add_plugin(physics).unwrap();
    let entity = app.world_mut().unwrap().spawn(pose(3.)).id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner.register_component::<T>().unwrap();
    let before = runner.capture_checkpoint().unwrap();
    let digest = runner.canonical_digest().unwrap();
    let world = runner.app_mut().world_mut().unwrap();
    world.entity_mut(entity).insert(pose(8.));
    let added = world.spawn(pose(42.)).id();
    assert_ne!(runner.canonical_digest().unwrap(), digest);
    runner.restore_checkpoint(&before).unwrap();
    assert_eq!(runner.canonical_digest().unwrap(), digest);
    assert_eq!(runner.app().world().get::<T>(entity), Some(&pose(3.)));
    assert!(runner.app().world().get::<T>(added).is_none());
}

#[cfg(feature = "physics-2d")]
mod two_d {
    use nara_physics2d::prelude::{Collider2d, Physics2dPlugin};
    use nara_scene_data::spatial::{GlobalTransform2d, Transform2d};

    use super::*;

    fn pose(x: f32) -> Transform2d {
        Transform2d::from_xy(x, 0.)
    }

    fn cameras(physics: Option<Physics2dPlugin>, explicit: bool) {
        let run = |late| {
            camera_run(
                physics,
                pose,
                GlobalTransform2d::from_transform,
                explicit,
                late,
            )
        };
        assert_eq!(run(false), run(true));
    }

    #[test]
    fn host_objects_without_solver() {
        cameras(None, false);
    }

    #[test]
    fn host_objects_with_2d_solver() {
        cameras(Some(Physics2dPlugin), false);
    }

    #[test]
    fn local_marker_overrides_global_2d_registration() {
        cameras(Some(Physics2dPlugin), true);
        globally_registered_transform(Physics2dPlugin, pose);
    }

    #[test]
    fn tracked_transform_owns_a_late_2d_collider() {
        tracked_run(Physics2dPlugin, pose, || Collider2d::circle(0.5));
    }

    #[test]
    fn a_disabled_2d_collider_keeps_its_checkpoint_ownership() {
        restore_disabled_body(Physics2dPlugin, pose, Collider2d::circle(0.5));
    }
}

#[cfg(feature = "physics-3d")]
mod three_d {
    use nara_physics3d::prelude::{Collider3d, Physics3dPlugin};
    use nara_scene_data::spatial::{GlobalTransform3d, Transform3d};

    use super::*;

    fn pose(x: f32) -> Transform3d {
        Transform3d::from_xyz(x, 0., 0.)
    }

    fn cameras(explicit: bool) {
        let run = |late| {
            camera_run(
                Some(Physics3dPlugin),
                pose,
                GlobalTransform3d::from_transform,
                explicit,
                late,
            )
        };
        assert_eq!(run(false), run(true));
    }

    #[test]
    fn host_objects_with_3d_solver() {
        cameras(false);
    }

    #[test]
    fn local_marker_overrides_global_3d_registration() {
        cameras(true);
        globally_registered_transform(Physics3dPlugin, pose);
    }

    #[test]
    fn tracked_transform_owns_a_late_3d_collider() {
        tracked_run(Physics3dPlugin, pose, || Collider3d::Sphere { radius: 0.5 });
    }

    #[test]
    fn a_disabled_3d_collider_keeps_its_checkpoint_ownership() {
        restore_disabled_body(Physics3dPlugin, pose, Collider3d::Sphere { radius: 0.5 });
    }
}
