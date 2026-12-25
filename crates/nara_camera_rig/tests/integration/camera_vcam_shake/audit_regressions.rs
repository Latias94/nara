use nara_app::{FixedMessage, VirtualTime};
use nara_camera_rig::{CameraFollowTarget, CameraLens, LensTrack, OrbitCamera3d, SpringArm3d};
use nara_render_data_3d::DepthOfFieldSettings;
use nara_scene::spatial::OriginExempt;

use super::{
    AnimationPlugin, Camera, CameraBrain, CameraCutMarker, ChildOf, Duration, Easing,
    FloatingOrigin3d, GlobalTransform, TimelineAsset, TimelinePlugin, TimelineTarget, Transform,
    Vec3, VirtualCamera, WorldOriginOffset3d, add_asset, advance, app, brain, camera, mapping,
    presentation,
};

#[cfg(feature = "physics-3d")]
#[test]
fn spring_arm_eye_collision_and_directed_branch_refresh_inside_the_origin_barrier() {
    use super::{CoreStage, FixedUpdateSet, IntoScheduleConfigs, Query, Res, SpatialSet};
    use nara_camera_rig::{CameraPresentationPoses, SpringArmSweep3d};
    use nara_physics3d::{Collider3d, Physics3dPlugin};

    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let pivot = Vec3::X * 4096.0;
    let rest = Vec3::Z * 8.0;
    let world = app.world_mut().unwrap();
    let target = world
        .spawn((OriginExempt, Transform::from_translation(pivot)))
        .id();
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::splat(0.5),
        },
        Transform::from_translation(pivot + Vec3::Z * 3.0),
    ));
    let orbit = world
        .spawn((
            camera(),
            OrbitCamera3d::default(),
            CameraFollowTarget(target),
            CameraBrain::new(7),
        ))
        .id();
    let camera = world
        .spawn((
            camera(),
            CameraFollowTarget(target),
            SpringArm3d {
                collision: Some(SpringArmSweep3d::default()),
                extension_damping: 0.0,
                ..SpringArm3d::new(rest)
            },
            CameraBrain::default(),
        ))
        .id();
    let local = Vec3::Y * 2.0;
    let virtual_shot = world
        .spawn((
            VirtualCamera::pbr_3d(),
            Transform::from_translation(local),
            ChildOf(camera),
        ))
        .id();
    let child = world
        .spawn((Transform::from_xyz(0.0, 1.0, 0.0), ChildOf(camera)))
        .id();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |origin: Res<WorldOriginOffset3d>,
               poses: Query<(&Transform, &GlobalTransform)>,
               brains: Query<&CameraBrain>,
               presented: Res<CameraPresentationPoses>| {
            if origin.generation == 1 {
                let (eye, global) = poses.get(camera).unwrap();
                assert_eq!(eye.translation, pivot + rest);
                assert_eq!(global.translation(), eye.translation);
                assert_eq!(
                    poses.get(virtual_shot).unwrap().1.translation(),
                    pivot + rest + local
                );
                assert_eq!(
                    Vec3::from(presented.get(camera).unwrap().translation),
                    pivot + rest + local
                );
                assert_eq!(
                    Vec3::from(presented.get(child).unwrap().translation),
                    pivot + rest + local + Vec3::Y
                );
                let (eye, global) = poses.get(orbit).unwrap();
                assert_eq!(
                    eye.translation,
                    pivot + Vec3::Z * OrbitCamera3d::default().distance
                );
                assert_eq!(global.translation(), eye.translation);
                let fallback = brains.get(orbit).unwrap().current_shot().unwrap();
                assert_eq!(
                    Vec3::from(fallback.pose.pbr().unwrap().translation),
                    eye.translation
                );
            }
        })
        .in_set(FixedUpdateSet::Finalize)
        .after(SpatialSet::PostRebaseRefresh),
    )
    .unwrap();

    app.step_fixed(Duration::from_millis(20)).unwrap();
    let obstructed = app.world().get::<Transform>(camera).unwrap().translation;
    assert_eq!(obstructed.x, pivot.x);
    assert!((1.0..3.0).contains(&obstructed.z), "{obstructed:?}");
    assert_eq!(brain(&app, camera).active(), Some(virtual_shot));
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_translation(pivot)));
    app.step_fixed(Duration::from_millis(20)).unwrap();
    assert_eq!(app.world().resource::<WorldOriginOffset3d>().generation, 1);
    assert_eq!(
        presentation(&app, camera).unwrap().translation,
        (pivot + rest + local).into()
    );
}

