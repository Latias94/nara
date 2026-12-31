use std::{collections::HashMap, time::Duration};

use nara_app::RuntimeInstance;
use nara_asset::AssetPlugin;
use nara_core::{Mat4, Vec2, Vec3};
use nara_ecs::Messages;
use nara_input::{
    ButtonTransitionPhase, InputEdge, InputPlugin, InputPointerId, InputSeatId, InputWindowId,
    MouseButton,
};
use nara_render_frame::{
    Color, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderTarget, RenderViewId,
    ViewLoadOp, ViewMapping3d, ViewportRect, WorldInputMapping2d,
    build_render_frame_packet_with_world_canvas,
    runtime_integration::publish_presented_world_frame,
};
use nara_scene::spatial::{SpatialPlugin, Transform};
use nara_window::WindowResolution;

use super::mesh::tests::test_cuboid;
use nara_render_data_3d::Mesh3d;

use super::*;

#[path = "tests/audit_regressions.rs"]
mod audit_regressions;

struct Fixture {
    app: App,
    mesh: Entity,
    camera: Entity,
    view: RenderViewId,
    presentation: RenderPresentationStamp,
    packet: nara_render_frame::RenderFramePacket,
}

impl Fixture {
    fn new() -> Self {
        Self::with_projection(Mat4::IDENTITY)
    }

    fn with_projection(projection: Mat4) -> Self {
        Self::with_app(App::new(), projection)
    }

    fn with_app(app: App, projection: Mat4) -> Self {
        Self::with_layers(app, projection, RenderLayers::DEFAULT)
    }

    fn with_layers(mut app: App, projection: Mat4, layers: RenderLayers) -> Self {
        let runtime = RuntimeInstance::start(App::new()).unwrap();
        let generation = runtime.generation();
        runtime.finish().unwrap();
        app.add_plugins((AssetPlugin, SpatialPlugin, InputPlugin, RayPick3dPlugin))
            .unwrap();
        #[cfg(feature = "physics-3d")]
        app.add_plugin(nara_physics3d::Physics3dPlugin).unwrap();
        app.add_systems(
            First,
            consume_screen_pointer_moves.in_set(InputSet::RouteUi),
        )
        .unwrap();
        let world = app.world_mut().unwrap();
        let window = Window {
            resolution: WindowResolution::new(100, 100).with_scale_factor(2.0),
            focused: true,
            ..Default::default()
        };
        world.spawn(window.clone());
        let mesh = world
            .spawn((
                Mesh3d::from_mesh(test_cuboid(Vec3::splat(0.5))),
                Pickable3d::Triangles,
                Transform::from_translation(Vec3::Z * 0.5),
            ))
            .id();
        let camera = world
            .spawn((
                nara_render_data::Camera::pbr_3d().with_render_layers(layers),
                RayPick3d::default(),
            ))
            .id();
        let view = RenderViewId::try_acquire().unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: layers.mask(),
            id: view,
            camera_entity: camera,
            target: RenderTarget::PrimaryWindow,
            viewport: ViewportRect::new(0, 0, 100, 100).unwrap(),
            mapping: ViewMapping3d::new(projection).unwrap().into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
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
        let mut history = world.resource_mut::<OriginHistory>();
        let lease = history.lease();
        history.bind_presentation(&packet, &lease).unwrap();
        publish_presented_world_frame(world, &packet, Some(WorldInputMapping2d::identity()));
        app.step_fixed(Duration::from_millis(17)).unwrap();
        Self {
            app,
            mesh,
            camera,
            view,
            presentation: packet.presentation_stamp(),
            packet,
        }
    }

    fn bind_mesh_submission(
        world: &mut nara_ecs::World,
        packet: &nara_render_frame::RenderFramePacket,
        presentation: RenderPresentationStamp,
    ) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let mut packet = packet.clone();
        let live = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        packet.set_submission(
            presentation.submission_id.unwrap(),
            nara_render_frame::frame::PresentationEpoch::new(std::sync::Arc::downgrade(&live)),
        );
        let mut history = world.resource_mut::<OriginHistory>();
        let lease = history.lease();
        history.bind_presentation(&packet, &lease).unwrap();
        publish_presented_world_frame(world, &packet, Some(WorldInputMapping2d::identity()));
        live
    }

    fn present_depth_panel(&mut self) {
        PresentedDepthPanels::publish(
            self.app.world_mut().unwrap(),
            WindowId::PRIMARY,
            self.presentation,
            [self.view],
        );
    }

    fn hits(&self) -> &WorldPointerHits3d {
        self.app.world().resource::<WorldPointerHits3d>()
    }

    fn move_mesh_to_z(&mut self, depth: f32) {
        let world = self.app.world_mut().unwrap();
        world
            .entity_mut(self.mesh)
            .insert(Transform::from_translation(Vec3::Z * depth));
        self.app.step_fixed(Duration::from_millis(17)).unwrap();
    }

    fn send(
        &mut self,
        exact: bool,
        kinds: impl IntoIterator<Item = InputEdgeKind>,
    ) -> Vec<PointerPickEvent3d> {
        self.app
            .world_mut()
            .unwrap()
            .resource_mut::<Messages<InputEdge>>()
            .write_batch(
                kinds
                    .into_iter()
                    .map(|kind| InputEdge::new(InputWindowId::PRIMARY, InputSeatId::PRIMARY, kind)),
            );
        if exact {
            self.app.step_fixed(Duration::from_millis(17)).unwrap();
        } else {
            self.app
                .update_with_delta(Duration::from_millis(17))
                .unwrap();
        }
        self.app
            .world_mut()
            .unwrap()
            .resource_mut::<Messages<PointerPickEvent3d>>()
            .drain()
            .collect()
    }
}

const CENTER: Vec2 = Vec2::splat(25.0);
const SCREEN: Vec2 = Vec2::splat(24.0);

fn consume_screen_pointer_moves(mut input: ResMut<InputFrame>) {
    if input.edges().first().is_some_and(|edge| {
        matches!(edge.kind, InputEdgeKind::PointerMoved { position, .. } if position == SCREEN)
    }) {
        for index in 0..input.edges().len() {
            input.consume(index);
        }
    }
}

fn pointer_move(position: Vec2) -> InputEdgeKind {
    InputEdgeKind::PointerMoved {
        pointer: InputPointerId::PRIMARY,
        position,
    }
}

fn button(phase: ButtonTransitionPhase, position: Vec2) -> InputEdgeKind {
    InputEdgeKind::PointerButton {
        pointer: InputPointerId::PRIMARY,
        button: MouseButton::Left,
        phase,
        position: Some(position),
    }
}

#[test]
fn projected_mesh_click_and_captured_drag_have_ordered_world_hits() {
    use ButtonTransitionPhase::{Pressed, Released};
    let mut fixture = Fixture::new();
    let events = fixture.send(
        false,
        [
            pointer_move(CENTER),
            button(Pressed, CENTER),
            button(Released, CENTER),
        ],
    );
    assert!(
        matches!(
            events.as_slice(),
            [
                PointerPickEvent3d::Over(_),
                PointerPickEvent3d::Down { .. },
                PointerPickEvent3d::Up { .. },
                PointerPickEvent3d::Click { .. },
            ]
        ),
        "{events:?}"
    );
    for event in &events {
        let pick = event.pick();
        assert_eq!(
            (pick.view, pick.camera, pick.hit.entity),
            (fixture.view, fixture.camera, fixture.mesh)
        );
        assert_eq!(pick.hit.point, Vec3::Z * 0.75);
        assert_eq!(pick.hit.normal, Vec3::Z);
        assert_eq!(pick.hit.distance, 0.25);
    }

    let outside = Vec2::new(46.0, 25.0);
    let events = fixture.send(
        true,
        [
            button(Pressed, CENTER),
            pointer_move(outside),
            button(Released, outside),
        ],
    );
    assert!(
        matches!(
            events.as_slice(),
            [
                PointerPickEvent3d::Down { .. },
                PointerPickEvent3d::Out(_),
                PointerPickEvent3d::DragStart { .. },
                PointerPickEvent3d::Drag { .. },
                PointerPickEvent3d::Up { .. },
                PointerPickEvent3d::DragEnd { .. },
            ]
        ),
        "{events:?}"
    );
    assert_eq!(events[3].pick().hit.entity, fixture.mesh);
    assert_eq!(events[3].pick().logical_position, outside);
}

