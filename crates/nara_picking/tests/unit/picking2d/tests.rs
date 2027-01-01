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
};
use nara_scene::spatial::{SpatialPlugin, Transform, Visibility};
use nara_window::{Window, WindowResolution};

use nara_render_2d::sprite::Sprite;

use super::coverage::mask_contains_point;
use super::*;
use nara_asset::{
    TextureRef, TileGridProjection2d,
    image::{ImageAsset, ImageFormat},
};
use nara_ecs::With;
use nara_render_2d::sprite::PainterHierarchyIndex;
use nara_render_data::ClipMask2d;
use nara_render_frame::PresentedSpritePicks2d;
use nara_scene::spatial::{ChildOf, GlobalRenderOrder2d, GlobalTransform, RenderOrder2d};

#[path = "tests/audit_regressions.rs"]
mod audit_regressions;

fn publish_presented_world_frame(
    world: &mut World,
    packet: &nara_render_frame::RenderFramePacket,
    mapping: Option<WorldInputMapping2d>,
) {
    let mut history = world.resource_mut::<crate::OriginHistory>();
    if packet.views().iter().any(|view| {
        packet
            .view_override::<crate::PickOriginLease>(view.id)
            .is_some()
    }) {
        history.bind_extracted_presentation(packet).unwrap();
    } else {
        let lease = history.lease();
        history.bind_presentation(packet, &lease).unwrap();
    }
    nara_render_frame::runtime_integration::publish_presented_world_frame(world, packet, mapping);
}

fn mapping_2d(origin: Vec2, viewport: ViewportRect) -> ViewMapping2d {
    // World origin at viewport center, 1 physical pixel == 1 world unit (+Y up).
    ViewMapping2d::orthographic(
        nara_core::Mat3::from_translation(origin),
        viewport.physical_height as f32,
        viewport,
    )
    .unwrap()
}

fn triangle_mesh(world: &mut World) -> nara_render_2d::mesh2d::Mesh2d {
    use nara_asset::Assets;
    use nara_render_2d::mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dVertex};

    let vertices = [Vec2::ZERO, Vec2::X, Vec2::Y].map(|position| Mesh2dVertex {
        position,
        uv: position,
        color: [1.0; 4],
    });
    let geometry = Mesh2dAsset::new(vertices.to_vec(), vec![0, 1, 2]).unwrap();
    Mesh2d::from_geometry(
        &mut world.get_resource_or_init::<Assets<Mesh2dAsset>>(),
        geometry,
    )
    .unwrap()
}

#[test]
fn sprite_and_mesh_picks_use_the_reflected_sheared_xy_basis() {
    use nara_core::{Affine3A, Vec3};

    let mut world = World::new();
    let mesh = triangle_mesh(&mut world);
    let mesh = world.spawn((mesh.with_layer(-1), Pickable2d)).id();
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::splat(2.0), Color::WHITE),
            Pickable2d,
        ))
        .id();
    let layers = RenderLayers::DEFAULT;
    let affine = Affine3A::from_cols(
        Vec3::new(-2.0, 1.0, 3.0).into(),
        Vec3::new(4.0, 2.0, 5.0).into(),
        Vec3::Z.into(),
        Vec3::new(20.0, -10.0, 100.0).into(),
    );
    let tiny_area = Affine3A::from_scale(Vec3::new(1e-23, 1e-23, 1.0));
    for pose in [affine, tiny_area] {
        for entity in [sprite, mesh] {
            world
                .entity_mut(entity)
                .insert(GlobalTransform::from_affine(pose));
        }
        let project = |point: Vec2| pose.transform_point3(point.extend(0.0)).truncate();
        let inner = project(Vec2::splat(0.25));
        assert_eq!(pick_mesh_2d(&world, inner, layers), Some(mesh));
        assert_eq!(pick_2d(&world, inner, layers), Some(sprite));
        let outside_triangle = project(Vec2::splat(0.75));
        assert_eq!(pick_mesh_2d(&world, outside_triangle, layers), None);
        assert_eq!(pick_2d(&world, outside_triangle, layers), Some(sprite));
        assert_eq!(pick_2d(&world, project(Vec2::splat(1.25)), layers), None);
    }

    let edge_on = Affine3A::from_cols(
        Vec3::X.into(),
        Vec3::Z.into(),
        Vec3::Y.into(),
        Vec3::ZERO.into(),
    );
    let mut non_finite = affine;
    non_finite.matrix3.x_axis.x = f32::INFINITY;
    for pose in [edge_on, non_finite] {
        for entity in [sprite, mesh] {
            world
                .entity_mut(entity)
                .insert(GlobalTransform::from_affine(pose));
        }
        assert_eq!(
            pick_mesh_2d(&world, pose.translation.truncate(), layers),
            None
        );
        assert_eq!(pick_2d(&world, pose.translation.truncate(), layers), None);
    }
}

