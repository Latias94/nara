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
                crate::input_route::NavigationInput {
                    edge: &edge,
                    consumed: false,
                    sample: Some(NavigationSample::Button(NavigationAction::Down)),
                    editing: false,
                    now: Duration::ZERO,
                    settings,
                },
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
        assert!(app.world().non_send::<Ui>().active_scopes.is_empty());
    }
}

#[test]
fn causal_menu_focus_is_live_and_hides_authored_content() {
    let (mut app, ids) = fixture();
    let mut param = SystemState::<MenuFocusCoordinator>::new(app.world_mut().unwrap());
    let mut first = menu(31, ids[0], A);
    first.initial_focus.scope = "SECRET_SCOPE".into();
    param
        .get_mut(app.world_mut().unwrap())
        .unwrap()
        .open(first)
        .unwrap();
    let ui = app.world().non_send::<Ui>();
    let s = ui.causal_snapshot();
    assert!(s.available && s.focus.trapped);
    assert_eq!(s.focus.scope_id, Some(31));
    let why = ui.causal_why(s.focus.node_id.unwrap()).unwrap();
    assert_eq!(why.decision, crate::UiWhyDecisionKind::FocusGranted);
    assert!(!format!("{s:?}{why:?}").contains("SECRET_SCOPE"));
    app.update_with_delta(Duration::ZERO).unwrap();
    let published = app.world().resource::<crate::UiCausalState>();
    assert_eq!(published.snapshot().focus, s.focus);
    assert_eq!(published.why(why.target_id), Some(why));
    param
        .get_mut(app.world_mut().unwrap())
        .unwrap()
        .open(menu(32, ids[1], A))
        .unwrap();
    let s = app.world().non_send::<Ui>().causal_snapshot();
    assert_eq!(s.focus.modal_depth, 2);
    assert!(s.focus.restore_node_id.is_some());
    assert!(
        param
            .get_mut(app.world_mut().unwrap())
            .unwrap()
            .close(MenuScopeId(32))
    );
    assert_eq!(
        app.world()
            .non_send::<Ui>()
            .causal_snapshot()
            .focus
            .scope_id,
        Some(31)
    );
}

#[test]
fn a_new_modal_invalidates_a_staged_activation_and_its_edit_lease() {
    use crate::{
        CollectionConfig, IndexedCollectionSource, RevealFollowUp, RevealStatus, RevealVirtual,
        ScrollAlign, UiCollectionError, UiCollectionSource,
    };
    let (mut app, ids) = fixture();
    let mut param = SystemState::<MenuFocusCoordinator>::new(app.world_mut().unwrap());
    param
        .get_mut(app.world_mut().unwrap())
        .unwrap()
        .open(menu(51, ids[0], A))
        .unwrap();
    let source = IndexedCollectionSource::new((0..100).map(|i| (i, i))).unwrap();
    let (mut list, lease) = {
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = ui.document_mut(ids[0]).unwrap();
        doc.prepare(
            fret_core::layout::ViewportMetrics::new([400., 320.]),
            1.,
            0.,
        )
        .unwrap();
        let root = doc.root();
        let mut list = doc
            .attach_collection(
                root,
                CollectionConfig {
                    scope: Some(MenuScopeId(51)),
                    ..Default::default()
                },
            )
            .unwrap();
        let jump = RevealVirtual {
            key: 80,
            expected_generation: source.revision().generation,
            alignment: ScrollAlign::Center,
            follow_up: RevealFollowUp::Activate,
        };
        assert_eq!(
            doc.reveal_collection_item(&mut list, &source, jump, |_, row| row.to_string())
                .unwrap(),
            RevealStatus::Pending
        );
        let lease = list.lease(&doc, &80).unwrap();
        (list, lease)
    };
    param
        .get_mut(app.world_mut().unwrap())
        .unwrap()
        .open(menu(52, ids[1], A))
        .unwrap();
    let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
    let mut doc = ui.document_mut(ids[0]).unwrap();
    assert_eq!(
        list.resolve_lease(&doc, &source, &lease),
        Err(UiCollectionError::StaleLease)
    );
    assert_eq!(
        list.complete_reveal(&mut doc, &source).unwrap(),
        RevealStatus::Stale
    );
    assert!(doc.drain_actions().is_empty());
}