#[test]
fn despawning_a_pressed_target_cancels_outside_drag_and_release() {
    use ButtonTransitionPhase::{Pressed, Released};

    let outside = Vec2::new(60.0, 25.0);
    for despawn in [false, true] {
        let mut fixture = Fixture::new();
        let pressed = fixture.send(false, [button(Pressed, CENTER), pointer_move(outside)]);
        assert!(matches!(
            pressed.last(),
            Some(PointerPickEvent3d::Drag { .. })
        ));
        if despawn {
            assert!(fixture.app.world_mut().unwrap().despawn(fixture.mesh));
        }
        let released = fixture.send(true, [button(Released, outside)]);
        if despawn {
            assert!(released.is_empty(), "{released:?}");
        } else {
            assert!(
                matches!(released.as_slice(), [PointerPickEvent3d::Up { pick, .. }, PointerPickEvent3d::DragEnd { pick: end, distance, .. }]
                if pick.hit.entity == fixture.mesh && pick.logical_position == outside
                    && end == pick && *distance == outside - CENTER)
            );
        }
    }
}

#[test]
fn capture_loss_and_focus_loss_cancel_the_active_route_once() {
    use ButtonTransitionPhase::{Pressed, Released};
    let outside = Vec2::new(60.0, 25.0);
    for cancel in [
        InputEdgeKind::PointerCaptureLost {
            pointer: InputPointerId::PRIMARY,
        },
        InputEdgeKind::Window(InputWindowEvent::Focused(false)),
    ] {
        let mut fixture = Fixture::new();
        let pressed = fixture.send(false, [button(Pressed, CENTER), pointer_move(outside)]);
        assert!(matches!(
            pressed.last(),
            Some(PointerPickEvent3d::Drag { .. })
        ));

        let result = fixture.send(
            true,
            [cancel, pointer_move(outside), button(Released, outside)],
        );
        assert!(
            matches!(result.as_slice(), [PointerPickEvent3d::Cancel { pick, button: MouseButton::Left }]
            if pick.hit.entity == fixture.mesh && pick.logical_position == outside),
            "{result:?}"
        );
    }
}

#[test]
fn focus_changes_apply_in_input_order_after_window_ingress() {
    use ButtonTransitionPhase::{Pressed, Released};
    let mut app = App::new();
    app.add_systems(
        First,
        (|mut windows: Query<&mut Window>| windows.single_mut().unwrap().focused = false)
            .in_set(FrameIngress),
    )
    .unwrap();
    let mut fixture = Fixture::with_app(app, Mat4::IDENTITY);
    let events = fixture.send(
        false,
        [
            button(Pressed, CENTER),
            InputEdgeKind::Window(InputWindowEvent::Focused(false)),
            button(Released, CENTER),
            button(Pressed, CENTER),
        ],
    );
    assert!(
        matches!(
            events.as_slice(),
            [
                PointerPickEvent3d::Over(_),
                PointerPickEvent3d::Down { .. },
                PointerPickEvent3d::Cancel { .. },
                PointerPickEvent3d::Out(_),
            ]
        ),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .all(|event| event.pick().hit.entity == fixture.mesh)
    );
    let events = fixture.send(
        true,
        [
            button(Pressed, CENTER),
            button(Released, CENTER),
            InputEdgeKind::Window(InputWindowEvent::Focused(true)),
            button(Pressed, CENTER),
            button(Released, CENTER),
        ],
    );
    assert!(
        matches!(
            events.as_slice(),
            [
                PointerPickEvent3d::Over(_),
                PointerPickEvent3d::Down { .. },
                PointerPickEvent3d::Up { .. },
                PointerPickEvent3d::Click { .. },
            ]
        ),
        "{events:?}"
    );
}

#[test]
fn losing_a_camera_or_view_cancels_a_live_capture_once() {
    use ButtonTransitionPhase::{Pressed, Released};
    use nara_render_frame::runtime_integration::clear_presented_world_frame;

    let outside = Vec2::new(60.0, 25.0);
    for lose_camera in [true, false] {
        let mut fixture = Fixture::new();
        let events = fixture.send(false, [button(Pressed, CENTER), pointer_move(outside)]);
        assert!(matches!(
            events.last(),
            Some(PointerPickEvent3d::Drag { .. })
        ));
        let world = fixture.app.world_mut().unwrap();
        if lose_camera {
            assert!(world.despawn(fixture.camera));
        } else {
            clear_presented_world_frame(world);
        }
        let events = fixture.send(true, []);
        assert!(
            matches!(events.as_slice(), [PointerPickEvent3d::Cancel { pick, button: MouseButton::Left }]
            if pick.hit.entity == fixture.mesh && pick.view == fixture.view && pick.logical_position == outside),
            "{events:?}"
        );
        assert!(
            fixture
                .send(true, [pointer_move(outside), button(Released, outside)])
                .is_empty()
        );
    }
}

#[test]
fn captured_drag_and_hover_exit_report_current_coordinates_after_a_fixed_rebase() {
    for exempt in [false, true] {
        captured_drag_after_rebase(exempt);
    }
}

fn captured_drag_after_rebase(exempt: bool) {
    use ButtonTransitionPhase::{Pressed, Released};
    use nara_ecs::{ChildOf, Disabled};
    use nara_scene::{FloatingOrigin3d, WorldOriginOffset3d, spatial::OriginExempt};

    let base = 10_000.0;
    let mut fixture = Fixture::with_projection(Mat4::from_translation(Vec3::NEG_X * base));
    let world = fixture.app.world_mut().unwrap();
    let relay = world.spawn(Disabled).id();
    if exempt {
        world.entity_mut(relay).insert(OriginExempt);
    }
    world
        .entity_mut(fixture.mesh)
        .insert((ChildOf(relay), Transform::from_xyz(base, 0.0, 0.5)));
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();
    let pressed = fixture.send(false, [pointer_move(CENTER), button(Pressed, CENTER)]);
    assert_eq!(pressed.len(), 2);
    assert_eq!(pressed[1].pick().hit.point, Vec3::new(base, 0.0, 0.75));

    fixture
        .app
        .world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xyz(base, 0.0, 0.0)));
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();
    let origin = fixture.app.world().resource::<WorldOriginOffset3d>();
    assert_eq!(origin.accumulated_offset, [f64::from(base), 0.0, 0.0]);
    let expected = Vec3::new(if exempt { base } else { 0.0 }, 0.0, 0.75);
    assert!(fixture.send(true, [pointer_move(CENTER)]).is_empty());
    assert_eq!(fixture.hits().get(0).unwrap().1.unwrap().point, expected);

    let outside = Vec2::new(46.0, 25.0);
    let events = fixture.send(true, [pointer_move(outside), button(Released, outside)]);
    assert!(
        matches!(
            events.as_slice(),
            [
                PointerPickEvent3d::Out(_),
                PointerPickEvent3d::DragStart { .. },
                PointerPickEvent3d::Drag { .. },
                PointerPickEvent3d::Up { .. },
                PointerPickEvent3d::DragEnd { .. },
            ]
        ),
        "{events:?}"
    );
    for event in events {
        assert_eq!(event.pick().hit.entity, fixture.mesh);
        assert_eq!(event.pick().hit.point, expected);
        assert_eq!(event.pick().hit.distance, 0.25);
    }
}