#[test]
fn inherited_sprite_group_keeps_the_child_painter_depth_against_mesh_bias() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let mut mesh = triangle_mesh(world).with_z_order(0.25);
    mesh.layer = 2;
    let mesh_entity = world
        .spawn((
            mesh,
            Pickable2d,
            Transform::from_xyz(0.0, 0.0, 100.0),
            RenderOrder2d {
                sub_order: 1.5,
                ..Default::default()
            },
        ))
        .id();
    let group = world
        .spawn(RenderOrder2d {
            sub_order: 1.25,
            ..Default::default()
        })
        .id();
    let parent = world
        .spawn((
            ChildOf(group),
            Sprite::from_color(Vec2::ONE, Color::WHITE).with_layer(2),
        ))
        .id();
    let mut sprite = Sprite::from_color(Vec2::ONE, Color::WHITE);
    sprite.inherit_sort = true;
    let child = world
        .spawn((
            ChildOf(parent),
            sprite,
            Pickable2d,
            RenderOrder2d {
                sub_order: 0.75,
                ..Default::default()
            },
        ))
        .id();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let point = Vec2::splat(0.25);
    assert_eq!(
        pick_2d(app.world(), point, RenderLayers::DEFAULT),
        Some(child)
    );
    app.world_mut()
        .unwrap()
        .get_mut::<nara_render_2d::mesh2d::Mesh2d>(mesh_entity)
        .unwrap()
        .z_order = 0.75;
    assert_eq!(
        pick_2d(app.world(), point, RenderLayers::DEFAULT),
        Some(mesh_entity)
    );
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
            Transform::IDENTITY,
            Pickable2d,
        ))
        .id();
    let view = RenderViewId::try_acquire().unwrap();
    let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
    let present = |app: &mut App, frame, offset| {
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: nara_core::RenderLayerMask::DEFAULT,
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
fn dpi_scaled_pointer_capture_survives_rebase_in_each_origin_domain() {
    use nara_ecs::Disabled;
    use nara_render_2d::{Camera, FlatViewPlugin};
    use nara_render_frame::RenderPlugin;
    use nara_scene::{FloatingOrigin3d, spatial::OriginExempt};
    use nara_window::PrimaryWindowId;

    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let generation = runtime.generation();
    runtime.finish().unwrap();
    let window = Window {
        resolution: WindowResolution::new(100, 100).with_scale_factor(2.0),
        focused: true,
        ..Default::default()
    };
    let base = 4096.0;
    for exempt in [false, true] {
        let mut app = App::new();
        app.add_plugins((
            SpatialPlugin,
            InputPlugin,
            RenderPlugin::default(),
            FlatViewPlugin,
            RayPick2dPlugin,
        ))
        .unwrap();
        app.insert_resource(PrimaryWindowId(window.id)).unwrap();
        let world = app.world_mut().unwrap();
        world.spawn(window.clone());
        world.spawn((
            Camera {
                projection: nara_render_data::CameraProjection::Orthographic {
                    height: 100.,
                    zoom: 1.,
                    near: 0.1,
                    far: 1000.,
                },
                ..Default::default()
            },
            Transform::from_xy(base, 0.0),
        ));
        let relay = world.spawn(Disabled).id();
        if exempt {
            world.entity_mut(relay).insert(OriginExempt);
        }
        let sprite = world
            .spawn((
                ChildOf(relay),
                Sprite::from_color(Vec2::splat(8.0), Color::WHITE),
                Transform::from_xy(base, 0.0),
                Pickable2d,
            ))
            .id();
        let frame_packet = |app: &App, index| {
            build_render_frame_packet_with_world_canvas(
                generation,
                index,
                Some(window.id),
                [&window],
                app.world().resource::<ExtractedViews>(),
                None,
            )
            .unwrap()
            .unwrap()
        };
        app.update_display_boundary(false).unwrap();
        let packet = frame_packet(&app, 1);
        publish_presented_world_frame(
            app.world_mut().unwrap(),
            &packet,
            Some(WorldInputMapping2d::identity()),
        );
        let center = Vec2::splat(25.0);
        let events = send(&mut app, true, [press(center)]);
        assert_eq!(
            events.last().unwrap().pick().hit.world_position,
            Vec2::X * base
        );
        app.world_mut()
            .unwrap()
            .spawn((FloatingOrigin3d, Transform::from_xy(base, 0.0)));
        assert!(send(&mut app, true, []).is_empty());
        let events = send(&mut app, true, [release(center)]);
        assert!(matches!(
            events.as_slice(),
            [
                PointerPickEvent2d::Up { .. },
                PointerPickEvent2d::Click { .. }
            ]
        ));
        for event in events {
            let hit = event.pick().hit;
            assert_eq!(hit.entity, sprite);
            assert_eq!(hit.screen_position, Vec2::splat(50.0));
            assert_eq!(
                hit.world_position,
                Vec2::X * if exempt { base } else { 0.0 }
            );
        }
        app.update_display_boundary(true).unwrap();
        let rebased_packet = frame_packet(&app, 2);
        assert_eq!(
            rebased_packet.world_origin_offset(),
            [f64::from(base), 0.0, 0.0]
        );
        assert_eq!(
            rebased_packet.views()[0].viewport_to_world(Vec2::splat(50.0)),
            Some(Vec2::ZERO)
        );
    }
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
                Transform::IDENTITY,
                Pickable2d,
            ))
            .id();
        let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: nara_core::RenderLayerMask::DEFAULT,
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
            Transform::IDENTITY,
            Pickable2d,
        ))
        .id();
    let top = world
        .spawn((
            Sprite::from_color(Vec2::splat(80.0), Color::WHITE).with_layer(2),
            Transform::IDENTITY,
            Pickable2d,
        ))
        .id();
    // Hidden sprite above `top` must be ignored.
    world.spawn((
        Sprite::from_color(Vec2::splat(200.0), Color::WHITE).with_layer(9),
        Transform::IDENTITY,
        Visibility::Hidden,
        Pickable2d,
    ));
    // Overlay sprite on layer 1, only visible in `overlay_view` covering the right half.
    let overlay_sprite = world
        .spawn((
            Sprite::from_color(Vec2::splat(100.0), Color::WHITE),
            Transform::IDENTITY,
            RenderLayers::layer(1),
            Pickable2d,
        ))
        .id();

    let full_vp = ViewportRect::new(0, 0, 200, 200).unwrap();
    let right_vp = ViewportRect::new(100, 0, 100, 200).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        id: base_view,
        camera_entity: base_camera,
        target: RenderTarget::PrimaryWindow,
        viewport: full_vp,
        mapping: mapping_2d(Vec2::ZERO, full_vp).into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    views.push(ExtractedView {
        view_layers: RenderLayers::layer(1).mask(),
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

#[test]
fn unified_2d_picking_orders_sprites_and_tilemaps_and_skips_empty_cells() {
    let mut app = App::new();
    app.add_plugins(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    // 2x2 grid covering [0, 32] x [0, 32]: cell (0,0) occupied, cell (1,0) empty, (0,1) & (1,1) occupied.
    let lower_tiles = world
        .spawn((
            PickTileLayer2d::new(Vec2::splat(16.0), 2, 2, 0, vec![1, 1, 1, 1]),
            Transform::IDENTITY,
            Pickable2d,
        ))
        .id();
    let upper_tiles = world
        .spawn((
            PickTileLayer2d::new(Vec2::splat(16.0), 2, 2, 2, vec![1, 0, 1, 1]),
            Transform::IDENTITY,
            Pickable2d,
        ))
        .id();
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::splat(32.0), Color::WHITE).with_layer(1),
            Transform::from_xy(16.0, 16.0),
            Pickable2d,
        ))
        .id();
    app.step_fixed(Duration::from_millis(16)).unwrap();

    let world = app.world();
    let occupied_cell = Vec2::new(8.0, 8.0);
    let empty_upper_cell = Vec2::new(24.0, 8.0);
    let policy = Pick2dPolicy::strict();

    // Order is lower_tiles (0) < sprite (1) < upper_tiles (2).
    assert_eq!(
        pick_2d_with_policy(world, occupied_cell, RenderLayers::DEFAULT, policy),
        Some(upper_tiles)
    );
    // Empty cell in upper_tiles (2) passes through to sprite (1).
    assert_eq!(
        pick_2d_with_policy(world, empty_upper_cell, RenderLayers::DEFAULT, policy),
        Some(sprite)
    );
    // Disabling skip_empty_tiles lets upper_tiles capture even its empty cell.
    assert_eq!(
        pick_2d_with_policy(
            world,
            empty_upper_cell,
            RenderLayers::DEFAULT,
            policy.with_skip_empty_tiles(false),
        ),
        Some(upper_tiles)
    );

    // Swapping sprite layer above upper_tiles flips the winner on the occupied cell.
    app.world_mut()
        .unwrap()
        .get_mut::<Sprite>(sprite)
        .unwrap()
        .layer = 5;
    assert_eq!(
        pick_2d_with_policy(app.world(), occupied_cell, RenderLayers::DEFAULT, policy),
        Some(sprite)
    );
    // Swapping lower_tiles above both flips the winner again.
    app.world_mut()
        .unwrap()
        .get_mut::<PickTileLayer2d>(lower_tiles)
        .unwrap()
        .layer = 10;
    assert_eq!(
        pick_2d_with_policy(app.world(), occupied_cell, RenderLayers::DEFAULT, policy),
        Some(lower_tiles)
    );
    assert_eq!(
        pick_2d_with_policy(app.world(), empty_upper_cell, RenderLayers::DEFAULT, policy),
        Some(lower_tiles)
    );
}

