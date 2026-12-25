use std::time::Duration;

use nara_app::{App, CoreStage, FrameIntent, RuntimeTimeSettings};
use nara_asset::AssetPlugin;
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::{Component, Disabled, Entity, IntoScheduleConfigs, Query, ResMut};
use nara_input::{
    ButtonTransitionPhase::{Pressed, Released},
    InputEdge, InputEdgeKind, InputFrame, InputPlugin, InputPointerId, InputSeatId, InputSet,
    InputWindowEvent, InputWindowId, KeyCode, MouseButton, MouseWheelUnit, TouchPhase,
};
use nara_render_frame::RenderTarget;
use nara_scene::spatial::{ChildOf, GlobalTransform, SpatialPlugin, Transform, Visibility};
use nara_scene::{FloatingOrigin3d, WorldOriginOffset3d};
use nara_window::{CursorGrabMode, CursorOptions, PrimaryWindowId, Window, WindowId};

use nara_render_data::Camera;

use super::{
    CameraFollowTarget, CameraRigPlugin, FlyCamera3d, FlyCameraCommand3d, OrbitCamera3d,
    SpringArm3d,
};

#[cfg(feature = "physics-3d")]
#[path = "tests/collision.rs"]
mod collision;

#[cfg(feature = "3d")]
#[path = "tests/occlusion.rs"]
mod occlusion;

const WINDOW: InputWindowId = InputWindowId::new(11);
const OTHER_WINDOW: InputWindowId = InputWindowId::new(12);
const SEAT: InputSeatId = InputSeatId::new(3);
const STEP: Duration = Duration::from_millis(40);

#[test]
fn repeated_shake_sample_preserves_the_pre_decay_offset() {
    use super::{CameraShake, CameraShakeState};

    let mut state = CameraShakeState::default();
    let settings = CameraShake {
        initial_trauma: 1.0,
        decay: 1.0,
        ..CameraShake::pbr_3d()
    };
    let time = nara_app::VirtualTime {
        frame: 1,
        delta: Duration::from_millis(100),
        elapsed: Duration::from_millis(100),
    };
    let offset = state.sample_frame(&settings, 1, &time).unwrap();
    assert_ne!(offset, nara_core::Mat4::IDENTITY);
    assert_eq!(state.trauma(), 0.9);
    assert_eq!(state.sample_frame(&settings, 1, &time), Some(offset));
    assert_eq!(state.trauma(), 0.9);
    assert_eq!(state.elapsed(), 0.1);
    state.set_trauma(0.5);
    assert_ne!(state.sample_frame(&settings, 1, &time), Some(offset));
    assert_eq!(state.trauma(), 0.5);
    state.reset();
    assert_eq!(state.sample_frame(&settings, 1, &time), None);
    assert_eq!(state.elapsed(), 0.0);
    state.impulse(0.25);
    assert!(state.sample_frame(&settings, 1, &time).is_some());
    assert_eq!(state.trauma(), 0.25);
    state.sample_frame(&settings, 2, &time);
    assert_eq!(state.trauma(), 0.15);
    assert_eq!(state.elapsed(), 0.1);
}

#[test]
fn lens_from_fov_preserves_the_vertical_angle_within_the_optical_range() {
    use super::CameraLens;

    let fov = 53.0_f32.to_radians();
    let lens = CameraLens::from_fov_y(fov, 36.0);
    assert_eq!(lens.sensor_height_mm, 36.0);
    assert!((lens.fov_y() - fov).abs() < 1e-6);
    assert_eq!(
        CameraLens::from_fov_y(f32::NAN, f32::INFINITY),
        CameraLens::default()
    );
    assert_eq!(
        CameraLens::from_fov_y(f32::MIN_POSITIVE, 24.0).focal_length_mm,
        1000.0
    );
}

#[test]
fn removing_the_lens_restores_fov_before_the_brain_samples_the_camera() {
    use super::{CameraBrain, CameraLens};
    use nara_render_data::CameraProjection;

    let mut app = app();
    let lens = CameraLens::default();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera {
                projection: CameraProjection::Perspective {
                    fov_y: 0.9,
                    near: 0.2,
                    far: None,
                },
                ..Camera::pbr_3d()
            },
            CameraBrain::default(),
            lens,
        ))
        .id();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        app.world().get::<Camera>(camera).unwrap().projection,
        CameraProjection::Perspective {
            fov_y: lens.fov_y(),
            near: 0.2,
            far: None,
        }
    );
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(camera).unwrap().projection = CameraProjection::Perspective {
        fov_y: lens.fov_y(),
        near: 0.3,
        far: Some(125.0),
    };
    world.entity_mut(camera).remove::<CameraLens>();
    app.update_with_delta(STEP).unwrap();
    let expected = CameraProjection::Perspective {
        fov_y: 0.9,
        near: 0.3,
        far: Some(125.0),
    };
    assert_eq!(
        app.world().get::<Camera>(camera).unwrap().projection,
        expected
    );
    let brain = app.world().get::<CameraBrain>(camera).unwrap();
    assert_eq!(brain.current_shot().unwrap().projection, expected);
}

#[test]
fn lens_removal_keeps_an_orthographic_edit_and_rebinds_the_next_baseline() {
    use super::CameraLens;
    use nara_render_data::CameraProjection;

    let mut app = app();
    let lens = CameraLens::default();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((Camera::pbr_3d(), lens))
        .id();
    app.update_with_delta(STEP).unwrap();
    let orthographic = CameraProjection::Orthographic {
        height: 8.0,
        zoom: 1.,
        near: 0.5,
        far: 125.0,
    };
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(camera).unwrap().projection = orthographic;
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        app.world().get::<Camera>(camera).unwrap().projection,
        orthographic
    );

    let perspective = CameraProjection::Perspective {
        fov_y: 0.45,
        near: 0.5,
        far: Some(125.0),
    };
    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(camera)
        .unwrap()
        .projection = perspective;
    app.update_with_delta(STEP).unwrap();
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(camera).unwrap().enabled = false;
    world.entity_mut(camera).remove::<CameraLens>();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        app.world().get::<Camera>(camera).unwrap().projection,
        perspective
    );
}