fn drag_fixture() -> (Fixture, Entity, Vec2) {
    let mut fixture = Fixture::new();
    let receiver = fixture
        .app
        .world_mut()
        .unwrap()
        .spawn((
            Mesh3d::from_mesh(test_cuboid(Vec3::splat(0.5))),
            Pickable3d::Triangles,
            Transform::from_xyz(0.65, 0.0, 0.5),
        ))
        .id();
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();
    let drop_at = Vec2::new(41.0, 25.0);
    (fixture, receiver, drop_at)
}

fn dragging_over_receiver() -> (Fixture, Entity, Vec2) {
    let (mut fixture, receiver, drop_at) = drag_fixture();
    let events = fixture.send(
        false,
        [
            button(ButtonTransitionPhase::Pressed, CENTER),
            pointer_move(drop_at),
        ],
    );
    assert!(events.iter().any(|event| matches!(event, PointerPickEvent3d::DragEnter { target, .. } if target.hit.entity == receiver)));
    (fixture, receiver, drop_at)
}

#[test]
fn despawned_drag_source_notifies_the_surviving_receiver_once() {
    use PointerPickEvent3d as Event;
    let (mut fixture, receiver, drop_at) = dragging_over_receiver();
    fixture.app.world_mut().unwrap().despawn(fixture.mesh);
    let events = fixture.send(false, []);
    assert!(
        matches!(events.as_slice(), [Event::DragLeave { source, target, distance, .. }]
        if source.hit.entity == fixture.mesh && target.hit.entity == receiver
        && source.logical_position == drop_at && *distance == drop_at - CENTER),
        "{events:?}"
    );
    assert!(
        fixture
            .send(false, [button(ButtonTransitionPhase::Released, drop_at)])
            .is_empty()
    );
}

#[test]
fn stationary_drag_leaves_hidden_receivers_and_forgets_dead_ones() {
    use PointerPickEvent3d as Event;
    for despawn in [false, true] {
        let (mut fixture, receiver, drop_at) = dragging_over_receiver();
        let world = fixture.app.world_mut().unwrap();
        if despawn {
            world.despawn(receiver);
        } else {
            world
                .entity_mut(receiver)
                .insert(nara_scene::spatial::Visibility::Hidden);
        }
        let mut events = fixture.send(false, []);
        events.extend(fixture.send(true, []));
        if despawn {
            assert!(matches!(events.as_slice(), [Event::Out(_)]), "{events:?}");
        } else {
            assert!(
                matches!(events.as_slice(), [Event::Out(_), Event::DragLeave { target, .. }]
                if target.hit.entity == receiver && target.logical_position == drop_at),
                "{events:?}"
            );
        }
        let released = fixture.send(false, [button(ButtonTransitionPhase::Released, drop_at)]);
        assert!(
            matches!(
                released.as_slice(),
                [Event::Up { .. }, Event::DragEnd { .. }]
            ),
            "{released:?}"
        );
    }
}

