use std::time::Duration;

use fret_core::{InputResponse, NodeId, PseudoState, UiTree, Utf16Range, layout::ViewportMetrics};
use fret_data::{DataStore, UiValue, parse_blueprint};
use nara_app::{App, RuntimeInstance};
use nara_asset::AssetPlugin;
use nara_core::{Mat4, Ray3d, Vec3};
use nara_ecs::IntoScheduleConfigs;
use nara_ecs::bevy_ecs::message::Messages;
use nara_input::{
    AxisValue,
    ButtonTransitionPhase::{Pressed, Released},
    GamepadAxis, GamepadButton, GamepadInputKind, ImeEventKind, InputEdge, InputPlugin,
    InputWindowId, KeyCode, KeyboardContext, MouseButton,
};
use nara_render_core::{
    Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    ViewLoadOp, ViewMapping3d, ViewportRect, WorldInputMapping2d, WorldRayHit3d,
    build_render_frame_packet_with_world_canvas, frame::build_render_frame_packet_for_source,
    runtime_integration::publish_presented_world_frame,
};
use nara_window::WindowResolution;

use crate::{
    UiActionEvent, UiDocument, UiFrameWork, UiInputSeat, UiPlugin, UiPresentation,
    WorldUiPresentation,
};

use super::*;

struct Fixture {
    app: App,
    camera: nara_ecs::Entity,
    view: RenderViewId,
    presentation: RenderPresentationStamp,
    window: Window,
    window_entity: nara_ecs::Entity,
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
        let window_entity = world.spawn(window.clone()).id();
        let camera = world.spawn_empty().id();
        let view = RenderViewId::try_acquire().unwrap();
        let mut views = ExtractedViews::default();
        let base = ExtractedView {
            view_layers: nara_core::RenderLayerMask::DEFAULT,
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
            presentation: frame.presentation_stamp(),
            window,
            window_entity,
        }
    }

    fn mount(&mut self, name: &str, mode: UiSurfaceMode, view: RenderViewId) -> UiId {
        let source = format!(
            r#"@fret(1)

action activate() = "{name}"

export component Hud() {{
    button(w: 100px, h: 100px, label: "Gate") {{
        on click => emit activate()
    }}
}}"#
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
        let revision = document.layout_revision();
        let mut ui = self.app.world_mut().unwrap().non_send_mut::<Ui>();
        let ui_id = ui.mount(document, mode);
        let mut surfaces = ui.surfaces.borrow_mut();
        let surface = surfaces.get_mut(&ui_id).unwrap();
        surface.screen_receipt = Some(crate::surface::ScreenReceipt::fixture(
            1,
            surface.binding_generation,
            surface.document.settled_layout_revision(),
        ));
        surface.presented = Some(UiPresentation {
            window: self.window.id,
            frame_index: 1,
            work: UiFrameWork::default(),
        });
        if matches!(mode, UiSurfaceMode::WorldSpace3d { .. }) {
            surface.publish_world_view(
                RenderTarget::Window(self.window.id),
                self.presentation,
                WorldUiPresentation {
                    painter_depth: match mode {
                        UiSurfaceMode::WorldSpace3d { transform, .. } => {
                            1. - f64::from(transform.w_axis.z)
                        }
                        _ => unreachable!(),
                    },
                    layout_revision: revision,
                    mode,
                    work: UiFrameWork::default(),
                    view: ExtractedView {
                        view_layers: nara_core::RenderLayerMask::DEFAULT,
                        id: view,
                        camera_entity: self.camera,
                        target: RenderTarget::PrimaryWindow,
                        viewport: ViewportRect::new(0, 0, 100, 100).unwrap(),
                        mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
                        order: 0,
                        load: ViewLoadOp::Load,
                    },
                },
                None,
            );
        }
        ui_id
    }

    fn click(&mut self, exact: bool) -> Vec<String> {
        self.send(click_at(CENTER), exact)
    }

    fn send(&mut self, kinds: impl IntoIterator<Item = InputEdgeKind>, exact: bool) -> Vec<String> {
        self.send_to(InputSeatId::PRIMARY, kinds, exact, 16)
    }

    fn send_to(
        &mut self,
        seat: InputSeatId,
        kinds: impl IntoIterator<Item = InputEdgeKind>,
        exact: bool,
        millis: u64,
    ) -> Vec<String> {
        let window = InputWindowId::new(self.window.id.get());
        let edges = kinds
            .into_iter()
            .map(|kind| InputEdge::new(window, seat, kind));
        self.drive(edges, exact, millis)
            .into_iter()
            .filter_map(|event| event.name)
            .collect()
    }

    fn drive(
        &mut self,
        edges: impl IntoIterator<Item = InputEdge>,
        exact: bool,
        millis: u64,
    ) -> Vec<UiActionEvent> {
        self.app
            .world_mut()
            .unwrap()
            .resource_mut::<Messages<InputEdge>>()
            .write_batch(edges);
        if exact {
            self.app.step_fixed(Duration::from_millis(millis)).unwrap();
        } else {
            self.app
                .update_with_delta(Duration::from_millis(millis))
                .unwrap();
        }
        self.app
            .world_mut()
            .unwrap()
            .resource_mut::<Messages<UiActionEvent>>()
            .drain()
            .collect()
    }

    fn tick(&mut self, millis: u64) {
        self.drive([], false, millis);
    }

    fn focused_key(&self, id: UiId, seat: InputSeatId) -> Option<String> {
        let doc = self.app.world().non_send::<Ui>().document(id).unwrap();
        doc.tree()
            .focused_for_seat(SeatId(seat.get()))
            .and_then(|node| doc.tree().key(node))
            .map(str::to_owned)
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
            view_layers: nara_core::RenderLayerMask::DEFAULT,
            window: self.window.id,
            camera: self.camera,
            view: self.view,
            frame_index: 1,
            presentation: self.presentation,
            target: RenderTarget::Window(self.window.id),
            ray: Ray3d::new(Vec3::Z, Vec3::NEG_Z).unwrap(),
            raster_position: CENTER,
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
fn stationary_cursor_refreshes_after_screen_and_world_layout_changes() {
    for mode in [
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        panel(0.5, true),
    ] {
        let mut fixture = Fixture::new();
        let source = r#"@fret(1)

extern readonly hide_cursor: Bool

export component Hud() {
    row(w: 100px, h: 100px) {
        if (hide_cursor == true) {
            frame(w: 100px, h: 100px, hit: .opaque, cursor: .none)
        }
    }
}"#;
        let mut document = UiDocument::new(parse_blueprint(source).unwrap(), "Hud").unwrap();
        let path = document.data_mut().path("hide_cursor");
        assert!(document.data_mut().set(path, UiValue::Bool(true)));
        let id = fixture.mount_document(document, mode, fixture.view);
        let cursor = |fixture: &Fixture| {
            *fixture
                .app
                .world()
                .get::<WindowCursorHint>(fixture.window_entity)
                .unwrap()
        };
        fixture.send([moved(CENTER)], false);
        assert_eq!(cursor(&fixture), WindowCursorHint::Hide, "{mode:?}");

        let target = RenderTarget::Window(fixture.window.id);
        let stamp = fixture.presentation;
        let view = fixture.view;
        for (hide, expected) in [
            (false, WindowCursorHint::Inherit),
            (true, WindowCursorHint::Hide),
        ] {
            {
                let ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
                let mut surfaces = ui.surfaces.borrow_mut();
                let surface = surfaces.get_mut(&id).unwrap();
                let presented = surface.world_presentation(target, view, stamp).copied();
                let metrics = ViewportMetrics::new([100.0, 100.0]);
                assert!(surface.document.data_mut().set(path, UiValue::Bool(hide)));
                if let Some((render_surface, _)) = mode.world_surface() {
                    surface
                        .document
                        .prepare_surface(metrics, render_surface, 0.0)
                        .unwrap();
                    let updated = WorldUiPresentation {
                        layout_revision: surface.document.layout_revision(),
                        ..presented.unwrap()
                    };
                    surface.clear_world_target_views(target);
                    surface.publish_world_view(target, stamp, updated, None);
                } else {
                    surface.document.prepare(metrics, 1.0, 0.0).unwrap();
                    surface.screen_receipt = Some(crate::surface::ScreenReceipt::fixture(
                        1,
                        surface.binding_generation,
                        surface.document.settled_layout_revision(),
                    ));
                }
            }
            fixture.tick(16);
            assert_eq!(cursor(&fixture), expected, "{mode:?}");
        }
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
        parse_blueprint(
            r#"@fret(1)

action blind() = "blind"

export component Hud() {
    button(w: 100px, h: 100px) {
        on click => emit blind()
    }
}"#,
        )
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
fn world_routing_rejects_rays_from_a_different_render_source_or_target() {
    let mut fixture = Fixture::new();
    let panel = fixture.mount("panel", panel(0.5, true), fixture.view);
    let ray = fixture.ray();
    let wrong_image = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    for (projection, actions) in [
        (
            PresentedRay3d {
                presentation: RenderPresentationStamp {
                    source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
                    ..ray.presentation
                },
                ..ray
            },
            &[][..],
        ),
        (
            PresentedRay3d {
                target: wrong_image,
                ..ray
            },
            &[][..],
        ),
        (ray, &["panel"][..]),
    ] {
        let mut queries = WorldPointerHits3d::default();
        queries.begin_batch(2);
        for index in 0..2 {
            queries.set(index, projection, None);
        }
        fixture.app.world_mut().unwrap().insert_resource(queries);
        assert_eq!(fixture.click(true), actions);
        assert_eq!(fixture.capture(panel), None);
    }
}

#[test]
fn surface_retirement_restores_world_pointer_and_keyboard_on_first_new_receipt() {
    let mut fixture = Fixture::new();
    let id = fixture.mount("panel", panel(0.5, true), fixture.view);
    let target = RenderTarget::Window(fixture.window.id);
    let geometry = fixture
        .app
        .world()
        .non_send::<Ui>()
        .world_presentation(id, target, fixture.view, fixture.presentation)
        .unwrap();
    assert_eq!(fixture.click(false), ["panel"]);
    fixture.send(
        [InputEdgeKind::Window(InputWindowEvent::SurfaceRetired)],
        false,
    );
    fixture.assert_focus(id, false);
    assert!(fixture.click(false).is_empty());
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        load: ViewLoadOp::Clear(Color::BLACK),
        ..geometry.view
    });
    let frame = build_render_frame_packet_for_source(
        fixture.presentation.source_generation,
        2,
        Some(fixture.window.id),
        [&fixture.window],
        &views,
        None,
        None,
    )
    .unwrap()
    .unwrap();
    let world = fixture.app.world_mut().unwrap();
    publish_presented_world_frame(world, &frame, Some(WorldInputMapping2d::identity()));
    world
        .non_send::<Ui>()
        .surfaces
        .borrow_mut()
        .get_mut(&id)
        .unwrap()
        .publish_world_view(target, frame.presentation_stamp(), geometry, None);
    assert_eq!(fixture.click(false), ["panel"]);
    assert_eq!(
        fixture.send(
            [InputEdgeKind::Key {
                key: KeyCode::Enter,
                phase: Pressed
            }],
            true
        ),
        ["panel"]
    );
}

#[test]
fn world_capture_continues_across_frames_of_the_same_render_source() {
    let mut fixture = Fixture::new();
    let id = fixture.mount("panel", panel(0.5, true), fixture.view);
    let target = RenderTarget::Window(fixture.window.id);
    let geometry = fixture
        .app
        .world()
        .non_send::<Ui>()
        .world_presentation(id, target, fixture.view, fixture.presentation)
        .unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        load: ViewLoadOp::Clear(Color::BLACK),
        ..geometry.view
    });
    fixture.send([button(MouseButton::Left, Pressed, CENTER)], false);
    assert_eq!(fixture.capture(id), Some(PointerButton::Primary));

    let current = fixture.presentation.source_generation;
    let replacement = RenderFrameSourceGeneration::try_acquire().unwrap();
    for (generation, expected_capture) in
        [(current, Some(PointerButton::Primary)), (replacement, None)]
    {
        let frame = build_render_frame_packet_for_source(
            generation,
            2,
            Some(fixture.window.id),
            [&fixture.window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let world = fixture.app.world_mut().unwrap();
        publish_presented_world_frame(world, &frame, Some(WorldInputMapping2d::identity()));
        world
            .non_send::<Ui>()
            .surfaces
            .borrow_mut()
            .get_mut(&id)
            .unwrap()
            .publish_world_view(target, frame.presentation_stamp(), geometry, None);
        fixture.tick(16);
        assert_eq!(fixture.capture(id), expected_capture);
    }
    assert!(
        fixture
            .send([button(MouseButton::Left, Released, CENTER)], false)
            .is_empty()
    );
    assert_eq!(fixture.click(false), ["panel"]);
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
    let slider = fixture.mount_source(
        r#"@fret(1)

action slider_preview() = "slider.preview"

action slider_commit() = "slider.commit"

action click() = "click"

export component Hud() {
    button(w: 100px, h: 100px) {
        on pointer_move => emit slider_preview()
        on pointer_up => emit slider_commit()
        on click => emit click()
    }
}"#,
        panel_at(0.0, 1.0, 0.5, true),
        fixture.view,
    );
    fixture
        .app
        .world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .document_mut(slider)
        .unwrap()
        .set_input_handler(slider_input);
    fixture.mount_source(
        r#"@fret(1)

action hud() = "hud"

export component Hud() {
    button(w: 20px, h: 100px) {
        on click => emit hud()
    }
}"#,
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
        r#"@fret(1)

action hud_up() = "hud.up"

export component Hud() {
    button(w: 20px, h: 100px) {
        on pointer_up => emit hud_up()
    }
}"#,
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
        r#"@fret(1)

action hud_scroll() = "hud.scroll"

export component Hud() {
    button(w: 20px, h: 100px) {
        on wheel => emit hud_scroll()
    }
}"#,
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
    let source = r#"@fret(1)

extern level: Number?

export component Hud() {
    col(w: 100px, h: 100px, align: .stretch) {
        slider(key: "level-slider", w: 100px, h: 100px, min: 0, max: 100, step: 1, value <=> level) {
            row(key: "level-track", w: 100px, h: 100px) @wire(headless::Slider::Track) as part track {
                frame @wire(headless::Slider::Fill) as part fill
                frame(w: 10px, h: 10px) @wire(headless::Slider::Thumb) as part thumb
            }
        }
    }
}"#;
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
fn hud_and_world_focus_changes_preserve_input_order_within_one_batch() {
    let mut fixture = Fixture::new();
    let world = fixture.mount("world", panel(0.5, true), fixture.view);
    let hud = fixture.mount_source(
        r#"@fret(1)

action hud() = "hud"

export component Hud() {
    button(w: 45px, h: 100px) {
        on click => emit hud()
    }
}"#,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    let hud_point = Vec2::new(25.0, 50.0);
    let world_point = Vec2::new(75.0, 50.0);
    let actions = fixture.send(
        click_at(world_point).into_iter().chain(click_at(hud_point)),
        false,
    );
    assert_eq!(actions, ["world", "hud"]);
    fixture.assert_focus(world, false);
    fixture.assert_focus(hud, true);

    let activate = || [key(KeyCode::Enter, Pressed), key(KeyCode::Enter, Released)];
    let actions = fixture.send(
        activate()
            .into_iter()
            .chain(click_at(world_point))
            .chain(activate())
            .chain(click_at(hud_point))
            .chain(activate()),
        true,
    );
    assert_eq!(actions, ["hud", "world", "world", "hud", "hud"]);
    fixture.assert_focus(world, false);
    fixture.assert_focus(hud, true);
}

#[test]
fn text_before_a_second_hud_click_stays_in_the_first_field() {
    let mut fixture = Fixture::new();
    let hud = fixture.mount_source(
        r#"@fret(1)

state first: String = ""

state second: String = ""

export component Hud() {
    col(w: 100px, h: 100px) {
        text_input(key: "first", w: 100px, h: 35px, value <=> first)
        text_input(key: "second", w: 100px, h: 35px, value <=> second)
    }
}"#,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    let first = Vec2::new(20.0, 12.0);
    let second = Vec2::new(20.0, 46.0);
    fixture.send(click_at(first), false);
    fixture.send(
        [InputEdgeKind::Text("甲".into())]
            .into_iter()
            .chain(click_at(second))
            .chain([InputEdgeKind::Text("乙".into())]),
        true,
    );

    let doc = fixture.app.world().non_send::<Ui>().document(hud).unwrap();
    let container = doc.tree().children(doc.root())[0];
    let fields = doc.tree().children(container);
    for (field, text) in fields.iter().zip(["甲", "乙"]) {
        assert_eq!(
            doc.tree()
                .text_for_range_utf16(*field, Utf16Range::new(0, 1)),
            Some(text)
        );
    }
}

#[test]
fn keyboard_and_gamepad_activate_the_focused_world_panel() {
    let mut fixture = Fixture::new();
    let panel = fixture.mount("world", panel(0.5, true), fixture.view);
    assert_eq!(fixture.click(false), ["world"]);
    fixture.assert_focus(panel, true);
    assert_eq!(
        fixture.send(
            [InputEdgeKind::Key {
                key: KeyCode::Enter,
                phase: Pressed,
            }],
            true,
        ),
        ["world"]
    );
    assert_eq!(
        fixture.send(
            [InputEdgeKind::Gamepad {
                gamepad: 4,
                kind: GamepadInputKind::Button {
                    button: GamepadButton::South,
                    phase: Pressed,
                },
            }],
            false,
        ),
        ["world"]
    );
}

#[test]
fn world_text_edit_receives_paired_text_preedit_commit_and_backspace_repeat() {
    let mut fixture = Fixture::new();
    let id = fixture.mount_source(
        r#"@fret(1)

extern value: String

export component Hud() {
    text_input(key: "entry", w: 100px, h: 35px, value <=> value)
}"#,
        panel(0.5, true),
        fixture.view,
    );
    let point = Vec2::new(22.0, 12.0);
    fixture.send(
        [moved(point), button(MouseButton::Left, Pressed, point)],
        false,
    );
    let state = fixture.app.world().resource::<UiPointerState>().clone();
    assert_eq!(state.hovered_ui(), Some(id));
    assert_eq!(state.focused_ui(), Some(id));
    assert!(state.is_over_ui() && state.is_capturing_pointer() && state.is_capturing_keyboard());
    let per_seat = state.for_seat(fixture.window.id, InputSeatId::PRIMARY);
    assert_eq!(per_seat.hovered_ui(), Some(id));
    assert_eq!(per_seat.focused_ui(), Some(id));
    assert!(per_seat.is_capturing_pointer() && per_seat.is_capturing_keyboard());
    assert_eq!(state.for_window(fixture.window.id), per_seat);
    assert_eq!(
        state
            .for_seat(fixture.window.id, InputSeatId::new(9))
            .hovered_ui(),
        None
    );
    let ime = |fixture: &Fixture| {
        *fixture
            .app
            .world()
            .get::<WindowImeState>(fixture.window_entity)
            .unwrap()
    };
    assert!(ime(&fixture).enabled && ime(&fixture).candidate_rect.is_some());

    let window = InputWindowId::new(fixture.window.id.get());
    let edge = |kind| InputEdge::new(window, InputSeatId::PRIMARY, kind);
    fixture.drive(
        [
            edge(button(MouseButton::Left, Released, point)),
            edge(key(KeyCode::KeyA, Pressed)),
            edge(InputEdgeKind::Text("abc".into()))
                .with_keyboard_context(KeyboardContext::TextFromPress(KeyCode::KeyA)),
            edge(InputEdgeKind::Ime(ImeEventKind::Preedit {
                text: "中".into(),
                cursor: Some((3, 3)),
            })),
        ],
        true,
        16,
    );
    let draft = |fixture: &Fixture, range| {
        let doc = fixture.app.world().non_send::<Ui>().document(id).unwrap();
        let node = doc.tree().focused().unwrap();
        (
            doc.tree()
                .text_for_range_utf16(node, range)
                .map(str::to_owned),
            doc.tree().marked_range_utf16(node),
        )
    };
    assert_eq!(
        draft(&fixture, Utf16Range::new(0, 4)),
        (Some("abc中".into()), Some(Utf16Range::new(3, 4)))
    );
    fixture.send(
        [InputEdgeKind::Ime(ImeEventKind::Commit("文".into()))],
        false,
    );
    assert_eq!(
        draft(&fixture, Utf16Range::new(0, 4)),
        (Some("abc文".into()), None)
    );
    fixture.send([key(KeyCode::Backspace, Pressed)], false);
    assert_eq!(
        draft(&fixture, Utf16Range::new(0, 3)).0.as_deref(),
        Some("abc")
    );
    fixture.tick(399);
    assert_eq!(
        draft(&fixture, Utf16Range::new(0, 3)).0.as_deref(),
        Some("abc")
    );
    fixture.tick(1);
    assert_eq!(
        draft(&fixture, Utf16Range::new(0, 2)).0.as_deref(),
        Some("ab")
    );
    fixture.send([key(KeyCode::Backspace, Released)], true);
    fixture.send(
        [InputEdgeKind::Window(InputWindowEvent::Focused(false))],
        false,
    );
    let state = fixture.app.world().resource::<UiPointerState>().clone();
    assert_eq!(state.focused_ui(), None);
    assert!(!state.is_over_ui() && !state.is_capturing_pointer() && !state.is_capturing_keyboard());
    assert_eq!(state.for_window(fixture.window.id), Default::default());
    assert!(!ime(&fixture).enabled);
}

fn key(key: KeyCode, phase: ButtonTransitionPhase) -> InputEdgeKind {
    InputEdgeKind::Key { key, phase }
}

fn pad(button: GamepadButton, phase: ButtonTransitionPhase) -> InputEdgeKind {
    InputEdgeKind::Gamepad {
        gamepad: 4,
        kind: GamepadInputKind::Button { button, phase },
    }
}

fn stick(axis: GamepadAxis, value: f32) -> InputEdgeKind {
    InputEdgeKind::Gamepad {
        gamepad: 4,
        kind: GamepadInputKind::Axis {
            axis,
            value: AxisValue::new(value).unwrap(),
        },
    }
}

const MENU: &str = r#"@fret(1)

action one() = "one"

action two() = "two"

action three() = "three"

action four() = "four"

export component Hud() {
    col(w: 100px, h: 100px) {
        button(key: "one", w: 100px, h: 20px) {
            on click => emit one()
        }
        button(key: "two", w: 100px, h: 20px) {
            on click => emit two()
        }
        button(key: "three", w: 100px, h: 20px) {
            on click => emit three()
        }
        button(key: "four", w: 100px, h: 20px) {
            on click => emit four()
        }
    }
}"#;

#[test]
fn arrows_and_dpad_repeat_on_real_time_until_released() {
    let mut fixture = Fixture::new();
    let screen = UiSurfaceMode::ScreenOverlay {
        target: RenderTarget::PrimaryWindow,
    };
    let id = fixture.mount_source(MENU, screen, fixture.view);
    fixture
        .app
        .world_mut()
        .unwrap()
        .insert_resource(UiNavigationRepeatSettings {
            initial_delay: Duration::from_millis(45),
            repeat_interval: Duration::from_millis(20),
        });
    fixture.send(click_at(Vec2::new(25.0, 10.0)), false);
    let assert_focus = |fixture: &Fixture, target| {
        assert_eq!(
            fixture.focused_key(id, InputSeatId::PRIMARY).as_deref(),
            Some(target)
        );
    };
    assert_focus(&fixture, "one");
    fixture.send([key(KeyCode::ArrowDown, Pressed)], false);
    assert_focus(&fixture, "two");
    fixture.tick(44);
    assert_focus(&fixture, "two");
    fixture.tick(1);
    assert_focus(&fixture, "three");
    fixture.tick(19);
    assert_focus(&fixture, "three");
    fixture.tick(1);
    assert_focus(&fixture, "four");
    fixture.send(
        [
            key(KeyCode::ArrowDown, Released),
            pad(GamepadButton::DPadUp, Pressed),
        ],
        true,
    );
    assert_focus(&fixture, "three");
    fixture.tick(45);
    assert_focus(&fixture, "two");
    fixture.send([pad(GamepadButton::DPadUp, Released)], false);
    fixture.tick(100);
    assert_focus(&fixture, "two");
}

#[test]
fn left_stick_uses_hysteresis_and_shoulders_follow_tab_order() {
    use GamepadAxis::LeftStickY;

    let mut fixture = Fixture::new();
    let id = fixture.mount_source(MENU, panel(0.5, false), fixture.view);
    fixture.send(click_at(Vec2::new(25.0, 10.0)), false);
    let focus = |fixture: &Fixture| fixture.focused_key(id, InputSeatId::PRIMARY).unwrap();
    fixture.send([stick(LeftStickY, -0.49)], true);
    assert_eq!(focus(&fixture), "one");
    fixture.send([stick(LeftStickY, -0.8)], true);
    assert_eq!(focus(&fixture), "two");
    fixture.send([stick(LeftStickY, -0.48), stick(LeftStickY, -0.58)], false);
    assert_eq!(focus(&fixture), "two");
    fixture.tick(400);
    assert_eq!(focus(&fixture), "three");
    fixture.send([stick(LeftStickY, -0.3)], false);
    fixture.tick(100);
    assert_eq!(focus(&fixture), "three");
    fixture.send([pad(GamepadButton::RightShoulder, Pressed)], false);
    assert_eq!(focus(&fixture), "four");
    fixture.send([pad(GamepadButton::LeftShoulder, Pressed)], true);
    assert_eq!(focus(&fixture), "three");
}

#[test]
fn active_seats_route_to_independent_world_and_screen_menus() {
    let mut fixture = Fixture::new();
    let world = fixture.mount_source(MENU, panel(0.5, false), fixture.view);
    let screen = fixture.mount_source(
        MENU,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    let first = InputSeatId::PRIMARY;
    let second = InputSeatId::new(2);
    let mut seats = UiInputSeats::new([first, second]);
    assert!(seats.set_target(first, Some(screen)));
    assert!(seats.set_target(second, Some(world)));
    fixture.app.world_mut().unwrap().insert_resource(seats);

    for (id, seat) in [(screen, first), (world, second)] {
        fixture.send_to(
            seat,
            [
                pad(GamepadButton::DPadDown, Pressed),
                pad(GamepadButton::DPadDown, Released),
            ],
            false,
            16,
        );
        assert_eq!(fixture.focused_key(id, seat).as_deref(), Some("one"));
    }
    fixture.send_to(
        second,
        [pad(GamepadButton::RightShoulder, Pressed)],
        true,
        16,
    );
    assert_eq!(fixture.focused_key(world, second).as_deref(), Some("two"));
    assert_eq!(fixture.focused_key(screen, first).as_deref(), Some("one"));
    assert_eq!(
        fixture.send_to(second, [pad(GamepadButton::South, Pressed)], false, 16),
        ["two"]
    );
    assert_eq!(
        fixture.send_to(first, [pad(GamepadButton::South, Pressed)], false, 16),
        ["one"]
    );
    assert!(
        fixture
            .send_to(
                InputSeatId::new(99),
                [pad(GamepadButton::South, Pressed)],
                false,
                16
            )
            .is_empty()
    );
}

#[test]
fn pointer_hits_follow_overlay_z_order_with_ui_id_ties() {
    let mut fixture = Fixture::new();
    let mode = UiSurfaceMode::ScreenOverlay {
        target: RenderTarget::PrimaryWindow,
    };
    let lower = fixture.mount("earlier", mode, fixture.view);
    let higher = fixture.mount("later", mode, fixture.view);
    assert_eq!(fixture.click(false), ["later"]);
    assert_eq!(
        fixture
            .app
            .world()
            .resource::<UiPointerState>()
            .hovered_ui(),
        Some(higher)
    );
    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        assert_eq!(ui.overlay_z_order(lower), 0);
        assert!(ui.set_overlay_z_order(lower, 4));
    }
    assert_eq!(fixture.click(true), ["earlier"]);
    let state = fixture.app.world().resource::<UiPointerState>().clone();
    assert_eq!(state.hovered_ui(), Some(lower));
    assert_eq!(state.focused_ui(), Some(lower));
    assert!(state.is_over_ui());
    assert!(!state.is_capturing_pointer());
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

#[test]
fn screen_modal_preempts_focused_world_panel_for_keyboard_and_gamepad() {
    let mut fixture = Fixture::new();
    let world = fixture.mount("world-ok", panel(0.5, true), fixture.view);
    // Focus the world panel button first.
    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = ui.document_mut(world).unwrap();
        let button = doc.tree().children(doc.root())[0];
        doc.set_focus(Some(button));
    }
    fixture.assert_focus(world, true);

    // Mount an open screen-space modal overlay and focus its confirm button.
    let modal_source = r#"@fret(1)

action modal_ok() = "modal-ok"

export component Hud() {
    dialog(default_open: true, w: 100px, h: 100px) {
        row(w: 100px, h: 100px) @wire(headless::Dialog::Content) as part content {
            button(key: "confirm", w: 100px, h: 100px, label: "Modal") {
                on click => emit modal_ok()
            }
        }
    }
}"#;
    let modal = fixture.mount_source(
        modal_source,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = ui.document_mut(modal).unwrap();
        let modal_node = doc.tree().children(doc.root())[0];
        let popup = doc.tree().children(modal_node)[0];
        let button = doc.tree().children(popup)[0];
        doc.set_focus(Some(button));
    }

    assert_eq!(
        fixture.send([key(KeyCode::Enter, Pressed)], false),
        ["modal-ok"]
    );
    assert_eq!(
        fixture.send([pad(GamepadButton::South, Pressed)], true),
        ["modal-ok"]
    );
}

#[test]
fn layer_change_keeps_the_displayed_button_until_its_window_presents() {
    use crate::{
        overlay::{FretOverlay, OverlayKind},
        surface::WorldSurfaceSettings,
    };
    use nara_render_core::gpu::{RenderPass, RenderPresentationHook};
    let mut fixture = Fixture::new();
    let mode = panel(0.5, false);
    let id = fixture.mount("button", mode, fixture.view);
    let window = fixture.window.id;
    let target = RenderTarget::Window(window);
    let mut overlay = FretOverlay::new(fixture.app.world().non_send::<Ui>(), OverlayKind::World);
    assert_eq!(fixture.click(true), ["button"]);
    let mut views = ExtractedViews::default();
    let image = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        let geometry = ui
            .world_presentation(id, target, fixture.view, fixture.presentation)
            .unwrap();
        views.push(ExtractedView {
            load: ViewLoadOp::Clear(Color::BLACK),
            ..geometry.view
        });
        ui.surfaces
            .borrow_mut()
            .get_mut(&id)
            .unwrap()
            .publish_world_view(image, fixture.presentation, geometry, None);
        ui.sync_world_surface(
            id,
            mode,
            WorldSurfaceSettings {
                layers: Some(crate::RenderLayers::layer(4)),
                ..Default::default()
            },
        );
    }
    let replacement = build_render_frame_packet_for_source(
        fixture.presentation.source_generation,
        2,
        Some(window),
        [&fixture.window],
        &views,
        None,
        None,
    )
    .unwrap()
    .unwrap();
    overlay.abort_frame();
    fixture.assert_focus(id, true);
    assert_eq!(fixture.click(true), ["button"]);
    overlay.on_window_submitted(fixture.app.world(), &replacement);
    assert_eq!(fixture.click(true), ["button"]);
    let world = fixture.app.world_mut().unwrap();
    overlay.on_presented(world, &replacement).unwrap();
    publish_presented_world_frame(world, &replacement, Some(WorldInputMapping2d::identity()));
    assert!(fixture.click(true).is_empty());
    let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
    assert!(
        ui.world_presentation(id, image, fixture.view, fixture.presentation)
            .is_some()
    );
    ui.sync_world_surface(
        id,
        mode,
        WorldSurfaceSettings {
            interactive: false,
            ..Default::default()
        },
    );
    assert!(
        ui.world_presentation(id, image, fixture.view, fixture.presentation)
            .is_none()
    );
}

fn tilted_panel(z: f32, angle: f32) -> UiSurfaceMode {
    let mut mode = panel(z, false);
    if let UiSurfaceMode::WorldSpace3d { transform, .. } = &mut mode {
        *transform *= Mat4::from_rotation_y(angle);
    }
    mode
}

#[test]
fn captured_move_or_release_beyond_far_plane_cancels_even_inside_the_button() {
    for move_first in [false, true] {
        let mut fixture = Fixture::new();
        let mode = tilted_panel(0.25, std::f32::consts::FRAC_PI_4);
        let owner = fixture.mount("captured", mode, fixture.view);
        let clipped = Vec2::new(70., 50.);
        let ray = Ray3d::new(Vec3::new(0.4, 0., 1.), Vec3::NEG_Z).unwrap();
        assert!(mode.intersect_world_ray(ray).unwrap().distance > 1.);
        fixture.send([button(MouseButton::Left, Pressed, CENTER)], true);
        assert_eq!(fixture.capture(owner), Some(PointerButton::Primary));
        if move_first {
            fixture.send([moved(clipped)], true);
            assert_eq!(fixture.capture(owner), None);
        }
        assert!(
            fixture
                .send([button(MouseButton::Left, Released, clipped)], true)
                .is_empty()
        );
        assert_eq!(fixture.capture(owner), None);
        assert_eq!(fixture.click(true), ["captured"]);
    }
}

#[test]
fn crossing_panels_without_depth_testing_use_painted_anchor_order_for_press_and_release() {
    let mut fixture = Fixture::new();
    let front = tilted_panel(0.6, 0.65);
    let back = tilted_panel(0.4, -0.65);
    let crossing = Vec2::new(70., 50.);
    let ray = Ray3d::new(Vec3::new(0.4, 0., 1.), Vec3::NEG_Z).unwrap();
    assert!(
        front.intersect_world_ray(ray).unwrap().distance
            > back.intersect_world_ray(ray).unwrap().distance
    );
    let owner = fixture.mount("back", back, fixture.view);
    fixture.send([button(MouseButton::Left, Pressed, crossing)], true);
    assert_eq!(fixture.capture(owner), Some(PointerButton::Primary));
    fixture.mount("front", front, fixture.view);
    assert!(
        fixture
            .send([button(MouseButton::Left, Released, crossing)], true)
            .is_empty()
    );
    assert_eq!(fixture.send(click_at(crossing), true), ["front"]);
    assert_eq!(
        fixture.send(
            [
                button(MouseButton::Left, Pressed, CENTER),
                button(MouseButton::Left, Released, crossing)
            ],
            true
        ),
        ["front"]
    );
}

#[test]
fn keyboard_repeat_is_not_cancelled_by_other_seat_modal_or_gamepad_routing() {
    let mut fixture = Fixture::new();
    let screen_mode = UiSurfaceMode::ScreenOverlay {
        target: RenderTarget::PrimaryWindow,
    };
    let seat1_menu = fixture.mount_source(MENU, screen_mode, fixture.view);
    let modal_source = r#"@fret(1)

action modal_ok() = "modal-ok"

export component Hud() {
    dialog(default_open: true, w: 100px, h: 100px) {
        row(w: 100px, h: 100px) @wire(headless::Dialog::Content) as part content {
            button(key: "confirm", w: 100px, h: 100px, label: "Modal") {
                on click => emit modal_ok()
            }
        }
    }
}"#;
    let seat2_modal = fixture.mount_source(modal_source, screen_mode, fixture.view);

    let seat1 = InputSeatId::PRIMARY;
    let seat2 = InputSeatId::new(2);
    let mut seats = UiInputSeats::new([seat1, seat2]);
    // seat1 is unassigned (`pointer_seat(seat1_menu) == Some(seat1)`), while seat2 owns
    // `seat2_modal`. With `gamepad = false` (keyboard), `seat2_modal` is ineligible for seat1,
    // whereas with `gamepad = true`, `seat2_modal` would preempt seat1's targets as a modal!
    assert!(seats.set_target(seat2, Some(seat2_modal)));
    fixture.app.world_mut().unwrap().insert_resource(seats);
    fixture
        .app
        .world_mut()
        .unwrap()
        .insert_resource(UiNavigationRepeatSettings {
            initial_delay: Duration::from_millis(40),
            repeat_interval: Duration::from_millis(20),
        });

    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = ui.document_mut(seat1_menu).unwrap();
        let col = doc.tree().children(doc.root())[0];
        let first = doc.tree().children(col)[0];
        doc.set_focus(Some(first));
    }
    assert_eq!(
        fixture.focused_key(seat1_menu, seat1).as_deref(),
        Some("one")
    );

    fixture.send_to(seat1, [key(KeyCode::ArrowDown, Pressed)], false, 16);
    assert_eq!(
        fixture.focused_key(seat1_menu, seat1).as_deref(),
        Some("two")
    );
    fixture.tick(40);
    assert_eq!(
        fixture.focused_key(seat1_menu, seat1).as_deref(),
        Some("three")
    );
    fixture.tick(20);
    assert_eq!(
        fixture.focused_key(seat1_menu, seat1).as_deref(),
        Some("four")
    );
}

#[test]
fn held_keyboard_and_gamepad_repeats_track_independent_polarity_targets_without_leaking() {
    let mut fixture = Fixture::new();
    let seat = InputSeatId::new(2);
    fixture
        .app
        .world_mut()
        .unwrap()
        .insert_resource(UiInputSeat(seat));
    fixture
        .app
        .world_mut()
        .unwrap()
        .insert_resource(UiNavigationRepeatSettings {
            initial_delay: Duration::from_millis(40),
            repeat_interval: Duration::from_millis(20),
        });

    let world_menu = fixture.mount_source(MENU, panel(0.5, false), fixture.view);
    let screen_menu = fixture.mount_source(
        MENU,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    // Settle the initial seat change and screen route ownership before setting focus.
    fixture.tick(16);

    // Give `screen_menu` primary/keyboard focus and `world_menu` seat-2 gamepad focus.
    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut screen_doc = ui.document_mut(screen_menu).unwrap();
        let screen_col = screen_doc.tree().children(screen_doc.root())[0];
        let screen_first = screen_doc.tree().children(screen_col)[0];
        screen_doc.set_focus(Some(screen_first));
        drop(screen_doc);

        let mut world_doc = ui.document_mut(world_menu).unwrap();
        assert!(
            world_doc
                .tab_focus_for_seat(SeatId(seat.get()), false)
                .consumed
        );
    }

    // Hold keyboard ArrowDown (routes to `screen_menu`) AND gamepad DPadDown (routes to `world_menu`).
    fixture.send_to(
        seat,
        [
            key(KeyCode::ArrowDown, Pressed),
            pad(GamepadButton::DPadDown, Pressed),
        ],
        false,
        16,
    );
    assert_eq!(
        fixture
            .focused_key(screen_menu, InputSeatId::PRIMARY)
            .as_deref(),
        Some("two")
    );
    assert_eq!(
        fixture.focused_key(world_menu, seat).as_deref(),
        Some("two")
    );

    // Both polarities must repeat independently on their own surfaces.
    fixture.tick(40);
    assert_eq!(
        fixture
            .focused_key(screen_menu, InputSeatId::PRIMARY)
            .as_deref(),
        Some("three")
    );
    assert_eq!(
        fixture.focused_key(world_menu, seat).as_deref(),
        Some("three")
    );

    // Now move keyboard focus to `world_menu` and hold ArrowDown on `world_menu`, then move
    // keyboard focus away back to `screen_menu` while `world_menu` retains seat-2 gamepad focus.
    // The held keyboard key on `world_menu` must cancel immediately instead of leaking via gamepad focus.
    fixture.send_to(
        seat,
        [
            key(KeyCode::ArrowDown, Released),
            pad(GamepadButton::DPadDown, Released),
        ],
        false,
        16,
    );
    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        ui.document_mut(screen_menu).unwrap().set_focus(None);
        let mut world_doc = ui.document_mut(world_menu).unwrap();
        let world_col = world_doc.tree().children(world_doc.root())[0];
        let world_first = world_doc.tree().children(world_col)[0];
        world_doc.set_focus(Some(world_first));
    }
    fixture.send_to(seat, [key(KeyCode::ArrowDown, Pressed)], false, 16);
    assert_eq!(
        fixture
            .focused_key(world_menu, InputSeatId::PRIMARY)
            .as_deref(),
        Some("two")
    );
    // Clear keyboard focus on `world_menu` while keeping `seat` gamepad focus on `world_menu`.
    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        ui.document_mut(world_menu).unwrap().set_focus(None);
        let mut screen_doc = ui.document_mut(screen_menu).unwrap();
        let screen_col = screen_doc.tree().children(screen_doc.root())[0];
        let screen_first = screen_doc.tree().children(screen_col)[0];
        screen_doc.set_focus(Some(screen_first));
    }
    fixture.tick(80);
    assert_eq!(
        fixture.focused_key(world_menu, InputSeatId::PRIMARY),
        None,
        "keyboard repeat must not leak onto world_menu via seat gamepad focus"
    );
    assert_eq!(
        fixture.focused_key(world_menu, seat).as_deref(),
        Some("three"),
        "world_menu seat gamepad focus must remain untouched"
    );
}

#[test]
fn remapped_confirm_and_tab_use_screen_owner_without_a_gameplay_map() {
    use nara_input::{
        ActionMaps, ConfirmConvention, InputCausalState, InputConsumptionOwner,
        InputCorrelationLedger,
    };
    let mut fixture = Fixture::new();
    let screen = fixture.mount_source(
        MENU,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    let seat = InputSeatId::PRIMARY;
    let world = fixture.app.world_mut().unwrap();
    let mut maps = world.resource_mut::<ActionMaps>();
    maps.remove(seat);
    maps.set_confirm_convention(seat, ConfirmConvention::EastConfirm)
        .unwrap();
    let correlation = world
        .resource_mut::<InputCorrelationLedger>()
        .allocate()
        .unwrap();
    fixture.send(
        [key(KeyCode::Tab, Pressed), key(KeyCode::Tab, Released)],
        false,
    );
    assert_eq!(fixture.focused_key(screen, seat).as_deref(), Some("one"));
    fixture.send(
        [key(KeyCode::Tab, Pressed), key(KeyCode::Tab, Released)],
        true,
    );
    assert_eq!(fixture.focused_key(screen, seat).as_deref(), Some("two"));
    fixture.send(
        [
            key(KeyCode::ShiftRight, Pressed),
            key(KeyCode::Tab, Pressed),
            key(KeyCode::Tab, Released),
            key(KeyCode::ShiftRight, Released),
        ],
        false,
    );
    assert_eq!(fixture.focused_key(screen, seat).as_deref(), Some("one"));
    let edge = InputEdge::new(
        InputWindowId::new(fixture.window.id.get()),
        seat,
        pad(GamepadButton::East, Pressed),
    )
    .with_correlation(correlation);
    let events = fixture.drive([edge], true, 16);
    assert_eq!(
        events
            .iter()
            .filter_map(|e| e.name.as_deref())
            .collect::<Vec<_>>(),
        ["one"]
    );
    let world = fixture.app.world();
    let receipt = world
        .resource::<InputCorrelationLedger>()
        .records(correlation)
        .next_back()
        .unwrap();
    assert_eq!(receipt.owner, InputConsumptionOwner::Ui);
    assert_eq!(
        world
            .resource::<InputCausalState>()
            .why(receipt.edge_id)
            .unwrap()
            .consumed_by,
        InputConsumptionOwner::Ui
    );
}

#[test]
fn modal_revokes_lower_capture_and_blocks_screen_and_world_clicks() {
    use crate::{FocusKey, MenuFocusCoordinator, MenuFocusScope, MenuScopeId};
    use nara_ecs::bevy_ecs::system::SystemState;
    for world in [false, true] {
        for exact in [false, true] {
            let mut fixture = Fixture::new();
            let screen = UiSurfaceMode::ScreenOverlay {
                target: RenderTarget::PrimaryWindow,
            };
            let lower = fixture.mount(
                "lower",
                if world { panel(0.5, false) } else { screen },
                fixture.view,
            );
            fixture.send([button(MouseButton::Left, Pressed, CENTER)], exact);
            assert!(fixture.capture(lower).is_some());
            let modal = fixture.mount_source(
                r#"@fret(1)
export component Hud() {
    button(key: "ok", w: 10px, h: 10px, label: "Ok")
}"#,
                screen,
                fixture.view,
            );
            let ecs = fixture.app.world_mut().unwrap();
            let mut state = SystemState::<MenuFocusCoordinator>::new(ecs);
            state
                .get_mut(ecs)
                .unwrap()
                .open(MenuFocusScope {
                    id: MenuScopeId(11),
                    window: fixture.window.id,
                    seat: InputSeatId::PRIMARY,
                    surface: modal,
                    priority: 300,
                    context: nara_input::ActionContext::navigation(),
                    modal: true,
                    initial_focus: FocusKey {
                        scope: "menu".into(),
                        item: "ok".into(),
                    },
                    return_focus: None,
                })
                .unwrap();
            assert!(fixture.capture(lower).is_none());
            assert!(
                fixture
                    .send([button(MouseButton::Left, Released, CENTER)], exact)
                    .is_empty()
            );
            assert!(fixture.click(exact).is_empty());
            let touch = |phase| InputEdgeKind::Touch {
                id: 19,
                phase,
                position: CENTER,
                force: None,
            };
            assert!(
                fixture
                    .send(
                        [touch(TouchPhase::Started), touch(TouchPhase::Ended)],
                        exact
                    )
                    .is_empty()
            );
            assert!(
                state
                    .get_mut(fixture.app.world_mut().unwrap())
                    .unwrap()
                    .close(MenuScopeId(11))
            );
            assert_eq!(fixture.click(exact), ["lower"]);
        }
    }
}

#[cfg(feature = "wgpu")]
#[test]
fn e10_host_density_does_not_change_screen_bounds_or_last_presented_picking() {
    use nara_render_core::{ViewPipelineId, gpu::*, graph::PassId};
    use std::{cell::Cell, rc::Rc};
    struct Scene(Rc<Cell<(u32, bool)>>);
    impl RenderViewPass for Scene {
        fn plan(&self, g: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
            let color = g.next_version(g.scene_color());
            g.add_pass(
                PassId("test.scene"),
                ViewStepId::new("scene"),
                &[],
                &[color],
            );
            g.set_scene_color(color);
            Ok(())
        }
        fn record(
            &mut self,
            ctx: &mut RenderPassContext<'_>,
            view: &ExtractedView,
            _: ViewStepId,
            _: ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            let resolution = ctx.resolved_view_plan().unwrap().resolution;
            assert_eq!(resolution.display_rect, view.viewport);
            let jitter_pixels = Vec2::new(0.25, -0.375);
            let metadata = ViewFrameContext3d::build(
                ctx,
                view,
                ViewFrameInputs3d {
                    jitter_pixels,
                    ..Default::default()
                },
            )?;
            ctx.publish_view_frame_context_3d(view.id, metadata);
            crate::overlay::OverlayKind::assert_raster_alignment(ctx, view);
            let (_, fail) = self.0.get();
            self.0.set((resolution.render_rect.physical_width, fail));
            if fail {
                return Err(WgpuRenderError::InvalidTarget("injected failed draw"));
            }
            Ok(())
        }
    }
    struct Spatial;
    impl ReconstructionPass for Spatial {
        fn requirements(
            &self,
            _: &ResolvedViewPlan,
        ) -> Result<ReconstructionRequirements, WgpuRenderError> {
            Ok(ReconstructionRequirements {
                output: wgpu::TextureFormat::Rgba16Float,
                history: None,
                usage: wgpu::TextureUsages::empty(),
            })
        }
        fn record(
            &mut self,
            _: ReconstructionContext<'_>,
            _: ReconstructionBinding<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    let raster = Rc::new(Cell::new((0, false)));
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Scene(raster.clone()))
        .unwrap();
    renderer
        .passes_mut()
        .register_reconstruction(Spatial)
        .unwrap();
    let extent = Extent2d::new(100, 100).unwrap();
    let color = TextureCache::default()
        .acquire(
            &gpu,
            PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba8UnormSrgb),
            &mut Default::default(),
        )
        .unwrap();
    let viewport = ViewportRect::new(13, 9, 61, 73).unwrap();
    let mut fixture = Fixture::with_viewports(viewport, None);
    let id = fixture.mount("panel", panel_at(0., 4., 0.5, true), fixture.view);
    let target = RenderTarget::Window(fixture.window.id);
    let mut geometry = fixture
        .app
        .world()
        .non_send::<Ui>()
        .world_presentation(id, target, fixture.view, fixture.presentation)
        .unwrap();
    geometry.view.viewport = viewport;
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        load: ViewLoadOp::Clear(Color::BLACK),
        ..geometry.view
    });
    for (i, (scale, width, fail)) in [
        (1., 61, false),
        (0.75, 46, false),
        (0.5, 30, true),
        (0.5, 30, false),
        (1., 61, false),
    ]
    .into_iter()
    .enumerate()
    {
        let packet = build_render_frame_packet_for_source(
            fixture.presentation.source_generation,
            i as u64 + 2,
            Some(fixture.window.id),
            [&fixture.window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let world = fixture.app.world_mut().unwrap();
        world.insert_resource(HostResolution {
            primary: Some(fixture.window.id),
            density: Some((scale, 1.)),
            ..Default::default()
        });
        raster.set((0, fail));
        let result = renderer.render_to_view(
            world,
            &RenderInput::capture(world, packet.clone()),
            color.target(),
        );
        assert_eq!(raster.get(), (width, fail));
        if fail {
            assert!(matches!(
                result,
                Err(WgpuRenderError::InvalidTarget("injected failed draw"))
            ));
            assert_ne!(fixture.presentation, packet.presentation_stamp());
        } else {
            let mut report = result.unwrap();
            renderer
                .present_window(world, &mut report, packet.target())
                .unwrap();
            renderer.poll_gpu().unwrap();
            let recorded = report.recorded_packet(packet.target()).unwrap();
            assert_eq!(recorded.history_outcome(), Some(true));
            fixture.presentation = recorded.presentation_stamp();
            publish_presented_world_frame(world, recorded, Some(WorldInputMapping2d::identity()));
            world
                .non_send::<Ui>()
                .surfaces
                .borrow_mut()
                .get_mut(&id)
                .unwrap()
                .publish_world_view(target, fixture.presentation, geometry, None);
        }
        let ui = world.non_send::<Ui>();
        assert_eq!(
            ui.world_presentation(id, target, fixture.view, fixture.presentation)
                .unwrap()
                .view
                .viewport,
            viewport
        );
        assert_eq!(
            ui.document(id).unwrap().layout_revision(),
            geometry.layout_revision
        );
        let screen = fixture.mount(
            "screen",
            UiSurfaceMode::ScreenOverlay {
                target: RenderTarget::PrimaryWindow,
            },
            fixture.view,
        );
        assert_eq!(
            fixture.send(click_at(Vec2::new(92., 92.)), false),
            ["screen"]
        );
        fixture
            .app
            .world_mut()
            .unwrap()
            .non_send_mut::<Ui>()
            .unmount(screen);
        assert_eq!(fixture.send(click_at(Vec2::new(43., 45.)), true), ["panel"]);
        assert!(fixture.send(click_at(Vec2::new(76., 45.)), true).is_empty());
    }
}

#[test]
fn modal_menu_scope_overrides_occluded_dialog_for_keyboard_and_window_ime() {
    use crate::{FocusKey, MenuFocusCoordinator, MenuFocusScope, MenuScopeId};
    use nara_ecs::bevy_ecs::system::SystemState;

    let mut fixture = Fixture::new();
    let screen = UiSurfaceMode::ScreenOverlay {
        target: RenderTarget::PrimaryWindow,
    };
    let modal_source = r#"@fret(1)
extern bg_text: String = "bg.text"
export component Hud() {
    dialog(default_open: true, w: 100px, h: 100px) {
        row(w: 100px, h: 100px) @wire(headless::Dialog::Content) as part content {
            text_input(key: "bg_input", value <=> bg_text, w: 80px, h: 24px)
        }
    }
}"#;
    let bg_dialog = fixture.mount_source(modal_source, screen, fixture.view);
    let menu_source = r#"@fret(1)
extern modal_text: String = "modal.text"
export component Hud() {
    col(w: 100px, h: 100px) {
        button(key: "ok", w: 60px, h: 24px, label: "Ok")
        text_input(key: "modal_input", value <=> modal_text, w: 80px, h: 24px)
    }
}"#;
    let menu_overlay = fixture.mount_source(menu_source, screen, fixture.view);
    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        assert!(ui.set_overlay_z_order(bg_dialog, 20));
        assert!(ui.set_overlay_z_order(menu_overlay, -10));
        let mut bg_doc = ui.document_mut(bg_dialog).unwrap();
        let input = bg_doc
            .tree()
            .find_by_key(bg_doc.root(), "bg_input")
            .unwrap();
        let root = bg_doc.root();
        assert!(bg_doc.focus_tree().set_focus_in(root, input));
        bg_doc.focus_tree().set_text_editing(input, true);
    }

    // Before the MenuFocusScope opens, the higher-order dialog owns window IME.
    fixture.send([], false);
    let bg_client = *fixture
        .app
        .world()
        .get::<WindowImeClient>(fixture.window_entity)
        .unwrap();
    assert!(
        fixture
            .app
            .world()
            .get::<WindowImeState>(fixture.window_entity)
            .unwrap()
            .enabled
    );
    assert_eq!(
        fixture.app.world().non_send::<Ui>().surfaces.borrow()[&bg_dialog]
            .ime_client
            .unwrap()
            .2,
        bg_client
    );

    // Open a modal MenuFocusScope focusing a button on the lower-order overlay.
    let ecs = fixture.app.world_mut().unwrap();
    let mut coordinator = SystemState::<MenuFocusCoordinator>::new(ecs);
    coordinator
        .get_mut(ecs)
        .unwrap()
        .open(MenuFocusScope {
            id: MenuScopeId(41),
            window: fixture.window.id,
            seat: InputSeatId::PRIMARY,
            surface: menu_overlay,
            priority: 300,
            context: nara_input::ActionContext::navigation(),
            modal: true,
            initial_focus: FocusKey {
                scope: "menu".into(),
                item: "ok".into(),
            },
            return_focus: None,
        })
        .unwrap();
    fixture.send([], false);
    assert!(
        !fixture
            .app
            .world()
            .get::<WindowImeState>(fixture.window_entity)
            .unwrap()
            .enabled,
        "modal MenuFocusScope focusing a button must disable OS IME even over an occluded dialog"
    );

    // Move focus inside the admitted modal overlay to its TextInput: both WindowImeState and
    // keyboard/IME routing must target menu_overlay despite bg_dialog's higher order and modal layer.
    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = ui.document_mut(menu_overlay).unwrap();
        let input = doc.tree().find_by_key(doc.root(), "modal_input").unwrap();
        let root = doc.root();
        assert!(doc.focus_tree().set_focus_in(root, input));
        doc.focus_tree().set_text_editing(input, true);
    }
    fixture.send(
        [InputEdgeKind::Ime(ImeEventKind::Commit("ok".into()))],
        false,
    );
    let modal_client = *fixture
        .app
        .world()
        .get::<WindowImeClient>(fixture.window_entity)
        .unwrap();
    assert!(
        fixture
            .app
            .world()
            .get::<WindowImeState>(fixture.window_entity)
            .unwrap()
            .enabled
    );
    assert_eq!(
        fixture.app.world().non_send::<Ui>().surfaces.borrow()[&menu_overlay]
            .ime_client
            .unwrap()
            .2,
        modal_client
    );
    let doc = fixture
        .app
        .world()
        .non_send::<Ui>()
        .document(menu_overlay)
        .unwrap();
    let input = doc.tree().find_by_key(doc.root(), "modal_input").unwrap();
    assert_eq!(
        doc.tree()
            .text_for_range_utf16(input, fret_core::Utf16Range::new(0, 2)),
        Some("ok")
    );
}

#[test]
fn non_text_world_panel_focus_does_not_steal_ime_or_text_from_screen_overlay() {
    let mut fixture = Fixture::new();
    let world_btn = fixture.mount("world-btn", panel(0.5, true), fixture.view);
    let screen_source = r#"@fret(1)
extern entry: String = "screen.entry"
export component Hud() {
    text_input(key: "entry", value <=> entry, w: 100px, h: 32px)
}"#;
    let screen_text = fixture.mount_source(
        screen_source,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
        fixture.view,
    );
    fixture.tick(16);

    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        {
            let mut surfaces = ui.surfaces.borrow_mut();
            let world_surface = surfaces.get_mut(&world_btn).unwrap();
            let btn = world_surface
                .document
                .tree()
                .children(world_surface.document.root())[0];
            world_surface.document.set_focus(Some(btn));
            world_surface.world_focus = Some((fixture.window.id, fixture.view));
        }
        let mut doc = ui.document_mut(screen_text).unwrap();
        let input = doc.tree().find_by_key(doc.root(), "entry").unwrap();
        let root = doc.root();
        assert!(doc.focus_tree().set_focus_in(root, input));
        doc.focus_tree().set_text_editing(input, true);
    }

    let window = InputWindowId::new(fixture.window.id.get());
    let edge = |kind| InputEdge::new(window, InputSeatId::PRIMARY, kind);

    let events = fixture.drive(
        [edge(InputEdgeKind::Ime(ImeEventKind::Preedit {
            text: "ni".into(),
            cursor: Some((2, 2)),
        }))],
        false,
        16,
    );
    assert!(
        events
            .iter()
            .all(|e| e.name.as_deref() != Some("world-btn"))
    );
    {
        let world = fixture.app.world();
        let ime = world.get::<WindowImeState>(fixture.window_entity).unwrap();
        let client = *world.get::<WindowImeClient>(fixture.window_entity).unwrap();
        assert!(ime.enabled);
        let surfaces = world.non_send::<Ui>().surfaces.borrow();
        assert_eq!(surfaces[&screen_text].ime_client.unwrap().2, client);
        assert!(surfaces[&world_btn].ime_client.is_none());
        let doc = &surfaces[&screen_text].document;
        let input = doc.tree().find_by_key(doc.root(), "entry").unwrap();
        assert_eq!(
            doc.tree()
                .text_for_range_utf16(input, Utf16Range::new(0, 2)),
            Some("ni")
        );
        assert_eq!(
            doc.tree().marked_range_utf16(input),
            Some(Utf16Range::new(0, 2))
        );
    }

    let events = fixture.drive(
        [
            edge(InputEdgeKind::Ime(ImeEventKind::Commit("你".into()))),
            edge(key(KeyCode::Space, Pressed)),
            edge(InputEdgeKind::Text(" ".into()))
                .with_keyboard_context(KeyboardContext::TextFromPress(KeyCode::Space)),
            edge(key(KeyCode::Space, Released)),
            edge(key(KeyCode::KeyA, Pressed)),
            edge(InputEdgeKind::Text("a".into()))
                .with_keyboard_context(KeyboardContext::TextFromPress(KeyCode::KeyA)),
            edge(key(KeyCode::KeyA, Released)),
        ],
        true,
        16,
    );
    assert!(
        events
            .iter()
            .all(|e| e.name.as_deref() != Some("world-btn"))
    );
    let doc = fixture
        .app
        .world()
        .non_send::<Ui>()
        .document(screen_text)
        .unwrap();
    let input = doc.tree().find_by_key(doc.root(), "entry").unwrap();
    assert_eq!(
        doc.tree()
            .text_for_range_utf16(input, Utf16Range::new(0, 3)),
        Some("你 a")
    );
    assert_eq!(doc.tree().marked_range_utf16(input), None);
}