#[test]
fn fly_camera_schema_registers_authored_controls() {
    use nara_reflect::{ComponentRegistryPlugin, Schema, component_registry};

    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        ComponentRegistryPlugin,
        InputPlugin,
        SpatialPlugin,
        #[cfg(feature = "2d")]
        nara_render_2d::FlatViewPlugin,
        CameraRigPlugin,
    ))
    .unwrap();
    let schemas = crate::builtin_camera_rig_schemas().unwrap();
    let schema = schemas
        .iter()
        .find(|schema| schema.id().as_str() == FlyCamera3d::COMPONENT_ID)
        .unwrap();
    let catalog = component_registry(app.world()).unwrap();
    let registered = catalog
        .components()
        .iter()
        .find(|schema| schema.id().as_str() == FlyCamera3d::COMPONENT_ID)
        .unwrap();
    assert_eq!(
        registered.postcard_schema_hash(),
        schema.postcard_schema_hash()
    );
    assert!(schema.field_at_path(&"velocity".parse().unwrap()).is_none());

    let fly = FlyCamera3d::default().with_speed(15.0);
    let encoded = fly.encode_component().unwrap();
    let decoded = FlyCamera3d::decode_component((&encoded).into()).unwrap();
    assert_eq!(decoded.speed, 15.0);
    assert_eq!(decoded.input_seat, fly.input_seat);
}

#[test]
fn lens_optics_mix_focal_length_aperture_and_focus_with_projection() {
    use super::{CameraLens, CameraShot};
    use nara_core::Affine3A;
    use nara_render_data::CameraProjection;

    let a = CameraLens::default();
    assert!((a.fov_y().to_degrees() - 37.849_29).abs() < 0.0001);
    let b = CameraLens {
        focal_length_mm: 140.0,
        f_stop: 16.0,
        focus_distance: 48.0,
        ..a
    };
    let projection = CameraProjection::Perspective {
        fov_y: 1.0,
        near: 0.2,
        far: Some(130.0),
    };
    let from = CameraShot::new(Affine3A::IDENTITY, projection).with_lens(a);
    let to = CameraShot::new(Affine3A::from_translation(Vec3::X * 2.0), projection).with_lens(b);
    let middle = CameraShot::mix(from, to, 0.5);
    let lens = middle.lens.unwrap();
    assert!((lens.focal_length_mm - 70.0).abs() < 1e-4);
    assert!((lens.focus_distance - 24.0).abs() < 1e-4);
    assert!((lens.f_stop - 8.0).abs() < 1e-4);
    assert_eq!(Vec3::from(middle.pose.pbr().unwrap().translation), Vec3::X);
    assert_eq!(
        middle.projection,
        CameraProjection::Perspective {
            fov_y: lens.fov_y(),
            near: 0.2,
            far: Some(130.0)
        }
    );
    assert_eq!(CameraShot::mix(from, to, f32::NAN).lens, Some(a));
    assert_eq!(CameraShot::mix(from, to, 1.0).lens, Some(b));
    let lensless = CameraShot::new(to.pose.pbr().unwrap(), CameraProjection::default());
    assert_eq!(CameraShot::mix(from, lensless, 0.0).lens, Some(a));
    let end = CameraShot::mix(from, lensless, 1.0);
    assert_eq!(end.lens, None);
    assert_eq!(end.projection, lensless.projection);
    assert_eq!(CameraShot::mix(lensless, to, 1.0).lens, Some(b));
    let invalid = CameraLens {
        focal_length_mm: f32::NAN,
        focus_distance: f32::INFINITY,
        sensor_height_mm: 0.0,
        f_stop: -1.0,
    };
    assert_eq!(from.with_lens(invalid).lens, Some(a));
}

#[cfg(feature = "3d")]
#[test]
fn switching_to_a_lensless_shot_restores_the_physical_cameras_dof() {
    use super::{CameraBrain, CameraLens, VirtualCamera};
    use nara_render_data_3d::DepthOfFieldSettings;

    let mut app = app();
    let world = app.world_mut().unwrap();
    let dof = DepthOfFieldSettings {
        enabled: true,
        focus_distance: 23.0,
        aperture_f_stop: 6.3,
        focal_length_mm: 45.0,
        max_blur_px: 18.0,
        ..Default::default()
    };
    let camera = world
        .spawn((Camera::pbr_3d(), CameraBrain::default(), dof))
        .id();
    let lens = CameraLens {
        focus_distance: 2.0,
        f_stop: 1.4,
        focal_length_mm: 85.0,
        ..Default::default()
    };
    let closeup = world
        .spawn((
            VirtualCamera {
                priority: 1,
                ..VirtualCamera::pbr_3d()
            },
            lens,
        ))
        .id();
    let wide = world.spawn(VirtualCamera::pbr_3d()).id();
    app.update_with_delta(STEP).unwrap();
    let read = |app: &App| *app.world().get::<DepthOfFieldSettings>(camera).unwrap();
    assert_eq!(read(&app).focus_distance, 2.0);

    app.world_mut()
        .unwrap()
        .get_mut::<VirtualCamera>(closeup)
        .unwrap()
        .enabled = false;
    for _ in 0..10 {
        app.update_with_delta(STEP).unwrap();
    }
    let brain = app.world().get::<CameraBrain>(camera).unwrap();
    assert_eq!(brain.active(), Some(wide));
    assert_eq!(brain.blend_progress(), 1.0);
    assert_eq!(read(&app), dof);
}

#[cfg(feature = "3d")]
#[test]
fn lens_autofocus_uses_inverse_affine_view_depth() {
    use super::{CameraBrain, CameraLens, LensTrack, VirtualCamera};
    use nara_render_data_3d::DepthOfFieldSettings;

    let mut app = app();
    let world = app.world_mut().unwrap();
    let target = world
        .spawn(Transform::from_translation(Vec3::new(2.0, 0.0, -12.0)))
        .id();
    let shot = world
        .spawn((
            VirtualCamera::pbr_3d(),
            LensTrack {
                focus_target: Some(target),
            },
            Transform {
                scale: Vec3::new(2.0, 1.0, 3.0),
                ..Transform::IDENTITY
            },
        ))
        .id();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default(),
            DepthOfFieldSettings::default(),
        ))
        .id();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<DepthOfFieldSettings>(camera)
            .unwrap()
            .focus_distance,
        4.0
    );

    // A singular pose cannot resolve a focal plane and the authored distance still applies.
    let world = app.world_mut().unwrap();
    let tracked = world
        .spawn((
            Camera::pbr_3d(),
            LensTrack {
                focus_target: Some(target),
            },
            Transform {
                scale: Vec3::new(0.0, 1.0, 3.0),
                ..Transform::IDENTITY
            },
            DepthOfFieldSettings::default(),
        ))
        .id();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<DepthOfFieldSettings>(tracked)
            .unwrap()
            .focus_distance,
        CameraLens::default().focus_distance
    );
    assert_eq!(
        app.world().get::<CameraBrain>(camera).unwrap().active(),
        Some(shot)
    );
}