#[test]
fn scale_change_waits_for_fresh_logical_pointer_coordinates() {
    use PointerPickEvent3d as Event;
    let mut fixture = Fixture::new();
    assert!(matches!(
        fixture.send(false, [pointer_move(CENTER)]).as_slice(),
        [Event::Over(_)]
    ));
    let change = InputEdgeKind::Window(InputWindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    assert!(matches!(
        fixture.send(false, [change]).as_slice(),
        [Event::Out(_)]
    ));
    // Allow hits again, as after presentation of a fresh frame.
    fixture
        .app
        .world_mut()
        .unwrap()
        .resource_mut::<PickWindows3d>()
        .stale
        .clear();
    assert!(fixture.send(false, []).is_empty());
    assert!(matches!(
        fixture.send(false, [pointer_move(CENTER)]).as_slice(),
        [Event::Over(_)]
    ));
}

#[test]
fn drag_and_drop_routes_source_and_receiver_in_input_order() {
    use ButtonTransitionPhase::{Pressed, Released};
    use PointerPickEvent3d as Event;

    let (mut fixture, receiver, drop_at) = drag_fixture();
    let gap = Vec2::new(33.0, 25.0);
    let events = fixture.send(
        false,
        [
            button(Pressed, CENTER),
            pointer_move(drop_at),
            pointer_move(gap),
            pointer_move(drop_at),
            button(Released, drop_at),
        ],
    );
    assert!(
        matches!(events.as_slice(), [
        Event::Over(_), Event::Down { .. }, Event::Out(_), Event::Over(_),
        Event::DragStart { .. }, Event::DragEnter { .. }, Event::Drag { .. },
        Event::Out(_), Event::DragLeave { .. }, Event::Drag { .. },
        Event::Over(_), Event::DragEnter { .. }, Event::Drag { .. }, Event::Up { .. },
        Event::Drop { source, target, button: MouseButton::Left, distance },
        Event::DragLeave { .. }, Event::DragEnd { pick, distance: end_distance, .. },
    ] if source.hit.entity == fixture.mesh && target.hit.entity == receiver
        && source.logical_position == drop_at && target.logical_position == drop_at
        && *distance == drop_at - CENTER && end_distance == distance && pick == source),
        "{events:?}"
    );
}

#[test]
fn stationary_3d_hover_tracks_visibility_and_respects_consumed_pointer_input() {
    use PointerPickEvent3d as Event;
    use nara_scene::spatial::Visibility;

    let mut fixture = Fixture::new();
    assert!(fixture.send(false, [pointer_move(SCREEN)]).is_empty());
    assert!(fixture.send(true, []).is_empty());
    let events = fixture.send(false, [button(ButtonTransitionPhase::Pressed, CENTER)]);
    assert!(matches!(
        events.as_slice(),
        [Event::Over(_), Event::Down { .. }]
    ));

    for (visibility, visible) in [(Visibility::Hidden, false), (Visibility::Visible, true)] {
        fixture
            .app
            .world_mut()
            .unwrap()
            .entity_mut(fixture.mesh)
            .insert(visibility);
        let mut events = fixture.send(false, []);
        events.extend(fixture.send(true, []));
        if visible {
            assert!(
                matches!(events.as_slice(), [Event::Over(pick)] if pick.hit.entity == fixture.mesh)
            );
        } else {
            assert!(
                matches!(events.as_slice(), [Event::Out(pick)] if pick.hit.entity == fixture.mesh)
            );
        }
        assert!(fixture.send(false, []).is_empty());
    }
    let events = fixture.send(false, [button(ButtonTransitionPhase::Released, CENTER)]);
    assert!(matches!(
        events.as_slice(),
        [Event::Up { .. }, Event::Click { .. }]
    ));
}

#[test]
fn submitted_mesh_uses_the_frozen_ray_but_reports_the_current_world_basis() {
    use nara_asset::model::AlphaMode;
    use nara_core::Affine3A;
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    use nara_render_frame::{PresentedMeshDraw, PresentedMeshes3d, TargetMeshes};
    use nara_scene::{FloatingOrigin3d, WorldOriginOffset3d};

    let base = 10_000.0;
    let mut fixture = Fixture::new();
    let world = fixture.app.world_mut().unwrap();
    let world_origin_offset = [3.0e9, 0.0, 0.0];
    world
        .resource_mut::<WorldOriginOffset3d>()
        .accumulated_offset = world_origin_offset;
    let target = RenderTarget::Window(WindowId::PRIMARY);
    let presentation = RenderPresentationStamp {
        submission_id: Some(1.try_into().unwrap()),
        ..fixture.presentation
    };
    let mesh = PresentedMeshDraw::new(
        fixture.mesh,
        test_cuboid(Vec3::splat(0.5)),
        Affine3A::from_translation(Vec3::new(base, 0.0, 0.5)),
        RenderLayers::DEFAULT,
        AlphaMode::Opaque,
        false,
        0.0,
    )
    .with_pickable(Some(nara_render_frame::PresentedMeshPick3d::Triangles));
    let _live = Fixture::bind_mesh_submission(
        world,
        &fixture
            .packet
            .clone()
            .with_world_origin_offset(world_origin_offset),
        presentation,
    );
    world.resource::<PresentedMeshes3d>().publish(
        target,
        TargetMeshes::new(
            presentation,
            world_origin_offset,
            HashMap::from([(fixture.view, vec![mesh])]),
            || true,
        ),
    );
    world.spawn((FloatingOrigin3d, Transform::from_xyz(base, 0.0, 0.0)));
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();

    let ray = PresentedRay3d {
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        window: WindowId::PRIMARY,
        frame_index: presentation.frame_index,
        presentation,
        target,
        camera: fixture.camera,
        view: fixture.view,
        ray: Ray3d::new(Vec3::new(base, 0.0, 1.0), Vec3::NEG_Z).unwrap(),
        raster_position: CENTER,
        far_distance: Some(1.0),
    };
    let (hit, occluder) = fixture
        .app
        .world_mut()
        .unwrap()
        .run_system_once(move |query: RayPickQuery3d| {
            (
                query.cast_presented(ray, RayPick3d::default(), RenderLayers::DEFAULT),
                query.occluder_distance(ray, RenderLayers::DEFAULT),
            )
        })
        .unwrap();
    let hit = hit.unwrap();
    assert_eq!(hit.entity, fixture.mesh);
    assert_eq!(hit.instance_index, None);
    assert_eq!(hit.point, Vec3::Z * 0.75);
    assert_eq!(hit.distance, 0.25);
    assert_eq!(occluder, Some(0.25));
}

#[test]
fn presented_50k_instances_match_direct_ties_layers_and_reject_stale_ordinals() {
    use nara_asset::model::AlphaMode;
    use nara_core::Affine3A;
    use nara_ecs::World;
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    use nara_render_frame::{PresentedMeshDraw, PresentedMeshPick3d, TargetMeshes};

    let mut fixture = Fixture::new();
    let layer = RenderLayers::layer(3);
    let mesh = test_cuboid(Vec3::splat(0.25));
    let record = |x| MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::new(x, 0., 0.5)),
        ..Default::default()
    };
    let mut records = vec![record(4.); 50_000];
    records[31_337] = record(0.);
    records[49_999] = record(0.);
    let multi = MultiMesh3d::new(mesh.clone(), MultiMesh3dInstances::new(records).unwrap())
        .with_layer_mask(layer);
    let revision = multi.instances.revision();
    let draw = |index: usize, fade| {
        PresentedMeshDraw::new(
            fixture.mesh,
            mesh.clone(),
            multi.visible_instances()[index].transform,
            layer,
            AlphaMode::Opaque,
            false,
            fade,
        )
        .with_pickable(Some(PresentedMeshPick3d::Triangles))
        .with_instance(index as u32, revision)
    };
    // Reverse submission order. At pixel zero only the negative half of the fade covers the ray.
    let mut draws: Vec<_> = (0..50_000)
        .rev()
        .map(|i| draw(i, if i == 31_337 { 0.5 } else { 0. }))
        .collect();
    let alternate = draw(31_337, -0.5);
    assert!(alternate.covers_pixel(Vec2::ZERO));
    assert!(!draw(31_337, 0.5).covers_pixel(Vec2::ZERO));
    draws.push(alternate);
    let host = fixture.mesh;
    fixture
        .app
        .world_mut()
        .unwrap()
        .entity_mut(host)
        .remove::<Mesh3d>()
        .insert((multi, Transform::default()));
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();
    let world = fixture.app.world_mut().unwrap();
    let target = RenderTarget::Window(WindowId::PRIMARY);
    let presentation = RenderPresentationStamp {
        submission_id: Some(1.try_into().unwrap()),
        ..fixture.presentation
    };
    let _live = Fixture::bind_mesh_submission(world, &fixture.packet, presentation);
    world.resource::<PresentedMeshes3d>().publish(
        target,
        TargetMeshes::new(
            presentation,
            [0.; 3],
            HashMap::from([(fixture.view, draws)]),
            || true,
        ),
    );
    let ray = PresentedRay3d {
        view_layers: layer.mask(),
        window: WindowId::PRIMARY,
        frame_index: presentation.frame_index,
        presentation,
        target,
        camera: fixture.camera,
        view: fixture.view,
        ray: Ray3d::new(Vec3::Z, Vec3::NEG_Z).unwrap(),
        raster_position: Vec2::ZERO,
        far_distance: Some(1.),
    };
    let cast = |world: &mut World| {
        world
            .run_system_once(move |q: RayPickQuery3d| {
                let options = RayPick3d::default();
                assert!(
                    q.cast_presented(ray, options, RenderLayers::DEFAULT)
                        .is_none()
                );
                (
                    q.cast(ray.ray, options),
                    q.cast_presented(ray, options, layer),
                )
            })
            .unwrap()
    };
    let (direct, presented) = cast(world);
    assert_eq!(presented, direct);
    let hit = presented.unwrap();
    assert_eq!((hit.entity, hit.instance_index), (host, Some(31_337)));
    assert_eq!(
        hit.instance_revision,
        Some(world.get::<MultiMesh3d>(host).unwrap().instances.revision())
    );
    world.get_mut::<MultiMesh3d>(host).unwrap().visible_count = Some(31_337);
    assert_eq!(cast(world), (None, None));
    let mut multi = world.get_mut::<MultiMesh3d>(host).unwrap();
    multi.visible_count = None;
    multi
        .instances
        .set_range(31_336, &[record(0.), record(4.)])
        .unwrap();
    let (direct, stale) = cast(world);
    let direct = direct.unwrap();
    assert_eq!(direct.instance_index, Some(31_336));
    assert_eq!(
        direct.instance_revision,
        Some(world.get::<MultiMesh3d>(host).unwrap().instances.revision())
    );
    assert_ne!(hit.instance_revision, direct.instance_revision);
    assert_eq!(stale, None);
}

