use std::time::Duration;

use nara_app::{App, CoreStage, FrameIntent, RuntimeTimeSettings};
use nara_asset::AssetPlugin;
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::{Entity, IntoScheduleConfigs, Query, ResMut};
use nara_input::{
    ButtonTransitionPhase::{Pressed, Released},
    InputEdge, InputEdgeKind, InputFrame, InputPlugin, InputPointerId, InputSeatId, InputSet,
    InputWindowEvent, InputWindowId, KeyCode, MouseButton, MouseWheelUnit, TouchPhase,
};
use nara_render_core::RenderTarget;
use nara_scene::spatial::{ChildOf, GlobalTransform3d, Spatial3dPlugin, Transform3d, Visibility};
use nara_window::{PrimaryWindowId, WindowId};

use crate::{Camera3d, Render3dPlugin};

use super::{CameraRig3dPlugin, FlyCamera3d, FlyCameraCommand3d, OrbitCamera3d, SpringArmCamera3d};

#[cfg(feature = "physics")]
mod collision;

const WINDOW: InputWindowId = InputWindowId::new(11);
const OTHER_WINDOW: InputWindowId = InputWindowId::new(12);
const SEAT: InputSeatId = InputSeatId::new(3);
const STEP: Duration = Duration::from_millis(40);

fn app() -> App {
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.add_plugin(InputPlugin).unwrap();
    app.add_plugin(Spatial3dPlugin).unwrap();
    app.add_plugin(Render3dPlugin).unwrap();
    app.add_plugin(CameraRig3dPlugin).unwrap();
    app.insert_resource(PrimaryWindowId(WindowId::new(WINDOW.get())))
        .unwrap();
    app
}

fn camera_at(app: &App, entity: Entity) -> Transform3d {
    let pose = *app.world().get::<Transform3d>(entity).unwrap();
    let world = app.world().get::<GlobalTransform3d>(entity).unwrap();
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
    let mut pose = Transform3d {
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
fn fly_wraps_large_finite_look_deltas_and_ignores_nonfinite_look() {
    use std::f32::consts::TAU;

    let fly = FlyCamera3d::default();
    for delta in [f32::MAX, -f32::MAX] {
        let mut pose = Transform3d {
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
    let mut fly = FlyCamera3d::default();
    fly.input_seat = Some(SEAT);
    fly.speed = 10.0;
    fly.boost_multiplier = 2.0;
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Camera3d::default(), fly))
        .id();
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
    let fly = FlyCamera3d::default();
    let distance = fly.speed * STEP.as_secs_f32();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Camera3d::default(), fly))
        .id();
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
            Camera3d {
                target: RenderTarget::Window(WindowId::new(OTHER_WINDOW.get())),
                ..Default::default()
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
        .spawn((Camera3d::default(), FlyCamera3d::default()))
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
    assert_eq!(camera_at(&app, entity), Transform3d::IDENTITY);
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
    assert_eq!(camera_at(&app, entity), Transform3d::IDENTITY);
}

fn orbit_fixture() -> (App, Entity, Entity) {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform3d::from_translation(Vec3::X)).id();
    let target = world
        .spawn((
            Transform3d::from_translation(Vec3::Y * 2.0),
            ChildOf(parent),
        ))
        .id();
    let mut orbit = OrbitCamera3d::default();
    orbit.target = Some(target);
    orbit.pitch_limit = 0.5;
    orbit.pan_sensitivity = 0.01;
    orbit.distance = 10.0;
    let camera = world.spawn((Camera3d::default(), orbit)).id();
    (app, parent, camera)
}

#[test]
fn orbit_pan_persists_with_a_hierarchical_target_and_pitch_stays_clamped() {
    let (mut app, parent, camera) = orbit_fixture();
    app.add_systems(
        CoreStage::Update,
        move |mut transforms: Query<&mut Transform3d>| {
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
    assert_eq!(orbit.pitch, 0.5);
    assert_vec(orbit.focus, -Vec3::X * 0.5);
    let pose = camera_at(&app, camera);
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
    let orbit = app.world().get::<OrbitCamera3d>(camera).unwrap();
    let actual = camera_at(&app, camera).translation.z;
    assert!(actual < 10.0 && actual > orbit.distance);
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
    assert_eq!(
        app.world().get::<OrbitCamera3d>(camera).unwrap().distance,
        10.0
    );
    send(
        &mut app,
        WINDOW,
        InputSeatId::PRIMARY,
        [cursor(Vec2::Y), scroll()],
    );
    app.step_fixed(STEP).unwrap();
    assert!(app.world().get::<OrbitCamera3d>(camera).unwrap().distance < 10.0);
}

#[test]
fn hidden_rigs_hold_their_pose_and_discard_held_controls() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let target = world.spawn(Transform3d::IDENTITY).id();
    let mut orbit = OrbitCamera3d::default();
    orbit.target = Some(target);
    let cameras = [
        world
            .spawn((Camera3d::default(), FlyCamera3d::default()))
            .id(),
        world.spawn((Camera3d::default(), orbit)).id(),
        world
            .spawn((Camera3d::default(), SpringArmCamera3d::new(target, Vec3::Z)))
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
    world.get_mut::<Transform3d>(target).unwrap().translation = Vec3::X;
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
    let target = world.spawn(Transform3d::default()).id();
    let mut arm = SpringArmCamera3d::new(target, Vec3::Z * 5.0);
    arm.pivot_offset = Vec3::Y;
    let camera = world.spawn((Camera3d::default(), arm)).id();
    app.step_fixed(STEP).unwrap();
    assert_vec(
        camera_at(&app, camera).translation,
        Vec3::new(0.0, 1.0, 5.0),
    );
    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(target)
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
fn spring_follow_uses_virtual_delta_and_supports_exact_steps_without_physics() {
    assert_vec(spring_follow(&[STEP * 2]), spring_follow(&[STEP, STEP]));
}
