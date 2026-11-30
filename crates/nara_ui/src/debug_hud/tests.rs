use fret_core::{ActionId, ChangeSource, layout::ViewportMetrics};
use nara_asset::AssetPlugin;
use nara_ecs::bevy_ecs::message::Messages;
use nara_input::{InputEdge, InputPlugin, InputSeatId};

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
    game.prepare(ViewportMetrics::new((640.0, 400.0)), 1.0, 0.0)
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