#[test]
fn submitted_mesh_eligibility_is_frozen_but_despawn_reveals_the_next_hit() {
    use nara_asset::model::{AlphaMode, MeshAsset, MeshAttributes};
    use nara_core::Affine3A;
    use nara_ecs::bevy_ecs::system::SystemState;
    use nara_render_frame::{PresentedMeshPick3d, PresentedMeshes3d, TargetMeshes};

    let mut fixture = Fixture::new();
    let world = fixture.app.world_mut().unwrap();
    let front = fixture.mesh;
    let back = world.spawn(Pickable3d::Bounds).id();
    let wall = world.spawn_empty().id();
    let target = RenderTarget::Window(WindowId::PRIMARY);
    let presentation = RenderPresentationStamp {
        submission_id: Some(1.try_into().unwrap()),
        ..fixture.presentation
    };
    let draw = |entity, z: f32, precision| {
        PresentedMeshDraw::new(
            entity,
            test_cuboid(Vec3::splat(0.25)),
            Affine3A::from_translation(Vec3::Z * z),
            RenderLayers::DEFAULT,
            AlphaMode::Opaque,
            false,
            0.0,
        )
        .with_pickable(precision)
    };
    // The ray crosses this triangle's bounds but misses its surface.
    let gap = world.spawn(Pickable3d::Triangles).id();
    let triangle = MeshAsset::new(
        vec![
            Vec3::new(-0.25, 1.0, 0.0),
            Vec3::X,
            Vec3::new(1.0, -0.25, 0.0),
        ],
        vec![0, 1, 2],
        MeshAttributes::default(),
    )
    .unwrap();
    let draws = vec![
        PresentedMeshDraw::new(
            gap,
            std::sync::Arc::new(triangle),
            Affine3A::from_translation(Vec3::Z * 0.875),
            RenderLayers::DEFAULT,
            AlphaMode::Opaque,
            false,
            0.0,
        )
        .with_pickable(Some(PresentedMeshPick3d::Triangles)),
        draw(wall, 0.75, None),
        draw(front, 0.5, Some(PresentedMeshPick3d::Triangles)),
        draw(back, 0.25, Some(PresentedMeshPick3d::Bounds)),
    ];
    let _live = Fixture::bind_mesh_submission(world, &fixture.packet, presentation);
    world.resource::<PresentedMeshes3d>().publish(
        target,
        TargetMeshes::new(
            presentation,
            [0.0; 3],
            HashMap::from([(fixture.view, draws)]),
            || true,
        ),
    );
    let ray = PresentedRay3d {
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        window: WindowId::PRIMARY,
        frame_index: presentation.frame_index,
        presentation,
        target,
        camera: fixture.camera,
        view: fixture.view,
        ray: Ray3d::new(Vec3::Z, Vec3::NEG_Z).unwrap(),
        raster_position: CENTER,
        far_distance: Some(1.0),
    };
    let mut state = SystemState::<RayPickQuery3d>::new(world);
    let mut pick = |world: &nara_ecs::World| {
        state
            .get(world)
            .unwrap()
            .cast_presented(ray, RayPick3d::default(), RenderLayers::DEFAULT)
            .map(|hit| hit.entity)
    };
    assert_eq!(pick(world), Some(front));
    world.entity_mut(front).remove::<Pickable3d>();
    world.entity_mut(front).insert(RenderLayers::layer(3));
    world.entity_mut(wall).insert(Pickable3d::Bounds);
    world.entity_mut(gap).insert(Pickable3d::Bounds);
    assert_eq!(pick(world), Some(front));
    world.entity_mut(front).insert(nara_ecs::Disabled);
    assert_eq!(pick(world), Some(back));
    world.entity_mut(front).remove::<nara_ecs::Disabled>();
    assert_eq!(pick(world), Some(front));
    world.despawn(front);
    assert_eq!(pick(world), Some(back));
    world.despawn(back);
    assert_eq!(pick(world), None);
}

#[test]
fn consumed_edges_and_retired_geometry_do_not_pick_the_scene() {
    use ButtonTransitionPhase::{Pressed, Released};
    let mut fixture = Fixture::new();
    let events = fixture.send(
        false,
        [
            pointer_move(SCREEN),
            button(Pressed, SCREEN),
            button(Released, SCREEN),
        ],
    );
    assert!(events.is_empty());
    let events = fixture.send(
        false,
        [
            InputEdgeKind::Window(InputWindowEvent::Resized {
                logical_size: Vec2::splat(50.0),
            }),
            button(Pressed, CENTER),
            button(Released, CENTER),
        ],
    );
    assert!(events.is_empty());
    assert!(
        fixture
            .send(true, [button(Pressed, CENTER), button(Released, CENTER)])
            .is_empty()
    );
}

#[test]
fn unmarked_wall_occludes_button_edges_without_a_pick_camera_and_after_camera_despawn() {
    use ButtonTransitionPhase::{Pressed, Released};
    let mut fixture = Fixture::new();
    assert!(fixture.presentation.submission_id.is_none());
    let world = fixture.app.world_mut().unwrap();
    world.entity_mut(fixture.mesh).remove::<Pickable3d>();
    world.entity_mut(fixture.camera).remove::<RayPick3d>();
    fixture.present_depth_panel();

    for exact in [false, true] {
        if exact {
            fixture
                .app
                .world_mut()
                .unwrap()
                .entity_mut(fixture.camera)
                .despawn();
        }
        let events = fixture.send(exact, [button(Pressed, CENTER), button(Released, CENTER)]);
        assert!(events.is_empty());
        for index in 0..2 {
            let (ray, scene_hit) = fixture.hits().get(index).unwrap();
            assert_eq!((ray.camera, ray.view), (fixture.camera, fixture.view));
            assert_eq!(scene_hit, None);
            assert_eq!(fixture.hits().occluder_distance(index), Some(0.25));
        }
    }
}

#[test]
fn short_gameplay_range_and_presented_far_clip_bound_their_own_queries() {
    use ButtonTransitionPhase::{Pressed, Released};
    let mut fixture = Fixture::new();
    let world = fixture.app.world_mut().unwrap();
    world
        .get_mut::<RayPick3d>(fixture.camera)
        .unwrap()
        .max_distance = 0.125;
    fixture.present_depth_panel();
    // The orthographic ray runs from z=1 to z=0 and the box extends 0.25 toward the camera.
    for (center_z, expected) in [(0.5, Some(0.25)), (-0.25, Some(1.0)), (-0.5, None)] {
        fixture.move_mesh_to_z(center_z);
        let events = fixture.send(true, [button(Pressed, CENTER), button(Released, CENTER)]);
        assert!(events.is_empty());
        for index in 0..2 {
            let (ray, scene_hit) = fixture.hits().get(index).unwrap();
            assert_eq!(ray.far_distance, Some(1.0));
            assert_eq!(scene_hit, None);
            assert_eq!(fixture.hits().occluder_distance(index), expected);
        }
    }
}

#[test]
fn infinite_projection_occludes_beyond_the_default_gameplay_range() {
    let projection =
        nara_core::camera::rh::proj::directx::perspective_infinite_reverse(1.0, 1.0, 1.0);
    let mut fixture = Fixture::with_projection(projection);
    fixture.present_depth_panel();
    fixture.move_mesh_to_z(-4096.0);
    assert!(fixture.send(false, [pointer_move(CENTER)]).is_empty());
    let (ray, scene_hit) = fixture.hits().get(0).unwrap();
    assert_eq!(ray.far_distance, None);
    assert_eq!(scene_hit, None);
    assert_eq!(fixture.hits().occluder_distance(0), Some(4094.75));
}

