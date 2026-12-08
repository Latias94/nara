#![cfg(feature = "interaction")]

use std::{f32::consts::PI, time::Duration};

use nara_app::{App, RuntimeTimeSettings};
use nara_asset::{AssetPlugin, add_asset};
use nara_core::{Mat4, Quat, Vec2, Vec3};
use nara_ecs::Entity;
use nara_gameplay_3d::camera_rig::{
    CameraBrain3d, CameraRig3dPlugin, CameraShake3d, CameraShake3dState, VirtualCamera3d,
};
use nara_input::InputPlugin;
use nara_render_3d::{Camera3d, Projection3d, Render3dPlugin};
use nara_render_core::{
    ExtractedViews, RenderImage2d, RenderPlugin, RenderTarget, ViewMapping3d, ViewportRect,
};
use nara_scene::{
    Name,
    animation::{AnimationPlugin, Easing},
    spatial::{ChildOf, GlobalTransform3d, Spatial3dPlugin, Transform3d, Visibility},
    timeline::{
        CameraCutMarker, TimelineAsset, TimelineBindings, TimelinePlayer, TimelinePlugin,
        TimelineTarget, TimelineTrack,
    },
};

const VIEWPORT: ViewportRect = ViewportRect {
    physical_x: 0,
    physical_y: 0,
    physical_width: 100,
    physical_height: 100,
};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        InputPlugin,
        Spatial3dPlugin,
        RenderPlugin::default(),
        Render3dPlugin,
        CameraRig3dPlugin,
    ))
    .unwrap();
    app
}

fn advance(app: &mut App, millis: u64) {
    app.update_with_delta(Duration::from_millis(millis))
        .unwrap();
}

fn camera() -> Camera3d {
    Camera3d {
        viewport: Some(VIEWPORT),
        ..Camera3d::default().with_target(RenderTarget::Image(
            RenderImage2d::allocate_handle().unwrap(),
        ))
    }
}

fn mapping(app: &App, entity: Entity) -> ViewMapping3d {
    app.world()
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .find(|view| view.camera_entity == entity)
        .unwrap()
        .mapping_3d()
        .unwrap()
}

fn brain(app: &App, entity: Entity) -> &CameraBrain3d {
    app.world().get::<CameraBrain3d>(entity).unwrap()
}

fn perspective(fov_y: f32, near: f32, far: f32) -> Projection3d {
    Projection3d::Perspective {
        fov_y,
        near,
        far: Some(far),
    }
}

fn orthographic(viewport_height: f32, near: f32, far: f32) -> Projection3d {
    Projection3d::Orthographic {
        viewport_height,
        near,
        far,
    }
}

fn spawn_shot(
    app: &mut App,
    priority: i32,
    position: f32,
    yaw: f32,
    projection: Projection3d,
) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((
            VirtualCamera3d {
                priority,
                projection: Some(projection),
                ..Default::default()
            },
            Transform3d::from_translation(Vec3::X * position)
                .with_rotation(Quat::from_rotation_y(yaw)),
        ))
        .id()
}

fn assert_mapping(actual: ViewMapping3d, pose: Mat4, projection: Projection3d) {
    let expected = projection.view_mapping(pose, VIEWPORT).unwrap();
    assert!(
        actual
            .world_to_clip_matrix()
            .abs_diff_eq(expected.world_to_clip_matrix(), 2e-5)
    );
}

