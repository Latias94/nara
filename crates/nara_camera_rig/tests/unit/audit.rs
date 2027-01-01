use super::*;
#[cfg(feature = "3d")]
use nara_render_data_3d::DepthOfFieldSettings;
use nara_scene::spatial::{AudioListener3d, AudioListenerPoses3d};

fn listener_position(world: &World, e: Entity) -> Vec3 {
    world
        .resource::<AudioListenerPoses3d>()
        .resolve(e, world.get::<GlobalTransform>(e).unwrap())
        .translation()
}

#[test]
fn a_confined_child_clamps_the_inherited_pose_before_its_socket_and_listener() {
    use nara_scene::spatial::SpatialAffineOverride;
    let mut app = app();
    let w = app.world_mut().unwrap();
    let parent = w.spawn((Camera::pbr_3d(), CameraBrain::default())).id();
    w.spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(20., 0., 0.)));
    let child = w
        .spawn((
            ChildOf(parent),
            Camera::pbr_3d(),
            CameraConfiner::default(),
            AudioListener3d,
        ))
        .id();
    let socket = w
        .spawn((
            ChildOf(child),
            SpatialAffineOverride(Affine3A::from_translation(Vec3::X * 3.).as_daffine3()),
            Transform::IDENTITY,
        ))
        .id();
    let listener = w
        .spawn((
            ChildOf(socket),
            AudioListener3d,
            Transform::from_xyz(0., 2., 0.),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world();
    assert_eq!(listener_position(w, child), Vec3::X);
    assert_eq!(listener_position(w, listener), Vec3::new(4., 2., 0.));
    assert_eq!(
        w.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::ZERO
    );
}

#[test]
fn exact_rebase_rechecks_exempt_shot_against_shifted_bounds_without_a_controller() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let eye = w
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default(),
            CameraConfiner::default(),
            AudioListener3d,
        ))
        .id();
    w.spawn((VirtualCamera::pbr_3d(), OriginExempt));
    w.spawn((FloatingOrigin3d, Transform::from_xyz(4096., 0., 0.)));
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let w = app.world();
    assert_eq!(listener_position(w, eye), -Vec3::X * 4095.);
    assert_eq!(
        w.get::<CameraBrain>(eye)
            .unwrap()
            .current_shot()
            .unwrap()
            .pose
            .pbr()
            .unwrap()
            .translation
            .x,
        -4095.
    );
}

#[test]
fn directed_arm_recovers_once_per_exact_step_and_display_resamples_are_free() {
    // A narrow X wall restricts only the director ray. The physical +Z arm remains at rest.
    let mut app = app();
    let w = app.world_mut().unwrap();
    let pivot = w.spawn(Transform::IDENTITY).id();
    let eye = w
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default(),
            CameraFollowTarget(pivot),
            SpringArm3d::default(),
            CameraConfiner::new(Vec2::splat(-10.), Vec2::new(2., 10.)),
            AudioListener3d,
        ))
        .id();
    w.spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(6., 0., 0.)));
    let step = Duration::from_secs_f64(1. / 60.);
    app.step_fixed(step).unwrap();
    assert_eq!(listener_position(app.world(), eye), Vec3::X * 2.);
    assert_eq!(
        app.world().get::<Transform>(eye).unwrap().translation,
        Vec3::Z * 6.
    );
    app.world_mut()
        .unwrap()
        .entity_mut(eye)
        .remove::<CameraConfiner>();
    app.step_fixed(step).unwrap();
    let expected = 2. + 4. * -(-6_f32 / 60.).exp_m1();
    assert!((listener_position(app.world(), eye).x - expected).abs() < 1e-5);
    app.update_display_boundary(true).unwrap();
    assert!((listener_position(app.world(), eye).x - expected).abs() < 1e-5);
    app.step_fixed(step).unwrap();
    let expected = 2. + 4. * -(-12_f32 / 60.).exp_m1();
    assert!((listener_position(app.world(), eye).x - expected).abs() < 1e-5);
}