#[test]
fn unified_2d_picking_respects_alpha_holes_clip_masks_locks_and_camera_zoom() {
    use std::sync::Arc;

    use nara_asset::{
        TextureRef,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    };
    use nara_render_data::{CanvasGroup2d, ClipMask2d};
    use nara_scene::spatial::ChildOf;

    // 4x4 RGBA8 donut texture: opaque border, transparent 2x2 center hole.
    let mut pixels = vec![255u8; 4 * 4 * 4];
    for y in 1..3 {
        for x in 1..3 {
            pixels[(y * 4 + x) * 4 + 3] = 0;
        }
    }
    let donut = Arc::new(
        ImageAsset::new(
            ImageExtent::new(4, 4),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            pixels,
        )
        .unwrap(),
    );

    let mut app = App::new();
    app.add_plugins(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let back = world
        .spawn((
            Sprite::from_color(Vec2::splat(40.0), Color::WHITE).with_layer(0),
            Transform::IDENTITY,
            Pickable2d,
        ))
        .id();
    let front_donut = world
        .spawn((
            Sprite::from_image(TextureRef::inline(donut), Vec2::splat(40.0)).with_layer(1),
            Transform::IDENTITY,
            Pickable2d,
        ))
        .id();
    let clip_parent = world
        .spawn((
            ClipMask2d {
                size: Vec2::new(10.0, 40.0),
                corner_radius: 0.0,
                inverted: false,
            },
            Transform::from_xy(-10.0, 0.0),
        ))
        .id();
    let clipped_top = world
        .spawn((
            Sprite::from_color(Vec2::splat(40.0), Color::WHITE).with_layer(2),
            Transform::from_xy(10.0, 0.0),
            ChildOf(clip_parent),
            Pickable2d,
        ))
        .id();
    let locked_overlay = world
        .spawn((
            Sprite::from_color(Vec2::splat(40.0), Color::WHITE).with_layer(3),
            Transform::IDENTITY,
            Pickable2d,
            PickLocked2d,
        ))
        .id();
    let group_parent = world
        .spawn((
            CanvasGroup2d::default().with_clip_rect(Vec2::new(8.0, 8.0)),
            Transform::from_xy(15.0, 15.0),
        ))
        .id();
    let group_child = world
        .spawn((
            Sprite::from_color(Vec2::splat(20.0), Color::WHITE).with_layer(4),
            Transform::IDENTITY,
            ChildOf(group_parent),
            Pickable2d,
        ))
        .id();
    app.step_fixed(Duration::from_millis(16)).unwrap();

    let world = app.world();
    let strict = Pick2dPolicy::strict();

    // Locked overlay at layer 3 is skipped by default, hit only when skip_locked is false.
    assert_eq!(
        pick_2d_with_policy(
            world,
            Vec2::ZERO,
            RenderLayers::DEFAULT,
            strict.with_skip_locked(false),
        ),
        Some(locked_overlay)
    );
    // At center (0, 0): locked_overlay skipped, clipped_top clipped out (mask covers x in [-15, -5]),
    // front_donut has alpha=0 hole -> hits back!
    assert_eq!(
        pick_2d_with_policy(world, Vec2::ZERO, RenderLayers::DEFAULT, strict),
        Some(back)
    );
    // Disabling alpha_threshold lets front_donut catch the transparent hole.
    assert_eq!(
        pick_2d_with_policy(
            world,
            Vec2::ZERO,
            RenderLayers::DEFAULT,
            strict.with_alpha_threshold(None),
        ),
        Some(front_donut)
    );
    // On front_donut's opaque right rim (15, 0): outside clip_parent & outside group_parent clip.
    assert_eq!(
        pick_2d_with_policy(world, Vec2::new(15.0, 0.0), RenderLayers::DEFAULT, strict),
        Some(front_donut)
    );
    // Inside clip_parent's mask at (-10, 0): hits clipped_top (layer 2).
    assert_eq!(
        pick_2d_with_policy(world, Vec2::new(-10.0, 0.0), RenderLayers::DEFAULT, strict),
        Some(clipped_top)
    );
    // Disabling respect_masks lets clipped_top win even at (0, 0).
    assert_eq!(
        pick_2d_with_policy(
            world,
            Vec2::ZERO,
            RenderLayers::DEFAULT,
            strict.with_respect_masks(false),
        ),
        Some(clipped_top)
    );
    // Inside group_parent's CanvasGroup2d clip_rect at (15, 15) hits group_child; at (22, 15) misses it.
    assert_eq!(
        pick_2d_with_policy(world, Vec2::new(15.0, 15.0), RenderLayers::DEFAULT, strict),
        Some(group_child)
    );
    assert_ne!(
        pick_2d_with_policy(world, Vec2::new(22.0, 15.0), RenderLayers::DEFAULT, strict),
        Some(group_child)
    );

    // Zoom and pan invariance through ExtractedView projection.
    let viewport = ViewportRect::new(0, 0, 200, 150).unwrap();
    let camera = Entity::PLACEHOLDER;
    for (pan, zoom) in [
        (Vec2::ZERO, 1.0_f32),
        (Vec2::new(7.5, -4.25), 0.5),
        (Vec2::new(-12.0, 6.0), 2.5),
        (Vec2::new(3.25, 2.75), 4.0),
    ] {
        let mapping = ViewMapping2d::orthographic(
            nara_core::Mat3::from_translation(pan),
            viewport.physical_height as f32 / zoom,
            viewport,
        )
        .unwrap();
        let view = ExtractedView {
            view_layers: nara_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::PrimaryWindow,
            viewport,
            mapping: mapping.into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        for (world_pt, expected) in [
            (Vec2::ZERO, back),
            (Vec2::new(15.0, 0.0), front_donut),
            (Vec2::new(-10.0, 0.0), clipped_top),
            (Vec2::new(15.0, 15.0), group_child),
        ] {
            let screen_pt = view.world_to_viewport(world_pt).unwrap();
            let hit = RayPickQuery2d::pick_pointer_with_policy(world, &view, screen_pt, strict)
                .expect("expected pointer hit at zoomed/panned view");
            assert_eq!(hit.entity, expected);
        }
    }
}

#[test]
fn submitted_pointer_click_skips_locked_foreground_in_painter_order() {
    use nara_render_frame::{
        PresentedSpriteGeometry2d, SpritePickPosition2d, frame::PresentationEpoch,
    };
    use std::{
        num::NonZeroU64,
        sync::{Arc, atomic::AtomicBool},
    };

    struct Overlap {
        camera: Entity,
        candidates: [Entity; 2],
    }
    impl PresentedSpriteGeometry2d for Overlap {
        fn is_live(&self) -> bool {
            true
        }
        fn pick_filtered(
            &self,
            view: RenderViewId,
            position: SpritePickPosition2d,
            eligible: &dyn Fn(Entity) -> bool,
        ) -> Option<RayPickHit2d> {
            let screen_position = match position {
                SpritePickPosition2d::Raster(p) | SpritePickPosition2d::Target(p) => p,
            };
            if screen_position.x < 0. {
                return None;
            }
            let entity = self
                .candidates
                .into_iter()
                .find(|&entity| eligible(entity))?;
            Some(RayPickHit2d {
                entity,
                camera: self.camera,
                view,
                screen_position,
                world_position: Vec2::ZERO,
            })
        }
    }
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
    let front = world
        .spawn((Sprite::default(), Pickable2d, PickLocked2d))
        .id();
    let back = world.spawn((Sprite::default(), Pickable2d)).id();
    let view = RenderViewId::try_acquire().unwrap();
    let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        id: view,
        camera_entity: camera,
        target: RenderTarget::PrimaryWindow,
        viewport,
        mapping: mapping_2d(Vec2::ZERO, viewport).into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let mut packet = build_render_frame_packet_with_world_canvas(
        generation,
        1,
        Some(window.id),
        [&window],
        &views,
        None,
    )
    .unwrap()
    .unwrap();
    let unavailable = Arc::new(AtomicBool::new(false));
    packet.set_submission(
        NonZeroU64::MIN,
        PresentationEpoch::new(Arc::downgrade(&unavailable)),
    );
    publish_presented_world_frame(world, &packet, Some(WorldInputMapping2d::identity()));
    world.resource::<PresentedSpritePicks2d>().publish(
        &packet,
        Some(Box::new(Overlap {
            camera,
            candidates: [front, back],
        })),
    );
    let center = Vec2::splat(50.);
    for (skip, expected) in [(true, back), (false, front)] {
        app.world_mut()
            .unwrap()
            .insert_resource(Pick2dPolicy::default().with_skip_locked(skip));
        let events = send(&mut app, false, [press(center), release(center)]);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, PointerPickEvent2d::Click { .. })
                    && event.pick().hit.entity == expected)
        );
        assert_eq!(
            RayPickQuery2d::pick_presented_pointer(
                app.world(),
                packet.target().logical_id(),
                packet.presentation_stamp(),
                view,
                center
            )
            .unwrap()
            .entity,
            expected
        );
    }
    app.world_mut().unwrap().spawn((
        nara_scene::FloatingOrigin3d,
        Transform::from_xyz(4096., 0., 0.),
    ));
    app.step_fixed(Duration::from_millis(17)).unwrap();
    let world = app.world();
    let stamp = packet.presentation_stamp();
    let target = packet.presentation_target();
    let current = world.resource::<crate::OriginHistory>().cursor();
    assert_eq!(current, 1);
    assert!(world.resource::<crate::OriginHistory>().is_live(0));
    let pick = |stamp, position, epoch| {
        RayPickQuery2d::try_pick_presented_pointer(world, target, stamp, view, position, epoch)
    };
    assert_eq!(
        pick(stamp, center, 0).unwrap().unwrap().world_position,
        Vec2::new(-4096., 0.)
    );
    assert_eq!(
        pick(stamp, center, current),
        Err(crate::PickUnavailable::RetiredOrigin)
    );
    assert_eq!(
        pick(stamp.extracted(), center, 0),
        Err(crate::PickUnavailable::MissingPresentation)
    );
    assert_eq!(pick(stamp, Vec2::NEG_ONE, 0), Ok(None));
}

