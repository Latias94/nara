use std::time::Duration;

use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet, RenderTime};
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::{DetectChanges, Disabled, Entity, IntoScheduleConfigs, Query, Res};
use nara_physics2d::{
    Collider2d, Physics2dPlugin, PhysicsInterpolation, PhysicsInterpolationSettings,
    PhysicsWorld2d, RigidBody2d, Teleport2d, Velocity2d,
};
use nara_scene::spatial::{
    FloatingOrigin3d, GlobalTransform, OriginExempt, RenderOrder2d, SpatialPlugin, Transform,
    WorldOriginOffset3d,
};

fn app(half_step: Duration) -> App {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    app.add_plugin(Physics2dPlugin).unwrap();
    app.insert_resource(FixedTime::new(half_step * 2).unwrap())
        .unwrap();
    app.insert_resource(PhysicsInterpolationSettings::interpolated())
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    app
}

fn visual(app: &App, entity: Entity) -> Vec2 {
    let world = app.world();
    let local = world.get::<Transform>(entity).unwrap().translation;
    assert_eq!(
        local,
        world.get::<GlobalTransform>(entity).unwrap().translation()
    );
    local.truncate()
}

fn authoritative(app: &App, entity: Entity) -> Vec2 {
    app.world()
        .resource::<PhysicsWorld2d>()
        .body_pose(entity)
        .unwrap()
        .translation
}