#[test]
fn modal_parent_blocks_gameplay_through_non_modal_children_and_other_windows() {
    let (mut app, ids) = fixture();
    app.insert_resource(ActionMaps::new(gameplay())).unwrap();
    let mut param = SystemState::<MenuFocusCoordinator>::new(app.world_mut().unwrap());
    let mut child = menu(62, ids[1], A);
    child.modal = false;
    let mut other = menu(63, ids[2], A);
    other.window = WindowId::new(3);
    other.modal = false;
    for scope in [menu(61, ids[0], A), child, other] {
        param
            .get_mut(app.world_mut().unwrap())
            .unwrap()
            .open(scope)
            .unwrap();
    }
    keys(&mut app, ButtonTransitionPhase::Pressed);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        !app.world()
            .resource::<FixedActionState>()
            .pressed("restart")
    );
    #[cfg(feature = "wgpu")]
    {
        let m = app.world().resource::<MenuScopes>();
        assert!(!m.admits(W, A, ids[0], false) && m.admits(W, A, ids[1], false));
        assert!(m.admits(W, B, ids[0], false) && m.admits(WindowId::new(3), A, ids[0], false));
    }
    assert!(
        param
            .get_mut(app.world_mut().unwrap())
            .unwrap()
            .close(MenuScopeId(61))
    );
    keys(&mut app, ButtonTransitionPhase::Released);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    keys(&mut app, ButtonTransitionPhase::Pressed);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        app.world()
            .resource::<FixedActionState>()
            .pressed("restart")
    );
}
#[test]
fn empty_stack_never_resurrects_a_lease_and_seats_keep_independent_focus() {
    let (mut app, ids) = fixture();
    let mut param = SystemState::<MenuFocusCoordinator>::new(app.world_mut().unwrap());
    let source = crate::IndexedCollectionSource::new([(1, 1)]).unwrap();
    let (list, lease) = {
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = ui.document_mut(ids[0]).unwrap();
        doc.prepare(
            fret_core::layout::ViewportMetrics::new([400., 320.]),
            1.,
            0.,
        )
        .unwrap();
        let root = doc.root();
        let mut list = doc.attach_collection(root, Default::default()).unwrap();
        list.project(&mut doc, &source, 0., |_, _| String::new())
            .unwrap();
        let lease = list.lease(&doc, &1).unwrap();
        (list, lease)
    };
    for scope in [menu(71, ids[1], A), menu(72, ids[2], B)] {
        param
            .get_mut(app.world_mut().unwrap())
            .unwrap()
            .open(scope)
            .unwrap();
    }
    let ui = app.world().non_send::<Ui>();
    assert_eq!(ui.causal_snapshot_for(W, A).focus.scope_id, Some(71));
    assert_eq!(ui.causal_snapshot_for(W, B).focus.scope_id, Some(72));
    assert!(
        param
            .get_mut(app.world_mut().unwrap())
            .unwrap()
            .close(MenuScopeId(72))
    );
    assert_eq!(
        app.world()
            .non_send::<Ui>()
            .causal_snapshot_for(W, A)
            .focus
            .scope_id,
        Some(71)
    );
    assert!(
        param
            .get_mut(app.world_mut().unwrap())
            .unwrap()
            .close(MenuScopeId(71))
    );
    let doc = app.world().non_send::<Ui>().document(ids[0]).unwrap();
    assert_eq!(
        list.resolve_lease(&doc, &source, &lease),
        Err(crate::UiCollectionError::StaleLease)
    );
    assert!(list.lease(&doc, &1).is_some());
    assert!(app.world().non_send::<Ui>().active_scopes.is_empty());
    assert_eq!(doc.inner.collections.scopes.len(), 1);
    drop(doc);
    let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
    let mut doc = ui.document_mut(ids[0]).unwrap();
    assert!(doc.detach_collection(list.id()));
    assert!(doc.inner.collections.scopes.is_empty());
}