#[test]
fn nine_slice_alpha_picks_keep_two_pixel_borders_on_a_stretched_quad() {
    use nara_asset::image::{ImageColorSpace, ImageExtent};
    use nara_render_2d::sprite::{NineSlice, SpriteScaleMode, TextureRegion};
    let mut pixels = vec![255; 10 * 10 * 4];
    for y in 2..8 {
        for x in 2..8 {
            pixels[(y * 10 + x) * 4 + 3] = 0;
        }
    }
    let image = ImageAsset::new(
        ImageExtent::new(10, 10),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )
    .unwrap();
    let mut sprite = Sprite::from_image(
        TextureRef::inline(std::sync::Arc::new(image)),
        Vec2::splat(100.),
    )
    .with_layer(1);
    sprite.scale_mode = SpriteScaleMode::Sliced(NineSlice::new(2., 2., 2., 2.));
    let mut app = App::new();
    app.add_plugins(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let origin = Transform::from_xy(50., 0.);
    let back = world
        .spawn((
            Sprite::from_color(Vec2::splat(100.), Color::WHITE),
            origin,
            Pickable2d,
        ))
        .id();
    let front = world.spawn((sprite, origin, Pickable2d)).id();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let pick = |x| {
        pick_2d_with_policy(
            app.world(),
            Vec2::new(x, 0.),
            RenderLayers::DEFAULT,
            Pick2dPolicy::strict(),
        )
    };
    assert_eq!(pick(1.), Some(front));
    assert_eq!(pick(10.), Some(back));
    assert_eq!(pick(90.), Some(back));
    assert_eq!(pick(99.), Some(front));

    // A flipped atlas subregion mirrors both the asymmetric borders and the UV span.
    let mut atlas = Sprite::from_color(Vec2::splat(100.), Color::WHITE)
        .with_texture_region(TextureRegion::new(Vec2::splat(0.25), Vec2::splat(0.5)));
    atlas.flip_x = true;
    atlas.flip_y = true;
    atlas.scale_mode = SpriteScaleMode::Sliced(NineSlice::new(1., 3., 1., 3.));
    let uv = atlas.texture_uv_at(Vec2::splat(-0.96), ImageExtent::new(20, 20));
    assert!(uv.distance(Vec2::splat(0.65)) < 1e-5);
}

#[test]
fn tied_sprites_follow_renderer_sibling_order_at_scale() {
    let mut app = App::new();
    app.add_plugins(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::IDENTITY).id();
    let sprites: Vec<_> = (0..1024)
        .map(|_| {
            world
                .spawn((
                    Sprite::from_color(Vec2::splat(10.0), Color::WHITE),
                    Transform::IDENTITY,
                    Pickable2d,
                ))
                .id()
        })
        .collect();
    for &entity in sprites.iter().rev() {
        world.entity_mut(entity).insert(ChildOf(parent));
    }
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let world = app.world();
    let mut index = PainterHierarchyIndex::default();
    let mut path = Vec::new();
    for (i, &entity) in sprites.iter().rev().enumerate() {
        assert_eq!(index.root(world, entity, &mut path), parent.index_u32());
        assert_eq!(path, [i]);
    }
    assert_eq!(
        pick_2d(world, Vec2::ZERO, RenderLayers::default()),
        Some(sprites[0])
    );
}

#[test]
fn alpha_picking_samples_streamable_sprite_tail_quadrants_with_zero_provider_calls() {
    use nara_asset::image::{
        ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent, ImageFlags, ImageFormat,
        ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct CountingProvider(AtomicUsize);
    impl ImageMipProvider for CountingProvider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Err(ImageMipLoadError::Io(std::io::Error::other(format!(
                "unexpected mip {level}"
            ))))
        }
    }

    // 256x256 streamable sprite with 64x64 resident tail (tail_base_mip = 2).
    // Top-left (u < 0.5, v < 0.5) and bottom-right (u >= 0.5, v >= 0.5) are opaque;
    // top-right and bottom-left are transparent.
    let extent = ImageExtent::new(256, 256);
    let mip_count = extent.mip_level_count();
    let tail_base_mip = 2;
    let mut tail = Vec::new();
    for level in tail_base_mip..mip_count {
        let ext = extent.mip_extent(level).unwrap();
        for y in 0..ext.height {
            for x in 0..ext.width {
                let opaque = (x < ext.width / 2) == (y < ext.height / 2);
                tail.extend_from_slice(&[255, 255, 255, if opaque { 255 } else { 0 }]);
            }
        }
    }
    let provider = Arc::new(CountingProvider(AtomicUsize::new(0)));
    let image = ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            ImageFlags::empty(),
            mip_count,
            tail_base_mip,
            ImageContentHash::for_streamable(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Srgb,
                ImageFlags::empty(),
                mip_count,
                [53; 32],
                b"picking2d",
            ),
            tail,
            Arc::clone(&provider) as Arc<dyn ImageMipProvider>,
        )
        .unwrap(),
    );

    let mut app = App::new();
    app.add_plugins(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let back = world
        .spawn((
            Sprite::from_color(Vec2::splat(100.0), Color::WHITE).with_layer(0),
            Transform::IDENTITY,
            Pickable2d,
        ))
        .id();
    let front = world
        .spawn((
            Sprite::from_image(image, Vec2::splat(100.0)).with_layer(1),
            Transform::IDENTITY,
            Pickable2d,
        ))
        .id();
    app.step_fixed(Duration::from_millis(16)).unwrap();

    let world = app.world();
    let strict = Pick2dPolicy::strict();
    // World 2D (+Y up): top-left is (-25, +25), top-right is (+25, +25),
    // bottom-left is (-25, -25), bottom-right is (+25, -25).
    assert_eq!(
        pick_2d_with_policy(world, Vec2::new(-25.0, 25.0), RenderLayers::DEFAULT, strict),
        Some(front),
        "top-left opaque quadrant must hit streamable sprite"
    );
    assert_eq!(
        pick_2d_with_policy(world, Vec2::new(25.0, 25.0), RenderLayers::DEFAULT, strict),
        Some(back),
        "top-right transparent quadrant must pass through to back sprite"
    );
    assert_eq!(
        pick_2d_with_policy(
            world,
            Vec2::new(-25.0, -25.0),
            RenderLayers::DEFAULT,
            strict
        ),
        Some(back),
        "bottom-left transparent quadrant must pass through to back sprite"
    );
    assert_eq!(
        pick_2d_with_policy(world, Vec2::new(25.0, -25.0), RenderLayers::DEFAULT, strict),
        Some(front),
        "bottom-right opaque quadrant must hit streamable sprite"
    );
    assert_eq!(provider.0.load(Ordering::Relaxed), 0);
}