#[cfg(feature = "3d")]
#[test]
fn lens_track_updates_camera_fov_and_thin_lens_settings_before_extraction() {
    use super::{CameraBrain, CameraLens, LensTrack, VirtualCamera};
    use nara_render_data::CameraProjection;
    use nara_render_data_3d::DepthOfFieldSettings;

    let mut app = app();
    let world = app.world_mut().unwrap();
    let lens = CameraLens {
        focal_length_mm: 70.0,
        f_stop: 2.0,
        ..Default::default()
    };
    let target = world
        .spawn(Transform::from_translation(Vec3::new(3.0, 4.0, -9.0)))
        .id();
    let track = LensTrack {
        focus_target: Some(target),
    };
    let dof = DepthOfFieldSettings {
        max_blur_px: 23.0,
        ..Default::default()
    };
    let camera = world.spawn((Camera::pbr_3d(), lens, track, dof)).id();
    let directed = world
        .spawn((Camera::pbr_3d(), CameraBrain::new(2), dof))
        .id();
    world.spawn((
        VirtualCamera {
            channel: 2,
            ..VirtualCamera::pbr_3d()
        },
        lens,
        track,
        Transform::from_translation(Vec3::Z),
    ));
    app.update_with_delta(STEP).unwrap();
    let CameraProjection::Perspective { fov_y, .. } =
        app.world().get::<Camera>(camera).unwrap().projection
    else {
        panic!("perspective")
    };
    assert_eq!(fov_y, lens.fov_y());
    let read_dof = |app: &App, camera| *app.world().get::<DepthOfFieldSettings>(camera).unwrap();
    assert_eq!(
        read_dof(&app, camera),
        DepthOfFieldSettings {
            focus_distance: 9.0,
            aperture_f_stop: 2.0,
            focal_length_mm: 70.0,
            ..dof
        }
    );
    assert_eq!(read_dof(&app, directed).focus_distance, 10.0);
    assert_eq!(
        app.world()
            .get::<CameraBrain>(directed)
            .unwrap()
            .current_shot()
            .unwrap()
            .lens
            .unwrap()
            .focus_distance,
        10.0
    );
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(target)
        .unwrap()
        .translation
        .z = -17.0;
    app.update_with_delta(STEP).unwrap();
    assert_eq!(read_dof(&app, camera).focus_distance, 17.0);
    assert_eq!(read_dof(&app, directed).focus_distance, 18.0);
    app.world_mut().unwrap().despawn(target);
    app.update_with_delta(STEP).unwrap();
    assert_eq!(read_dof(&app, camera).focus_distance, lens.focus_distance);
    assert_eq!(read_dof(&app, directed).focus_distance, lens.focus_distance);
}

#[derive(Component)]
struct SuspendedCamera;

fn app() -> App {
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.add_plugin(InputPlugin).unwrap();
    app.add_plugin(SpatialPlugin).unwrap();
    #[cfg(feature = "2d")]
    app.add_plugin(nara_render_2d::FlatViewPlugin).unwrap();
    app.add_plugin(CameraRigPlugin).unwrap();
    app.insert_resource(PrimaryWindowId(WindowId::new(WINDOW.get())))
        .unwrap();
    app
}

fn camera_at(app: &App, entity: Entity) -> Transform {
    let pose = *app.world().get::<Transform>(entity).unwrap();
    let world = app.world().get::<GlobalTransform>(entity).unwrap();
    assert_vec(world.translation(), pose.translation);
    pose
}

fn assert_vec(actual: Vec3, expected: Vec3) {
    assert!(actual.abs_diff_eq(expected, 1e-4), "{actual} != {expected}");
}

fn key(key: KeyCode, phase: nara_input::ButtonTransitionPhase) -> InputEdgeKind {
    InputEdgeKind::Key { key, phase }
}

fn button(
    button: MouseButton,
    phase: nara_input::ButtonTransitionPhase,
    at: Vec2,
) -> InputEdgeKind {
    InputEdgeKind::PointerButton {
        pointer: InputPointerId::PRIMARY,
        button,
        phase,
        position: Some(at),
    }
}

fn cursor(position: Vec2) -> InputEdgeKind {
    InputEdgeKind::PointerMoved {
        pointer: InputPointerId::PRIMARY,
        position,
    }
}

fn wheel(unit: MouseWheelUnit, lines_or_pixels: f32, position: Option<Vec2>) -> InputEdgeKind {
    InputEdgeKind::Wheel {
        pointer: InputPointerId::PRIMARY,
        delta: Vec2::Y * lines_or_pixels,
        unit,
        phase: TouchPhase::Moved,
        position,
    }
}

fn send(
    app: &mut App,
    window: InputWindowId,
    seat: InputSeatId,
    edges: impl IntoIterator<Item = InputEdgeKind>,
) {
    let world = app.world_mut().unwrap();
    for kind in edges {
        world.write_message(InputEdge::new(window, seat, kind));
    }
}

fn consume_on_both_schedules(
    app: &mut App,
    predicate: impl Fn(&InputEdge) -> bool + Copy + Send + Sync + 'static,
) {
    let route = move |mut frame: ResMut<InputFrame>| {
        if !frame.is_resolved() {
            for index in 0..frame.edges().len() {
                if predicate(&frame.edges()[index]) {
                    assert!(frame.consume(index));
                }
            }
        }
    };
    app.add_systems(CoreStage::First, route.in_set(InputSet::RouteUi))
        .unwrap();
    app.add_systems(FrameIntent, route.in_set(InputSet::RouteUi))
        .unwrap();
}