#[test]
fn priority_respects_channel_enable_inherited_visibility_and_entity_id() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let primary = world.spawn((camera(), CameraBrain3d::default())).id();
    let second = world.spawn((camera(), CameraBrain3d::new(1))).id();
    let tied = [1.0, 2.0].map(|x| {
        world
            .spawn((
                VirtualCamera3d {
                    priority: 5,
                    ..Default::default()
                },
                Transform3d::from_translation(Vec3::X * x),
            ))
            .id()
    });
    let hidden = world
        .spawn((Transform3d::IDENTITY, Visibility::Hidden))
        .id();
    world.spawn((
        VirtualCamera3d {
            priority: i32::MAX,
            ..Default::default()
        },
        ChildOf(hidden),
    ));
    world.spawn(VirtualCamera3d {
        priority: i32::MAX,
        enabled: false,
        ..Default::default()
    });
    let other = world
        .spawn(VirtualCamera3d {
            priority: 9,
            channel: 1,
            ..Default::default()
        })
        .id();

    advance(&mut app, 0);
    let winner = tied
        .into_iter()
        .min_by_key(|entity| entity.to_bits())
        .unwrap();
    assert_eq!(brain(&app, primary).active(), Some(winner));
    assert_eq!(brain(&app, second).active(), Some(other));
    assert_eq!(
        mapping(&app, primary).camera_world_position().unwrap(),
        app.world().get::<Transform3d>(winner).unwrap().translation
    );
    assert_eq!(app.world().resource::<ExtractedViews>().as_slice().len(), 2);
}

#[test]
fn blend_retargets_from_displayed_pose_and_keeps_valid_reverse_z_lenses() {
    let mut app = app();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            camera(),
            CameraBrain3d::default().with_default_blend(0.5, Easing::Linear),
        ))
        .id();
    let start = spawn_shot(
        &mut app,
        0,
        0.0,
        170_f32.to_radians(),
        perspective(0.8, 0.25, 20.0),
    );
    advance(&mut app, 0);
    let original = mapping(&app, camera);
    let target = spawn_shot(
        &mut app,
        1,
        8.0,
        -170_f32.to_radians(),
        perspective(1.2, 0.75, 80.0),
    );
    app.world_mut().unwrap().entity_mut(start).despawn();
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).active(), Some(target));
    assert_eq!(brain(&app, camera).blend_progress(), 0.0);
    assert_eq!(mapping(&app, camera), original);

    advance(&mut app, 250);
    let halfway = mapping(&app, camera);
    assert_eq!(brain(&app, camera).blend_progress(), 0.5);
    assert_mapping(
        halfway,
        Mat4::from_rotation_translation(Quat::from_rotation_y(PI), Vec3::X * 4.0),
        perspective(1.0, 0.5, 50.0),
    );
    let ortho = orthographic(6.0, 0.25, 100.0);
    let next = spawn_shot(&mut app, 2, 20.0, PI, ortho);
    app.world_mut()
        .unwrap()
        .get_mut::<VirtualCamera3d>(target)
        .unwrap()
        .enabled = false;
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).active(), Some(next));
    assert_eq!(mapping(&app, camera), halfway);
    advance(&mut app, 250);
    assert_mapping(
        mapping(&app, camera),
        Mat4::from_rotation_translation(Quat::from_rotation_y(PI), Vec3::X * 12.0),
        perspective(1.0, 0.5, 50.0),
    );
    advance(&mut app, 250);
    assert_eq!(brain(&app, camera).blend_progress(), 1.0);
    assert_mapping(
        mapping(&app, camera),
        Mat4::from_rotation_translation(Quat::from_rotation_y(PI), Vec3::X * 20.0),
        ortho,
    );

    let last = spawn_shot(&mut app, 3, 22.0, PI, orthographic(10.0, 0.75, 200.0));
    advance(&mut app, 0);
    advance(&mut app, 250);
    assert_mapping(
        mapping(&app, camera),
        Mat4::from_rotation_translation(Quat::from_rotation_y(PI), Vec3::X * 21.0),
        orthographic(8.0, 0.5, 150.0),
    );
    let displayed = mapping(&app, camera);
    for shot in [next, last] {
        app.world_mut().unwrap().entity_mut(shot).despawn();
    }
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).active(), None);
    assert_eq!(mapping(&app, camera), displayed);
    advance(&mut app, 250);
    advance(&mut app, 250);
    assert_mapping(
        mapping(&app, camera),
        Mat4::IDENTITY,
        Projection3d::default(),
    );
    assert_eq!(
        app.world().get::<Transform3d>(camera),
        Some(&Transform3d::IDENTITY)
    );
    assert_eq!(
        app.world().get::<Camera3d>(camera).unwrap().projection,
        Projection3d::default()
    );
}