#[test]
fn projected_tile_picks_use_signed_storage_and_projected_sort_centers() {
    use nara_asset::{TileCoord, TileGridProjection2d as P, TileStaggerIndex};
    for projection in [
        P::Orthogonal,
        P::IsometricDiamond,
        P::HexPointy {
            stagger_index: TileStaggerIndex::Odd,
            hex_side_length: 5.,
        },
        P::HexFlat {
            stagger_index: TileStaggerIndex::Even,
            hex_side_length: 8.,
        },
    ] {
        let size = Vec2::new(16., 10.);
        let layer = PickTileLayer2d::new(size, 3, 2, 1, vec![0, 1, 0, 1, 0, 1])
            .with_origin(-2, -1)
            .with_projection(projection)
            .with_y_sort_anchor(Vec2::Y);
        for y in -1..=0 {
            for x in -2..=0 {
                let center = projection.cell_center_local(TileCoord::new(x, y), size);
                let hit = |skip| {
                    layer.hit_order(
                        &GlobalTransform::default(),
                        center + Vec2::splat(0.25),
                        None,
                        skip,
                        (Default::default(), 0.),
                    )
                };
                assert_eq!(hit(true).is_some(), (x + y) % 2 == 0);
                assert_eq!(hit(false).unwrap().sort_y, center.y + 1.);
            }
        }
        let outside = projection.cell_center_local(TileCoord::new(1, -1), size);
        assert!(
            layer
                .hit_order(
                    &GlobalTransform::default(),
                    outside,
                    None,
                    false,
                    (Default::default(), 0.)
                )
                .is_none()
        );
    }
}

