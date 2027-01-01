use nara_animation::{AnimationPlugin, timeline::TimelinePlugin};
use nara_app::{SimClock, VirtualTime};
use nara_asset::AssetPlugin;
use nara_camera_rig::{CameraBrain, CameraTargetGroup, VirtualCamera};
use nara_ecs::{IntoScheduleConfigs, Query, Res};
use nara_scene::{
    Easing, FloatingOrigin3d, WorldOriginOffset3d,
    spatial::{GlobalTransform, InheritedVisibility, OriginExempt, SpatialSet, Visibility},
};

use super::{CoreStage, Duration, Transform, Vec2, Vec3, advance, app, center, image_camera};

#[test]
fn timeline_cut_resolves_after_same_frame_visibility_is_published() {
    use nara_app::RealTime;

    for clock in [SimClock::Virtual, SimClock::Fixed] {
        let mut app = app(false);
        app.add_plugins((AssetPlugin, AnimationPlugin, TimelinePlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let camera = world
            .spawn((image_camera(100.0), CameraBrain::default()))
            .id();
        let preferred = world
            .spawn(VirtualCamera {
                priority: 1,
                ..Default::default()
            })
            .id();
        let position = Vec2::new(24.0, -8.0);
        let cut = world
            .spawn((
                VirtualCamera::default(),
                Transform::from_translation(position.extend(0.0)),
                Visibility::Hidden,
            ))
            .id();
        crate::schedule_cut(world, cut, clock);
        app.add_systems(
            CoreStage::PostUpdate,
            (move |now: Res<RealTime>, mut visibility: Query<&mut Visibility>| {
                if now.frame > 1 {
                    *visibility.get_mut(cut).unwrap() = Visibility::Visible;
                }
            })
            .in_set(SpatialSet::PosePostProcess),
        )
        .unwrap();

        advance(&mut app, 0);
        let active = |app: &nara_app::App| app.world().get::<CameraBrain>(camera).unwrap().active();
        assert_eq!(active(&app), Some(preferred));
        assert!(!app.world().get::<InheritedVisibility>(cut).unwrap().get());
        advance(&mut app, 20);
        assert!(app.world().get::<InheritedVisibility>(cut).unwrap().get());
        assert_eq!(active(&app), Some(cut), "{clock:?}");
        assert_eq!(center(&app, camera), position);
    }
}

#[test]
fn paused_tracking_keeps_the_origin_of_group_centers_and_retired_targets() {
    for group in [false, true] {
        let mut app = app(false);
        let world = app.world_mut().unwrap();
        let first = world
            .spawn((OriginExempt, Transform::from_xy(4100.0, 0.0)))
            .id();
        let camera = world
            .spawn((
                image_camera(100.0),
                Transform::from_xy(4096.0, 0.0),
                super::CameraFollow::default().with_smooth_time(0.1),
            ))
            .id();
        if group {
            let second = world
                .spawn((OriginExempt, Transform::from_xy(4120.0, 0.0)))
                .id();
            world
                .entity_mut(camera)
                .insert(CameraTargetGroup(vec![first, second]));
        } else {
            world
                .entity_mut(camera)
                .insert(super::CameraFollowTarget(first));
        }
        advance(&mut app, 100);
        let before = center(&app, camera);
        assert!(before.x > 4096.0);
        let world = app.world_mut().unwrap();
        if !group {
            world.despawn(first);
        }
        world.spawn((FloatingOrigin3d, Transform::from_xy(4096.0, 0.0)));
        app.step_fixed(Duration::from_millis(20)).unwrap();
        assert_eq!(app.world().resource::<WorldOriginOffset3d>().generation, 1);
        assert_eq!(
            app.world()
                .get::<GlobalTransform>(camera)
                .unwrap()
                .translation(),
            Vec3::ZERO
        );
        app.update_display_boundary(true).unwrap();
        assert_eq!(center(&app, camera), before, "group={group}");
    }
}

#[test]
fn mixed_framing_refits_retained_extrema_and_rebases_a_frozen_blend_start() {
    let mut app = app(false);
    let world = app.world_mut().unwrap();
    let left = world
        .spawn((OriginExempt, Transform::from_xy(4100.0, 0.0)))
        .id();
    let middle = world
        .spawn((OriginExempt, Transform::from_xy(4110.0, 0.0)))
        .id();
    let right = world.spawn(Transform::from_xy(4120.0, 0.0)).id();
    let output = world
        .spawn((
            image_camera(100.0),
            Transform::from_xy(4096.0, 0.0),
            super::CameraFollow::default().with_smooth_time(0.1),
            CameraTargetGroup(vec![left, middle, right]),
            CameraBrain::default().with_default_blend(1.0, Easing::Linear),
        ))
        .id();
    advance(&mut app, 100);
    let before = center(&app, output);
    let anchor = app
        .world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xy(4096.0, 0.0)))
        .id();
    app.step_fixed(Duration::from_millis(20)).unwrap();
    app.update_display_boundary(true).unwrap();
    let rebased = before - Vec2::X * 2043.0;
    assert!(center(&app, output).abs_diff_eq(rebased, 0.001));

    app.world_mut().unwrap().spawn((
        OriginExempt,
        VirtualCamera::default(),
        Transform::from_xy(4200.0, 0.0),
    ));
    app.update_display_boundary(true).unwrap();
    let from = |app: &nara_app::App| {
        let blend = app
            .world()
            .get::<CameraBrain>(output)
            .unwrap()
            .transition()
            .unwrap();
        assert_eq!(blend.elapsed, 0.0);
        blend.from.pose.flat().unwrap().translation
    };
    assert!(from(&app).abs_diff_eq(rebased, 0.001));
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(anchor)
        .unwrap()
        .translation
        .x = 4096.0;
    app.step_fixed(Duration::from_millis(20)).unwrap();
    assert_eq!(app.world().resource::<WorldOriginOffset3d>().generation, 2);
    assert!(from(&app).abs_diff_eq(rebased - Vec2::X * 2048.0, 0.001));
}

