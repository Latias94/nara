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

#[test]
fn application_suspended_and_viewport_metrics_changed_clear_stuck_camera_inputs() {
    use nara_input::{InputWindowEvent, KeyCode};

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
    let win_a = Window {
        resolution: WindowResolution::new(200, 100),
        focused: true,
        ..Default::default()
    };
    let win_b = Window {
        id: nara_window::WindowId::new(2),
        resolution: WindowResolution::new(200, 100),
        focused: true,
        ..Default::default()
    };
    app.insert_resource(PrimaryWindowId(win_a.id)).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(win_a.clone());
    world.spawn(win_b.clone());
    let cam_a = world
        .spawn((
            Camera {
                viewport: ViewportRect::new(0, 0, 200, 100),
                ..Camera::pbr_3d()
            },
            FlyCamera3d::default()
                .with_speed(10.0)
                .with_move_damping(0.0)
                .with_look_sensitivity(0.01),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let views = world.resource::<ExtractedViews>();
    let view_a = views
        .as_slice()
        .iter()
        .find(|v| v.camera_entity == cam_a)
        .unwrap()
        .id;
    let packet_a = build_render_frame_packet_with_world_canvas(
        generation,
        1,
        Some(win_a.id),
        [&win_a],
        views,
        None,
    )
    .unwrap()
    .unwrap();
    publish_presented_world_frame(world, &packet_a, Some(WorldInputMapping2d::identity()));
    world.entity_mut(cam_a).insert(CameraInputTarget::viewport(
        win_a.id,
        InputSeatId::PRIMARY,
        view_a,
    ));
    let cam_b = world
        .spawn((
            Camera {
                target: nara_render_data::RenderTarget::Window(win_b.id),
                viewport: ViewportRect::new(0, 0, 200, 100),
                ..Camera::pbr_3d()
            },
            FlyCamera3d::default()
                .with_speed(10.0)
                .with_move_damping(0.0)
                .with_look_sensitivity(0.01),
            CameraInputTarget::window(win_b.id, InputSeatId::PRIMARY),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();

    let push = |app: &mut App, window: nara_window::WindowId, kind: InputEdgeKind| {
        app.world_mut().unwrap().write_message(InputEdge::new(
            InputWindowId::new(window.get()),
            InputSeatId::PRIMARY,
            kind,
        ));
    };

    // Start dragging & holding W on both windows.
    for win in [win_a.id, win_b.id] {
        push(
            &mut app,
            win,
            InputEdgeKind::PointerButton {
                pointer: InputPointerId::PRIMARY,
                button: MouseButton::Right,
                phase: ButtonTransitionPhase::Pressed,
                position: Some(Vec2::new(50.0, 50.0)),
            },
        );
        push(
            &mut app,
            win,
            InputEdgeKind::Key {
                key: KeyCode::KeyW,
                phase: ButtonTransitionPhase::Pressed,
            },
        );
    }
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert!(app.world().get::<Transform>(cam_a).unwrap().translation.z < 0.0);
    assert!(app.world().get::<Transform>(cam_b).unwrap().translation.z < 0.0);

    // ViewportMetricsChanged on win_a cancels win_a's pointer drag so a jumped cursor causes zero rotation.
    let rot_a_before = app.world().get::<Transform>(cam_a).unwrap().rotation;
    push(
        &mut app,
        win_a.id,
        InputEdgeKind::Window(InputWindowEvent::ViewportMetricsChanged {
            geometry_revision: 2,
            logical_width: 200.0,
            logical_height: 100.0,
            usable_min: [0.0, 0.0],
            usable_max: [200.0, 100.0],
        }),
    );
    push(
        &mut app,
        win_a.id,
        InputEdgeKind::PointerMoved {
            pointer: InputPointerId::PRIMARY,
            position: Vec2::new(180.0, 90.0),
        },
    );
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world().get::<Transform>(cam_a).unwrap().rotation,
        rot_a_before
    );

    // Re-arm drag on win_a, then send ApplicationSuspended on win_a only -> MUST clear BOTH win_a and win_b!
    push(
        &mut app,
        win_a.id,
        InputEdgeKind::PointerButton {
            pointer: InputPointerId::PRIMARY,
            button: MouseButton::Right,
            phase: ButtonTransitionPhase::Pressed,
            position: Some(Vec2::new(50.0, 50.0)),
        },
    );
    push(
        &mut app,
        win_a.id,
        InputEdgeKind::Window(InputWindowEvent::ApplicationSuspended),
    );
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let pose_a_suspended = *app.world().get::<Transform>(cam_a).unwrap();
    let pose_b_suspended = *app.world().get::<Transform>(cam_b).unwrap();

    // Subsequent frame with moved pointers and no pressed buttons must keep BOTH cameras stationary.
    for win in [win_a.id, win_b.id] {
        push(
            &mut app,
            win,
            InputEdgeKind::PointerMoved {
                pointer: InputPointerId::PRIMARY,
                position: Vec2::new(190.0, 10.0),
            },
        );
    }
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert_eq!(
        *app.world().get::<Transform>(cam_a).unwrap(),
        pose_a_suspended
    );
    assert_eq!(
        *app.world().get::<Transform>(cam_b).unwrap(),
        pose_b_suspended
    );
}

#[test]
fn viewport_resize_scale_and_metrics_events_clear_held_movement_keys() {
    use nara_input::{InputWindowEvent, KeyCode};

    let events = [
        InputWindowEvent::ViewportMetricsChanged {
            geometry_revision: 2,
            logical_width: 200.0,
            logical_height: 100.0,
            usable_min: [0.0, 0.0],
            usable_max: [200.0, 100.0],
        },
        InputWindowEvent::Resized {
            logical_size: Vec2::new(300.0, 150.0),
        },
        InputWindowEvent::ScaleFactorChanged { scale_factor: 2.0 },
    ];

    for event in events {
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
        let cam = world
            .spawn((
                Camera {
                    viewport: ViewportRect::new(0, 0, 200, 100),
                    ..Camera::pbr_3d()
                },
                FlyCamera3d::default()
                    .with_speed(10.0)
                    .with_move_damping(0.0)
                    .with_look_sensitivity(0.01),
            ))
            .id();
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        let views = world.resource::<ExtractedViews>();
        let view = views
            .as_slice()
            .iter()
            .find(|v| v.camera_entity == cam)
            .unwrap()
            .id;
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
        world.entity_mut(cam).insert(CameraInputTarget::viewport(
            window.id,
            InputSeatId::PRIMARY,
            view,
        ));
        app.update_with_delta(Duration::ZERO).unwrap();

        let push = |app: &mut App, kind: InputEdgeKind| {
            app.world_mut().unwrap().write_message(InputEdge::new(
                InputWindowId::new(window.id.get()),
                InputSeatId::PRIMARY,
                kind,
            ));
        };

        // Hold RMB + W inside the viewport rig and verify forward motion starts.
        push(
            &mut app,
            InputEdgeKind::PointerButton {
                pointer: InputPointerId::PRIMARY,
                button: MouseButton::Right,
                phase: ButtonTransitionPhase::Pressed,
                position: Some(Vec2::new(50.0, 50.0)),
            },
        );
        push(
            &mut app,
            InputEdgeKind::Key {
                key: KeyCode::KeyW,
                phase: ButtonTransitionPhase::Pressed,
            },
        );
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        let moved = *app.world().get::<Transform>(cam).unwrap();
        assert!(
            moved.translation.z < 0.0,
            "viewport camera must move while holding RMB+W before {event:?}"
        );

        // Firing ViewportMetricsChanged / Resized / ScaleFactorChanged without releasing W
        // or moving the pointer must clear held movement keys and stop immediately.
        push(&mut app, InputEdgeKind::Window(event));
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert_eq!(
            *app.world().get::<Transform>(cam).unwrap(),
            moved,
            "held movement must stop immediately on {event:?}"
        );

        // Subsequent frames without new key presses must remain stationary.
        app.update_with_delta(Duration::from_millis(100)).unwrap();
        assert_eq!(
            *app.world().get::<Transform>(cam).unwrap(),
            moved,
            "held movement must stay cleared after {event:?}"
        );
    }
}