#[test]
fn fly_commands_use_scene_forward_and_up_with_bounded_diagonal_boost() {
    let mut fly = FlyCamera3d::default();
    fly.speed = 4.0;
    fly.boost_multiplier = 3.0;
    let mut pose = Transform {
        rotation: Quat::from_rotation_y(-std::f32::consts::FRAC_PI_2),
        scale: Vec3::splat(2.0),
        ..Default::default()
    };
    fly.apply(
        &mut pose,
        FlyCameraCommand3d {
            movement: Vec3::new(1.0, 1.0, 1.0),
            boost: true,
            ..Default::default()
        },
        0.5,
    );
    assert_vec(pose.translation, Vec3::ONE.normalize() * 6.0);
    assert_eq!(pose.scale, Vec3::splat(2.0));
    fly.pitch_limit = 0.5;
    fly.apply(
        &mut pose,
        FlyCameraCommand3d {
            look_delta: Vec2::new(0.0, 2.0),
            ..Default::default()
        },
        0.0,
    );
    assert_vec(
        pose.orientation() * Vec3::NEG_Z,
        Vec3::new(0.5_f32.cos(), 0.5_f32.sin(), 0.0),
    );
}

#[test]
fn exact_substeps_use_fixed_delta_and_sample_pointer_impulses_once() {
    use std::num::NonZeroU32;

    let mut app = app();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d(),
            FlyCamera3d::default()
                .with_input_seat(Some(SEAT))
                .with_move_damping(0.0)
                .with_look_sensitivity(0.01)
                .with_speed(10.0)
                .with_speed_scroll_sensitivity(std::f32::consts::LN_2),
        ))
        .id();
    send(
        &mut app,
        WINDOW,
        SEAT,
        [
            key(KeyCode::KeyW, Pressed),
            button(MouseButton::Right, Pressed, Vec2::ONE),
            InputEdgeKind::MouseMotion {
                pointer: InputPointerId::PRIMARY,
                delta: Vec2::X * 10.0,
            },
            wheel(MouseWheelUnit::Lines, 1.0, Some(Vec2::ONE)),
        ],
    );
    app.step_fixed_batch(STEP, NonZeroU32::new(3).unwrap())
        .unwrap();
    let pose = camera_at(&app, camera);
    let rotation = Quat::from_rotation_y(-0.1);
    assert_vec(pose.orientation() * Vec3::NEG_Z, rotation * Vec3::NEG_Z);
    assert_vec(
        pose.translation,
        rotation * Vec3::NEG_Z * (20.0 * STEP.as_secs_f32() * 3.0),
    );
    assert_eq!(app.world().get::<FlyCamera3d>(camera).unwrap().speed, 20.0);
}

#[test]
fn fly_wraps_large_finite_look_deltas_and_ignores_nonfinite_look() {
    use std::f32::consts::TAU;

    let fly = FlyCamera3d::default().with_move_damping(0.0);
    for delta in [f32::MAX, -f32::MAX] {
        let mut pose = Transform {
            rotation: Quat::from_rotation_y(0.75),
            ..Default::default()
        };
        let look = |x| FlyCameraCommand3d {
            look_delta: Vec2::new(x, 0.0),
            ..Default::default()
        };
        fly.apply(&mut pose, look(delta), 0.0);
        assert!(pose.rotation.is_normalized());
        let expected = Quat::from_rotation_y(0.75 + delta % TAU);
        assert_vec(pose.rotation * Vec3::NEG_Z, expected * Vec3::NEG_Z);
        let wrapped = pose;
        for invalid in [f32::NAN, f32::INFINITY] {
            fly.apply(&mut pose, look(invalid), 0.0);
            assert_eq!(pose, wrapped);
        }
    }
}

#[test]
fn fly_routes_one_window_and_seat_and_releases_consumed_controls() {
    let mut app = app();
    consume_on_both_schedules(&mut app, |edge| {
        matches!(
            edge.kind,
            InputEdgeKind::Key {
                key: KeyCode::KeyW,
                phase: Pressed
            } | InputEdgeKind::Key {
                phase: Released,
                ..
            }
        )
    });
    let fly = FlyCamera3d::default()
        .with_input_seat(Some(SEAT))
        .with_speed(10.0)
        .with_boost_multiplier(2.0)
        .with_move_damping(0.0);
    let entity = app.world_mut().unwrap().spawn((Camera::pbr_3d(), fly)).id();
    send(&mut app, OTHER_WINDOW, SEAT, [key(KeyCode::KeyA, Pressed)]);
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [key(KeyCode::KeyD, Pressed)],
    );
    send(
        &mut app,
        WINDOW,
        SEAT,
        [
            key(KeyCode::KeyW, Pressed),
            key(KeyCode::KeyQ, Pressed),
            key(KeyCode::ShiftRight, Pressed),
        ],
    );
    assert_eq!(app.update_with_delta(STEP).unwrap().status.fixed_steps, 2);
    assert_vec(camera_at(&app, entity).translation, Vec3::NEG_Y * 0.8);
    app.step_fixed(STEP).unwrap();
    assert_vec(camera_at(&app, entity).translation, Vec3::NEG_Y * 1.6);
    send(
        &mut app,
        WINDOW,
        SEAT,
        [
            key(KeyCode::KeyQ, Released),
            key(KeyCode::ShiftRight, Released),
        ],
    );
    app.step_fixed(STEP).unwrap();
    assert_vec(camera_at(&app, entity).translation, Vec3::NEG_Y * 1.6);
    send(&mut app, WINDOW, SEAT, [key(KeyCode::KeyE, Pressed)]);
    app.update_with_delta(STEP).unwrap();
    assert_vec(camera_at(&app, entity).translation, Vec3::NEG_Y * 1.2);
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [InputEdgeKind::Window(InputWindowEvent::Focused(false))],
    );
    app.step_fixed(STEP).unwrap();
    assert_vec(camera_at(&app, entity).translation, Vec3::NEG_Y * 1.2);
}

#[test]
fn fly_wasd_uses_scaled_elapsed_time_but_the_full_exact_step() {
    let mut app = app();
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.5)
        .unwrap();
    let fly = FlyCamera3d::default().with_move_damping(0.0);
    let distance = fly.speed * STEP.as_secs_f32();
    let entity = app.world_mut().unwrap().spawn((Camera::pbr_3d(), fly)).id();
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [key(KeyCode::KeyW, Pressed), key(KeyCode::KeyD, Pressed)],
    );
    let diagonal = Vec3::new(1.0, 0.0, -1.0).normalize();
    app.update_with_delta(STEP).unwrap();
    assert_vec(
        camera_at(&app, entity).translation,
        diagonal * distance * 0.5,
    );
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [
            key(KeyCode::KeyW, Released),
            key(KeyCode::KeyD, Released),
            key(KeyCode::KeyS, Pressed),
            key(KeyCode::KeyA, Pressed),
        ],
    );
    app.step_fixed(STEP).unwrap();
    assert_vec(
        camera_at(&app, entity).translation,
        diagonal * distance * -0.5,
    );
}