#[test]
fn panel_registrations_are_scoped_to_a_presented_window_frame_and_view() {
    let mut fixture = Fixture::new();
    let primary = WindowId::PRIMARY;
    let other = WindowId::new(7);
    let view = fixture.view;
    let stamp = fixture.presentation;
    let world = fixture.app.world_mut().unwrap();
    PresentedDepthPanels::publish(world, other, stamp, [view]);
    for (presentation, registered, expected) in [
        (stamp, view.subview(2), None),
        (
            RenderPresentationStamp {
                frame_index: 2,
                ..stamp
            },
            view,
            None,
        ),
        (
            RenderPresentationStamp {
                source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
                ..stamp
            },
            view,
            None,
        ),
        (stamp, view, Some(0.25)),
    ] {
        PresentedDepthPanels::publish(
            fixture.app.world_mut().unwrap(),
            primary,
            presentation,
            [registered],
        );
        fixture.send(true, [pointer_move(CENTER)]);
        assert_eq!(
            fixture.hits().get(0).unwrap().1.unwrap().entity,
            fixture.mesh
        );
        assert_eq!(fixture.hits().occluder_distance(0), expected);
    }
    let world = fixture.app.world_mut().unwrap();
    PresentedDepthPanels::publish(world, primary, stamp, []);
    assert!(
        world
            .resource::<PresentedDepthPanels>()
            .contains(other, stamp, view)
    );
    PresentedDepthPanels::clear(world, other);
    assert!(
        !world
            .resource::<PresentedDepthPanels>()
            .contains(other, stamp, view)
    );
    fixture.send(true, [pointer_move(CENTER)]);
    assert_eq!(fixture.hits().occluder_distance(0), None);
}

#[cfg(feature = "physics-3d")]
#[test]
fn panel_depth_uses_the_nearest_mesh_or_solid_and_gameplay_can_pick_a_sensor() {
    use nara_physics3d::{Collider3d, Sensor3d};

    let mut fixture = Fixture::new();
    fixture.present_depth_panel();
    let world = fixture.app.world_mut().unwrap();
    let sensor = world
        .spawn((
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.03125),
            },
            Transform::from_translation(Vec3::Z * 0.9375),
            Sensor3d,
        ))
        .id();
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::splat(0.125),
        },
        Transform::from_translation(Vec3::Z * 0.5),
    ));
    world.entity_mut(fixture.camera).insert(RayPick3d {
        max_distance: 0.125,
        meshes: false,
        physics: Some(PhysicsQueryFilter3d {
            include_sensors: true,
            ..Default::default()
        }),
        ..Default::default()
    });
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();
    fixture.send(false, [pointer_move(CENTER)]);
    let hit = fixture.hits().get(0).unwrap().1.unwrap();
    assert_eq!((hit.entity, hit.distance), (sensor, 0.03125));
    assert_eq!(fixture.hits().occluder_distance(0), Some(0.25));

    let world = fixture.app.world_mut().unwrap();
    world.entity_mut(fixture.mesh).despawn();
    world.get_mut::<RayPick3d>(fixture.camera).unwrap().physics = None;
    fixture.send(true, [pointer_move(CENTER)]);
    assert_eq!(fixture.hits().get(0).unwrap().1, None);
    assert_eq!(fixture.hits().occluder_distance(0), Some(0.375));
}

#[cfg(feature = "physics-3d")]
#[test]
fn old_presentation_queries_rebased_colliders_and_authored_meshes_without_hitting_a_decoy() {
    use nara_physics3d::Collider3d;
    use nara_scene::{FloatingOrigin3d, WorldOriginOffset3d};

    let base = 10_000.0;
    let mut fixture = Fixture::with_projection(Mat4::from_translation(Vec3::NEG_X * base));
    fixture.present_depth_panel();
    let world = fixture.app.world_mut().unwrap();
    world
        .entity_mut(fixture.mesh)
        .insert(Transform::from_xyz(base, 0.0, 0.5));
    let shape = Collider3d::Cuboid {
        half_extents: Vec3::splat(0.03125),
    };
    let collider = world
        .spawn((shape.clone(), Transform::from_xyz(base, 0.0, 0.875)))
        .id();
    world.spawn((shape, Transform::from_xyz(2.0 * base, 0.0, 0.9375)));
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();
    fixture.send(false, [pointer_move(CENTER)]);
    assert_eq!(fixture.hits().get(0).unwrap().1.unwrap().entity, collider);

    fixture
        .app
        .world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xyz(base, 0.0, 0.0)));
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();
    let origin = fixture.app.world().resource::<WorldOriginOffset3d>();
    assert_eq!(origin.accumulated_offset, [f64::from(base), 0.0, 0.0]);

    fixture.send(false, [pointer_move(CENTER)]);
    let (ray, hit) = fixture.hits().get(0).unwrap();
    let hit = hit.unwrap();
    assert_eq!(ray.presentation, fixture.presentation);
    assert_eq!(ray.ray.origin(), Vec3::new(base, 0.0, 1.0));
    assert_eq!(hit.entity, collider);
    assert_eq!(hit.point, Vec3::Z * 0.90625);
    assert_eq!(fixture.hits().occluder_distance(0), Some(0.09375));

    fixture.app.world_mut().unwrap().despawn(collider);
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();
    fixture.send(false, [pointer_move(CENTER)]);
    let hit = fixture.hits().get(0).unwrap().1.unwrap();
    assert_eq!(hit.entity, fixture.mesh);
    assert_eq!(hit.point, Vec3::Z * 0.75);
    assert_eq!(fixture.hits().occluder_distance(0), Some(0.25));
}

#[cfg(feature = "physics-3d")]
#[test]
fn panel_clicks_use_the_nearest_visible_solid_on_the_camera_layers() {
    use ButtonTransitionPhase::{Pressed, Released};
    use nara_physics3d::Collider3d;
    use nara_scene::spatial::Visibility;

    let mut fixture = Fixture::with_layers(App::new(), Mat4::IDENTITY, RenderLayers::layer(3));
    fixture.present_depth_panel();
    let camera_layers = RenderLayers::layer(3);
    let shape = Collider3d::Cuboid {
        half_extents: Vec3::splat(0.03125),
    };
    let world = fixture.app.world_mut().unwrap();
    world.despawn(fixture.mesh);
    world.entity_mut(fixture.camera).remove::<RayPick3d>();
    world
        .get_mut::<nara_render_data::Camera>(fixture.camera)
        .unwrap()
        .render_layers = RenderLayers::DEFAULT;
    world.spawn((shape.clone(), Transform::from_translation(Vec3::Z * 0.875)));
    world.spawn((
        shape.clone(),
        Transform::from_translation(Vec3::Z * 0.75),
        camera_layers,
        Visibility::Hidden,
    ));
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();

    let click = || [button(Pressed, CENTER), button(Released, CENTER)];
    fixture.send(false, click());
    for index in 0..2 {
        assert_eq!(fixture.hits().get(index).unwrap().0.view, fixture.view);
        assert_eq!(fixture.hits().occluder_distance(index), None);
    }

    // This solid is in front of the panel at z=0.25, behind both rejected colliders.
    fixture.app.world_mut().unwrap().spawn((
        shape,
        Transform::from_translation(Vec3::Z * 0.5),
        camera_layers,
    ));
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();
    fixture.send(true, click());
    for index in 0..2 {
        assert_eq!(fixture.hits().occluder_distance(index), Some(0.46875));
    }
}