#[test]
fn projected_default_order_uses_local_y_until_explicitly_overridden() {
    use TileGridProjection2d as P;
    use nara_asset::{TileCoord, TileStaggerAxis, TileStaggerIndex};
    let stagger_index = TileStaggerIndex::Odd;
    let translation = Vec2::new(5., 30.);
    let global = GlobalTransform::from(Transform::from_xyz(5., 30., 0.));
    for projection in [
        P::Orthogonal,
        P::IsometricDiamond,
        P::IsometricStaggered {
            axis: TileStaggerAxis::Y,
            index: stagger_index,
        },
        P::HexPointy {
            stagger_index,
            hex_side_length: 5.,
        },
        P::HexFlat {
            stagger_index,
            hex_side_length: 8.,
        },
    ] {
        let size = Vec2::new(16., 10.);
        let layer = PickTileLayer2d::new(size, 3, 3, 1, vec![1; 9]).with_projection(projection);
        let center = projection.cell_center_local(TileCoord::new(1, 2), size);
        let hit = |layer: &PickTileLayer2d, y_sort_offset| {
            layer
                .hit_order(
                    &global,
                    center + translation,
                    None,
                    true,
                    (
                        GlobalRenderOrder2d {
                            y_sort_offset,
                            ..Default::default()
                        },
                        7.,
                    ),
                )
                .unwrap()
                .sort_y
        };
        assert_eq!(
            hit(&layer, None),
            if projection == P::Orthogonal {
                0.
            } else {
                center.y
            }
        );
        assert_eq!(hit(&layer, Some(3.)), 40.);
        let anchored = layer.with_y_sort_anchor(Vec2::Y);
        assert_eq!(hit(&anchored, None), center.y + 38.);
        assert_eq!(hit(&anchored, Some(3.)), 40.);
    }
}