#[test]
fn causal_capture_prioritizes_modal_and_limits_diagnostics() {
    let (mut app, ids) = fixture();
    let mut state = SystemState::<MenuFocusCoordinator>::new(app.world_mut().unwrap());
    let mut selected = ids[0];
    {
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        for _ in 0..20 {
            selected = ui.mount_overlay(
                UiDocument::from_fretb(include_bytes!("../fixtures/control_reload.fretb"), "Hud")
                    .unwrap(),
            );
            let mut doc = ui.document_mut(selected).unwrap();
            doc.inner.observation.diagnostic_total = 1;
            doc.inner
                .observation
                .diagnostics
                .push(crate::UiBindingDiagnosticSummary {
                    code: crate::UiBindingDiagnosticCode::MissingTarget,
                    node_id: selected.raw(),
                });
        }
    }
    state
        .get_mut(app.world_mut().unwrap())
        .unwrap()
        .open(menu(89, selected, A))
        .unwrap();
    let s = app.world().non_send::<Ui>().causal_snapshot();
    assert_eq!(
        (s.surfaces.len(), s.surfaces_total, s.surfaces_truncated),
        (16, 23, 7)
    );
    assert_eq!(
        (
            s.binding_diagnostics.len(),
            s.diagnostics_total,
            s.diagnostics_truncated
        ),
        (16, 20, 4)
    );
    assert_eq!(s.surfaces[0].surface_id, selected.raw());
    assert_eq!(s.binding_diagnostics[0].node_id, selected.raw());
    app.update_with_delta(Duration::ZERO).unwrap();
    use nara_ecs::DetectChanges;
    let before = app
        .world()
        .resource_ref::<crate::UiCausalState>()
        .last_changed();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        before,
        app.world()
            .resource_ref::<crate::UiCausalState>()
            .last_changed()
    );
}

#[test]
fn focus_explanation_survives_stale_pointer_hits_and_menu_round_trip() {
    let (mut app, ids) = fixture();
    let mut param = SystemState::<MenuFocusCoordinator>::new(app.world_mut().unwrap());
    let id = {
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = ui.document_mut(ids[0]).unwrap();
        doc.prepare(
            fret_core::layout::ViewportMetrics::new([400., 320.]),
            1.,
            0.,
        )
        .unwrap();
        let node = doc.tree().find_by_key(doc.root(), "previous").unwrap();
        doc.set_focus(Some(node));
        doc.hit_decision(Some(node), true, SeatId::PRIMARY);
        doc.tree().semantics_id(node)
    };
    assert_eq!(
        app.world()
            .non_send::<Ui>()
            .causal_why(id)
            .unwrap()
            .decision,
        crate::UiWhyDecisionKind::FocusGranted
    );
    let mut menu_state = param.get_mut(app.world_mut().unwrap()).unwrap();
    menu_state.open(menu(77, ids[1], A)).unwrap();
    assert!(menu_state.close(MenuScopeId(77)));
    assert_eq!(
        app.world()
            .non_send::<Ui>()
            .causal_why(id)
            .unwrap()
            .decision,
        crate::UiWhyDecisionKind::FocusGranted
    );
}