#[cfg(feature = "physics-3d")]
#[test]
fn collider_pick_skips_hidden_hierarchy_and_other_layers_before_choosing_the_nearest_hit() {
    use nara_physics3d::Collider3d;
    use nara_scene::spatial::{ChildOf, Visibility};

    let mut fixture = Fixture::with_layers(App::new(), Mat4::IDENTITY, RenderLayers::layer(3));
    let layers = RenderLayers::layer(3);
    let world = fixture.app.world_mut().unwrap();
    world.despawn(fixture.mesh);
    world
        .get_mut::<nara_render_data::Camera>(fixture.camera)
        .unwrap()
        .render_layers = RenderLayers::DEFAULT;
    let parent = world.spawn((Transform::IDENTITY, Visibility::Hidden)).id();
    let shape = Collider3d::Cuboid {
        half_extents: Vec3::splat(0.03125),
    };
    world.spawn((shape.clone(), Transform::from_xyz(0.0, 0.0, 0.125)));
    world.spawn((
        shape.clone(),
        Transform::from_xyz(0.0, 0.0, 0.25),
        layers,
        ChildOf(parent),
    ));
    let visible = world
        .spawn((shape, Transform::from_xyz(0.0, 0.0, 0.5), layers))
        .id();
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();

    let events = fixture.send(true, [button(ButtonTransitionPhase::Pressed, CENTER)]);
    assert!(
        matches!(events.last(), Some(PointerPickEvent3d::Down { pick, .. }) if pick.hit.entity == visible)
    );
}

#[test]
fn picking_and_panel_occlusion_respect_camera_render_layers() {
    use nara_render_data::RenderLayers;

    let mut fixture = Fixture::new();
    fixture.present_depth_panel();

    // Put mesh on layer 1 while camera views default layer 0: must neither pick nor occlude.
    fixture
        .app
        .world_mut()
        .unwrap()
        .entity_mut(fixture.mesh)
        .insert(RenderLayers::layer(1));
    fixture.send(true, [pointer_move(CENTER)]);
    assert_eq!(fixture.hits().get(0).unwrap().1, None);
    assert_eq!(fixture.hits().occluder_distance(0), None);

    fixture
        .app
        .world_mut()
        .unwrap()
        .entity_mut(fixture.mesh)
        .insert(RenderLayers::layer(0));
    fixture.send(true, [pointer_move(CENTER)]);
    assert_eq!(
        fixture.hits().get(0).unwrap().1.unwrap().entity,
        fixture.mesh
    );
    assert_eq!(fixture.hits().occluder_distance(0), Some(0.25));
}

#[test]
fn presented_picking_never_falls_back_to_the_authored_mesh_of_a_culled_lod() {
    let mut fixture = Fixture::new();
    fixture.present_depth_panel();
    fixture.send(true, [pointer_move(CENTER)]);
    assert_eq!(
        fixture.hits().get(0).unwrap().1.unwrap().entity,
        fixture.mesh
    );
    let world = fixture.app.world_mut().unwrap();
    world
        .entity_mut(fixture.mesh)
        .insert(nara_render_data_3d::LodGroup3d {
            levels: vec![nara_render_data_3d::LodLevel3d {
                max_distance: Some(0.1),
                mesh: nara_asset::AssetProductRef::primary(
                    "d88675b4-cfe8-43fa-86e6-b37035ea5541".parse().unwrap(),
                )
                .into(),
                material: None,
            }],
            ..Default::default()
        });
    fixture.send(true, [pointer_move(CENTER)]);
    assert_eq!(fixture.hits().get(0).unwrap().1, None);
    assert_eq!(fixture.hits().occluder_distance(0), None);
}

#[test]
fn multimesh_from_mesh_supports_ray_picking() {
    use nara_core::Affine3A;
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};

    let mut fixture = Fixture::new();
    let world = fixture.app.world_mut().unwrap();
    world.despawn(fixture.mesh);
    let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::Z * 0.5),
        ..Default::default()
    }])
    .unwrap();
    let multi_entity = world
        .spawn((
            MultiMesh3d::from_mesh(test_cuboid(Vec3::splat(0.5)), instances),
            Pickable3d::Triangles,
            Transform::IDENTITY,
        ))
        .id();
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();
    let events = fixture.send(
        true,
        [
            pointer_move(CENTER),
            button(ButtonTransitionPhase::Pressed, CENTER),
        ],
    );
    assert!(
        matches!(events.last(), Some(PointerPickEvent3d::Down { pick, .. }) if pick.hit.instance_index == Some(0))
    );
    let hit = fixture
        .hits()
        .get(0)
        .unwrap()
        .1
        .expect("MultiMesh3d::from_mesh entity should be ray-pickable");
    assert_eq!(hit.entity, multi_entity);
}

#[test]
fn ui_reorder_after_query_cannot_dispatch_a_click_to_the_replacement_record() {
    use nara_core::Affine3A;
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    let mut app = App::new();
    app.add_systems(
        FrameIntent,
        (|input: Res<InputFrame>, mut hosts: Query<&mut MultiMesh3d>| {
            if !input.edges().is_empty() {
                let mut host = hosts.single_mut().unwrap();
                let records = host.visible_instances();
                let swapped = [records[1], records[0]];
                host.instances.set_range(0, &swapped).unwrap();
            }
        })
        .after(InputSet::QueryWorldPointer)
        .before(InputSet::PickWorld),
    )
    .unwrap();
    let mut fixture = Fixture::with_app(app, Mat4::IDENTITY);
    let records = [0., 5.].map(|x| MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::X * x),
        ..Default::default()
    });
    fixture
        .app
        .world_mut()
        .unwrap()
        .entity_mut(fixture.mesh)
        .remove::<Mesh3d>()
        .insert(MultiMesh3d::from_mesh(
            test_cuboid(Vec3::splat(0.5)),
            MultiMesh3dInstances::new(records).unwrap(),
        ));
    let events = fixture.send(true, [button(ButtonTransitionPhase::Pressed, CENTER)]);
    assert_eq!(
        fixture.hits().get(0).unwrap().1.unwrap().entity,
        fixture.mesh
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, PointerPickEvent3d::Down { .. }))
    );
}

fn sibling_instances() -> Fixture {
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    let mut fixture = Fixture::new();
    let instances = [0., 0.5].map(|x| MultiMesh3dInstance {
        transform: nara_core::Affine3A::from_translation(Vec3::X * x),
        ..Default::default()
    });
    fixture
        .app
        .world_mut()
        .unwrap()
        .entity_mut(fixture.mesh)
        .remove::<Mesh3d>()
        .insert(MultiMesh3d::from_mesh(
            test_cuboid(Vec3::splat(0.25)),
            MultiMesh3dInstances::new(instances).unwrap(),
        ));
    fixture.app.step_fixed(Duration::from_millis(17)).unwrap();
    fixture
}

#[test]
fn sibling_instances_have_distinct_hover_and_drop_targets() {
    let mut fixture = sibling_instances();
    fixture.send(true, [button(ButtonTransitionPhase::Pressed, CENTER)]);
    let events = fixture.send(true, [pointer_move(CENTER + Vec2::X * 12.5)]);
    assert!(
        matches!(&events[..], [PointerPickEvent3d::Out(old), PointerPickEvent3d::Over(new), ..]
        if old.hit.instance_index == Some(0) && new.hit.instance_index == Some(1)),
        "{events:?}"
    );
    assert!(events.iter().any(
        |event| matches!(event, PointerPickEvent3d::DragEnter { source, target, .. }
        if source.hit.instance_index == Some(0) && target.hit.instance_index == Some(1))
    ));
}