#[test]
fn tilemap_log_sync_handles_idle_edits_rewind_replacement_and_detachment() {
    use nara_asset::tilemap::{LogicalTile, TileIndex, TilemapMutationLog};
    use nara_ecs::DetectChanges;
    let paint = |log: &TilemapMutationLog, x, occupied: bool| {
        log.snapshot().set_logical_cell(
            (x, 0),
            occupied.then_some(LogicalTile::Manual {
                tile: TileIndex(0),
                transform: Default::default(),
                color: nara_core::Color::WHITE,
            }),
            Default::default(),
        );
    };
    let log = TilemapMutationLog::new(Vec2::ONE);
    paint(&log, -2, true);
    let saved = log.checkpoint();
    assert!(PickTileLayer2d::from_tilemap_layer(&log, 1).is_none());
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, InputPlugin, RayPick2dPlugin))
        .unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            log.clone(),
            PickTilemapLayer2d::default(),
        ))
        .id();
    let tick = Duration::from_millis(16);
    let changed = |app: &App| {
        app.world()
            .entity(entity)
            .get_ref::<PickTileLayer2d>()
            .unwrap()
            .last_changed()
    };
    let pick =
        |app: &App, x: f32| pick_2d(app.world(), Vec2::new(x + 0.5, 0.5), RenderLayers::DEFAULT);
    app.step_fixed(tick).unwrap();
    assert_eq!(pick(&app, -2.), Some(entity));
    let before = changed(&app);
    app.step_fixed(tick).unwrap();
    assert_eq!(changed(&app), before);
    paint(&log, 0, true);
    app.step_fixed(tick).unwrap();
    assert_eq!(
        app.world().get::<PickTileLayer2d>(entity).unwrap().cells,
        [1, 0, 1]
    );
    assert_eq!(pick(&app, -1.), None);
    assert_eq!(pick(&app, 0.), Some(entity));
    log.restore(&saved);
    paint(&log, -2, false);
    app.step_fixed(tick).unwrap();
    assert_eq!(pick(&app, -2.), None);
    assert_eq!(pick(&app, 0.), None);
    let replacement = TilemapMutationLog::new(Vec2::ONE);
    paint(&replacement, 2, true);
    paint(&replacement, -2_000_000, true);
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert(replacement);
    app.step_fixed(tick).unwrap();
    assert!(
        app.world()
            .get::<PickTileLayer2d>(entity)
            .unwrap()
            .cells
            .is_empty()
    );
    assert_eq!(pick(&app, 2.), Some(entity));
    assert_eq!(pick(&app, 1.), None);
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<TilemapMutationLog>();
    app.step_fixed(tick).unwrap();
    assert!(app.world().get::<PickTileLayer2d>(entity).is_none());
}

