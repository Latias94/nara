use std::time::Duration;

use fret_core::{InputResponse, NodeId, PseudoState, UiTree, layout::ViewportMetrics};
use fret_data::{DataStore, UiValue, parse_blueprint};
use nara_app::{App, RuntimeInstance};
use nara_asset::AssetPlugin;
use nara_core::{Mat4, Ray3d, Vec3};
use nara_ecs::IntoScheduleConfigs;
use nara_ecs::bevy_ecs::message::Messages;
use nara_input::{
    ButtonTransitionPhase::{Pressed, Released},
    InputEdge, InputPlugin, InputWindowId, MouseButton,
};
use nara_render_core::{
    Color, Extent2d, ExtractedView, ExtractedViews, RenderTarget, ViewLoadOp, ViewMapping3d,
    ViewportRect, WorldInputMapping2d, WorldRayHit3d, build_render_frame_packet_with_world_canvas,
    runtime_integration::publish_presented_world_frame,
};
use nara_window::WindowResolution;

use crate::{
    UiActionEvent, UiDocument, UiFrameWork, UiPlugin, UiPresentation, surface::WorldUiPresentation,
};

use super::*;

struct Fixture {
    app: App,
    camera: nara_ecs::Entity,
    view: RenderViewId,
    window: Window,
}

impl Fixture {
    fn new() -> Self {
        Self::with_viewports(ViewportRect::new(0, 0, 100, 100).unwrap(), None)
    }

