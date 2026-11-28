use super::*;
use std::time::Duration;

#[test]
fn retry_preserves_text_focus_until_a_hud_free_frame_presents() {
    use crate::{
        UiNode, UiPrimarySurfaceMetrics, UiRoot, UiStyle, UiSurfaceEndpoint, UiSurfaceId,
        UiSurfaceSlot, UiTextInput, install_ui_surface, latest_presented_ui_frame,
        ui_candidate_frame,
    };
    use nara_app::{App, CoreStage, RuntimeInstance};
    use nara_ecs::{Res, ResMut, Resource, bevy_ecs::hierarchy::ChildOf};
    use nara_input::{
        ButtonTransitionPhase::{Pressed, Released},
        ImeEventKind, InputEdge, InputEdgeKind, InputFrame, KeyCode, MouseButton,
    };
    use nara_window::WindowImeState;

    #[derive(Default, Resource)]
    struct Consumption(Vec<bool>);

    let surface = UiSurfaceId::new(1).unwrap();
    let endpoint = UiSurfaceEndpoint::new(
        nara_input::InputWindowId::PRIMARY,
        nara_input::InputSeatId::PRIMARY,
        nara_input::InputPointerId::PRIMARY,
    );
    let transform = UiPrimarySurfaceMetrics::new(surface, 320, 180, [0; 4])
        .direct_transform()
        .unwrap();
    let secondary = UiSurfaceId::new(2).unwrap();
    let secondary_window = WindowId::new(2);
    let mut app = App::new();
    app.add_plugins((nara_input::InputPlugin, crate::UiPlugin::default()))
        .unwrap()
        .init_resource::<Consumption>()
        .unwrap()
        .add_systems(
            CoreStage::Update,
            |input: Res<InputFrame>, mut consumption: ResMut<Consumption>| {
                consumption.0 = (0..input.edges().len())
                    .map(|index| input.is_consumed(index))
                    .collect();
            },
        )
        .unwrap();
    let world = app.world_mut().unwrap();
    install_ui_surface(
        world,
        UiSurfaceSlot::new(surface, endpoint, transform).unwrap(),
    )
    .unwrap();
    install_ui_surface(
        world,
        UiSurfaceSlot::new(
            secondary,
            UiSurfaceEndpoint::new(
                nara_input::InputWindowId::new(secondary_window.get()),
                endpoint.seat(),
                endpoint.pointer(),
            ),
            transform,
        )
        .unwrap(),
    )
    .unwrap();
    let root = world.spawn(UiRoot::default()).id();
    let field = world
        .spawn((
            ChildOf(root),
            UiNode::new(UiStyle::absolute(8.0, 8.0, 200.0, 32.0)),
            UiTextInput {
                value: "Retry".into(),
                placeholder: String::new(),
                max_chars: Some(16),
                enabled: true,
            },
        ))
        .id();
    let window = world.spawn(Window::default()).id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::from_millis(16)).unwrap();
    let mut hud_window = WindowHud::default();
    let send = |world: &mut World, kind| {
        world.write_message(InputEdge::new(endpoint.window(), endpoint.seat(), kind));
    };

    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let frame = ui_candidate_frame(world, surface).unwrap().unwrap();
                let hud = crate::hud::HudPresentation {
                    frame,
                    glyph_count: 5,
                };
                hud_window
                    .publish(world, WindowId::PRIMARY, 1, Ok(Some(hud)))
                    .unwrap();
                assert_eq!(
                    world
                        .resource::<DesktopHudPresentation>()
                        .latest
                        .unwrap()
                        .glyph_count,
                    5
                );
                for phase in [Pressed, Released] {
                    send(
                        world,
                        InputEdgeKind::PointerButton {
                            pointer: endpoint.pointer(),
                            button: MouseButton::Left,
                            phase,
                            position: Some([10.0, 12.0].into()),
                        },
                    );
                }
            })
        })
        .unwrap();
    runtime.drive(Duration::from_millis(16)).unwrap();

    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let candidate = ui_candidate_frame(world, surface).unwrap().unwrap();
                assert!(latest_presented_ui_frame(world, surface).is_some());
                let secondary_frame = ui_candidate_frame(world, secondary).unwrap().unwrap();
                let hud = HudPresentation {
                    frame: secondary_frame,
                    glyph_count: 5,
                };
                hud_window
                    .publish(world, secondary_window, 1, Ok(Some(hud)))
                    .unwrap();
                assert!(latest_presented_ui_frame(world, secondary).is_some());
                hud_window
                    .publish(world, secondary_window, 2, Ok(None))
                    .unwrap();
                assert!(latest_presented_ui_frame(world, secondary).is_none());
                assert!(latest_presented_ui_frame(world, surface).is_some());

                hud_window.invalidate(world, WindowId::PRIMARY);
                assert!(latest_presented_ui_frame(world, surface).is_none());
                assert!(std::sync::Arc::ptr_eq(
                    &candidate,
                    &ui_candidate_frame(world, surface).unwrap().unwrap()
                ));
                hud_window.sync_input(world);
                let ime = world.get::<WindowImeState>(window).unwrap();
                assert!(ime.enabled);
                assert!(ime.candidate_rect.is_none());
                send(
                    world,
                    InputEdgeKind::Key {
                        key: KeyCode::KeyX,
                        phase: Pressed,
                    },
                );
                send(
                    world,
                    InputEdgeKind::Ime(ImeEventKind::Preedit {
                        text: "x".into(),
                        cursor: Some((0, 1)),
                    }),
                );
            })
        })
        .unwrap();
    runtime.drive(Duration::from_millis(16)).unwrap();
    assert_eq!(runtime.world().resource::<Consumption>().0, [true, true]);

    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let hud = crate::hud::HudPresentation {
                    frame: ui_candidate_frame(world, surface).unwrap().unwrap(),
                    glyph_count: 6,
                };
                hud_window
                    .publish(world, WindowId::PRIMARY, 2, Ok(Some(hud)))
                    .unwrap();
                hud_window.sync_input(world);
                assert!(
                    world
                        .get::<WindowImeState>(window)
                        .unwrap()
                        .candidate_rect
                        .is_some()
                );
                hud_window
                    .publish(world, WindowId::PRIMARY, 3, Ok(None))
                    .unwrap();
                assert!(world.resource::<DesktopHudPresentation>().latest.is_none());
                send(
                    world,
                    InputEdgeKind::Key {
                        key: KeyCode::KeyX,
                        phase: Released,
                    },
                );
                send(
                    world,
                    InputEdgeKind::Key {
                        key: KeyCode::KeyY,
                        phase: Pressed,
                    },
                );
                send(world, InputEdgeKind::Ime(ImeEventKind::Commit("y".into())));
            })
        })
        .unwrap();
    runtime.drive(Duration::from_millis(16)).unwrap();
    assert_eq!(
        runtime.world().resource::<Consumption>().0,
        [true, false, false]
    );
    assert_eq!(
        runtime.world().get::<UiTextInput>(field).unwrap().value,
        "Retry"
    );
    assert_eq!(
        runtime.world().get::<WindowImeState>(window),
        Some(&WindowImeState::default())
    );
    assert!(latest_presented_ui_frame(runtime.world(), surface).is_none());
}
