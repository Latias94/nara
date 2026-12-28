use super::*;
use crate::{Ui, UiDocument};
use fret_core::SeatId;
use nara_app::{App, FixedTime};
use nara_ecs::bevy_ecs::system::SystemState;
use nara_input::*;
use std::time::Duration;
const A: InputSeatId = InputSeatId::PRIMARY;
const B: InputSeatId = InputSeatId::new(2);
const W: WindowId = WindowId::PRIMARY;
fn menu(id: u64, surface: UiId, seat: InputSeatId) -> MenuFocusScope {
    MenuFocusScope {
        id: MenuScopeId(id),
        window: W,
        seat,
        surface,
        priority: 300 + id as i32,
        context: ActionContext::navigation(),
        modal: true,
        initial_focus: FocusKey {
            scope: id.to_string(),
            item: "previous".into(),
        },
        return_focus: None,
    }
}
fn gameplay() -> ActionMap {
    ActionMapBuilder::gameplay()
        .bind_key("confirm", KeyCode::Enter)
        .unwrap()
        .bind_key("cancel", KeyCode::Escape)
        .unwrap()
        .bind_key("restart", KeyCode::KeyR)
        .unwrap()
        .build()
        .unwrap()
}
fn fixture() -> (App, [UiId; 3]) {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    install(&mut app).unwrap();
    let mut ui = Ui::default();
    let ids = std::array::from_fn(|_| {
        ui.mount_overlay(
            UiDocument::from_fretb(include_bytes!("../fixtures/control_reload.fretb"), "Hud")
                .unwrap(),
        )
    });
    app.world_mut().unwrap().insert_non_send(ui);
    #[cfg(feature = "wgpu")]
    app.init_resource::<crate::native_ui::WorldUiRoutes>()
        .unwrap();
    (app, ids)
}
fn focused(app: &App, id: UiId, seat: InputSeatId) -> bool {
    let doc = app.world().non_send::<Ui>().document(id).unwrap();
    doc.tree()
        .focused_for_seat(SeatId(seat.get()))
        .and_then(|n| doc.tree().key(n))
        == Some("previous")
}
fn keys(app: &mut App, phase: ButtonTransitionPhase) {
    for key in [KeyCode::Enter, KeyCode::Escape, KeyCode::KeyR] {
        app.world_mut()
            .unwrap()
            .write_message(InputEdge::new(
                InputWindowId::PRIMARY,
                A,
                InputEdgeKind::Key { key, phase },
            ))
            .unwrap();
    }
}
#[test]
fn thousand_zero_tick_cycles_with_held_controls() {
    let (mut app, ids) = fixture();
    app.insert_resource(ActionMaps::new(gameplay())).unwrap();
    let mut param = SystemState::<MenuFocusCoordinator>::new(app.world_mut().unwrap());
    for _ in 0..1000 {
        keys(&mut app, ButtonTransitionPhase::Pressed);
        app.update_with_delta(Duration::ZERO).unwrap();
        for (index, &id) in ids.iter().enumerate() {
            param
                .get_mut(app.world_mut().unwrap())
                .unwrap()
                .open(menu(index as u64, id, A))
                .unwrap();
            assert!(focused(&app, id, A));
        }
        app.world_mut()
            .unwrap()
            .resource_mut::<InputCapture>()
            .begin_button_capture(InputWindowId::PRIMARY, A);
        #[cfg(feature = "wgpu")]
        {
            use crate::input_route::{NavigationRoute, UiNavigationRepeatSettings};
            let mut route = NavigationRoute::new(W, A);
            let settings = UiNavigationRepeatSettings::default();
            let edge = InputEdge::new(
                InputWindowId::PRIMARY,
                A,
                InputEdgeKind::Key {
                    key: KeyCode::ArrowDown,
                    phase: ButtonTransitionPhase::Pressed,
                },
            );
            route.route_edge(
                &edge,
                false,
                Some(NavigationSample::Button(NavigationAction::Down)),
                false,
                Duration::ZERO,
                settings,
                |_, _| (Default::default(), Some(ids[2])),
            );
            let mut pending = false;
            route.repeat(settings.initial_delay, settings, |_, _, event| {
                pending = event.is_some();
                true
            });
            assert!(pending);
            app.world_mut()
                .unwrap()
                .resource_mut::<crate::native_ui::WorldUiRoutes>()
                .navigation_for_test()
                .insert((W, A), route);
        }
        for index in (0..3).rev() {
            assert!(
                param
                    .get_mut(app.world_mut().unwrap())
                    .unwrap()
                    .close(MenuScopeId(index))
            );
            assert!(!focused(&app, ids[index as usize], A));
            let doc = app
                .world()
                .non_send::<Ui>()
                .document(ids[index as usize])
                .unwrap();
            assert_eq!(doc.tree().focused_seats().count(), 0);
            assert!(
                doc.tree()
                    .scope_tree()
                    .scope_for(doc.root(), fret_core::behaviors::ScopeKind::FocusScope)
                    .is_none()
            );
            if index > 0 {
                assert!(focused(&app, ids[index as usize - 1], A));
            }
        }
        assert!(
            app.world()
                .resource::<ActionMaps>()
                .context_stack()
                .is_empty()
        );
        assert!(!app.world().resource::<InputCapture>().is_active(A));
        #[cfg(feature = "wgpu")]
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<crate::native_ui::WorldUiRoutes>()
                .navigation_for_test()
                .is_empty()
        );
        keys(&mut app, ButtonTransitionPhase::Pressed);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let fixed = app.world().resource::<FixedActionState>();
        assert!(
            fixed
                .edges()
                .iter()
                .all(|e| e.phase != ActionPhase::Started)
        );
        assert!(fixed.snapshot().held().is_empty());
        keys(&mut app, ButtonTransitionPhase::Released);
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    keys(&mut app, ButtonTransitionPhase::Pressed);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        app.world()
            .resource::<FixedActionState>()
            .just_pressed("restart")
    );
}
#[test]
fn atomic_failure_seats_out_of_order_and_replacement() {
    let (mut app, [a, b, c]) = fixture();
    let mut state = SystemState::<MenuFocusCoordinator>::new(app.world_mut().unwrap());
    app.world_mut()
        .unwrap()
        .resource_mut::<ActionMaps>()
        .remove(A);
    let mut bad = menu(1, a, A);
    bad.context = ActionContext::new("absent").unwrap();
    assert!(
        state
            .get_mut(app.world_mut().unwrap())
            .unwrap()
            .open(bad)
            .is_err()
    );
    assert!(!focused(&app, a, A));
    assert!(
        app.world()
            .resource::<ActionMaps>()
            .context_stack()
            .is_empty()
    );
    for s in [menu(1, a, A), menu(2, b, A), menu(3, c, A), menu(4, a, B)] {
        state
            .get_mut(app.world_mut().unwrap())
            .unwrap()
            .open(s)
            .unwrap();
    }
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<ActionMaps>()
        .set_primary(gameplay())
        .unwrap();
    world
        .resource_mut::<ActionMaps>()
        .set_primary(gameplay())
        .unwrap();
    state.get_mut(world).unwrap().close(MenuScopeId(2));
    assert!(focused(&app, c, A) && focused(&app, a, B));
    state
        .get_mut(app.world_mut().unwrap())
        .unwrap()
        .close(MenuScopeId(3));
    assert!(focused(&app, a, A) && focused(&app, a, B));
    app.world_mut().unwrap().non_send_mut::<Ui>().unmount(a);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<ActionMaps>()
            .context_stack()
            .is_empty()
    );
}
#[test]
fn capture_cancellation_only_pops_owner() {
    let (mut app, [a, b, _]) = fixture();
    let mut state = SystemState::<MenuFocusCoordinator>::new(app.world_mut().unwrap());
    for s in [menu(1, a, A), menu(2, b, A)] {
        state
            .get_mut(app.world_mut().unwrap())
            .unwrap()
            .open(s)
            .unwrap();
    }
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<InputCapture>()
        .begin_button_capture(InputWindowId::PRIMARY, A);
    world.resource_mut::<InputCapture>().cancel();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(focused(&app, a, A));
    assert!(!focused(&app, b, A));
    assert_eq!(
        app.world()
            .resource::<ActionMaps>()
            .context_stack()
            .layers()
            .count(),
        1
    );
}
#[test]
fn lifecycle_retires_exact_scope() {
    for cause in 0..4 {
        let (mut app, [id, ..]) = fixture();
        let mut state = SystemState::<MenuFocusCoordinator>::new(app.world_mut().unwrap());
        let world = app.world_mut().unwrap();
        state.get_mut(world).unwrap().open(menu(1, id, A)).unwrap();
        match cause {
            0 => {
                let entity = world.spawn_empty().id();
                world
                    .non_send_mut::<Ui>()
                    .set_bound_entity(id, Some(entity));
            }
            1 => {
                let replacement = UiDocument::from_fretb(
                    include_bytes!("../fixtures/control_reload.fretb"),
                    "Hud",
                )
                .unwrap();
                *world.non_send_mut::<Ui>().document_mut(id).unwrap() = replacement;
            }
            2 => {
                world
                    .write_message(InputEdge::new(
                        InputWindowId::PRIMARY,
                        A,
                        InputEdgeKind::Window(InputWindowEvent::SurfaceRetired),
                    ))
                    .unwrap();
            }
            _ => {
                world.resource_mut::<ActionMaps>().remove(A);
            }
        }
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(
            app.world()
                .resource::<ActionMaps>()
                .context_stack()
                .is_empty()
        );
        assert!(!focused(&app, id, A));
    }
}