#[test]
fn fly_rmb_respects_consumed_press_and_motion_without_a_delayed_jump() {
    let mut app = app();
    let blocked = Vec2::new(10.0, 0.0);
    let first = Vec2::new(1.0, 0.0);
    consume_on_both_schedules(&mut app, move |edge| match edge.kind {
        InputEdgeKind::PointerButton {
            phase: Pressed,
            position,
            ..
        } => position == Some(first),
        InputEdgeKind::PointerButton {
            phase: Released, ..
        } => true,
        InputEdgeKind::PointerMoved { position, .. } => position == blocked,
        _ => false,
    });
    let mut fly = FlyCamera3d::default();
    fly.look_sensitivity = 0.1;
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera {
                target: RenderTarget::Window(WindowId::new(OTHER_WINDOW.get())),
                ..Camera::pbr_3d()
            },
            fly,
        ))
        .id();
    send(
        &mut app,
        OTHER_WINDOW,
        InputSeatId::PRIMARY,
        [
            button(MouseButton::Right, Pressed, first),
            cursor(Vec2::new(2.0, 0.0)),
            button(MouseButton::Right, Released, Vec2::new(2.0, 0.0)),
        ],
    );
    app.update_with_delta(STEP).unwrap();
    assert_eq!(camera_at(&app, entity).rotation, Quat::IDENTITY);
    send(
        &mut app,
        OTHER_WINDOW,
        InputSeatId::PRIMARY,
        [
            button(MouseButton::Right, Pressed, Vec2::new(5.0, 0.0)),
            cursor(blocked),
            cursor(Vec2::new(12.0, 0.0)),
            button(MouseButton::Right, Released, Vec2::new(12.0, 0.0)),
            cursor(Vec2::new(15.0, 0.0)),
        ],
    );
    app.step_fixed(STEP).unwrap();
    assert_vec(
        camera_at(&app, entity).orientation() * Vec3::NEG_Z,
        Vec3::new(0.2_f32.sin(), 0.0, -0.2_f32.cos()),
    );
}

#[test]
fn fly_paused_time_drops_pointer_motion_and_a_rebound_seat_drops_held_input() {
    let mut app = app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Camera::pbr_3d(), FlyCamera3d::default()))
        .id();
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [
            key(KeyCode::KeyW, Pressed),
            button(MouseButton::Right, Pressed, Vec2::ZERO),
            cursor(Vec2::new(50.0, 0.0)),
        ],
    );
    app.update_with_delta(STEP).unwrap();
    assert_eq!(camera_at(&app, entity), Transform::IDENTITY);
    app.world_mut()
        .unwrap()
        .get_mut::<FlyCamera3d>(entity)
        .unwrap()
        .input_seat = Some(SEAT);
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(false);
    app.update_with_delta(STEP).unwrap();
    assert_eq!(camera_at(&app, entity), Transform::IDENTITY);
}

fn orbit_fixture() -> (App, Entity, Entity) {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_translation(Vec3::X)).id();
    let target = world
        .spawn((Transform::from_translation(Vec3::Y * 2.0), ChildOf(parent)))
        .id();
    let orbit = OrbitCamera3d {
        pitch_limit: 0.5,
        pan_sensitivity: 0.01,
        distance: 10.0,
        ..OrbitCamera3d::default()
    };
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            #[cfg(feature = "3d")]
            orbit.with_target(target),
            #[cfg(not(feature = "3d"))]
            (orbit, CameraFollowTarget(target)),
        ))
        .id();
    (app, parent, camera)
}

#[test]
fn orbit_pan_persists_with_a_hierarchical_target_and_pitch_stays_clamped() {
    let (mut app, parent, camera) = orbit_fixture();
    app.add_systems(
        CoreStage::Update,
        move |mut transforms: Query<&mut Transform>| {
            transforms.get_mut(parent).unwrap().translation += Vec3::X;
        },
    )
    .unwrap();
    app.update_with_delta(STEP).unwrap();
    assert_vec(
        camera_at(&app, camera).translation,
        Vec3::new(2.0, 2.0, 10.0),
    );
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [
            button(MouseButton::Middle, Pressed, Vec2::ZERO),
            cursor(Vec2::X * 5.0),
            button(MouseButton::Middle, Released, Vec2::X * 5.0),
            button(MouseButton::Right, Pressed, Vec2::ZERO),
            cursor(Vec2::Y * 1_000.0),
        ],
    );
    app.update_with_delta(STEP).unwrap();
    let orbit = app.world().get::<OrbitCamera3d>(camera).unwrap();
    assert_eq!(orbit.pitch, 0.0);
    assert_eq!(orbit.focus, Vec3::ZERO);
    let pose = camera_at(&app, camera);
    assert!((pose.translation.y - (2.0 + 0.5_f32.sin() * 10.0)).abs() < 1e-4);
    let focus = Vec3::new(2.5, 2.0, 0.0);
    assert_vec(
        pose.orientation() * Vec3::NEG_Z,
        (focus - pose.translation).normalize(),
    );
    app.update_with_delta(STEP).unwrap();
    assert_vec(
        camera_at(&app, camera).translation - pose.translation,
        Vec3::X,
    );
}

fn orbit_zoom(partitions: &[Duration], unit: MouseWheelUnit, scroll: f32) -> f32 {
    let (mut app, _, camera) = orbit_fixture();
    app.update_with_delta(STEP).unwrap();
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [wheel(unit, scroll, Some(Vec2::ZERO))],
    );
    for &step in partitions {
        app.update_with_delta(step).unwrap();
    }
    let actual = camera_at(&app, camera).translation.z;
    let goal = 10.0
        * (-0.12 * scroll
            / if unit == MouseWheelUnit::Pixels {
                40.0
            } else {
                1.0
            })
        .exp();
    assert!(actual < 10.0 && actual > goal);
    actual
}

#[test]
fn orbit_wheel_zoom_damps_independently_of_frame_partition() {
    let once = orbit_zoom(&[STEP * 2], MouseWheelUnit::Lines, 2.0);
    let twice = orbit_zoom(&[STEP, STEP], MouseWheelUnit::Lines, 2.0);
    assert!((once - twice).abs() < 1e-4);
    assert!((once - orbit_zoom(&[STEP * 2], MouseWheelUnit::Pixels, 80.0)).abs() < 1e-4);
}