#[test]
fn higher_order_non_text_screen_overlay_does_not_steal_space_or_ime_from_lower_text_input() {
    let mut fixture = Fixture::new();
    let screen = UiSurfaceMode::ScreenOverlay {
        target: RenderTarget::PrimaryWindow,
    };
    let lower_source = r#"@fret(1)
extern entry: String = "lower.entry"
export component Hud() {
    text_input(key: "entry", value <=> entry, w: 100px, h: 32px)
}"#;
    let lower_text = fixture.mount_source(lower_source, screen, fixture.view);
    let top_btn = fixture.mount("top-btn", screen, fixture.view);
    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        assert!(ui.set_overlay_z_order(lower_text, 0));
        assert!(ui.set_overlay_z_order(top_btn, 20));
    }
    fixture.tick(16);

    {
        let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
        {
            let mut doc = ui.document_mut(top_btn).unwrap();
            let btn = doc.tree().children(doc.root())[0];
            doc.set_focus(Some(btn));
        }
        let mut doc = ui.document_mut(lower_text).unwrap();
        let input = doc.tree().find_by_key(doc.root(), "entry").unwrap();
        let root = doc.root();
        assert!(doc.focus_tree().set_focus_in(root, input));
        doc.focus_tree().set_text_editing(input, true);
    }

    let window = InputWindowId::new(fixture.window.id.get());
    let edge = |kind| InputEdge::new(window, InputSeatId::PRIMARY, kind);
    let events = fixture.drive(
        [
            edge(key(KeyCode::Space, Pressed)),
            edge(InputEdgeKind::Text(" ".into()))
                .with_keyboard_context(KeyboardContext::TextFromPress(KeyCode::Space)),
            edge(key(KeyCode::Space, Released)),
            edge(InputEdgeKind::Ime(ImeEventKind::Commit("ok".into()))),
        ],
        false,
        16,
    );
    assert!(
        events.iter().all(|e| e.name.as_deref() != Some("top-btn")),
        "higher-order non-text button must not steal Space from lower TextInput"
    );
    {
        let world = fixture.app.world();
        let ime = world.get::<WindowImeState>(fixture.window_entity).unwrap();
        let client = *world.get::<WindowImeClient>(fixture.window_entity).unwrap();
        assert!(ime.enabled);
        let surfaces = world.non_send::<Ui>().surfaces.borrow();
        assert_eq!(surfaces[&lower_text].ime_client.unwrap().2, client);
        assert!(surfaces[&top_btn].ime_client.is_none());
        let doc = &surfaces[&lower_text].document;
        let input = doc.tree().find_by_key(doc.root(), "entry").unwrap();
        assert_eq!(
            doc.tree()
                .text_for_range_utf16(input, Utf16Range::new(0, 3)),
            Some(" ok")
        );
    }

    // Once no TextInput is active, the higher-order focused button retains keyboard priority.
    fixture
        .app
        .world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .document_mut(lower_text)
        .unwrap()
        .set_focus(None);
    assert_eq!(
        fixture.send(
            [key(KeyCode::Space, Pressed), key(KeyCode::Space, Released)],
            true
        ),
        ["top-btn"]
    );
}

