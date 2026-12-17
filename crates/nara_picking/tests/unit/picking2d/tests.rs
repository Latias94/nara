use std::time::Duration;

use nara_app::{App, CoreStage::First, RuntimeInstance};
use nara_core::Vec2;
use nara_ecs::{IntoScheduleConfigs, ResMut, World, bevy_ecs::message::Messages};
use nara_input::{
    ButtonTransitionPhase, InputEdge, InputEdgeKind, InputFrame, InputPlugin, InputPointerId,
    InputSeatId, InputSet, InputWindowEvent, InputWindowId, MouseButton, TouchPhase,
};
use nara_render_data::RenderLayers;
use nara_render_frame::{
    Color, ExtractedView, ExtractedViews, RenderTarget, RenderViewId, ViewLoadOp, ViewMapping2d,
    ViewportRect, WorldInputMapping2d, build_render_frame_packet_with_world_canvas,
    runtime_integration::publish_presented_world_frame,
};
use nara_scene::spatial::{SpatialPlugin, Transform2d, Visibility};
use nara_window::{Window, WindowResolution};

use nara_render_2d::sprite::Sprite;

use super::*;

fn mapping_2d(origin: Vec2, viewport: ViewportRect) -> ViewMapping2d {
    // World origin at viewport center, 1 physical pixel == 1 world unit (+Y up).
    ViewMapping2d::orthographic(
        nara_core::Mat3::from_translation(origin),
        viewport.physical_height as f32,
        viewport,
    )
    .unwrap()
}

fn consume_blocked_edge(mut input: ResMut<InputFrame>) {
    for index in 0..input.edges().len() {
        if matches!(
            input.edges()[index].kind,
            InputEdgeKind::PointerButton {
                position: Some(pos),
                ..
            } if pos == Vec2::new(10.0, 10.0)
        ) {
            input.consume(index);
        }
    }
}

fn press(position: Vec2) -> InputEdgeKind {
    InputEdgeKind::PointerButton {
        pointer: InputPointerId::PRIMARY,
        button: MouseButton::Left,
        phase: ButtonTransitionPhase::Pressed,
        position: Some(position),
    }
}

fn release(position: Vec2) -> InputEdgeKind {
    InputEdgeKind::PointerButton {
        pointer: InputPointerId::PRIMARY,
        button: MouseButton::Left,
        phase: ButtonTransitionPhase::Released,
        position: Some(position),
    }
}

fn queue_inputs(world: &mut World, kinds: impl IntoIterator<Item = InputEdgeKind>) {
    world.resource_mut::<Messages<InputEdge>>().write_batch(
        kinds
            .into_iter()
            .map(|kind| InputEdge::new(InputWindowId::PRIMARY, InputSeatId::PRIMARY, kind)),
    );
}

#[test]
fn stationary_2d_pointer_enters_when_a_new_camera_mapping_covers_it() {
    use PointerPickEvent2d as Event;

    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let generation = runtime.generation();
    runtime.finish().unwrap();
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, InputPlugin, RayPick2dPlugin))
        .unwrap();
    let window = Window {
        resolution: WindowResolution::new(100, 100),
        focused: true,
        ..Default::default()
    };
    let world = app.world_mut().unwrap();
    world.spawn(window.clone());
    let camera = world.spawn_empty().id();
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::splat(10.0), Color::WHITE),
            Transform2d::IDENTITY,
            Pickable2d,
        ))
        .id();
    let view = RenderViewId::try_acquire().unwrap();
    let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
    let present = |app: &mut App, frame, offset| {
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            id: view,
            camera_entity: camera,
            target: RenderTarget::PrimaryWindow,
            viewport,
            mapping: mapping_2d(offset, viewport).into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let packet = build_render_frame_packet_with_world_canvas(
            generation,
            frame,
            Some(window.id),
            [&window],
            &views,
            None,
        )
        .unwrap()
        .unwrap();
        publish_presented_world_frame(
            app.world_mut().unwrap(),
            &packet,
            Some(WorldInputMapping2d::identity()),
        );
    };
    let center = Vec2::splat(50.0);
    present(&mut app, 1, Vec2::X * 25.0);
    assert!(
        send(
            &mut app,
            true,
            [InputEdgeKind::PointerMoved {
                pointer: InputPointerId::PRIMARY,
                position: center
            }]
        )
        .is_empty()
    );
    present(&mut app, 2, Vec2::ZERO);
    assert!(
        matches!(send(&mut app, false, []).as_slice(), [Event::Over(pick)] if pick.hit.entity == sprite && pick.logical_position == center)
    );
    assert!(send(&mut app, true, []).is_empty());
    present(&mut app, 3, Vec2::X * 25.0);
    assert!(
        matches!(send(&mut app, true, []).as_slice(), [Event::Out(pick)] if pick.hit.entity == sprite && pick.logical_position == center)
    );
}