#[test]
fn orbit_zoom_requires_a_located_scroll_unclaimed_by_the_hud() {
    let (mut app, _, camera) = orbit_fixture();
    consume_on_both_schedules(
        &mut app,
        |edge| matches!(edge.kind, InputEdgeKind::Wheel { position: Some(at), .. } if at == Vec2::X),
    );
    let scroll = || wheel(MouseWheelUnit::Lines, 1.0, None);
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [scroll(), cursor(Vec2::X), scroll()],
    );
    app.step_fixed(STEP).unwrap();
    assert_eq!(camera_at(&app, camera).translation.z, 10.0);
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [cursor(Vec2::Y), scroll()],
    );
    app.step_fixed(STEP).unwrap();
    assert!(camera_at(&app, camera).translation.z < 10.0);
}

#[test]
fn hidden_rigs_hold_their_pose_and_discard_held_controls() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let target = world.spawn(Transform::IDENTITY).id();
    let orbit = OrbitCamera3d::default();
    let cameras = [
        world.spawn((Camera::pbr_3d(), FlyCamera3d::default())).id(),
        world
            .spawn((Camera::pbr_3d(), orbit, CameraFollowTarget(target)))
            .id(),
        world
            .spawn((
                Camera::pbr_3d(),
                SpringArm3d::new(Vec3::Z),
                CameraFollowTarget(target),
            ))
            .id(),
    ];
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [key(KeyCode::KeyW, Pressed)],
    );
    app.update_with_delta(STEP).unwrap();
    let visible = cameras.map(|camera| camera_at(&app, camera));
    let world = app.world_mut().unwrap();
    for camera in cameras {
        world.entity_mut(camera).insert(Visibility::Hidden);
    }
    world.get_mut::<Transform>(target).unwrap().translation = Vec3::X;
    app.step_fixed(STEP).unwrap();
    assert_eq!(cameras.map(|camera| camera_at(&app, camera)), visible);

    let world = app.world_mut().unwrap();
    for camera in cameras {
        world.entity_mut(camera).insert(Visibility::Visible);
    }
    app.update_with_delta(STEP).unwrap();
    assert_eq!(camera_at(&app, cameras[0]), visible[0]);
    assert_eq!(camera_at(&app, cameras[1]).translation.x, 1.0);
    assert!(camera_at(&app, cameras[2]).translation.x > 0.0);
}

fn spring_follow(partitions: &[Duration]) -> Vec3 {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let target = world.spawn(Transform::default()).id();
    let mut arm = SpringArm3d::new(Vec3::Z * 5.0);
    arm.pivot_offset = Vec3::Y;
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            #[cfg(feature = "3d")]
            arm.with_target(target),
            #[cfg(not(feature = "3d"))]
            (arm, CameraFollowTarget(target)),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_vec(
        camera_at(&app, camera).translation,
        Vec3::new(0.0, 1.0, 5.0),
    );
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(target)
        .unwrap()
        .translation = Vec3::X * 8.0;
    for &step in partitions {
        app.step_fixed(step).unwrap();
    }
    let pose = camera_at(&app, camera);
    assert_vec(pose.orientation() * Vec3::NEG_Z, Vec3::NEG_Z);
    assert!(pose.translation.x > 0.0 && pose.translation.x < 8.0);
    pose.translation
}

#[test]
fn spring_follow_is_consistent_across_exact_step_sizes_without_physics() {
    assert_vec(spring_follow(&[STEP * 2]), spring_follow(&[STEP, STEP]));
}

#[test]
fn spring_arm_preserves_follow_lag_through_a_rebase_while_disabled() {
    let mut app = app();
    let shift = Vec3::new(4096.0, 0.0, -2048.0);
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<SuspendedCamera>();
    let target = world.spawn(Transform::from_translation(shift)).id();
    let mut arm = SpringArm3d::new(Vec3::Z * 5.0);
    arm.pivot_offset = Vec3::Y;
    arm.follow_damping = 2.0;
    let camera = world
        .spawn((Camera::pbr_3d(), arm, CameraFollowTarget(target)))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_vec(
        camera_at(&app, camera).translation,
        shift + Vec3::new(0.0, 1.0, 5.0),
    );

    let world = app.world_mut().unwrap();
    world.entity_mut(camera).insert((SuspendedCamera, Disabled));
    world.spawn((FloatingOrigin3d, Transform::from_translation(shift)));
    world.get_mut::<Transform>(target).unwrap().translation += Vec3::X * 8.0;
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().resource::<WorldOriginOffset3d>().last_delta,
        shift
    );

    app.world_mut()
        .unwrap()
        .entity_mut(camera)
        .remove::<(SuspendedCamera, Disabled)>();
    app.step_fixed(STEP).unwrap();
    let expected_x = 8.0 * -(-2.0 * STEP.as_secs_f32()).exp_m1();
    assert_vec(
        camera_at(&app, camera).translation,
        Vec3::new(expected_x, 1.0, 5.0),
    );
    assert_eq!(app.world().get::<SpringArm3d>(camera), Some(&arm));
}

#[test]
fn targetless_orbit_keeps_its_pending_pan_but_targeted_focus_stays_local() {
    let mut app = app();
    let shift = Vec3::Z * 4096.0;
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<SuspendedCamera>();
    let settings = OrbitCamera3d {
        focus: shift + Vec3::Y * 3.0,
        distance: 10.0,
        pan_damping: 2.0,
        pan_sensitivity: 0.01,
        ..OrbitCamera3d::default()
    };
    let camera = world.spawn((Camera::pbr_3d(), settings)).id();
    let target = world.spawn(Transform::from_translation(shift)).id();
    let targeted = world
        .spawn((
            Camera::pbr_3d(),
            OrbitCamera3d {
                focus: Vec3::Y * 2.0,
                input_seat: None,
                ..settings
            },
            CameraFollowTarget(target),
        ))
        .id();
    app.update_with_delta(STEP).unwrap();
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [
            button(MouseButton::Middle, Pressed, Vec2::ZERO),
            cursor(-Vec2::X * 5.0),
            button(MouseButton::Middle, Released, -Vec2::X * 5.0),
        ],
    );
    app.update_with_delta(STEP).unwrap();
    let before = camera_at(&app, camera);
    let weight = -(-2.0 * STEP.as_secs_f32()).exp_m1();
    assert_vec(before.translation, Vec3::new(0.5 * weight, 3.0, 4106.0));

    let world = app.world_mut().unwrap();
    world.entity_mut(camera).insert(SuspendedCamera);
    world.spawn((FloatingOrigin3d, Transform::from_translation(shift)));
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(camera)
        .remove::<SuspendedCamera>();
    app.update_with_delta(STEP).unwrap();
    let after = camera_at(&app, camera);
    let expected_x = before.translation.x + (0.5 - before.translation.x) * weight;
    assert_vec(after.translation, Vec3::new(expected_x, 3.0, 10.0));
    assert_eq!(after.rotation, before.rotation);
    assert_eq!(
        app.world().get::<OrbitCamera3d>(camera).unwrap().focus,
        Vec3::Y * 3.0
    );
    assert_eq!(
        app.world().get::<OrbitCamera3d>(targeted).unwrap().focus,
        Vec3::Y * 2.0
    );
    assert_vec(
        camera_at(&app, targeted).translation,
        Vec3::new(0.0, 2.0, 10.0),
    );
}