#[test]
fn stale_multimesh_press_and_drag_cancel_before_release() {
    use nara_render_data_3d::MultiMesh3d;
    for dragging in [false, true] {
        for edit in ["reorder", "shrink", "remove"] {
            let mut fixture = sibling_instances();
            let events = fixture.send(true, [button(ButtonTransitionPhase::Pressed, CENTER)]);
            let pressed = events.last().unwrap().pick().hit;
            assert_eq!(pressed.instance_index, Some(0));
            assert!(pressed.instance_revision.is_some());
            if dragging {
                let events = fixture.send(true, [pointer_move(CENTER + Vec2::X * 12.5)]);
                assert!(
                    events
                        .iter()
                        .any(|e| matches!(e, PointerPickEvent3d::DragStart { .. }))
                );
            }
            let world = fixture.app.world_mut().unwrap();
            match edit {
                "reorder" => {
                    let mut host = world.get_mut::<MultiMesh3d>(fixture.mesh).unwrap();
                    let records = host.visible_instances();
                    let swapped = [records[1], records[0]];
                    host.instances.set_range(0, &swapped).unwrap();
                }
                "shrink" => {
                    world
                        .get_mut::<MultiMesh3d>(fixture.mesh)
                        .unwrap()
                        .visible_count = Some(0)
                }
                _ => {
                    world.entity_mut(fixture.mesh).remove::<MultiMesh3d>();
                }
            }
            let events = fixture.send(true, [button(ButtonTransitionPhase::Released, CENTER)]);
            assert!(
                events.iter().any(
                    |e| matches!(e, PointerPickEvent3d::Cancel { pick, .. } if pick.hit == pressed)
                ),
                "{edit} {events:?}"
            );
            assert!(!events.iter().any(|e| matches!(
                e,
                PointerPickEvent3d::Up { .. }
                    | PointerPickEvent3d::Click { .. }
                    | PointerPickEvent3d::Drop { .. }
                    | PointerPickEvent3d::DragEnd { .. }
            )));
        }
    }
}

#[test]
fn cached_hit_rechecks_camera_after_ui_routing() {
    for mutation in 0..3 {
        let mut app = App::new();
        app.add_systems(
            FrameIntent,
            (move |world: &mut nara_ecs::World| {
                if world.resource::<InputFrame>().edges().is_empty() {
                    return;
                }
                let camera = world
                    .resource::<WorldPointerHits3d>()
                    .get(0)
                    .unwrap()
                    .0
                    .camera;
                let mut camera = world.entity_mut(camera);
                match mutation {
                    0 => {
                        camera.remove::<RayPick3d>();
                    }
                    1 => {
                        camera.insert(nara_render_data::Camera::flat_2d());
                    }
                    _ => camera.despawn(),
                }
            })
            .after(InputSet::QueryWorldPointer)
            .before(InputSet::PickWorld),
        )
        .unwrap();
        let mut fixture = Fixture::with_app(app, Mat4::IDENTITY);
        let events = fixture.send(true, [button(ButtonTransitionPhase::Pressed, CENTER)]);
        assert_eq!(
            fixture.hits().get(0).unwrap().1.unwrap().entity,
            fixture.mesh
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, PointerPickEvent3d::Down { .. }))
        );
    }
}

#[test]
fn host_focus_loss_removal_and_replacement_cancel_before_release() {
    use PointerPickEvent3d as Event;
    for action in ["blur", "remove", "replace", "disable"] {
        let mut f = Fixture::new();
        f.send(false, [button(ButtonTransitionPhase::Pressed, CENTER)]);
        let world = f.app.world_mut().unwrap();
        let (id, window) = world
            .query::<(Entity, &Window)>()
            .single(world)
            .map(|(id, w)| (id, w.clone()))
            .unwrap();
        match action {
            "blur" => world.get_mut::<Window>(id).unwrap().focused = false,
            "disable" => {
                world.entity_mut(f.mesh).insert(nara_ecs::Disabled);
            }
            _ => {
                world.despawn(id);
                if action == "replace" {
                    world.spawn(window);
                }
            }
        }
        let events = f.send(true, [button(ButtonTransitionPhase::Released, CENTER)]);
        assert!(
            matches!(events.as_slice(), [Event::Cancel { .. }, Event::Out(_), ..]),
            "{action} {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Click { .. } | Event::Up { .. }))
        );
    }
}

#[test]
fn stationary_drag_enters_newly_enabled_receiver_once() {
    use PointerPickEvent3d as Event;
    let (mut f, receiver, _) = dragging_over_receiver();
    f.app
        .world_mut()
        .unwrap()
        .entity_mut(receiver)
        .insert(nara_ecs::Disabled);
    let events = f.send(false, []);
    assert!(
        events.iter().any(
            |event| matches!(event, Event::DragLeave{target,..} if target.hit.entity==receiver)
        )
    );
    f.app
        .world_mut()
        .unwrap()
        .entity_mut(receiver)
        .remove::<nara_ecs::Disabled>();
    let events = f.send(true, []);
    assert!(
        matches!(events.as_slice(),[Event::Over(_),Event::DragEnter{target,..}] if target.hit.entity==receiver),
        "{events:?}"
    );
    assert!(f.send(false, []).is_empty());
}

#[test]
fn changed_instance_or_disabled_winner_recasts_to_the_next_host() {
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    for disable in [false, true] {
        let mut app = App::new();
        app.add_systems(
            FrameIntent,
            (move |world: &mut nara_ecs::World| {
                let Some((_, Some(hit))) = world.resource::<WorldPointerHits3d>().get(0) else {
                    return;
                };
                if disable {
                    world.entity_mut(hit.entity).insert(nara_ecs::Disabled);
                } else {
                    let mut host = world.get_mut::<MultiMesh3d>(hit.entity).unwrap();
                    let mut record = host.visible_instances()[0];
                    record.transform.translation.x = 5.;
                    host.instances.set_range(0, &[record]).unwrap();
                }
            })
            .after(InputSet::QueryWorldPointer)
            .before(InputSet::PickWorld),
        )
        .unwrap();
        let mut f = Fixture::with_app(app, Mat4::IDENTITY);
        let world = f.app.world_mut().unwrap();
        world
            .entity_mut(f.mesh)
            .remove::<Mesh3d>()
            .insert(MultiMesh3d::from_mesh(
                test_cuboid(Vec3::splat(0.5)),
                MultiMesh3dInstances::new([MultiMesh3dInstance::default()]).unwrap(),
            ));
        let back = world
            .spawn((
                Mesh3d::from_mesh(test_cuboid(Vec3::splat(0.25))),
                Pickable3d::Triangles,
                Transform::from_xyz(0., 0., 0.25),
            ))
            .id();
        f.app.step_fixed(Duration::from_millis(17)).unwrap();
        let events = f.send(true, [button(ButtonTransitionPhase::Pressed, CENTER)]);
        assert_eq!(f.hits().get(0).unwrap().1.unwrap().entity, f.mesh);
        assert!(
            events.iter().any(
                |event| matches!(event,PointerPickEvent3d::Down{pick,..} if pick.hit.entity==back)
            ),
            "{events:?}"
        );
    }
}

#[test]
fn presentation_retired_between_query_and_dispatch_rejects_the_cached_press() {
    let mut app = App::new();
    app.add_systems(
        FrameIntent,
        (|world: &mut nara_ecs::World| {
            if !world.resource::<InputFrame>().edges().is_empty() {
                nara_render_frame::runtime_integration::clear_presented_world_frame(world);
            }
        })
        .after(InputSet::QueryWorldPointer)
        .before(InputSet::PickWorld),
    )
    .unwrap();
    let mut f = Fixture::with_app(app, Mat4::IDENTITY);
    let events = f.send(true, [button(ButtonTransitionPhase::Pressed, CENTER)]);
    assert_eq!(f.hits().get(0).unwrap().1.unwrap().entity, f.mesh);
    assert!(events.is_empty(), "{events:?}");
}