#[cfg(feature = "3d")]
#[test]
fn post_confiner_focus_uses_the_published_target_and_freezes_the_start_lens() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let target = w.spawn(Transform::from_xyz(0., 0., 5.)).id();
    let eye = w
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default(),
            CameraConfiner::default(),
            DepthOfFieldSettings::default(),
        ))
        .id();
    w.spawn((
        VirtualCamera::pbr_3d(),
        Transform::from_xyz(0., 0., 10.),
        LensTrack {
            focus_target: Some(target),
        },
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world_mut().unwrap();
    assert_eq!(
        w.get::<DepthOfFieldSettings>(eye).unwrap().focus_distance,
        12.
    );
    w.get_mut::<Transform>(target).unwrap().translation.z = -2.;
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world_mut().unwrap();
    assert_eq!(
        w.resource::<ResolvedCameraLenses>()
            .get(eye)
            .unwrap()
            .focus_distance,
        3.
    );
    w.spawn((
        VirtualCamera {
            priority: 1,
            ..VirtualCamera::pbr_3d()
        },
        CameraLens::default(),
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .get::<CameraBrain>(eye)
            .unwrap()
            .transition()
            .unwrap()
            .from
            .lens
            .unwrap()
            .focus_distance,
        3.
    );
}

#[cfg(feature = "3d")]
#[test]
fn snapshot_covers_directed_and_physical_lenses_with_or_without_dof() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let physical = w
        .spawn((
            Camera::pbr_3d(),
            CameraLens {
                focus_distance: 7.,
                ..Default::default()
            },
        ))
        .id();
    let directed = w
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default(),
            DepthOfFieldSettings::default(),
        ))
        .id();
    let virtual_eye = w.spawn((Camera::pbr_3d(), CameraBrain::default())).id();
    w.spawn((
        VirtualCamera::pbr_3d(),
        CameraLens {
            focus_distance: 21.,
            ..Default::default()
        },
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world_mut().unwrap();
    let values: std::collections::HashMap<_, _> =
        w.resource::<ResolvedCameraLenses>().iter_dof().collect();
    assert_eq!(values.len(), 3);
    assert_eq!(values[&physical].focus_distance, 7.);
    assert_eq!(values[&directed].focus_distance, 21.);
    assert_eq!(values[&virtual_eye].focus_distance, 21.);
    assert!(w.get::<DepthOfFieldSettings>(physical).is_none());
    w.entity_mut(physical).remove::<CameraLens>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<ResolvedCameraLenses>()
            .get(physical)
            .is_none()
    );
}

#[test]
fn projection_baseline_expires_on_flat_switch_and_camera_replacement() {
    let perspective = |fov_y| CameraProjection::Perspective {
        fov_y,
        near: 0.1,
        far: None,
    };
    for replace in [false, true] {
        let mut app = app();
        let w = app.world_mut().unwrap();
        let eye = w
            .spawn((
                Camera {
                    projection: perspective(0.9),
                    ..Camera::pbr_3d()
                },
                CameraLens::default(),
            ))
            .id();
        app.update_with_delta(Duration::ZERO).unwrap();
        let w = app.world_mut().unwrap();
        assert_ne!(w.get::<Camera>(eye).unwrap().projection, perspective(0.9));
        let mut row = w.entity_mut(eye);
        row.remove::<CameraLens>();
        if replace {
            row.remove::<Camera>();
        } else {
            row.insert(Camera::flat_2d());
            // Invoke optics directly so the test also works in PBR-only apps.
            crate::optics::sync_lens_projection(w).unwrap();
        }
        w.entity_mut(eye).insert(Camera {
            projection: perspective(1.2),
            ..Camera::pbr_3d()
        });
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().get::<Camera>(eye).unwrap().projection,
            perspective(1.2)
        );
    }
}

#[test]
fn telephoto_distance_uses_the_physical_near_plane() {
    let (mut camera, mut rig) = TelephotoRig::preset();
    rig.distance = 0.05;
    assert!(rig.validate_schema().is_ok());
    camera.projection = CameraProjection::Perspective {
        fov_y: rig.fov_y,
        near: 0.01,
        far: None,
    };
    let mut app = app();
    let w = app.world_mut().unwrap();
    let target = w.spawn(Transform::IDENTITY).id();
    let eye = w.spawn((camera, rig, CameraFollowTarget(target))).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world();
    assert!(w.resource::<RigDiagnostics>().0.is_empty());
    assert!(
        (w.get::<Transform>(eye)
            .unwrap()
            .translation
            .distance(Vec3::Y)
            - 0.05)
            .abs()
            < 1e-6
    );
}

#[test]
fn telephoto_keeps_last_good_projection_and_pose_on_invalid_edits() {
    let (camera, rig) = TelephotoRig::preset();
    let mut app = app();
    let w = app.world_mut().unwrap();
    let target = w.spawn(Transform::IDENTITY).id();
    let eye = w.spawn((camera, rig, CameraFollowTarget(target))).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let original = *app.world().get::<Transform>(eye).unwrap();
    for bad in [
        CameraProjection::Perspective {
            fov_y: rig.fov_y,
            near: 25.,
            far: None,
        },
        Camera::flat_2d().projection,
        CameraProjection::Perspective {
            fov_y: rig.fov_y,
            near: 0.,
            far: None,
        },
    ] {
        app.world_mut()
            .unwrap()
            .get_mut::<Camera>(eye)
            .unwrap()
            .projection = bad;
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(target)
            .unwrap()
            .translation = Vec3::splat(50.);
        if matches!(bad, CameraProjection::Perspective { near: 0., .. }) {
            app.update_display_boundary(true).unwrap();
        } else {
            app.update_with_delta(Duration::from_millis(10)).unwrap();
        }
        let w = app.world();
        assert_eq!(w.get::<Camera>(eye).unwrap().projection, camera.projection);
        assert_eq!(*w.get::<Transform>(eye).unwrap(), original);
        assert!(
            w.resource::<RigDiagnostics>()
                .0
                .contains(&(eye, RigIssue::InvalidTelephoto))
        );
    }
}