#[test]
fn unmappable_high_priority_shot_falls_through_to_a_valid_camera() {
    let mut app = app(false);
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn((image_camera(100.0), CameraBrain::default()))
        .id();
    let valid = world
        .spawn((VirtualCamera::default(), Transform::from_xy(12.0, 3.0)))
        .id();
    let preferred = world
        .spawn((
            VirtualCamera {
                priority: 1,
                transition: nara_camera_rig::CameraTransition::Cut,
                ..Default::default()
            },
            Transform::from_xy(20.0, 0.0).with_scale(Vec3::new(1e20, 1e20, 1.0)),
        ))
        .id();

    advance(&mut app, 0);
    let active = |app: &nara_app::App| app.world().get::<CameraBrain>(camera).unwrap().active();
    assert_eq!(active(&app), Some(valid));
    assert_eq!(center(&app, camera), Vec2::new(12.0, 3.0));

    let world = app.world_mut().unwrap();
    world
        .entity_mut(preferred)
        .insert(Transform::from_xy(20.0, 0.0));
    let mut candidate = world.get_mut::<VirtualCamera>(preferred).unwrap();
    candidate.zoom = Some(f32::MIN_POSITIVE);
    candidate.height = Some(100.0);
    advance(&mut app, 0);
    assert_eq!(active(&app), Some(valid));

    app.world_mut()
        .unwrap()
        .get_mut::<VirtualCamera>(preferred)
        .unwrap()
        .zoom = None;
    advance(&mut app, 0);
    assert_eq!(active(&app), Some(preferred));
    assert_eq!(center(&app, camera), Vec2::X * 20.0);
}

#[test]
fn blend_starts_at_the_rebased_fallback_in_the_follow_targets_origin_domain() {
    let mut app = app(false);
    let world = app.world_mut().unwrap();
    let target = world
        .spawn((OriginExempt, Transform::from_xy(4096.0, 0.0)))
        .id();
    let camera = world
        .spawn((
            image_camera(100.0),
            super::CameraFollowTarget(target),
            CameraBrain::default().with_default_blend(1.0, Easing::Linear),
        ))
        .id();
    advance(&mut app, 0);
    assert_eq!(center(&app, camera), Vec2::X * 4096.0);

    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xy(4096.0, 0.0)));
    app.step_fixed(Duration::from_millis(20)).unwrap();
    let shot = app
        .world_mut()
        .unwrap()
        .spawn((
            VirtualCamera::default(),
            OriginExempt,
            Transform::from_xy(4128.0, 0.0),
        ))
        .id();
    app.update_display_boundary(true).unwrap();

    let brain = app.world().get::<CameraBrain>(camera).unwrap();
    assert_eq!(brain.active(), Some(shot));
    let blend = brain.transition().unwrap();
    assert_eq!(blend.elapsed, 0.0);
    assert_eq!(
        blend.from.pose.flat().unwrap().translation,
        Vec2::X * 4096.0
    );
    assert_eq!(center(&app, camera), Vec2::X * 4096.0);
    advance(&mut app, 125);
    assert_eq!(center(&app, camera), Vec2::X * 4100.0);
}

#[test]
fn paused_lookahead_samples_exact_step_motion_without_advancing_display_time() {
    let mut app = app(false);
    let world = app.world_mut().unwrap();
    let target = world
        .spawn((OriginExempt, Transform::from_xy(4098.0, 0.0)))
        .id();
    let camera = world
        .spawn((
            image_camera(100.0),
            super::CameraFollowTarget(target),
            super::CameraFollow::default().with_look_ahead(Vec2::X * 0.2),
        ))
        .id();
    advance(&mut app, 0);
    let move_target = |app: &mut nara_app::App, position_x| {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(target)
            .unwrap()
            .translation
            .x = position_x;
    };
    move_target(&mut app, 4100.0);
    advance(&mut app, 20);
    assert_eq!(center(&app, camera), Vec2::X * 4120.0);
    move_target(&mut app, 4102.0);
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xy(4096.0, 0.0)));
    app.step_fixed(Duration::from_millis(20)).unwrap();
    let elapsed = app.world().resource::<VirtualTime>().elapsed;
    for _ in 0..2 {
        app.update_display_boundary(true).unwrap();
        let time = app.world().resource::<VirtualTime>();
        assert_eq!(time.delta, Duration::ZERO);
        assert_eq!(time.elapsed, elapsed);
        assert_eq!(center(&app, camera), Vec2::X * 4122.0);
    }
}

#[test]
fn exempt_camera_preserves_damped_tracking_across_origin_shift() {
    let mut app = app(false);
    let w = app.world_mut().unwrap();
    let target = w.spawn((OriginExempt, Transform::from_xy(20., 0.))).id();
    let eye = w
        .spawn((
            OriginExempt,
            image_camera(100.),
            Transform::from_xy(10., 0.),
            super::CameraFollowTarget(target),
            super::CameraFollow::default().with_smooth_time(0.2),
        ))
        .id();
    advance(&mut app, 100);
    let before = center(&app, eye);
    assert!(before.x > 10. && before.x < 20.);
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xy(4096., 0.)));
    app.step_fixed(Duration::from_millis(20)).unwrap();
    app.update_display_boundary(true).unwrap();
    assert_eq!(center(&app, eye), before);
}