#[test]
fn first_paused_display_tracks_a_late_parent_transform() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_xyz(3.0, 0.0, 0.0)).id();
    let target = world
        .spawn((ChildOf(parent), Transform::from_xyz(2.0, 0.0, 0.0)))
        .id();
    let rest = Vec3::Z * 6.0;
    let camera = world
        .spawn((
            camera(),
            SpringArm3d::new(rest).with_follow_damping(0.0),
            CameraFollowTarget(target),
        ))
        .id();
    advance(&mut app, 20);
    assert_eq!(
        mapping(&app, camera).camera_world_position(),
        Some(Vec3::X * 5.0 + rest)
    );
    let elapsed = app.world().resource::<VirtualTime>().elapsed;
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(parent)
        .unwrap()
        .translation
        .x = 10.0;

    app.update_display_boundary(true).unwrap();

    assert_eq!(app.world().resource::<VirtualTime>().elapsed, elapsed);
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(target)
            .unwrap()
            .translation(),
        Vec3::X * 12.0
    );
    assert_eq!(
        mapping(&app, camera).camera_world_position(),
        Some(Vec3::X * 12.0 + rest)
    );
}

#[test]
fn fixed_timeline_cut_presents_the_start_before_advancing_a_short_blend() {
    use nara_animation::timeline::TimelineCameraCutEvent;
    use nara_app::SimClock;

    let mut app = app();
    app.add_plugins((AnimationPlugin, TimelinePlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let camera = world.spawn((camera(), CameraBrain::default())).id();
    let start = world
        .spawn(VirtualCamera {
            priority: 1,
            ..VirtualCamera::pbr_3d()
        })
        .id();
    let end = world
        .spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(20.0, 0.0, 0.0)))
        .id();
    let timeline = add_asset(world, TimelineAsset::new(1.0, Vec::new()).unwrap()).unwrap();
    advance(&mut app, 0);
    assert_eq!(brain(&app, camera).active(), Some(start));
    app.world_mut()
        .unwrap()
        .write_message(FixedMessage(TimelineCameraCutEvent {
            entity: end,
            timeline,
            camera: Some(end),
            marker: CameraCutMarker {
                time_secs: 0.0,
                camera: TimelineTarget::SelfEntity,
                blend_secs: 0.01,
            },
            clock: SimClock::Fixed,
        }));

    advance(&mut app, 20);

    assert_eq!(brain(&app, camera).active(), Some(end));
    assert_eq!(brain(&app, camera).transition().unwrap().elapsed, 0.0);
    assert_eq!(
        mapping(&app, camera).camera_world_position(),
        Some(Vec3::ZERO)
    );
    advance(&mut app, 5);
    assert!((brain(&app, camera).blend_progress() - 0.5).abs() < 1e-6);
    let eye = mapping(&app, camera).camera_world_position().unwrap();
    assert!(eye.abs_diff_eq(Vec3::X * 10.0, 1e-5));
    advance(&mut app, 6);
    assert!(brain(&app, camera).transition().is_none());
    assert_eq!(
        mapping(&app, camera).camera_world_position(),
        Some(Vec3::X * 20.0)
    );
}

#[test]
fn virtual_camera_autofocus_reads_presented_children_and_freezes_the_start_lens() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn((
            camera(),
            CameraBrain::default().with_default_blend(0.5, Easing::Linear),
            DepthOfFieldSettings::default(),
        ))
        .id();
    let target = world
        .spawn((Transform::from_xyz(0.0, 0.0, -3.0), ChildOf(camera)))
        .id();
    let pose = Transform::from_xyz(0.0, 0.0, 100.0);
    let source_lens = CameraLens {
        focus_distance: 50.0,
        ..Default::default()
    };
    world.spawn((
        VirtualCamera::pbr_3d(),
        pose,
        source_lens,
        LensTrack {
            focus_target: Some(target),
        },
    ));

    advance(&mut app, 0);

    let dof = |app: &nara_app::App| {
        app.world()
            .get::<DepthOfFieldSettings>(camera)
            .unwrap()
            .focus_distance
    };
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(target)
            .unwrap()
            .translation()
            .z,
        -3.0
    );
    assert_eq!(presentation(&app, target).unwrap().translation.z, 97.0);
    assert_eq!(
        brain(&app, camera)
            .current_shot()
            .unwrap()
            .lens
            .unwrap()
            .focus_distance,
        3.0
    );
    assert_eq!(dof(&app), 3.0);

    app.world_mut().unwrap().spawn((
        VirtualCamera {
            priority: 1,
            ..VirtualCamera::pbr_3d()
        },
        pose,
        source_lens,
        LensTrack {
            focus_target: Some(target),
        },
    ));
    advance(&mut app, 0);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(target)
        .unwrap()
        .translation
        .z = -12.0;
    advance(&mut app, 250);

    let blend = brain(&app, camera).transition().unwrap();
    assert_eq!(blend.from.lens.unwrap().focus_distance, 3.0);
    assert!((dof(&app) - 6.0).abs() < 1e-5);
    advance(&mut app, 250);
    assert_eq!(dof(&app), 12.0);
}

