use std::time::Duration;

use bevy_ecs::prelude::{Component, Entity, IntoScheduleConfigs, Query, Res};
use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet, RenderTime};
use nara_core::Vec3;
use nara_physics3d::{
    Collider3d, Physics3dPlugin, PhysicsInterpolation, PhysicsInterpolationSettings,
    PhysicsWorld3d, RigidBody3d, Teleport3d, Velocity3d,
};
use nara_scene::spatial::{GlobalTransform3d, Spatial3dPlugin, Transform3d};

fn app(half_step: Duration) -> App {
    let mut app = App::new();
    app.add_plugin(Spatial3dPlugin).unwrap();
    app.add_plugin(Physics3dPlugin).unwrap();
    app.insert_resource(FixedTime::new(half_step * 2).unwrap())
        .unwrap();
    app.insert_resource(PhysicsInterpolationSettings::interpolated())
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    app
}

fn visual(app: &App, entity: Entity) -> Vec3 {
    let world = app.world();
    let local = world.get::<Transform3d>(entity).unwrap().translation;
    assert_eq!(
        local,
        world
            .get::<GlobalTransform3d>(entity)
            .unwrap()
            .translation()
    );
    local
}

fn authoritative(app: &App, entity: Entity) -> Vec3 {
    app.world()
        .resource::<PhysicsWorld3d>()
        .body_pose(entity)
        .unwrap()
        .translation
}

fn body(app: &mut App, velocity: Vec3) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Velocity3d {
                linear: velocity,
                angular: Vec3::ZERO,
            },
        ))
        .id()
}

#[test]
fn high_refresh_frames_interpolate_against_committed_fixed_poses() {
    // Half a step at 120 Hz under 60 Hz simulation, then at 144 Hz under 72 Hz simulation.
    for half_step in [
        Duration::from_nanos(8_333_334),
        Duration::from_nanos(6_944_445),
    ] {
        let mut app = app(half_step);
        let actor = body(&mut app, Vec3::X * 6.0);
        app.add_systems(
            CoreStage::FixedUpdate,
            (move |physics: Res<PhysicsWorld3d>, poses: Query<&Transform3d>| {
                if let Some(pose) = physics.body_pose(actor) {
                    assert_eq!(poses.get(actor).unwrap().translation, pose.translation);
                }
            })
            .in_set(FixedUpdateSet::Prepare),
        )
        .unwrap();
        app.update_with_delta(half_step * 2).unwrap();
        let first = authoritative(&app, actor);
        assert_eq!(visual(&app, actor), first);
        for (frame, alpha) in [
            (half_step * 2, 0.0),
            (half_step, 0.5),
            (half_step, 0.0),
            (half_step, 0.5),
        ] {
            app.update_with_delta(frame).unwrap();
            assert_eq!(
                app.world().resource::<RenderTime>().interpolation_alpha(),
                alpha
            );
            let committed = authoritative(&app, actor);
            let rendered = visual(&app, actor);
            let distance = 6.0 * (half_step * 2).as_secs_f32();
            let expected = committed.x - (1.0 - alpha) * distance;
            assert!(
                (rendered.x - expected).abs() < 1.0e-5,
                "{rendered:?} {committed:?} {alpha}"
            );
        }
        let before = visual(&app, actor).x;
        let quarter = half_step / 2;
        app.update_with_delta(quarter).unwrap();
        let next = visual(&app, actor).x;
        assert!(next > before);
        app.update_with_delta(half_step).unwrap();
        assert!(visual(&app, actor).x > next);
    }
}

#[test]
fn teleports_and_edited_poses_snap_and_stationary_frames_do_not_drift() {
    let half_step = Duration::from_millis(5);
    let mut app = app(half_step);
    let actor = body(&mut app, Vec3::X * 2.0);
    app.update_with_delta(half_step * 4).unwrap();
    assert_ne!(visual(&app, actor), authoritative(&app, actor));

    for (position, explicit) in [(5.0, true), (10.0, false)] {
        let world = app.world_mut().unwrap();
        let mut body = world.entity_mut(actor);
        body.get_mut::<Transform3d>().unwrap().translation = Vec3::X * position;
        if explicit {
            body.insert(Teleport3d);
        }
        app.update_with_delta(half_step * 2).unwrap();
        let committed = authoritative(&app, actor);
        assert!(
            (committed.x - position - 0.02).abs() < 1.0e-4,
            "{committed:?}"
        );
        assert_eq!(visual(&app, actor), committed);
        app.update_with_delta(half_step).unwrap();
        assert_eq!(visual(&app, actor), committed);
        app.update_with_delta(half_step).unwrap();
    }

    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .insert(Velocity3d::default());
    app.update_with_delta(half_step * 2).unwrap();
    let stopped = authoritative(&app, actor);
    for _ in 0..160 {
        app.update_with_delta(half_step).unwrap();
        assert_eq!(visual(&app, actor), stopped);
        assert_eq!(authoritative(&app, actor), stopped);
    }
}

#[test]
fn extrapolation_and_mode_overrides_leave_fixed_poses_exact() {
    let half_step = Duration::from_millis(5);
    let mut app = app(half_step);
    let actor = body(&mut app, Vec3::X * 2.0);
    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .insert(PhysicsInterpolation::Extrapolate);
    app.update_with_delta(half_step * 5).unwrap();
    let committed = authoritative(&app, actor);
    assert!((visual(&app, actor).x - (committed.x + 0.01)).abs() < 1.0e-5);
    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .insert(PhysicsInterpolation::None);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(visual(&app, actor), committed);
    app.step_fixed(half_step * 2).unwrap();
    assert_eq!(visual(&app, actor), authoritative(&app, actor));
}

#[test]
fn a_disabled_body_keeps_its_committed_pose_when_reenabled() {
    #[derive(Component)]
    #[component(storage = "SparseSet")]
    struct DisabledForTest;

    let half_step = Duration::from_millis(5);
    let mut app = app(half_step);
    app.world_mut()
        .unwrap()
        .register_disabling_component::<DisabledForTest>();
    let actor = body(&mut app, Vec3::X * 2.0);
    app.update_with_delta(half_step * 5).unwrap();
    let committed = authoritative(&app, actor);
    assert_ne!(visual(&app, actor), committed);

    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .insert(DisabledForTest);
    app.update_with_delta(Duration::ZERO).unwrap();
    app.step_fixed(half_step * 2).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .remove::<DisabledForTest>()
        .insert(Velocity3d::default());
    app.step_fixed(half_step * 2).unwrap();
    assert_eq!(authoritative(&app, actor), committed);
}

#[test]
fn editing_one_axis_preserves_authoritative_other_axes_across_interpolation() {
    let half_step = Duration::from_millis(5);
    let mut app = app(half_step);
    let actor = body(&mut app, Vec3::X * 2.0);
    app.update_with_delta(half_step * 5).unwrap();
    let committed = authoritative(&app, actor);
    assert_ne!(visual(&app, actor).x, committed.x);

    // Modify only Y on the interpolated transform; X/Z must stay authoritative.
    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(actor)
        .unwrap()
        .translation
        .y = 3.0;
    app.step_fixed(half_step * 2).unwrap();
    let next = authoritative(&app, actor);
    assert!(
        (next.x - (committed.x + 0.02)).abs() < 1.0e-4,
        "expected authoritative x to continue from {}, got {}",
        committed.x,
        next.x
    );
    assert!((next.y - 3.0).abs() < 1.0e-4);
}