fn send(
    app: &mut App,
    exact: bool,
    kinds: impl IntoIterator<Item = InputEdgeKind>,
) -> Vec<PointerPickEvent2d> {
    queue_inputs(app.world_mut().unwrap(), kinds);
    if exact {
        app.step_fixed(Duration::from_millis(17)).unwrap();
    } else {
        app.update_with_delta(Duration::from_millis(17)).unwrap();
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<PointerPickEvent2d>>()
        .drain()
        .collect()
}

#[test]
fn ray_pick_2d_replays_focus_from_the_start_of_the_frame() {
    use nara_window::{PrimaryWindow, WindowEvent, WindowPlugin, push_window_driver_event};

    for focused in [true, false] {
        let window = Window {
            resolution: WindowResolution::new(100, 100),
            focused,
            ..Default::default()
        };
        let mut app = App::new();
        app.add_plugins((
            WindowPlugin {
                primary_window: Some(window.clone()),
            },
            SpatialPlugin,
            InputPlugin,
            RayPick2dPlugin,
        ))
        .unwrap();
        let world = app.world_mut().unwrap();
        let window_entity = world
            .query_filtered::<Entity, With<PrimaryWindow>>()
            .single(world)
            .unwrap();
        let camera = world.spawn_empty().id();
        let sprite = world
            .spawn((
                Sprite::from_color(Vec2::splat(80.0), Color::WHITE),
                Transform2d::IDENTITY,
                Pickable2d,
            ))
            .id();
        let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::PrimaryWindow,
            viewport,
            mapping: mapping_2d(Vec2::ZERO, viewport).into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let mut runtime = RuntimeInstance::start(app).unwrap();
        runtime.drive(Duration::ZERO).unwrap();
        let packet = build_render_frame_packet_with_world_canvas(
            runtime.generation(),
            1,
            Some(window.id),
            [&window],
            &views,
            None,
        )
        .unwrap()
        .unwrap();
        runtime
            .apply_command(move |world: &mut World| {
                publish_presented_world_frame(
                    world,
                    &packet,
                    Some(WorldInputMapping2d::identity()),
                );
            })
            .unwrap();

        let before = Vec2::new(45.0, 50.0);
        let after = Vec2::new(55.0, 50.0);
        let focus_edge = InputEdgeKind::Window(InputWindowEvent::Focused(!focused));
        let kinds = if focused {
            vec![press(before), focus_edge]
        } else {
            vec![
                press(before),
                release(before),
                focus_edge,
                press(after),
                release(after),
            ]
        };
        runtime
            .with_driver_scope(|scope| {
                scope.apply_command(move |world: &mut World| queue_inputs(world, kinds));
                push_window_driver_event(
                    scope,
                    WindowEvent::Focused {
                        window_id: window.id,
                        focused: !focused,
                    },
                )
                .unwrap();
            })
            .unwrap();
        runtime.drive(Duration::ZERO).unwrap();
        assert_eq!(
            runtime
                .world()
                .get::<Window>(window_entity)
                .unwrap()
                .focused,
            !focused
        );
        let downs: Vec<_> = runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world
                        .resource_mut::<Messages<PointerPickEvent2d>>()
                        .drain()
                        .filter_map(|event| match event {
                            PointerPickEvent2d::Down { pick, .. } => Some(pick.hit),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                })
            })
            .unwrap()
            .output;
        assert_eq!(downs.len(), 1);
        assert_eq!(downs[0].entity, sprite);
        assert_eq!(
            downs[0].screen_position,
            if focused { before } else { after }
        );
        runtime.finish().unwrap();
    }
}