#[test]
fn tilemap_plane_indices_include_negative_z_and_dual_grid_offsets() {
    use nara_asset::tilemap::{
        LogicalTile, TileAtlasLayout, TileAutoLayerDef, TileAutotileRule, TileGridTopology,
        TileIndex, TileRuleCandidate, TileSetAsset, TileTerrain, TileTerrainId, TilemapMutationLog,
        TilemapTerrainConfig,
    };
    use std::sync::Arc;
    let tileset = TileSetAsset {
        image: "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 1, 1),
        sampler: Default::default(),
        tiles: vec![Default::default()],
        animations: vec![],
        terrains: vec![TileTerrain {
            name: "land".into(),
            default_tile: TileIndex(0),
            group_mask: Default::default(),
            collision: Default::default(),
        }],
        auto_layers: vec![
            TileAutoLayerDef {
                id: 0,
                name: "floor".into(),
                topology: TileGridTopology::Standard,
                z_order_offset: -1,
            },
            TileAutoLayerDef {
                id: 1,
                name: "corners".into(),
                topology: TileGridTopology::DualGrid,
                z_order_offset: 1,
            },
        ],
        rules: vec![TileAutotileRule {
            layer: 1,
            chance: 10_000,
            symmetry: Default::default(),
            extra_neighbors: vec![],
            dual_corners: Some([Default::default(); 4]),
            terrain: TileTerrainId(0),
            priority: 0,
            neighbors: Default::default(),
            candidates: vec![TileRuleCandidate {
                transform: Default::default(),
                tile: TileIndex(0),
                weight: 1,
            }],
        }],
    };
    let log = TilemapMutationLog::new(Vec2::ONE);
    log.snapshot().terrain = Some(Arc::new(TilemapTerrainConfig {
        lookup: Arc::new(tileset.rule_lookup().unwrap().into_owned()),
        layers: tileset.auto_layers.into(),
        seed: 0,
        bounds: None,
    }));
    log.snapshot().set_logical_cell(
        (0, 0),
        Some(LogicalTile::Terrain {
            id: TileTerrainId(0),
            group_mask: Default::default(),
            color: nara_core::Color::WHITE,
        }),
        Default::default(),
    );
    let hit = |index, position| {
        PickTileLayer2d::from_tilemap_layer(&log, index)
            .unwrap()
            .hit_order(
                &GlobalTransform::default(),
                Vec2::splat(position),
                None,
                true,
                (Default::default(), 0.),
            )
            .is_some()
    };
    assert!(hit(0, 0.5));
    assert!(!hit(1, 0.5));
    assert!(hit(2, 1.25));
    assert!(!hit(2, -0.75));
}