#[test]
fn autofocus_resolves_the_lens_entity_and_target_in_the_same_presented_snapshot() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let director = world.spawn((camera(), CameraBrain::new(1))).id();
    world.spawn((
        VirtualCamera {
            channel: 1,
            ..VirtualCamera::pbr_3d()
        },
        Transform::from_xyz(0.0, 0.0, 100.0),
    ));
    let target = world
        .spawn((ChildOf(director), Transform::from_xyz(0.0, 0.0, -3.0)))
        .id();
    let lens = world
        .spawn((
            VirtualCamera {
                channel: 2,
                ..VirtualCamera::pbr_3d()
            },
            ChildOf(director),
            Transform::from_xyz(0.0, 0.0, -1.0),
            LensTrack {
                focus_target: Some(target),
            },
        ))
        .id();
    let receiver = world
        .spawn((
            camera(),
            CameraBrain::new(2),
            DepthOfFieldSettings::default(),
        ))
        .id();
    advance(&mut app, 0);
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(lens)
            .unwrap()
            .translation()
            .z,
        -1.0
    );
    assert_eq!(presentation(&app, lens).unwrap().translation.z, 99.0);
    assert_eq!(presentation(&app, target).unwrap().translation.z, 97.0);
    assert_eq!(
        app.world()
            .get::<DepthOfFieldSettings>(receiver)
            .unwrap()
            .focus_distance,
        2.0
    );
}

#[test]
fn targetless_orbit_focus_rebases_even_when_its_disabled_eye_cannot_round_the_shift() {
    let mut app = app();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            camera(),
            OrbitCamera3d {
                pan_damping: 8.0,
                ..Default::default()
            },
        ))
        .id();
    advance(&mut app, 0);
    let extreme = 2.0_f32.powi(38);
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(camera).unwrap().enabled = false;
    world.get_mut::<Transform>(camera).unwrap().translation.x = extreme;
    world.spawn((FloatingOrigin3d, Transform::from_xyz(4096.0, 0.0, 0.0)));
    app.step_fixed(Duration::from_millis(20)).unwrap();
    assert_eq!(
        app.world().resource::<WorldOriginOffset3d>().last_delta,
        Vec3::X * 4096.0
    );
    assert_eq!(
        app.world().get::<Transform>(camera).unwrap().translation.x,
        extreme
    );
    assert_eq!(
        app.world().get::<OrbitCamera3d>(camera).unwrap().focus,
        Vec3::NEG_X * 4096.0
    );

    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(camera)
        .unwrap()
        .enabled = true;
    app.update_display_boundary(true).unwrap();
    assert_eq!(
        mapping(&app, camera).camera_world_position(),
        Some(Vec3::new(-4096.0, 0.0, 6.0))
    );
}

#[test]
fn fallback_blend_origin_tracks_a_solved_exempt_follow_target_during_rebase() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let target = world
        .spawn((OriginExempt, Transform::from_xyz(4096.0, 0.0, 0.0)))
        .id();
    let camera = world
        .spawn((
            camera(),
            SpringArm3d::new(Vec3::Z * 6.0),
            CameraFollowTarget(target),
            CameraBrain::default().with_default_blend(1.0, Easing::Linear),
        ))
        .id();
    advance(&mut app, 0);
    let expected = Vec3::new(4096.0, 0.0, 6.0);
    assert_eq!(
        mapping(&app, camera).camera_world_position(),
        Some(expected)
    );
    app.world_mut().unwrap().spawn((
        VirtualCamera::pbr_3d(),
        OriginExempt,
        Transform::from_xyz(4128.0, 0.0, 6.0),
    ));
    advance(&mut app, 0);
    assert_eq!(
        Vec3::from(
            brain(&app, camera)
                .transition()
                .unwrap()
                .from
                .pose
                .pbr()
                .unwrap()
                .translation
        ),
        expected
    );
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xyz(4096.0, 0.0, 0.0)));
    app.step_fixed(Duration::from_millis(20)).unwrap();
    let blend = brain(&app, camera).transition().unwrap();
    assert_eq!(blend.elapsed, 0.0);
    assert_eq!(
        Vec3::from(blend.from.pose.pbr().unwrap().translation),
        expected
    );
    app.update_display_boundary(true).unwrap();
    assert_eq!(
        mapping(&app, camera).camera_world_position(),
        Some(expected)
    );
}