fn fly_damped_run(partitions: &[Duration]) -> Vec3 {
    let mut app = app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d(),
            FlyCamera3d::default()
                .with_speed(10.0)
                .with_move_damping(12.0),
        ))
        .id();
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [key(KeyCode::KeyW, Pressed)],
    );
    for &step in partitions {
        app.update_with_delta(step).unwrap();
    }
    camera_at(&app, entity).translation
}

#[test]
fn fly_move_damping_is_exact_across_frame_partitions_and_decelerates_smoothly() {
    let once = fly_damped_run(&[STEP * 2]);
    let twice = fly_damped_run(&[STEP, STEP]);
    assert_vec(once, twice);
    // Damped displacement over 80ms must be strictly positive and less than undamped 10 * 0.08 = 0.8.
    assert!(once.z < -0.1 && once.z > -0.8);

    // Releasing W lets velocity smoothly decay instead of halting instantaneously.
    let mut app = app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d(),
            FlyCamera3d::default()
                .with_speed(10.0)
                .with_move_damping(12.0),
        ))
        .id();
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [key(KeyCode::KeyW, Pressed)],
    );
    app.update_with_delta(STEP).unwrap();
    let after_accel = camera_at(&app, entity).translation.z;
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [key(KeyCode::KeyW, Released)],
    );
    app.update_with_delta(STEP).unwrap();
    let after_release = camera_at(&app, entity).translation.z;
    assert!(after_release < after_accel);
}

#[test]
fn fly_prefers_raw_mouse_motion_without_double_counting_and_supports_look_damping() {
    let mut app = app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d(),
            FlyCamera3d::default()
                .with_look_sensitivity(0.05)
                .with_move_damping(0.0),
        ))
        .id();
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [
            button(MouseButton::Right, Pressed, Vec2::ZERO),
            cursor(Vec2::new(50.0, 0.0)),
            InputEdgeKind::MouseMotion {
                pointer: InputPointerId::PRIMARY,
                delta: Vec2::new(4.0, 0.0),
            },
            InputEdgeKind::MouseMotion {
                pointer: InputPointerId::PRIMARY,
                delta: Vec2::new(2.0, 0.0),
            },
        ],
    );
    app.update_with_delta(STEP).unwrap();
    // Raw delta is (4 + 2) * -0.05 = -0.3 rad yaw; cursor(50, 0) must not be double-counted.
    assert_vec(
        camera_at(&app, entity).orientation() * Vec3::NEG_Z,
        Vec3::new(0.3_f32.sin(), 0.0, -0.3_f32.cos()),
    );

    // With look_damping > 0, rotation eases toward the target angle across frames.
    let mut damped_app = self::app();
    let damped = damped_app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d(),
            FlyCamera3d::default()
                .with_look_sensitivity(0.1)
                .with_look_damping(15.0),
        ))
        .id();
    send(
        &mut damped_app,
        WINDOW,
        InputSeatId::PRIMARY,
        [
            button(MouseButton::Right, Pressed, Vec2::ZERO),
            InputEdgeKind::MouseMotion {
                pointer: InputPointerId::PRIMARY,
                delta: Vec2::new(5.0, 0.0),
            },
            button(MouseButton::Right, Released, Vec2::ZERO),
        ],
    );
    damped_app.update_with_delta(STEP).unwrap();
    let x1 = (camera_at(&damped_app, damped).orientation() * Vec3::NEG_Z).x;
    assert!(x1 > 0.0 && x1 < 0.5_f32.sin());
    for _ in 0..20 {
        damped_app.update_with_delta(STEP).unwrap();
    }
    assert_vec(
        camera_at(&damped_app, damped).orientation() * Vec3::NEG_Z,
        Vec3::new(0.5_f32.sin(), 0.0, -0.5_f32.cos()),
    );
}

#[test]
fn fly_grab_cursor_locks_on_rmb_and_restores_on_release_and_capture_loss() {
    let mut app = app();
    let win_entity = app
        .world_mut()
        .unwrap()
        .spawn(Window::default().with_id(WindowId::new(WINDOW.get())))
        .id();
    let _cam = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d(),
            FlyCamera3d::default().with_grab_cursor_on_look(true),
        ))
        .id();

    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [button(MouseButton::Right, Pressed, Vec2::ZERO)],
    );
    app.update_with_delta(STEP).unwrap();
    let grabbed = *app.world().get::<CursorOptions>(win_entity).unwrap();
    assert!(!grabbed.visible);
    assert_eq!(grabbed.grab_mode, CursorGrabMode::Locked);

    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [button(MouseButton::Right, Released, Vec2::ZERO)],
    );
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        *app.world().get::<CursorOptions>(win_entity).unwrap(),
        CursorOptions::default()
    );

    // PointerCaptureLost (e.g. Escape) also releases look and restores CursorOptions.
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [button(MouseButton::Right, Pressed, Vec2::ZERO)],
    );
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<CursorOptions>(win_entity)
            .unwrap()
            .grab_mode,
        CursorGrabMode::Locked
    );
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [InputEdgeKind::PointerCaptureLost {
            pointer: InputPointerId::PRIMARY,
        }],
    );
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        *app.world().get::<CursorOptions>(win_entity).unwrap(),
        CursorOptions::default()
    );
}

