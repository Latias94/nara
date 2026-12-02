use fret_core::{ActionId, ChangeSource, layout::ViewportMetrics};
use nara_asset::{AssetPlugin, AssetStates, Assets, Handle, add_asset};
use nara_ecs::bevy_ecs::message::Messages;
use nara_input::{InputEdge, InputPlugin, InputSeatId};
use nara_window::{CursorIcon, Window, WindowCursorHint};

use crate::{UiFrameWork, UiPlugin, UiPresentation};

use super::*;

#[test]
fn shortcuts_toggle_separate_overlays_and_inspect_presented_game_geometry() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let mut game = UiDocument::new(
        parse_blueprint("template Game { box id=marker width=100 height=60 pointer-events=none; }")
            .unwrap(),
        "Game",
    )
    .unwrap();
    game.prepare(ViewportMetrics::new([640.0, 400.0]), 1.0, 0.0)
        .unwrap();
    let node = game.tree().children(game.root())[0];
    let bounds = game.tree().visual_bounds(node).unwrap();
    let point = Vec2::new(bounds.x + 10.0, bounds.y + 10.0);
    let mut ui = world.non_send_mut::<Ui>();
    let game = ui.mount(
        game,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    ui.surfaces.borrow_mut().get_mut(&game).unwrap().presented = Some(UiPresentation {
        window: WindowId::PRIMARY,
        frame_index: 1,
        work: UiFrameWork::default(),
    });

    let press = |key| InputEdgeKind::Key {
        key,
        phase: ButtonTransitionPhase::Pressed,
    };
    let release = |key| InputEdgeKind::Key {
        key,
        phase: ButtonTransitionPhase::Released,
    };
    send(
        &mut app,
        [
            press(KeyCode::F3),
            press(KeyCode::F3),
            press(KeyCode::F12),
            InputEdgeKind::PointerMoved {
                pointer: nara_input::InputPointerId::PRIMARY,
                position: point,
            },
        ],
    );

    let world = app.world();
    assert!(world.resource::<RenderDiagnostics>().is_enabled());
    let hud = world.non_send::<DebugHud>();
    let metrics = hud.metrics.mounted.unwrap();
    let inspector = hud.inspector.mounted.unwrap();
    let inspect_hit = read_value(world.non_send::<Ui>(), inspector, "node");
    assert!(inspect_hit.as_str().unwrap().starts_with("marker"));
    assert_eq!(
        read_value(world.non_send::<Ui>(), inspector, "has_hit"),
        UiValue::Bool(true)
    );
    assert_eq!(
        read_value(world.non_send::<Ui>(), metrics, "colliders"),
        UiValue::Bool(false)
    );

    let world = app.world_mut().unwrap();
    world
        .resource_mut::<Messages<UiActionEvent>>()
        .write(UiActionEvent {
            ui: metrics,
            name: Some("debug.colliders".into()),
            action: UiAction::Trigger {
                source: node,
                action: ActionId(0),
                payload: None,
                source_kind: ChangeSource::Mouse,
            },
        });
    app.update_with_delta(Duration::from_millis(130)).unwrap();
    assert!(app.world().resource::<DebugDrawLayers>().colliders);
    assert_eq!(
        read_value(app.world().non_send::<Ui>(), metrics, "colliders"),
        UiValue::Bool(true)
    );

    send(&mut app, [release(KeyCode::F3), press(KeyCode::F3)]);
    assert!(!app.world().resource::<RenderDiagnostics>().is_enabled());
    assert!(app.world().non_send::<Ui>().document(metrics).is_none());
    assert!(app.world().non_send::<Ui>().document(inspector).is_some());
    send(&mut app, [release(KeyCode::F12), press(KeyCode::F12)]);
    assert!(app.world().non_send::<Ui>().document(inspector).is_none());
}

#[test]
fn reload_toast_skips_history_and_survives_draining_identical_reloads() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    let asset = add_asset(app.world_mut().unwrap(), 0u32).unwrap();
    let fail = |app: &mut App, asset: Handle<u32>| {
        app.world_mut()
            .unwrap()
            .resource_scope(|world, mut assets: nara_ecs::Mut<Assets<u32>>| {
                world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
                    assets
                        .record_reload_failure(
                            asset,
                            &mut states,
                            &mut world.resource_mut::<AssetEvents>(),
                            "same failure",
                        )
                        .unwrap();
                });
            });
    };
    fail(&mut app, asset);
    send(&mut app, [metrics_key(ButtonTransitionPhase::Pressed)]);
    let id = app.world().non_send::<DebugHud>().metrics.mounted.unwrap();
    let toast = |app: &App| read_value(app.world().non_send::<Ui>(), id, "reload");
    assert_eq!(toast(&app).as_str(), Some(""));

    fail(&mut app, asset);
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetEvents>()
        .drain();
    app.update_with_delta(Duration::from_millis(130)).unwrap();
    assert_eq!(toast(&app).as_str(), Some("Reload failed"));
    let first = app.world().non_send::<DebugHud>().reload_until;
    app.update_with_delta(Duration::from_millis(130)).unwrap();
    assert_eq!(toast(&app).as_str(), Some("Reload failed"));
    assert_eq!(app.world().non_send::<DebugHud>().reload_until, first);

    fail(&mut app, asset);
    app.update_with_delta(Duration::from_millis(130)).unwrap();
    assert!(app.world().non_send::<DebugHud>().reload_until > first);
}