fn body(app: &mut App, velocity: Vec2) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Velocity2d {
                linear: velocity,
                angular: 0.0,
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
        let actor = body(&mut app, Vec2::X * 6.0);
        app.add_systems(
            CoreStage::FixedUpdate,
            (move |physics: Res<PhysicsWorld2d>, poses: Query<&Transform>| {
                if let Some(pose) = physics.body_pose(actor) {
                    assert_eq!(poses.get(actor).unwrap().xy(), pose.translation);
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
    let actor = body(&mut app, Vec2::X * 2.0);
    app.update_with_delta(half_step * 4).unwrap();
    assert_ne!(visual(&app, actor), authoritative(&app, actor));

    for (position, explicit) in [(5.0, true), (10.0, false)] {
        let world = app.world_mut().unwrap();
        let mut body = world.entity_mut(actor);
        body.get_mut::<Transform>().unwrap().translation = (Vec2::X * position).extend(0.0);
        if explicit {
            body.insert(Teleport2d);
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
        .insert(Velocity2d::default());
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
    let actor = body(&mut app, Vec2::X * 2.0);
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
    let half_step = Duration::from_millis(5);
    let mut app = app(half_step);
    let actor = body(&mut app, Vec2::X * 2.0);
    app.update_with_delta(half_step * 5).unwrap();
    let committed = authoritative(&app, actor);
    assert_ne!(visual(&app, actor), committed);

    app.world_mut().unwrap().entity_mut(actor).insert(Disabled);
    app.update_with_delta(Duration::ZERO).unwrap();
    app.step_fixed(half_step * 2).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .remove::<Disabled>()
        .insert(Velocity2d::default());
    app.step_fixed(half_step * 2).unwrap();
    assert_eq!(authoritative(&app, actor), committed);
}

#[test]
fn editing_one_axis_preserves_authoritative_other_axis_across_interpolation() {
    let half_step = Duration::from_millis(5);
    let mut app = app(half_step);
    let actor = body(&mut app, Vec2::X * 2.0);
    app.update_with_delta(half_step * 5).unwrap();
    let committed = authoritative(&app, actor);
    assert_ne!(visual(&app, actor).x, committed.x);

    // Modify only Y on the interpolated transform; X must stay at the authoritative committed X.
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(actor)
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

#[test]
fn stationary_pose_and_change_tick_survive_equivalent_rotation_and_visual_edits() {
    let half_step = Duration::from_millis(5);
    let mut app = app(half_step);
    let actor = body(&mut app, Vec2::ZERO);
    let initial = Transform::from_xyz(1.0, -3.0, 7.0).with_rotation_z(2.713_529_3);
    app.world_mut().unwrap().entity_mut(actor).insert(initial);
    app.update_with_delta(half_step * 2).unwrap();
    let solver_pose = |app: &App| {
        app.world()
            .resource::<PhysicsWorld2d>()
            .body_pose(actor)
            .unwrap()
    };
    let pose = solver_pose(&app);
    let check = |app: &mut App, expected: Transform| {
        let stamp = app
            .world()
            .entity(actor)
            .get_ref::<Transform>()
            .unwrap()
            .last_changed();
        for elapsed in [Duration::ZERO, half_step * 2, half_step * 6, half_step] {
            app.update_with_delta(elapsed).unwrap();
            let transform = app.world().entity(actor).get_ref::<Transform>().unwrap();
            assert_eq!(*transform, expected);
            assert_eq!(transform.last_changed(), stamp);
            assert_eq!(solver_pose(app), pose);
        }
    };
    check(&mut app, initial);
    let edited = Transform {
        translation: Vec3::new(1.0, -3.0, 14.0),
        rotation: -initial.rotation,
        scale: Vec3::new(-2.0, 3.0, 4.0),
    };
    app.world_mut().unwrap().entity_mut(actor).insert((
        edited,
        RenderOrder2d {
            sub_order: 4.0,
            ..Default::default()
        },
    ));
    check(&mut app, edited);
}

#[test]
fn x_edit_restores_interpolated_y_and_rotation_before_physics() {
    let half_step = Duration::from_millis(5);
    let mut app = app(half_step);
    let actor = body(&mut app, Vec2::new(2.0, 3.0));
    app.world_mut()
        .unwrap()
        .get_mut::<Velocity2d>(actor)
        .unwrap()
        .angular = 2.0;
    app.update_with_delta(half_step * 5).unwrap();
    let pose = |app: &App| {
        app.world()
            .resource::<PhysicsWorld2d>()
            .body_pose(actor)
            .unwrap()
    };
    let committed = pose(&app);
    let world = app.world_mut().unwrap();
    let mut transform = world.get_mut::<Transform>(actor).unwrap();
    assert_ne!(transform.translation.y, committed.translation.y);
    assert_ne!(
        transform.rotation,
        Quat::from_rotation_z(committed.rotation)
    );
    transform.translation.x = 5.0;
    app.update_with_delta(Duration::ZERO).unwrap();
    app.step_fixed(half_step * 2).unwrap();
    let result = pose(&app);
    assert!(
        result
            .translation
            .abs_diff_eq(Vec2::new(5.02, committed.translation.y + 0.03), 1e-5)
    );
    assert!((result.rotation - committed.rotation - 0.02).abs() < 1e-5);
}

#[test]
fn presentation_z_scale_and_order_edits_keep_the_planar_history() {
    let half_step = Duration::from_millis(5);
    let run = |edited| {
        let mut app = app(half_step);
        let actor = body(&mut app, Vec2::new(2.0, 3.0));
        app.world_mut()
            .unwrap()
            .get_mut::<Velocity2d>(actor)
            .unwrap()
            .angular = 2.0;
        app.update_with_delta(half_step * 5).unwrap();
        let scale = Vec3::new(-2.0, 3.0, 4.0);
        if edited {
            let mut entity = app.world_mut().unwrap().entity_mut(actor);
            let mut transform = entity.get_mut::<Transform>().unwrap();
            transform.translation.z = 12.0;
            transform.scale = scale;
            transform.rotation = -transform.rotation;
            entity.insert(RenderOrder2d {
                sub_order: 4.0,
                ..Default::default()
            });
        }
        app.update_with_delta(half_step * 4).unwrap();
        let world = app.world();
        let transform = world.get::<Transform>(actor).unwrap();
        assert_eq!(transform.translation.z, if edited { 12.0 } else { 0.0 });
        assert_eq!(transform.scale, if edited { scale } else { Vec3::ONE });
        (
            world.resource::<PhysicsWorld2d>().body_pose(actor).unwrap(),
            transform.xy(),
            transform.rotation,
        )
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn frame_rebase_moves_committed_and_interpolated_poses_and_refreshes_queries() {
    let half_step = Duration::from_millis(5);
    let mut app = app(half_step);
    let shift = Vec2::new(4096.0, -2048.0);
    let actor = body(&mut app, Vec2::new(2.0, 3.0));
    let world = app.world_mut().unwrap();
    world
        .get_mut::<Transform>(actor)
        .unwrap()
        .set_xy(shift + Vec2::X * 3.0);
    let exempt = world
        .spawn((
            OriginExempt,
            Collider2d::circle(1.0),
            Transform::from_xy(-5.0, 0.0),
        ))
        .id();
    app.update_with_delta(half_step * 5).unwrap();
    let committed = authoritative(&app, actor);
    let presentation = visual(&app, actor);
    assert_ne!(committed, presentation);
    app.world_mut().unwrap().spawn((
        FloatingOrigin3d,
        Transform::from_translation(shift.extend(0.0)),
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert_eq!(world.resource::<WorldOriginOffset3d>().generation, 1);
    assert_eq!(authoritative(&app, actor), committed - shift);
    assert_eq!(visual(&app, actor), presentation - shift);
    let physics = world.resource::<PhysicsWorld2d>();
    let query = |point| {
        physics
            .overlap_circle(point, 0.05, Default::default())
            .unwrap()
    };
    assert_eq!(query(committed - shift), [actor]);
    assert_eq!(query(Vec2::NEG_X * 5.0), [exempt]);
    assert!(query(committed).is_empty());
    app.step_fixed(half_step * 2).unwrap();
    assert!(
        authoritative(&app, actor).abs_diff_eq(committed - shift + Vec2::new(0.02, 0.03), 1e-5)
    );
}