#[test]
fn route_world_ui_resets_window_ime_enabled_by_on_presented_before_first_routed_frame() {
    use crate::{
        FocusKey, MenuFocusCoordinator, MenuFocusScope, MenuScopeId,
        overlay::{FretOverlay, OverlayKind},
    };
    use nara_ecs::bevy_ecs::system::SystemState;
    use nara_render_core::gpu::RenderPresentationHook;

    for blur_instead_of_modal in [false, true] {
        let mut fixture = Fixture::new();
        let screen = UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        };
        let bg_source = r#"@fret(1)
extern bg_text: String = "bg.text"
export component Hud() {
    dialog(default_open: true, w: 100px, h: 100px) {
        row(w: 100px, h: 100px) @wire(headless::Dialog::Content) as part content {
            text_input(key: "bg_input", value <=> bg_text, w: 80px, h: 24px)
        }
    }
}"#;
        let bg_dialog = fixture.mount_source(bg_source, screen, fixture.view);
        let menu_overlay = fixture.mount_source(
            r#"@fret(1)
export component Hud() {
    button(key: "ok", w: 60px, h: 24px, label: "Ok")
}"#,
            screen,
            fixture.view,
        );
        let bg_layout_revision = {
            let mut ui = fixture.app.world_mut().unwrap().non_send_mut::<Ui>();
            let mut doc = ui.document_mut(bg_dialog).unwrap();
            let input = doc.tree().find_by_key(doc.root(), "bg_input").unwrap();
            let root = doc.root();
            assert!(doc.focus_tree().set_focus_in(root, input));
            doc.focus_tree().set_text_editing(input, true);
            doc.settled_layout_revision()
        };

        // Enable IME via on_presented before route_world_ui has ever inserted this window into ime_windows.
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: nara_core::RenderLayerMask::DEFAULT,
            id: fixture.view,
            camera_entity: fixture.camera,
            target: RenderTarget::PrimaryWindow,
            viewport: ViewportRect::new(0, 0, 100, 100).unwrap(),
            mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let packet = build_render_frame_packet_for_source(
            fixture.presentation.source_generation,
            2,
            Some(fixture.window.id),
            [&fixture.window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let mut overlay =
            FretOverlay::new(fixture.app.world().non_send::<Ui>(), OverlayKind::Screen);
        overlay.record_pending_screen(
            bg_dialog,
            fixture.window.id,
            packet.presentation_stamp(),
            bg_layout_revision,
        );
        {
            let world = fixture.app.world_mut().unwrap();
            overlay.on_presented(world, &packet).unwrap();
        }
        assert!(
            fixture
                .app
                .world()
                .get::<WindowImeState>(fixture.window_entity)
                .unwrap()
                .enabled
        );
        assert_ne!(
            *fixture
                .app
                .world()
                .get::<WindowImeClient>(fixture.window_entity)
                .unwrap(),
            WindowImeClient::default()
        );

        if blur_instead_of_modal {
            fixture.send(
                [InputEdgeKind::Window(InputWindowEvent::Focused(false))],
                false,
            );
        } else {
            let ecs = fixture.app.world_mut().unwrap();
            let mut coordinator = SystemState::<MenuFocusCoordinator>::new(ecs);
            coordinator
                .get_mut(ecs)
                .unwrap()
                .open(MenuFocusScope {
                    id: MenuScopeId(52),
                    window: fixture.window.id,
                    seat: InputSeatId::PRIMARY,
                    surface: menu_overlay,
                    priority: 300,
                    context: nara_input::ActionContext::navigation(),
                    modal: true,
                    initial_focus: FocusKey {
                        scope: "menu".into(),
                        item: "ok".into(),
                    },
                    return_focus: None,
                })
                .unwrap();
            fixture.send([], false);
        }

        assert_eq!(
            *fixture
                .app
                .world()
                .get::<WindowImeState>(fixture.window_entity)
                .unwrap(),
            WindowImeState::default(),
            "blur_instead_of_modal={blur_instead_of_modal}: WindowImeState must reset to disabled"
        );
        assert_eq!(
            *fixture
                .app
                .world()
                .get::<WindowImeClient>(fixture.window_entity)
                .unwrap(),
            WindowImeClient::default(),
            "blur_instead_of_modal={blur_instead_of_modal}: WindowImeClient must reset to default"
        );
    }

    // Non-UI WindowImeClient ownership must remain intact when no UI surface claims IME.
    let mut fixture = Fixture::new();
    let external_client = WindowImeClient::allocate();
    let external_state = WindowImeState {
        enabled: true,
        candidate_rect: None,
    };
    {
        let world = fixture.app.world_mut().unwrap();
        *world
            .get_mut::<WindowImeState>(fixture.window_entity)
            .unwrap() = external_state;
        *world
            .get_mut::<WindowImeClient>(fixture.window_entity)
            .unwrap() = external_client;
    }
    fixture.send([], false);
    assert_eq!(
        *fixture
            .app
            .world()
            .get::<WindowImeState>(fixture.window_entity)
            .unwrap(),
        external_state
    );
    assert_eq!(
        *fixture
            .app
            .world()
            .get::<WindowImeClient>(fixture.window_entity)
            .unwrap(),
        external_client
    );
}