#[test]
fn ray_pick_2d_plugin_routes_presses_respects_ui_layers_dpi_and_stale_windows() {
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let generation = runtime.generation();
    runtime.finish().unwrap();

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, InputPlugin, RayPick2dPlugin))
        .unwrap();
    app.add_systems(First, consume_blocked_edge.in_set(InputSet::RouteUi))
        .unwrap();

    let world = app.world_mut().unwrap();
    // 200x200 physical window at 2x DPI => 100x100 logical coordinates.
    let window = Window {
        resolution: WindowResolution::new(200, 200).with_scale_factor(2.0),
        focused: true,
        ..Default::default()
    };
    world.spawn(window.clone());

    let base_camera = world.spawn(RenderLayers::layer(0)).id();
    let overlay_camera = world.spawn(RenderLayers::layer(1)).id();
    let base_view = RenderViewId::try_acquire().unwrap();
    let overlay_view = RenderViewId::try_acquire().unwrap();

    let bottom = world
        .spawn((
            Sprite::from_color(Vec2::splat(200.0), Color::WHITE).with_layer(0),
            Transform2d::IDENTITY,
            Pickable2d,
        ))
        .id();
    let top = world
        .spawn((
            Sprite::from_color(Vec2::splat(80.0), Color::WHITE).with_layer(2),
            Transform2d::IDENTITY,
            Pickable2d,
        ))
        .id();
    // Hidden sprite above `top` must be ignored.
    world.spawn((
        Sprite::from_color(Vec2::splat(200.0), Color::WHITE).with_layer(9),
        Transform2d::IDENTITY,
        Visibility::Hidden,
        Pickable2d,
    ));
    // Overlay sprite on layer 1, only visible in `overlay_view` covering the right half.
    let overlay_sprite = world
        .spawn((
            Sprite::from_color(Vec2::splat(100.0), Color::WHITE),
            Transform2d::IDENTITY,
            RenderLayers::layer(1),
            Pickable2d,
        ))
        .id();

    let full_vp = ViewportRect::new(0, 0, 200, 200).unwrap();
    let right_vp = ViewportRect::new(100, 0, 100, 200).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        id: base_view,
        camera_entity: base_camera,
        target: RenderTarget::PrimaryWindow,
        viewport: full_vp,
        mapping: mapping_2d(Vec2::ZERO, full_vp).into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    views.push(ExtractedView {
        id: overlay_view,
        camera_entity: overlay_camera,
        target: RenderTarget::PrimaryWindow,
        viewport: right_vp,
        mapping: mapping_2d(Vec2::ZERO, right_vp).into(),
        order: 1,
        load: ViewLoadOp::Load,
    });
    let packet = build_render_frame_packet_with_world_canvas(
        generation,
        1,
        Some(window.id),
        [&window],
        &views,
        None,
    )
    .unwrap()
    .unwrap();
    assert!(packet.presentation_stamp().submission_id.is_none());
    publish_presented_world_frame(world, &packet, Some(WorldInputMapping2d::identity()));
    app.step_fixed(Duration::from_millis(17)).unwrap();

    let downs = |events: Vec<PointerPickEvent2d>| -> Vec<RayPickHit2d> {
        events
            .into_iter()
            .filter_map(|event| match event {
                PointerPickEvent2d::Down { pick, .. } => Some(pick.hit),
                _ => None,
            })
            .collect()
    };

    // 1. Left half center (logical 45, 50 => physical 90, 100 => world (-10, 0)) hits `top`
    // and emits the full Over -> Down -> Up -> Click lifecycle.
    let events = send(
        &mut app,
        false,
        [press(Vec2::new(45.0, 50.0)), release(Vec2::new(45.0, 50.0))],
    );
    assert!(matches!(
        events.as_slice(),
        [
            PointerPickEvent2d::Over(_),
            PointerPickEvent2d::Down { .. },
            PointerPickEvent2d::Up { .. },
            PointerPickEvent2d::Click { .. },
        ]
    ));
    let hit = events[1].pick().hit;
    assert_eq!(hit.entity, top);
    assert_eq!(hit.camera, base_camera);
    assert_eq!(hit.view, base_view);
    assert_eq!(hit.screen_position, Vec2::new(90.0, 100.0));
    assert!((hit.world_position - Vec2::new(-10.0, 0.0)).length() < 1e-3);

    // 2. Outer left (logical 15, 50 => physical 30, 100 => world (-70, 0)) hits `bottom` via touch.
    let hits = downs(send(
        &mut app,
        true,
        [InputEdgeKind::Touch {
            id: 7,
            phase: TouchPhase::Started,
            position: Vec2::new(15.0, 50.0),
            force: None,
        }],
    ));
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entity, bottom);

    // 3. Right half (logical 75, 50 => physical 150, 100) is covered by `overlay_view` (layer 1).
    let hits = downs(send(
        &mut app,
        false,
        [press(Vec2::new(75.0, 50.0)), release(Vec2::new(75.0, 50.0))],
    ));
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entity, overlay_sprite);
    assert_eq!(hits[0].camera, overlay_camera);
    assert_eq!(hits[0].view, overlay_view);

    // 4. UI-consumed edge at (10, 10) emits no Down/Click, whereas an unconsumed press at the
    // neighboring point (12, 10) hits `bottom`.
    let hits = downs(send(
        &mut app,
        false,
        [press(Vec2::new(10.0, 10.0)), release(Vec2::new(10.0, 10.0))],
    ));
    assert!(hits.is_empty());
    let hits = downs(send(
        &mut app,
        false,
        [press(Vec2::new(12.0, 10.0)), release(Vec2::new(12.0, 10.0))],
    ));
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entity, bottom);

    // 4b. Dragging beyond the drag threshold emits Drag + Up without Click, and focus loss cancels.
    let drag_events = send(
        &mut app,
        false,
        [
            press(Vec2::new(45.0, 50.0)),
            InputEdgeKind::PointerMoved {
                pointer: InputPointerId::PRIMARY,
                position: Vec2::new(52.0, 50.0),
            },
            release(Vec2::new(52.0, 50.0)),
        ],
    );
    assert!(drag_events.iter().any(
        |event| matches!(event, PointerPickEvent2d::Drag { pick, .. } if pick.hit.entity == top)
    ));
    assert!(
        !drag_events
            .iter()
            .any(|event| matches!(event, PointerPickEvent2d::Click { .. }))
    );

    // 5. Window focus loss cancels hover/press and blocks picking; resize marks frame stale.
    let events = send(
        &mut app,
        true,
        [
            InputEdgeKind::Window(InputWindowEvent::Focused(false)),
            press(Vec2::new(45.0, 50.0)),
            release(Vec2::new(45.0, 50.0)),
        ],
    );
    assert!(downs(events).is_empty());
    let point = Vec2::new(45.0, 50.0);
    assert!(downs(send(&mut app, true, [press(point), release(point)])).is_empty());
    let hits = downs(send(
        &mut app,
        false,
        [
            InputEdgeKind::Window(InputWindowEvent::Focused(true)),
            InputEdgeKind::Window(InputWindowEvent::Resized {
                logical_size: Vec2::new(120.0, 100.0),
            }),
            press(Vec2::new(45.0, 50.0)),
            release(Vec2::new(45.0, 50.0)),
        ],
    ));
    assert!(hits.is_empty());
}