#[test]
fn closing_and_rebinding_metrics_clear_the_previous_window_cursor() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin, UiDebugHudPlugin))
        .unwrap();
    let window = app.world_mut().unwrap().spawn(Window::default()).id();
    send(&mut app, [metrics_key(ButtonTransitionPhase::Pressed)]);
    let (id, point) = present_metrics(&mut app);
    let pointer = nara_input::InputPointerId::PRIMARY;
    let moved = |position| InputEdgeKind::PointerMoved { pointer, position };
    send(&mut app, [moved(point)]);
    let cursor = |app: &App| *app.world().get::<WindowCursorHint>(window).unwrap();
    assert_eq!(
        cursor(&app),
        WindowCursorHint::Fallback(CursorIcon::Pointer)
    );

    app.world_mut().unwrap().non_send_mut::<Ui>().set_surface(
        id,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::Window(WindowId::new(7)),
        },
    );
    send(&mut app, []);
    assert_eq!(cursor(&app), WindowCursorHint::Inherit);

    app.world_mut().unwrap().non_send_mut::<Ui>().set_surface(
        id,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    let (_, point) = present_metrics(&mut app);
    send(
        &mut app,
        [
            moved(point),
            InputEdgeKind::PointerButton {
                pointer,
                button: nara_input::MouseButton::Left,
                phase: ButtonTransitionPhase::Pressed,
                position: Some(point),
            },
        ],
    );
    assert_eq!(
        cursor(&app),
        WindowCursorHint::Fallback(CursorIcon::Pointer)
    );
    assert!(
        app.world()
            .non_send::<Ui>()
            .document(id)
            .unwrap()
            .mouse_capture_button()
            .is_some()
    );
    send(
        &mut app,
        [
            metrics_key(ButtonTransitionPhase::Released),
            metrics_key(ButtonTransitionPhase::Pressed),
        ],
    );
    assert_eq!(cursor(&app), WindowCursorHint::Inherit);
    let hud = app.world().non_send::<DebugHud>();
    assert!(
        hud.metrics
            .closed
            .as_ref()
            .unwrap()
            .mouse_capture_button()
            .is_none()
    );
}

fn metrics_key(phase: ButtonTransitionPhase) -> InputEdgeKind {
    InputEdgeKind::Key {
        key: KeyCode::F3,
        phase,
    }
}

fn present_metrics(app: &mut App) -> (UiId, Vec2) {
    let world = app.world_mut().unwrap();
    let id = world.non_send::<DebugHud>().metrics.mounted.unwrap();
    let ui = world.non_send::<Ui>();
    let mut surfaces = ui.surfaces.borrow_mut();
    let surface = surfaces.get_mut(&id).unwrap();
    let document = &mut surface.document;
    document
        .prepare(ViewportMetrics::new([640.0, 480.0]), 1.0, 0.0)
        .unwrap();
    let tree = document.tree();
    let mut nodes = vec![document.root()];
    let bounds = loop {
        let node = nodes.pop().unwrap();
        if tree.key(node) == Some("debug-colliders") {
            break tree.visual_bounds(node).unwrap();
        }
        nodes.extend_from_slice(tree.children(node));
    };
    surface.presented = Some(UiPresentation {
        window: WindowId::PRIMARY,
        frame_index: 1,
        work: UiFrameWork::default(),
    });
    (
        id,
        Vec2::new(
            bounds.x + bounds.width * 0.5,
            bounds.y + bounds.height * 0.5,
        ),
    )
}

fn send<const N: usize>(app: &mut App, kinds: [InputEdgeKind; N]) {
    let mut edges = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<InputEdge>>();
    edges.write(InputEdge::new(
        InputWindowId::PRIMARY,
        InputSeatId::PRIMARY,
        InputEdgeKind::Window(InputWindowEvent::Focused(true)),
    ));
    edges.write_batch(
        kinds.map(|kind| InputEdge::new(InputWindowId::PRIMARY, InputSeatId::PRIMARY, kind)),
    );
    app.update_with_delta(Duration::from_millis(16)).unwrap();
}

fn read_value(ui: &Ui, id: UiId, key: &str) -> UiValue {
    let document = ui.document(id).unwrap();
    let data = document.data();
    data.get(data.find_path(key).unwrap()).unwrap().clone()
}
