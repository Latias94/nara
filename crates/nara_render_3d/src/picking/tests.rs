use std::time::Duration;

use nara_app::RuntimeInstance;
use nara_asset::AssetPlugin;
use nara_core::{Mat4, Vec3};
use nara_ecs::bevy_ecs::message::Messages;
use nara_input::{InputEdge, InputPlugin, InputWindowId};
use nara_render_core::{
    Color, ExtractedView, ExtractedViews, RenderTarget, ViewLoadOp, ViewMapping3d, ViewportRect,
    WorldInputMapping2d, build_render_frame_packet_with_world_canvas,
    runtime_integration::publish_presented_world_frame,
};
use nara_scene::spatial::{Spatial3dPlugin, Transform3d};
use nara_window::WindowResolution;

use crate::{Mesh3d, Render3dPlugin, geometry::cuboid};

use super::*;

struct Fixture {
    app: App,
    mesh: Entity,
    camera: Entity,
    view: RenderViewId,
}

impl Fixture {
    fn new() -> Self {
        let runtime = RuntimeInstance::start(App::new()).unwrap();
        let generation = runtime.generation();
        runtime.finish().unwrap();
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            Spatial3dPlugin,
            InputPlugin,
            Render3dPlugin,
            RayPick3dPlugin,
        ))
        .unwrap();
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
                Mesh3d(cuboid(Vec3::splat(0.5)).unwrap()),
                Pickable3d::Triangles,
                Transform3d::from_translation(Vec3::Z * 0.5),
            ))
            .id();
        let camera = world.spawn(RayPick3d::default()).id();
        let view = RenderViewId::try_acquire().unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            id: view,
            camera_entity: camera,
            target: RenderTarget::PrimaryWindow,
            viewport: ViewportRect::new(0, 0, 100, 100).unwrap(),
            mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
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
        publish_presented_world_frame(world, &packet, Some(WorldInputMapping2d::identity()));
        app.step_fixed(Duration::from_millis(17)).unwrap();
        Self {
            app,
            mesh,
            camera,
            view,
        }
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
                PointerPickEvent3d::Drag { .. },
                PointerPickEvent3d::Up { .. },
            ]
        ),
        "{events:?}"
    );
    assert_eq!(events[2].pick().hit.entity, fixture.mesh);
    assert_eq!(events[2].pick().logical_position, outside);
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