#[test]
fn removing_or_disabling_the_last_camera_releases_its_cursor_grab() {
    for orbit in [false, true] {
        for retire in 0..4 {
            let mut app = app();
            let original = CursorOptions::default().with_grab_mode(CursorGrabMode::Confined);
            let world = app.world_mut().unwrap();
            world.register_disabling_component::<SuspendedCamera>();
            let window = world
                .spawn((
                    Window::default().with_id(WindowId::new(WINDOW.get())),
                    original,
                ))
                .id();
            let mut camera = world.spawn(Camera::pbr_3d());
            if orbit {
                camera.insert(OrbitCamera3d {
                    grab_cursor_on_drag: true,
                    ..Default::default()
                });
            } else {
                camera.insert(FlyCamera3d::default());
            }
            let camera = camera.id();

            send(
                &mut app,
                WINDOW,
                InputSeatId::PRIMARY,
                [button(MouseButton::Right, Pressed, Vec2::ZERO)],
            );
            app.step_fixed(STEP).unwrap();
            assert_eq!(
                app.world().get::<CursorOptions>(window),
                Some(&CursorOptions::locked_hidden())
            );

            let world = app.world_mut().unwrap();
            match retire {
                0 => assert!(world.despawn(camera)),
                1 if orbit => {
                    world.entity_mut(camera).remove::<OrbitCamera3d>();
                }
                1 => {
                    world.entity_mut(camera).remove::<FlyCamera3d>();
                }
                2 => {
                    world.entity_mut(camera).insert(Disabled);
                }
                _ => {
                    world.entity_mut(camera).insert(SuspendedCamera);
                }
            }
            app.step_fixed(STEP).unwrap();
            assert_eq!(
                app.world().get::<CursorOptions>(window),
                Some(&original),
                "orbit={orbit}, retirement={retire}"
            );
        }
    }
}

#[test]
fn fly_and_orbit_share_a_window_grab_until_the_last_holder_releases() {
    let mut app = app();
    let original = CursorOptions::default().with_grab_mode(CursorGrabMode::Confined);
    let world = app.world_mut().unwrap();
    let window = world
        .spawn((
            Window::default().with_id(WindowId::new(WINDOW.get())),
            original,
        ))
        .id();
    let fly = world.spawn((Camera::pbr_3d(), FlyCamera3d::default())).id();
    world.spawn((
        Camera::pbr_3d(),
        OrbitCamera3d {
            grab_cursor_on_drag: true,
            input_seat: Some(SEAT),
            ..Default::default()
        },
    ));
    for seat in [InputSeatId::PRIMARY, SEAT] {
        send(
            &mut app,
            WINDOW,
            seat,
            [button(MouseButton::Right, Pressed, Vec2::ZERO)],
        );
        app.update_with_delta(STEP).unwrap();
        assert_eq!(
            app.world().get::<CursorOptions>(window),
            Some(&CursorOptions::locked_hidden())
        );
    }
    app.world_mut().unwrap().despawn(fly);
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        app.world().get::<CursorOptions>(window),
        Some(&CursorOptions::locked_hidden())
    );
    send(
        &mut app,
        WINDOW,
        SEAT,
        [button(MouseButton::Right, Released, Vec2::ZERO)],
    );
    app.update_with_delta(STEP).unwrap();
    assert_eq!(app.world().get::<CursorOptions>(window), Some(&original));
}

#[test]
fn fly_wheel_scales_speed_only_while_looking_and_clamps_to_range() {
    let mut app = app();
    let cam = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d(),
            FlyCamera3d::default()
                .with_speed(10.0)
                .with_speed_range(2.0, 20.0)
                .with_speed_scroll_sensitivity(0.25),
        ))
        .id();

    // Scrolling while not looking leaves speed unchanged.
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [wheel(MouseWheelUnit::Lines, 2.0, Some(Vec2::ZERO))],
    );
    app.update_with_delta(STEP).unwrap();
    assert_eq!(app.world().get::<FlyCamera3d>(cam).unwrap().speed, 10.0);

    // Scrolling while RMB looking scales speed and respects max_speed.
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [
            button(MouseButton::Right, Pressed, Vec2::ZERO),
            wheel(MouseWheelUnit::Lines, 10.0, Some(Vec2::ZERO)),
        ],
    );
    app.update_with_delta(STEP).unwrap();
    assert_eq!(app.world().get::<FlyCamera3d>(cam).unwrap().speed, 20.0);

    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [wheel(MouseWheelUnit::Lines, -30.0, Some(Vec2::ZERO))],
    );
    app.update_with_delta(STEP).unwrap();
    assert_eq!(app.world().get::<FlyCamera3d>(cam).unwrap().speed, 2.0);
}

#[test]
fn spring_arm_max_lag_distance_bounds_pivot_separation() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let target = world.spawn(Transform::default()).id();
    let arm = SpringArm3d::new(Vec3::Z * 5.0)
        .with_follow_damping(2.0)
        .with_max_lag_distance(Some(1.5));
    let camera = world
        .spawn((Camera::pbr_3d(), arm, CameraFollowTarget(target)))
        .id();
    app.step_fixed(STEP).unwrap();

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(target)
        .unwrap()
        .translation = Vec3::X * 20.0;
    app.step_fixed(STEP).unwrap();

    let pose = camera_at(&app, camera);
    // Target jumped to x=20; with max_lag_distance=1.5, pivot must stay within 1.5 units of x=20.
    assert!(pose.translation.x >= 18.49 && pose.translation.x <= 20.0);
}

#[cfg(feature = "3d")]
#[test]
fn lens_focus_is_translation_invariant_at_large_world_coordinates() {
    use super::LensTrack;
    use nara_render_data_3d::DepthOfFieldSettings;

    let focus = |offset: Vec3| {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let target = world
            .spawn(Transform::from_translation(
                offset + Vec3::new(-1.0, 0.0, -1.0),
            ))
            .id();
        let camera = world
            .spawn((
                Camera::pbr_3d(),
                LensTrack {
                    focus_target: Some(target),
                },
                Transform {
                    translation: offset,
                    rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_4),
                    ..Transform::IDENTITY
                },
                DepthOfFieldSettings::default(),
            ))
            .id();
        app.update_with_delta(STEP).unwrap();
        app.world()
            .get::<DepthOfFieldSettings>(camera)
            .unwrap()
            .focus_distance
    };
    let origin = focus(Vec3::ZERO);
    let far = focus(Vec3::splat(1_000_000.0));
    assert!((origin - 2.0_f32.sqrt()).abs() < 1e-5, "origin={origin}");
    assert!((origin - far).abs() < 1e-5, "origin={origin}, far={far}");
}