#[test]
fn live_timeline_cuts_use_named_cameras_bound_entities_and_blend_overrides() {
    let mut app = app();
    app.add_plugins((AnimationPlugin, TimelinePlugin)).unwrap();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((camera(), CameraBrain3d::default()))
        .id();
    let lens = Projection3d::default();
    let high = spawn_shot(&mut app, 3, 2.0, 0.0, lens);
    let cut = spawn_shot(&mut app, 1, 10.0, 0.0, lens);
    let blend = spawn_shot(&mut app, 2, 30.0, 0.0, lens);
    let timeline = TimelineAsset::new(
        2.0,
        vec![TimelineTrack::CameraCut {
            markers: vec![
                CameraCutMarker {
                    time_secs: 0.125,
                    camera: TimelineTarget::Named("cut".into()),
                    blend_secs: 0.0,
                },
                CameraCutMarker {
                    time_secs: 0.25,
                    camera: TimelineTarget::Named("binding".into()),
                    blend_secs: 0.5,
                },
            ],
        }],
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(cut).insert(Name::new("cut"));
    let timeline = add_asset(world, timeline).unwrap();
    world.spawn((
        TimelinePlayer::new(timeline),
        TimelineBindings {
            named: [("binding".into(), blend)].into(),
            ..Default::default()
        },
    ));
    let eye = |app: &App| mapping(app, camera).camera_world_position().unwrap().x;
    advance(&mut app, 0);
    assert_eq!(brain(&app, camera).active(), Some(high));
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).active(), Some(cut));
    assert_eq!(eye(&app), 10.0);
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).active(), Some(blend));
    assert_eq!(eye(&app), 10.0);
    advance(&mut app, 250);
    assert_eq!(brain(&app, camera).blend_progress(), 0.5);
    assert_eq!(eye(&app), 20.0);
    advance(&mut app, 250);
    assert_eq!(eye(&app), 30.0);
    app.world_mut()
        .unwrap()
        .get_mut::<CameraBrain3d>(camera)
        .unwrap()
        .clear_timeline_override();
    advance(&mut app, 0);
    assert_eq!(brain(&app, camera).active(), Some(high));
    assert_eq!(eye(&app), 30.0);
    advance(&mut app, 250);
    assert_eq!(eye(&app), 2.0);
}

#[test]
fn seeded_shake_keeps_authored_and_global_pose_exact_for_ten_thousand_frames() {
    let mut app = app();
    let authored = Transform3d::from_translation(Vec3::new(12.0, -3.0, 20.0))
        .with_rotation(Quat::from_rotation_y(0.7));
    let world = app.world_mut().unwrap();
    let (first, same, different) = (23, 23, 24);
    let cameras = [first, same, different].map(|seed| {
        world
            .spawn((
                camera(),
                authored,
                CameraShake3d {
                    initial_trauma: 0.75,
                    decay: 0.0,
                    seed,
                    ..Default::default()
                },
            ))
            .id()
    });
    let [first, same, different] = cameras;
    let base = authored.affine().into();
    let unshaken = Projection3d::default()
        .view_mapping(base, VIEWPORT)
        .unwrap();
    for _ in 0..10_000 {
        advance(&mut app, 16);
        assert_eq!(mapping(&app, first), mapping(&app, same));
        assert_ne!(mapping(&app, first), mapping(&app, different));
        for camera in cameras {
            assert_eq!(app.world().get::<Transform3d>(camera), Some(&authored));
            assert_eq!(
                app.world()
                    .get::<GlobalTransform3d>(camera)
                    .unwrap()
                    .matrix(),
                base
            );
        }
    }
    let shaken = mapping(&app, first);
    assert_ne!(
        shaken.camera_world_position(),
        unshaken.camera_world_position()
    );
    assert!(
        !shaken
            .ray(Vec2::ZERO)
            .unwrap()
            .direction()
            .abs_diff_eq(unshaken.ray(Vec2::ZERO).unwrap().direction(), 1e-4)
    );
    app.world_mut()
        .unwrap()
        .get_mut::<CameraShake3dState>(first)
        .unwrap()
        .reset();
    advance(&mut app, 0);
    assert_eq!(mapping(&app, first), unshaken);
    assert_eq!(
        app.world()
            .get::<CameraShake3dState>(first)
            .unwrap()
            .elapsed(),
        0.0
    );
}

