use std::{num::NonZeroU32, time::Duration};

use nara_app::{App, RuntimeInstance};
use nara_core::{Vec2, Vec3};
use nara_input::{
    ButtonTransitionPhase, InputEdge, InputEdgeKind, InputPlugin, InputPointerId, InputSeatId,
    InputWindowId, MouseButton, MouseWheelUnit, TouchPhase,
};
use nara_render_2d::FlatViewPlugin;
use nara_render_data::Camera;
use nara_render_frame::{
    ExtractedViews, RenderPlugin, ViewportRect, WorldInputMapping2d,
    build_render_frame_packet_with_world_canvas,
    runtime_integration::publish_presented_world_frame,
};
use nara_scene::spatial::{SpatialPlugin, Transform};
use nara_window::{PrimaryWindowId, Window, WindowResolution};

use nara_camera_rig::{CameraInputTarget, CameraRigPlugin, FlyCamera3d};

#[test]
fn split_viewports_route_motion_and_wheel_to_their_own_rigs_on_one_seat() {
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let generation = runtime.generation();
    runtime.finish().unwrap();

    let mut app = App::new();
    app.add_plugins((
        InputPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        CameraRigPlugin,
    ))
    .unwrap();
    let window = Window {
        resolution: WindowResolution::new(200, 100),
        focused: true,
        ..Default::default()
    };
    app.insert_resource(PrimaryWindowId(window.id)).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(window.clone());
    let left = world
        .spawn(Camera {
            viewport: ViewportRect::new(0, 0, 100, 100),
            projection: nara_render_data::CameraProjection::Orthographic {
                height: 100.,
                zoom: 1.,
                near: 0.1,
                far: 1000.,
            },
            ..Default::default()
        })
        .id();
    let right = world
        .spawn((
            Camera {
                viewport: ViewportRect::new(100, 0, 100, 100),
                ..Camera::pbr_3d()
            },
            FlyCamera3d::default()
                .with_speed(10.0)
                .with_look_sensitivity(0.01),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let views = world.resource::<ExtractedViews>();
    let view_id = |camera| {
        views
            .as_slice()
            .iter()
            .find(|view| view.camera_entity == camera)
            .unwrap()
            .id
    };
    let (left_view, right_view) = (view_id(left), view_id(right));
    let packet = build_render_frame_packet_with_world_canvas(
        generation,
        1,
        Some(window.id),
        [&window],
        views,
        None,
    )
    .unwrap()
    .unwrap();
    publish_presented_world_frame(world, &packet, Some(WorldInputMapping2d::identity()));
    for (camera, view) in [(left, left_view), (right, right_view)] {
        world.entity_mut(camera).insert(CameraInputTarget::viewport(
            window.id,
            InputSeatId::PRIMARY,
            view,
        ));
    }
    let send = |app: &mut App, edges: [InputEdgeKind; 4]| {
        let world = app.world_mut().unwrap();
        for kind in edges {
            world.write_message(InputEdge::new(
                InputWindowId::new(window.id.get()),
                InputSeatId::PRIMARY,
                kind,
            ));
        }
        app.step_fixed_batch(Duration::from_millis(16), NonZeroU32::new(3).unwrap())
            .unwrap();
    };
    let button = |button, phase, x| InputEdgeKind::PointerButton {
        pointer: InputPointerId::PRIMARY,
        button,
        phase,
        position: Some(Vec2::new(x, 50.0)),
    };
    let motion = InputEdgeKind::MouseMotion {
        pointer: InputPointerId::PRIMARY,
        delta: Vec2::new(10.0, 0.0),
    };
    let wheel = |x| InputEdgeKind::Wheel {
        pointer: InputPointerId::PRIMARY,
        delta: Vec2::Y,
        unit: MouseWheelUnit::Lines,
        phase: TouchPhase::Moved,
        position: Some(Vec2::new(x, 50.0)),
    };
    let left_shot = |app: &App| {
        let view = app
            .world()
            .resource::<ExtractedViews>()
            .as_slice()
            .iter()
            .find(|view| view.id == left_view)
            .unwrap();
        let center = view.viewport_to_world(Vec2::splat(50.0)).unwrap();
        let edge = view.viewport_to_world(Vec2::new(90.0, 50.0)).unwrap();
        (center, edge - center)
    };

    let active = ButtonTransitionPhase::Pressed;
    let release = ButtonTransitionPhase::Released;
    send(
        &mut app,
        [
            button(MouseButton::Middle, active, 50.0),
            motion.clone(),
            wheel(50.0),
            button(MouseButton::Middle, release, 150.0),
        ],
    );
    let right_pose = *app.world().get::<Transform>(right).unwrap();
    assert_eq!(right_pose, Transform::IDENTITY);
    app.update_with_delta(Duration::ZERO).unwrap();
    let (center, half_width_sample) = left_shot(&app);
    assert!(center.abs_diff_eq(Vec2::new(-10.0, 0.0), 1e-4));
    assert!(half_width_sample.abs_diff_eq(Vec2::X * (40.0 / 0.12_f32.exp()), 1e-4));

    send(
        &mut app,
        [
            button(MouseButton::Right, active, 150.0),
            motion.clone(),
            wheel(150.0),
            InputEdgeKind::PointerMoved {
                pointer: InputPointerId::PRIMARY,
                position: Vec2::new(140.0, 50.0),
            },
        ],
    );
    let right_pose = app.world().get::<Transform>(right).unwrap();
    assert!(
        (right_pose.orientation() * Vec3::NEG_Z)
            .abs_diff_eq(nara_core::Quat::from_rotation_y(-0.1) * Vec3::NEG_Z, 1e-5)
    );
    assert!(
        (app.world().get::<FlyCamera3d>(right).unwrap().speed - 10.0 * 0.15_f32.exp()).abs() < 1e-5
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(left_shot(&app), (center, half_width_sample));

    send(
        &mut app,
        [
            button(MouseButton::Middle, active, 50.0),
            motion,
            wheel(50.0),
            button(MouseButton::Middle, release, 50.0),
        ],
    );
    let right_pose = app.world().get::<Transform>(right).unwrap();
    assert!(
        (right_pose.orientation() * Vec3::NEG_Z)
            .abs_diff_eq(nara_core::Quat::from_rotation_y(-0.2) * Vec3::NEG_Z, 1e-5)
    );
    assert!(
        (app.world().get::<FlyCamera3d>(right).unwrap().speed - 10.0 * 0.30_f32.exp()).abs() < 1e-5
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(left_shot(&app), (center, half_width_sample));

    // Releasing a cross-viewport drag outside the rig's viewport must clear held movement keys
    // so movement does not leak after capture ends without a subsequent PointerMoved edge.
    let key = |code: nara_input::KeyCode, phase: ButtonTransitionPhase| InputEdgeKind::Key {
        key: code,
        phase,
    };
    let before_cross_release = *app.world().get::<Transform>(right).unwrap();
    send(
        &mut app,
        [
            button(MouseButton::Right, active, 150.0),
            key(nara_input::KeyCode::KeyW, active),
            InputEdgeKind::PointerMoved {
                pointer: InputPointerId::PRIMARY,
                position: Vec2::new(50.0, 50.0),
            },
            button(MouseButton::Right, release, 50.0),
        ],
    );
    let after_release = *app.world().get::<Transform>(right).unwrap();
    assert_eq!(after_release.translation, before_cross_release.translation);
    // Advancing another frame with no new pointer movement must keep the rig stationary.
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert_eq!(
        app.world().get::<Transform>(right).unwrap().translation,
        after_release.translation
    );
}