#[test]
fn causal_publish_tracks_ime_composition_without_prepare() {
    use fret_core::{FocusMode, InputEvent, Utf16Range};

    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    install(&mut app).unwrap();
    let mut ui = Ui::default();
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    let node = doc.tree().find_by_key(doc.root(), "panel").unwrap();
    doc.focus_tree()
        .node_mut(node)
        .unwrap()
        .edit_style(|s| s.focus_mode = FocusMode::All)
        .unwrap();
    doc.focus_tree()
        .set_text_input(node, Some(Default::default()));
    doc.prepare(
        fret_core::layout::ViewportMetrics::new([120., 80.]),
        1.0,
        0.0,
    )
    .unwrap();
    let root = doc.root();
    assert!(doc.focus_tree().set_focus_in(root, node));
    doc.focus_tree().set_text_editing(node, true);
    let id = ui.mount_overlay(doc);
    app.world_mut().unwrap().insert_non_send(ui);

    let publish = |app: &mut App| {
        app.world_mut()
            .unwrap()
            .run_system_cached(crate::causality::publish)
            .unwrap();
        app.world().resource::<crate::UiCausalState>().snapshot()
    };

    let initial = publish(&mut app);
    assert!(!initial.ime.composing);

    // Start IME preedit without an intervening prepare pass.
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .document_mut(id)
        .unwrap()
        .dispatch(InputEvent::ImePreedit {
            text: "ni".into(),
            selection_utf16: Some(Utf16Range::new(0, 2)),
        });
    let composing = publish(&mut app);
    assert!(composing.ime.composing);
    assert!(!format!("{composing:?}").contains("\"ni\""));

    // End IME preedit without an intervening prepare pass.
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .document_mut(id)
        .unwrap()
        .dispatch(InputEvent::ImePreedit {
            text: "".into(),
            selection_utf16: None,
        });
    let cleared = publish(&mut app);
    assert!(!cleared.ime.composing);
}

#[cfg(all(feature = "fret-authoring", any(unix, windows)))]
#[test]
fn app_kit_item_keys_resolve_only_for_unambiguous_initial_focus()
-> Result<(), Box<dyn std::error::Error>> {
    let source = r#"@fret(1)
import { Accordion, AccordionItem } from "@fret_ui/app/components/accordion.fret"
import { RadioGroup } from "@fret_ui/app/components/radio_group.fret"
import { ChoiceItem } from "@fret_ui/app/components/select.fret"
import { Tabs, TabItem } from "@fret_ui/app/components/tabs.fret"
const sections: List<AccordionItem> = [{ id: 1, label: "A" }]
const options: List<ChoiceItem> = [{ id: 1, label: "A" }]
const tabs: List<TabItem> = [{ id: 1, label: "A", closable: true }]
export component Menu() {
    col {
        Accordion::<RowKey>(items: sections)
        RadioGroup(items: options)
        Tabs(items: tabs)
    }
}"#;
    let multiple = source
        .replace(" }]", r#" }, { id: 2, label: "B" }]"#)
        .replace(
            "closable: true }, { id: 2,",
            "closable: true }, { id: 2, closable: true,",
        );
    for (source, unique) in [(source, true), (multiple.as_str(), false)] {
        let blueprint = crate::compile_fret_project_blueprint("menu.fret", |path| {
            Ok((path == "menu.fret").then(|| source.as_bytes().to_vec()))
        })?;
        let mut doc = UiDocument::new(blueprint, "Menu")?;
        doc.prepare(
            fret_core::layout::ViewportMetrics::new([700., 500.]),
            1.,
            0.,
        )?;
        for item in ["accordion_toggle", "radio_option", "tab", "tab_close"] {
            let key = FocusKey {
                scope: "menu".into(),
                item: item.into(),
            };
            let tree = doc.tree();
            let node = tree.find_by_key(doc.root(), item).unwrap();
            assert_eq!(
                tree.find_unique_by_key(doc.root(), item),
                unique.then_some(node),
                "{item}"
            );
            let initial = restoration::initial(&doc, SeatId::PRIMARY, &key);
            let expected = if item == "tab_close" {
                tree.find_by_key(doc.root(), "tab").unwrap()
            } else {
                node
            };
            assert_eq!(initial, unique.then_some(expected), "{item}");
            if unique {
                doc.set_focus(initial);
                assert_eq!(doc.tree().focused(), initial);
            }
        }
    }
    Ok(())
}