    fn with_viewports(viewport: ViewportRect, foreground: Option<ViewportRect>) -> Self {
        let runtime = RuntimeInstance::start(App::new()).unwrap();
        let generation = runtime.generation();
        runtime.finish().unwrap();
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
            .unwrap();
        let window = Window {
            resolution: WindowResolution::new(100, 100),
            focused: true,
            ..Default::default()
        };
        let world = app.world_mut().unwrap();
        world.spawn(window.clone());
        let camera = world.spawn_empty().id();
        let view = RenderViewId::try_acquire().unwrap();
        let mut views = ExtractedViews::default();
        let base = ExtractedView {
            id: view,
            camera_entity: camera,
            target: RenderTarget::PrimaryWindow,
            viewport,
            mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        views.push(base);
        if let Some(viewport) = foreground {
            views.push(ExtractedView {
                id: view.subview(1),
                viewport,
                order: 1,
                load: ViewLoadOp::Load,
                ..base
            });
        }
        let frame = build_render_frame_packet_with_world_canvas(
            generation,
            1,
            Some(window.id),
            [&window],
            &views,
            None,
        )
        .unwrap()
        .unwrap();
        publish_presented_world_frame(world, &frame, Some(WorldInputMapping2d::identity()));
        Self {
            app,
            camera,
            view,
            window,
        }
    }

    fn mount(&mut self, name: &str, mode: UiSurfaceMode, view: RenderViewId) -> UiId {
        let source = format!(
            "template Hud {{ button width=100 height=100 label=\"Gate\" on-click=\"{name}\"; }}"
        );
        self.mount_source(&source, mode, view)
    }

    fn mount_source(&mut self, source: &str, mode: UiSurfaceMode, view: RenderViewId) -> UiId {
        let document = UiDocument::new(parse_blueprint(source).unwrap(), "Hud").unwrap();
        self.mount_document(document, mode, view)
    }

    fn mount_document(
        &mut self,
        mut document: UiDocument,
        mode: UiSurfaceMode,
        view: RenderViewId,
    ) -> UiId {
        let metrics = ViewportMetrics::new([100.0, 100.0]);
        if let Some((surface, _)) = mode.world_surface() {
            document.prepare_surface(metrics, surface, 0.0).unwrap();
        } else {
            document.prepare(metrics, 1.0, 0.0).unwrap();
        }
        let revision = document.prepared_revision();
        let mut ui = self.app.world_mut().unwrap().non_send_mut::<Ui>();
        let ui_id = ui.mount(document, mode);
        let mut surfaces = ui.surfaces.borrow_mut();
        let surface = surfaces.get_mut(&ui_id).unwrap();
        surface.presented = Some(UiPresentation {
            window: self.window.id,
            frame_index: 1,
            work: UiFrameWork::default(),
        });
        if matches!(mode, UiSurfaceMode::WorldSpace3d { .. }) {
            surface.world_presented.insert(
                self.window.id,
                WorldUiPresentation {
                    frame_index: 1,
                    layout_revision: revision,
                    mode,
                    views: vec![view],
                },
            );
        }
        ui_id
    }

    fn click(&mut self, exact: bool) -> Vec<String> {
        self.send(click_at(CENTER), exact)
    }

    fn send(&mut self, kinds: impl IntoIterator<Item = InputEdgeKind>, exact: bool) -> Vec<String> {
        let window = InputWindowId::new(self.window.id.get());
        let edges = kinds
            .into_iter()
            .map(|kind| InputEdge::new(window, InputSeatId::PRIMARY, kind));
        self.app
            .world_mut()
            .unwrap()
            .resource_mut::<Messages<InputEdge>>()
            .write_batch(edges);
        if exact {
            self.app.step_fixed(Duration::from_millis(16)).unwrap();
        } else {
            self.app
                .update_with_delta(Duration::from_millis(16))
                .unwrap();
        }
        self.app
            .world_mut()
            .unwrap()
            .resource_mut::<Messages<UiActionEvent>>()
            .drain()
            .filter_map(|event| event.name)
            .collect()
    }

    fn assert_focus(&self, ui: UiId, focused: bool) {
        let document = self.app.world().non_send::<Ui>().document(ui).unwrap();
        let node = document.tree().children(document.root())[0];
        assert_eq!(document.tree().focused(), focused.then_some(node));
        assert_eq!(
            document
                .tree()
                .pseudo_state(node)
                .contains(PseudoState::FOCUSED),
            focused
        );
    }

    fn capture(&self, id: UiId) -> Option<PointerButton> {
        self.app
            .world()
            .non_send::<Ui>()
            .document(id)
            .unwrap()
            .mouse_capture_button()
    }

    fn ray(&self) -> PresentedRay3d {
        PresentedRay3d {
            window: self.window.id,
            camera: self.camera,
            view: self.view,
            frame_index: 1,
            ray: Ray3d::new(Vec3::Z, Vec3::NEG_Z).unwrap(),
            far_distance: Some(1.0),
        }
    }
}

const CENTER: Vec2 = Vec2::splat(50.0);

fn button(button: MouseButton, phase: ButtonTransitionPhase, position: Vec2) -> InputEdgeKind {
    InputEdgeKind::PointerButton {
        pointer: InputPointerId::PRIMARY,
        button,
        phase,
        position: Some(position),
    }
}

fn click_at(point: Vec2) -> [InputEdgeKind; 2] {
    [Pressed, Released].map(|phase| button(MouseButton::Left, phase, point))
}

fn moved(position: Vec2) -> InputEdgeKind {
    InputEdgeKind::PointerMoved {
        pointer: InputPointerId::PRIMARY,
        position,
    }
}

fn panel(depth: f32, depth_test: bool) -> UiSurfaceMode {
    panel_at(0.0, 2.0, depth, depth_test)
}

fn panel_at(x: f32, width: f32, depth: f32, depth_test: bool) -> UiSurfaceMode {
    UiSurfaceMode::WorldSpace3d {
        transform: Mat4::from_translation(Vec3::new(x, 0.0, depth)),
        size_meters: Vec2::new(width, 2.0),
        resolution: Extent2d::new(100, 100).unwrap(),
        double_sided: false,
        depth_test,
    }
}

#[test]
fn screen_then_nearest_presented_world_panel_claim_the_edge_in_both_schedules() {
    let mut fixture = Fixture::new();
    let near = fixture.mount("near", panel(0.8, true), fixture.view);
    fixture.mount("far", panel(0.3, true), fixture.view);
    fixture.mount("other-viewport", panel(0.9, true), fixture.view.subview(1));
    let screen = fixture.mount(
        "screen",
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    assert_eq!(fixture.click(false), ["screen"]);
    let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
    ui.unmount(screen);
    let moved = UiSurfaceMode::WorldSpace3d {
        transform: Mat4::from_translation(Vec3::X * 50.0),
        size_meters: Vec2::splat(2.0),
        resolution: Extent2d::new(100, 100).unwrap(),
        double_sided: false,
        depth_test: true,
    };
    ui.set_surface(near, moved);
    assert_eq!(fixture.click(true), ["far"]);
}

#[test]
fn unpresented_world_panel_leaves_the_press_for_the_scene() {
    let mut fixture = Fixture::new();
    let mode = panel(0.5, true);
    let document = UiDocument::new(
        parse_blueprint(r#"template Hud { button width=100 height=100 on-click="blind"; }"#)
            .unwrap(),
        "Hud",
    )
    .unwrap();
    let surface = fixture
        .app
        .world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .mount(document, mode);
    fixture
        .app
        .add_systems(
            nara_app::CoreStage::First,
            (|frame: Res<InputFrame>| {
                assert_eq!(frame.edges().len(), 2);
                assert!((0..2).all(|index| !frame.is_consumed(index)));
            })
            .in_set(nara_input::InputSet::PickWorld),
        )
        .unwrap();
    assert!(fixture.click(false).is_empty());
    assert_eq!(fixture.capture(surface), None);
}

#[test]
fn changing_world_geometry_cancels_capture_and_clears_hover_before_representing() {
    let mut fixture = Fixture::new();
    let surface = fixture.mount("panel", panel(0.5, true), fixture.view);
    fixture.send(
        [moved(CENTER), button(MouseButton::Left, Pressed, CENTER)],
        false,
    );
    assert_eq!(fixture.capture(surface), Some(PointerButton::Primary));
    let hovered = |fixture: &Fixture| {
        let document = fixture
            .app
            .world()
            .non_send::<Ui>()
            .document(surface)
            .unwrap();
        let node = document.tree().children(document.root())[0];
        document
            .tree()
            .pseudo_state(node)
            .contains(PseudoState::HOVERED)
    };
    assert!(hovered(&fixture));
    assert!(
        fixture
            .app
            .world_mut()
            .unwrap()
            .non_send_mut::<Ui>()
            .set_surface(surface, panel(0.6, true))
    );
    assert_eq!(fixture.capture(surface), None);
    assert!(!hovered(&fixture));
    assert!(
        fixture
            .send([button(MouseButton::Left, Released, CENTER)], true)
            .is_empty()
    );
    assert!(fixture.click(false).is_empty());
}

#[test]
fn panel_occlusion_is_independent_of_gameplay_hits() {
    let mut fixture = Fixture::new();
    fixture.mount("hidden", panel(0.8, true), fixture.view);
    let overlay = fixture.mount("through", panel(0.3, false), fixture.view);
    let ray = fixture.ray();
    let mut queries = WorldPointerHits3d::default();
    queries.begin_batch(2);
    for i in 0..2 {
        queries.set_with_occluder(i, ray, None, Some(0.1));
    }
    fixture.app.world_mut().unwrap().insert_resource(queries);
    assert_eq!(fixture.click(false), ["through"]);
    fixture
        .app
        .world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .unmount(overlay);
    assert!(fixture.click(true).is_empty());
    let mut queries = fixture
        .app
        .world_mut()
        .unwrap()
        .resource_mut::<WorldPointerHits3d>();
    for index in 0..2 {
        queries.set_with_occluder(index, ray, None, Some(1.0 - 0.8));
    }
    assert!(fixture.click(true).is_empty());
    let sensor = WorldRayHit3d {
        entity: fixture.camera,
        point: Vec3::Z * 0.9,
        normal: Vec3::Z,
        distance: 0.1,
    };
    let mut queries = fixture
        .app
        .world_mut()
        .unwrap()
        .resource_mut::<WorldPointerHits3d>();
    for i in 0..2 {
        queries.set_with_occluder(i, ray, Some(sensor), None);
    }
    assert_eq!(fixture.click(true), ["hidden"]);
}

#[test]
fn capture_ignores_unrelated_release_outside_the_view() {
    let mut fixture = Fixture::new();
    let ui = fixture.mount("owner", panel(0.5, true), fixture.view);
    fixture.send(
        [
            button(MouseButton::Left, Pressed, CENTER),
            button(MouseButton::Right, Pressed, CENTER),
            button(MouseButton::Right, Released, Vec2::new(140.0, 50.0)),
        ],
        false,
    );
    assert_eq!(
        fixture
            .app
            .world()
            .non_send::<Ui>()
            .document(ui)
            .unwrap()
            .mouse_capture_button(),
        Some(PointerButton::Primary)
    );
    assert_eq!(
        fixture.send([button(MouseButton::Left, Released, CENTER)], true),
        ["owner"]
    );
}

#[test]
fn captured_slider_commits_unclipped_release_after_a_hud_hover() {
    fn slider_input(
        tree: &mut UiTree,
        data: &mut DataStore,
        root: NodeId,
        event: InputEvent,
    ) -> InputResponse {
        if let InputEvent::PointerUp {
            id,
            button: PointerButton::Primary,
            point: [x, _],
            ..
        } = &event
            && tree.pointer_capture(*id).is_some()
        {
            let path = data.path("release_x");
            assert!(data.set(path, UiValue::F64(f64::from(*x))));
        }
        tree.dispatch_surface_pointer(root, event, Default::default())
    }
    let mut fixture = Fixture::new();
    let slider = fixture.mount_source(r#"template Hud { button width=100 height=100 on-pointer-move="slider.preview" on-pointer-up="slider.commit" on-click="click"; }"#,
        panel_at(0.0, 1.0, 0.5, true), fixture.view);
    fixture
        .app
        .world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .document_mut(slider)
        .unwrap()
        .set_input_handler(slider_input);
    fixture.mount_source(
        r#"template Hud { button width=20 height=100 on-click="hud"; }"#,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );

    // The world panel covers window X = 25..75. The HUD owns X = 0..20.
    let outside = Vec2::new(10.0, 50.0);
    let actions = fixture.send(
        [
            button(MouseButton::Left, Pressed, CENTER),
            moved(outside),
            button(MouseButton::Left, Released, outside),
        ],
        false,
    );
    assert_eq!(actions, ["slider.preview", "slider.commit"]);
    let document = fixture
        .app
        .world()
        .non_send::<Ui>()
        .document(slider)
        .unwrap();
    let path = document.data().find_path("release_x").unwrap();
    let Some(UiValue::F64(x)) = document.data().get(path) else {
        panic!("missing slider release")
    };
    assert!((x + 30.0).abs() < 0.001, "panel X = {x}");
    assert_eq!(document.mouse_capture_button(), None);
}

#[test]
fn screen_hud_cancels_an_in_bounds_world_release() {
    let mut fixture = Fixture::new();
    let owner = fixture.mount("owner", panel(0.5, true), fixture.view);
    fixture.mount_source(
        r#"template Hud { button width=20 height=100 on-pointer-up="hud.up"; }"#,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    let over_hud = Vec2::new(10.0, 50.0);
    assert_eq!(
        fixture.send(
            [
                button(MouseButton::Left, Pressed, CENTER),
                moved(over_hud),
                button(MouseButton::Left, Released, over_hud),
            ],
            true
        ),
        ["hud.up"]
    );
    assert_eq!(fixture.capture(owner), None);
    assert_eq!(fixture.click(false), ["owner"]);
}

#[test]
fn secondary_chord_preserves_primary_screen_capture_through_release() {
    let mut fixture = Fixture::new();
    let hud = fixture.mount(
        "hud.click",
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    let panel = fixture.mount("panel.click", panel(0.5, true), fixture.view);
    assert!(
        fixture
            .send([button(MouseButton::Left, Pressed, CENTER)], false)
            .is_empty()
    );
    assert_eq!(fixture.capture(hud), Some(PointerButton::Primary));

    assert!(
        fixture
            .send(
                [
                    button(MouseButton::Right, Pressed, CENTER),
                    button(MouseButton::Right, Released, CENTER),
                ],
                false
            )
            .is_empty()
    );
    assert_eq!(fixture.capture(hud), Some(PointerButton::Primary));
    assert_eq!(fixture.capture(panel), None);

    assert_eq!(
        fixture.send([button(MouseButton::Left, Released, CENTER)], false),
        ["hud.click"]
    );
    assert_eq!(fixture.capture(hud), None);
}

#[test]
fn wheel_over_hud_or_without_a_position_leaves_the_drag_captured() {
    let mut fixture = Fixture::new();
    let owner = fixture.mount("owner", panel(0.5, true), fixture.view);
    fixture.mount_source(
        r#"template Hud { button width=20 height=100 on-wheel="hud.scroll"; }"#,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    let wheel = |position| InputEdgeKind::Wheel {
        pointer: InputPointerId::PRIMARY,
        delta: Vec2::Y,
        unit: nara_input::MouseWheelUnit::Lines,
        phase: TouchPhase::Moved,
        position,
    };
    assert_eq!(
        fixture.send(
            [
                button(MouseButton::Left, Pressed, CENTER),
                wheel(Some(Vec2::new(10.0, 50.0))),
                wheel(None),
            ],
            false
        ),
        ["hud.scroll"]
    );
    assert_eq!(fixture.capture(owner), Some(PointerButton::Primary));
    assert_eq!(
        fixture.send([button(MouseButton::Left, Released, CENTER)], true),
        ["owner"]
    );
}

#[test]
fn viewport_clipping_and_other_views_cancel_release_on_the_hidden_half_of_a_button() {
    let viewport = ViewportRect::new(0, 0, 60, 100).unwrap();
    for (foreground, released_x) in [(None, 70.0), (ViewportRect::new(50, 0, 50, 100), 55.0)] {
        let mut fixture = Fixture::with_viewports(viewport, foreground);
        let owner = fixture.mount("owner", panel_at(0.0, 4.0, 0.5, true), fixture.view);
        let visible = Vec2::new(30.0, 50.0);
        fixture.send([button(MouseButton::Left, Pressed, visible)], false);
        assert_eq!(fixture.capture(owner), Some(PointerButton::Primary));
        assert!(
            fixture
                .send(
                    [button(
                        MouseButton::Left,
                        Released,
                        Vec2::new(released_x, 50.0)
                    )],
                    true
                )
                .is_empty()
        );
        assert_eq!(fixture.capture(owner), None);
        assert_eq!(fixture.send(click_at(visible), true), ["owner"]);
    }
}

#[test]
fn move_past_an_oblique_panel_horizon_preserves_capture_until_pointer_left() {
    let mut fixture = Fixture::new();
    let mut tilted = panel(0.5, true);
    if let UiSurfaceMode::WorldSpace3d { transform, .. } = &mut tilted {
        *transform *= Mat4::from_rotation_y(std::f32::consts::FRAC_PI_4);
    }
    let owner = fixture.mount("owner", tilted, fixture.view);
    fixture
        .app
        .add_systems(
            nara_app::CoreStage::First,
            (|frame: Res<InputFrame>| {
                for (index, edge) in frame.edges().iter().enumerate() {
                    match edge.kind {
                        InputEdgeKind::PointerMoved { .. } => assert!(frame.is_consumed(index)),
                        InputEdgeKind::PointerLeft { .. } => assert!(!frame.is_consumed(index)),
                        _ => {}
                    }
                }
            })
            .in_set(nara_input::InputSet::PickWorld),
        )
        .unwrap();
    fixture.send(
        [
            button(MouseButton::Left, Pressed, CENTER),
            moved(Vec2::new(10.0, 50.0)),
        ],
        false,
    );
    assert_eq!(fixture.capture(owner), Some(PointerButton::Primary));
    fixture.send(
        [InputEdgeKind::PointerLeft {
            pointer: InputPointerId::PRIMARY,
        }],
        false,
    );
    assert_eq!(fixture.capture(owner), None);
}

#[test]
fn authored_slider_commits_in_world_space_and_clears_capture_on_pointer_leave() {
    let source = r#"template Hud { box width=100 height=100 flex-direction="column" align-items="stretch" {
            slider id=level-slider width=100 height=100 bind:value="{level}" min=0 max=100 step=1 {
                box id=level-track part=track width=100 height=100 {
                    box part=fill
                    box part=thumb width=10 height=10
                }
            }
        } }"#;
    let mut document = UiDocument::new(parse_blueprint(source).unwrap(), "Hud").unwrap();
    let data = document.data_mut();
    let level = data.path("level");
    assert!(data.set(level, UiValue::F64(0.0)));
    let mut fixture = Fixture::new();
    let id = fixture.mount_document(document, panel(0.5, true), fixture.view);
    let point = Vec2::new(55.0, 50.0);
    assert_eq!(
        fixture
            .send(click_at(point), false)
            .last()
            .map(String::as_str),
        Some("level")
    );
    fixture.send([button(MouseButton::Left, Pressed, point)], true);
    assert_eq!(fixture.capture(id), Some(PointerButton::Primary));
    assert!(
        fixture
            .send(
                [InputEdgeKind::PointerLeft {
                    pointer: InputPointerId::PRIMARY
                }],
                true
            )
            .iter()
            .all(|name| name == "level")
    );
    assert_eq!(fixture.capture(id), None);
}

#[test]
fn captured_release_is_cancelled_by_scene_depth_or_a_foreground_panel() {
    let mut fixture = Fixture::new();
    fixture.mount("owner", panel(0.5, true), fixture.view);
    let ray = fixture.ray();
    let mut queries = WorldPointerHits3d::default();
    queries.begin_batch(2);
    queries.set_with_occluder(0, ray, None, None);
    queries.set_with_occluder(1, ray, None, Some(0.1));
    fixture.app.world_mut().unwrap().insert_resource(queries);
    assert!(fixture.click(false).is_empty());
    fixture
        .app
        .world_mut()
        .unwrap()
        .remove_resource::<WorldPointerHits3d>();

    for (depth, tested) in [(0.75, true), (0.5, true), (0.2, false)] {
        fixture.send([button(MouseButton::Left, Pressed, CENTER)], true);
        let front = fixture.mount("front", panel(depth, tested), fixture.view);
        assert!(
            fixture
                .send([button(MouseButton::Left, Released, CENTER)], true)
                .is_empty()
        );
        fixture
            .app
            .world_mut()
            .unwrap()
            .non_send_mut::<Ui>()
            .unmount(front);
    }
}

#[test]
fn picking_prioritizes_overlay_panels_then_distance_then_last_mounted() {
    let mut fixture = Fixture::new();
    for (name, z, tested) in [
        ("overlay-far", 0.1, false),
        ("overlay-near", 0.4, false),
        ("overlay-tie", 0.4, false),
        ("tested", 0.9, true),
    ] {
        fixture.mount(name, panel(z, tested), fixture.view);
    }
    assert_eq!(fixture.click(true), ["overlay-tie"]);
}

#[test]
fn primary_press_moves_focus_between_world_panels_and_clears_it_on_scene_and_hud() {
    let mut fixture = Fixture::new();
    let left = fixture.mount("left", panel_at(-0.5, 0.6, 0.5, true), fixture.view);
    let right = fixture.mount("right", panel_at(0.5, 0.6, 0.5, true), fixture.view);
    let l = Vec2::new(25.0, 50.0);
    let r = Vec2::new(75.0, 50.0);
    fixture.send(click_at(l).into_iter().chain(click_at(r)), false);
    fixture.assert_focus(left, false);
    fixture.assert_focus(right, true);
    fixture.click(true);
    fixture.assert_focus(right, false);
    fixture.send(click_at(l), true);
    fixture.assert_focus(left, true);
    fixture.mount(
        "hud",
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    assert_eq!(fixture.click(false), ["hud"]);
    fixture.assert_focus(left, false);
}

#[test]
fn focus_loss_retirement_and_seat_changes_blur_every_presented_document() {
    fn record_blur(
        tree: &mut UiTree,
        data: &mut DataStore,
        root: NodeId,
        event: InputEvent,
    ) -> InputResponse {
        if event == InputEvent::WindowFocus(false) {
            let path = data.path("blurred");
            assert!(data.set(path, UiValue::Bool(true)));
        }
        tree.dispatch_surface_pointer(root, event, Default::default())
    }
    for event in [
        Some(InputWindowEvent::Focused(false)),
        Some(InputWindowEvent::CloseRequested),
        Some(InputWindowEvent::SurfaceRetired),
        None,
    ] {
        let mut fixture = Fixture::new();
        let a = fixture.mount("a", panel(0.5, true), fixture.view);
        let b = fixture.mount("b", panel(0.7, false), fixture.view);
        for id in [a, b] {
            let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
            let mut doc = ui.document_mut(id).unwrap();
            let node = doc.tree().children(doc.root())[0];
            doc.set_focus(Some(node));
            doc.set_input_handler(record_blur);
        }
        if event.is_none() {
            fixture
                .app
                .world_mut()
                .unwrap()
                .resource_mut::<UiInputSeat>()
                .0 = InputSeatId::new(8);
        }
        fixture.send(event.map(InputEdgeKind::Window), true);
        for id in [a, b] {
            fixture.assert_focus(id, false);
            let doc = fixture.app.world().non_send::<Ui>().document(id).unwrap();
            let path = doc.data().find_path("blurred").unwrap();
            assert_eq!(doc.data().get(path), Some(&UiValue::Bool(true)));
        }
    }
}