#[test]
fn trauma_is_quadratic_and_uses_virtual_time_for_phase_and_decay() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let [full, half] = [1.0, 0.5].map(|initial_trauma| {
        world
            .spawn((
                camera(),
                CameraShake3d {
                    initial_trauma,
                    decay: 1.0,
                    max_translation: Vec3::ONE,
                    ..Default::default()
                },
            ))
            .id()
    });
    advance(&mut app, 0);
    let half_position = mapping(&app, half).camera_world_position().unwrap();
    let full_view = mapping(&app, full);
    assert!(half_position.abs_diff_eq(full_view.camera_world_position().unwrap() * 0.25, 1e-6));
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.0)
        .unwrap();
    advance(&mut app, 125);
    assert_eq!(mapping(&app, full), full_view);
    assert_eq!(
        app.world()
            .get::<CameraShake3dState>(full)
            .unwrap()
            .trauma(),
        1.0
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.5)
        .unwrap();
    advance(&mut app, 250);
    let state = app.world().get::<CameraShake3dState>(full).unwrap();
    assert_eq!(state.trauma(), 0.875);
    assert_eq!(state.elapsed(), 0.125);
    let world = app.world_mut().unwrap();
    let mut state = world.get_mut::<CameraShake3dState>(full).unwrap();
    state.impulse(f32::NAN);
    state.impulse(5.0);
    assert!(state.is_shaking());
    assert_eq!(state.trauma(), 1.0);
    let settings = *world.get::<CameraShake3d>(half).unwrap();
    world
        .entity_mut(half)
        .remove::<CameraShake3d>()
        .insert(settings);
    advance(&mut app, 0);
    assert_eq!(
        app.world()
            .get::<CameraShake3dState>(half)
            .unwrap()
            .trauma(),
        0.5
    );
}

#[test]
fn reset_before_first_extraction_suppresses_initial_trauma_until_reinserted() {
    let mut app = app();
    let base_pose = Transform3d::from_translation(Vec3::new(0.0, 2.0, 6.0));
    let unshaken = Projection3d::default()
        .view_mapping(base_pose.affine().into(), VIEWPORT)
        .unwrap();
    let cam = app
        .world_mut()
        .unwrap()
        .spawn((
            camera(),
            base_pose,
            CameraShake3d {
                initial_trauma: 0.9,
                decay: 0.5,
                max_translation: Vec3::ONE,
                ..Default::default()
            },
        ))
        .id();
    app.world_mut()
        .unwrap()
        .get_mut::<CameraShake3dState>(cam)
        .unwrap()
        .reset();
    advance(&mut app, 0);
    assert_eq!(mapping(&app, cam), unshaken);
    assert_eq!(
        app.world().get::<CameraShake3dState>(cam).unwrap().trauma(),
        0.0
    );

    let world = app.world_mut().unwrap();
    let settings = *world.get::<CameraShake3d>(cam).unwrap();
    world
        .entity_mut(cam)
        .remove::<CameraShake3d>()
        .insert(settings);
    advance(&mut app, 0);
    assert_ne!(mapping(&app, cam), unshaken);
    assert_eq!(
        app.world().get::<CameraShake3dState>(cam).unwrap().trauma(),
        0.9
    );
}

#[test]
fn virtual_camera_with_non_invertible_near_plane_falls_back_cleanly() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let phys_pose = Transform3d::from_translation(Vec3::new(0.0, 1.0, 5.0));
    let cam = world
        .spawn((camera(), phys_pose, CameraBrain3d::default()))
        .id();
    world.spawn((
        VirtualCamera3d {
            priority: 100,
            projection: Some(Projection3d::Perspective {
                fov_y: std::f32::consts::FRAC_PI_3,
                near: 1e-40,
                far: None,
            }),
            ..Default::default()
        },
        Transform3d::default(),
    ));
    advance(&mut app, 16);
    let expected = Projection3d::default()
        .view_mapping(Transform3d::default().affine().into(), VIEWPORT)
        .unwrap();
    assert_eq!(mapping(&app, cam), expected);
}