#[cfg(not(any(feature = "2d", feature = "3d")))]
#[test]
fn flat_volume_uses_directed_xy_and_canonical_z() {
    use nara_render_frame::{CameraViewIdentity, view_values::MergedCameraViews};
    let mut app = app();
    let w = app.world_mut().unwrap();
    let parent = w.spawn((Camera::pbr_3d(), CameraBrain::default())).id();
    w.spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(20., 0., 100.)));
    let flat = w
        .spawn((
            Camera {
                viewport: nara_core::ViewportRect::new(0, 0, 128, 128),
                ..Camera::flat_2d()
            },
            ChildOf(parent),
        ))
        .id();
    let v = w
        .spawn((
            AtmosphereVolume::default(),
            Transform::from_xyz(20., 0., 0.),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world_mut().unwrap();
    let id = w
        .get::<CameraViewIdentity<Camera>>(flat)
        .unwrap()
        .id()
        .unwrap();
    let mut frame = w.resource_mut::<MergedCameraViews>();
    frame.cameras = vec![(id, flat)];
    frame.generation += 1;
    w.run_system_cached(crate::follow::prepare_flat).unwrap();
    w.run_system_cached(crate::volumes::publish_weights)
        .unwrap();
    let weights = w.resource::<ViewVolumeWeights>().get(id);
    assert_eq!(weights.len(), 1);
    assert_eq!(weights[0].entity, v);
    assert_eq!(weights[0].weight, 1.);
}

#[test]
fn a_targeted_cut_never_reports_an_unselected_ray_conflict() {
    use nara_animation::timeline::{CameraCutMarker, TimelineCameraCutEvent, TimelineTarget};
    use nara_ecs::Messages;
    let mut app = app();
    let w = app.world_mut().unwrap();
    let pivot = w.spawn(Transform::IDENTITY).id();
    let eye = w
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default(),
            CameraFollowTarget(pivot),
            SpringArm3d::default(),
            CameraConfiner::new(Vec2::new(-1., 4.), Vec2::new(1., 6.)),
        ))
        .id();
    let conflict = w
        .spawn((
            VirtualCamera {
                priority: 3,
                ..VirtualCamera::pbr_3d()
            },
            Transform::from_xyz(6., 0., 0.),
        ))
        .id();
    let valid = w
        .spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(0., 0., 6.)))
        .id();
    w.init_resource::<Messages<TimelineCameraCutEvent>>();
    for target in [valid, conflict] {
        app.world_mut()
            .unwrap()
            .resource_mut::<Messages<TimelineCameraCutEvent>>()
            .write(TimelineCameraCutEvent {
                entity: target,
                camera: Some(target),
                timeline: nara_asset::allocate_anonymous_handle().unwrap(),
                marker: CameraCutMarker {
                    time_secs: 0.,
                    camera: TimelineTarget::SelfEntity,
                    blend_secs: 0.,
                },
                clock: nara_app::SimClock::Virtual,
            });
        app.update_with_delta(Duration::ZERO).unwrap();
        let w = app.world();
        assert_eq!(w.get::<CameraBrain>(eye).unwrap().active(), Some(target));
        assert_eq!(
            w.resource::<RigDiagnostics>()
                .0
                .contains(&(eye, RigIssue::ConfinerCollisionConflict)),
            target == conflict
        );
    }
}

#[test]
fn a_zero_weight_blend_cannot_restore_an_out_of_bounds_origin_after_lens_refresh() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let eye = w
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default().with_default_blend(1., nara_scene::Easing::Step),
            CameraConfiner::default(),
            AudioListener3d,
        ))
        .id();
    w.spawn((VirtualCamera::pbr_3d(), OriginExempt, CameraLens::default()));
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world_mut().unwrap();
    w.spawn((
        VirtualCamera {
            priority: 1,
            ..VirtualCamera::pbr_3d()
        },
        Transform::from_xyz(1., 0., 0.),
    ));
    w.spawn((FloatingOrigin3d, Transform::from_xyz(4096., 0., 0.)));
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let w = app.world();
    let brain = w.get::<CameraBrain>(eye).unwrap();
    assert_eq!(brain.blend_progress(), 0.);
    assert_eq!(
        brain
            .transition()
            .unwrap()
            .from
            .pose
            .pbr()
            .unwrap()
            .translation
            .x,
        0.
    );
    assert_eq!(
        brain
            .current_shot()
            .unwrap()
            .pose
            .pbr()
            .unwrap()
            .translation
            .x,
        -4095.
    );
    assert_eq!(listener_position(w, eye), -Vec3::X * 4095.);
}

#[test]
fn large_physical_and_directed_arms_keep_their_independent_offsets() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let pivot = w.spawn(Transform::IDENTITY).id();
    let eye = w
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default(),
            CameraFollowTarget(pivot),
            SpringArm3d::new(Vec3::Z * 1e20),
            AudioListener3d,
        ))
        .id();
    w.spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(1e20, 0., 0.)));
    app.step_fixed(Duration::from_secs_f64(1. / 60.)).unwrap();
    assert_eq!(
        app.world().get::<Transform>(eye).unwrap().translation,
        Vec3::Z * 1e20
    );
    assert_eq!(listener_position(app.world(), eye), Vec3::X * 1e20);
}
