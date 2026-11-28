use nara_core::Vec2;
use nara_input::{
    AxisValue, GamepadAxis, GamepadButton, GamepadInputKind, ImeEventKind, InputBinding,
    InputCapture, InputCaptureResult, MouseWheelUnit, TouchPhase,
};

use crate::{
    UiBackAction, UiFocusMode, UiOptionPicker, UiProgressBar, UiScrollView, UiSlider, UiTextInput,
    UiToggle, UiWidgetEvent,
    kernel::{UiLocalKey, UiPoint, UiResolvedBrush, UiRootKey, UiRootStatus},
};

use super::*;

fn key(root: Entity, target: Entity) -> UiKey {
    UiKey::scoped(
        UiRootKey::entity(root.to_bits()),
        UiLocalKey::entity(target.to_bits()),
    )
    .unwrap()
}

fn pointer_move([x, y]: [f32; 2]) -> InputEdgeKind {
    InputEdgeKind::PointerMoved {
        pointer: InputPointerId::PRIMARY,
        position: [x, y + 25.0].into(),
    }
}

fn press_key(key: KeyCode) -> [InputEdgeKind; 2] {
    [Phase::Pressed, Phase::Released].map(|phase| InputEdgeKind::Key { key, phase })
}

fn press_pad(button: GamepadButton) -> [InputEdgeKind; 2] {
    [Phase::Pressed, Phase::Released].map(|phase| InputEdgeKind::Gamepad {
        gamepad: 1,
        kind: GamepadInputKind::Button { button, phase },
    })
}

fn stick(axis: GamepadAxis, value: f32) -> InputEdgeKind {
    InputEdgeKind::Gamepad {
        gamepad: 1,
        kind: GamepadInputKind::Axis {
            axis,
            value: AxisValue::new(value).unwrap(),
        },
    }
}

fn wheel(delta: [f32; 2], unit: MouseWheelUnit) -> InputEdgeKind {
    InputEdgeKind::Wheel {
        pointer: InputPointerId::PRIMARY,
        delta: delta.into(),
        unit,
        phase: TouchPhase::Moved,
        position: Some([40.0, 48.0].into()),
    }
}

fn advance(runtime: &mut RuntimeInstance, edges: impl IntoIterator<Item = InputEdgeKind>) {
    input(runtime, WINDOW, edges);
    runtime.drive(Duration::ZERO).unwrap();
}

fn started(app: App) -> RuntimeInstance {
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let accepted = frame(&runtime);
    submit(&mut runtime, &accepted, 1);
    runtime
}

fn focused(runtime: &RuntimeInstance) -> Option<Entity> {
    state(runtime.world()).unwrap().surfaces[&surface()]
        .interaction
        .focused
        .as_ref()
        .map(|target| target.binding.entity)
}

fn set_position(world: &mut World, target: Entity, region: [f32; 4]) {
    let [left, top, width, height] = region;
    world
        .entity_mut(target)
        .insert(UiNode::new(UiStyle::absolute(left, top, width, height)));
}

fn has_focus_border(frame: &UiFrame, key: &UiKey) -> bool {
    frame.paint().iter().any(|primitive| {
        matches!(primitive, UiPaintPrimitive::Rect { key: Some(visible), border: Some(_), .. } if visible == key)
    })
}

#[test]
fn progress_is_read_only_and_toggle_uses_each_input_modality() {
    let mut app = default_app();
    let world = app.world_mut().unwrap();
    let root = world.spawn(UiRoot::default()).id();
    let progress = world
        .spawn((
            ChildOf(root),
            UiProgressBar {
                label: Some("Shield".into()),
                ..UiProgressBar::new(0.25)
            },
        ))
        .id();
    set_position(world, progress, [10.0, 8.0, 120.0, 22.0]);
    let toggle = world
        .spawn((ChildOf(root), UiToggle::new("Mute", false)))
        .id();
    set_position(world, toggle, [10.0, 38.0, 120.0, 32.0]);
    let mut runtime = started(app);
    let accepted = frame(&runtime);
    let progress_key = key(root, progress);
    assert!(
        !accepted
            .focus_order()
            .iter()
            .any(|fact| fact.key() == &progress_key)
    );
    assert!(
        !accepted
            .hit_regions()
            .iter()
            .any(|region| region.key() == &progress_key)
    );
    assert!(accepted.paint().iter().any(|primitive| {
        matches!(primitive, UiPaintPrimitive::Rect {
            rect, brush: Some(UiResolvedBrush::Solid(color)), ..
        } if rect.origin() == UiPoint::new(10.0, 8.0) && rect.size().width() == 30.0
            && *color == crate::UiThemePalette::default().positive)
    }));
    let mut events = runtime
        .world()
        .resource::<Messages<UiWidgetEvent>>()
        .get_cursor();

    advance(&mut runtime, click([40.0, 77.0]));
    assert!(runtime.world().get::<UiToggle>(toggle).unwrap().checked);
    assert!(!runtime.world().resource::<GameplayFire>().0);
    assert_eq!(
        ui_surface_focus_mode(runtime.world(), surface()),
        Some(UiFocusMode::Pointer)
    );
    assert!(!has_focus_border(&frame(&runtime), &key(root, toggle)));
    let changes: Vec<_> = events.read(runtime.world().resource()).cloned().collect();
    assert_eq!(
        changes,
        [
            UiWidgetEvent::Hovered {
                target: toggle,
                surface_id: surface()
            },
            UiWidgetEvent::Focused {
                target: toggle,
                surface_id: surface()
            },
            UiWidgetEvent::Clicked {
                target: toggle,
                surface_id: surface(),
                source: UiActivationSource::Pointer
            },
            UiWidgetEvent::Toggled {
                target: toggle,
                surface_id: surface(),
                checked: true
            },
        ]
    );

    advance(&mut runtime, press_key(KeyCode::Space));
    assert!(!runtime.world().get::<UiToggle>(toggle).unwrap().checked);
    assert_eq!(
        ui_surface_focus_mode(runtime.world(), surface()),
        Some(UiFocusMode::Keyboard)
    );
    assert!(has_focus_border(&frame(&runtime), &key(root, toggle)));
    advance(&mut runtime, press_pad(GamepadButton::South));
    assert!(runtime.world().get::<UiToggle>(toggle).unwrap().checked);
    assert_eq!(
        ui_surface_focus_mode(runtime.world(), surface()),
        Some(UiFocusMode::Gamepad)
    );
    assert!(has_focus_border(&frame(&runtime), &key(root, toggle)));
    advance(&mut runtime, [pointer_move([190.0, 85.0])]);
    assert!(!has_focus_border(&frame(&runtime), &key(root, toggle)));
    assert_eq!(focused(&runtime), Some(toggle));
    assert!(matches!(
        runtime.request_control(RuntimeControl::Pause),
        RuntimeControlRequestResult::Accepted(_)
    ));
    runtime.drive(Duration::ZERO).unwrap();
    input(&mut runtime, WINDOW, press_key(KeyCode::Enter));
    assert!(matches!(
        runtime.request_control(RuntimeControl::StepFixedTick),
        RuntimeControlRequestResult::Accepted(_)
    ));
    runtime.drive(Duration::ZERO).unwrap();
    assert!(!runtime.world().get::<UiToggle>(toggle).unwrap().checked);
    in_world(&mut runtime, |world| {
        world.get_mut::<UiToggle>(toggle).unwrap().enabled = false;
    });
    advance(&mut runtime, press_key(KeyCode::Space));
    assert!(!runtime.world().get::<UiToggle>(toggle).unwrap().checked);
    assert_eq!(focused(&runtime), None);
    runtime.finish().unwrap();
}

#[test]
fn slider_drag_keeps_its_accepted_track_and_live_range_until_release_or_modal_exclusion() {
    let mut app = default_app();
    let world = app.world_mut().unwrap();
    let root = world.spawn(UiRoot::default()).id();
    let slider = world
        .spawn((
            ChildOf(root),
            UiSlider {
                step: Some(0.25),
                ..UiSlider::default()
            },
        ))
        .id();
    set_position(world, slider, [20.0, 20.0, 80.0, 28.0]);
    let mut runtime = started(app);
    advance(&mut runtime, [mouse(Phase::Pressed, [60.0, 55.0])]);
    let value = |runtime: &RuntimeInstance| runtime.world().get::<UiSlider>(slider).unwrap().value;
    assert_eq!(value(&runtime), 0.5);
    assert!(!runtime.world().resource::<GameplayFire>().0);
    in_world(&mut runtime, |world| {
        world.get_mut::<UiSlider>(slider).unwrap().max = 2.0;
        set_position(world, slider, [110.0, 20.0, 60.0, 28.0]);
    });
    runtime.drive(Duration::ZERO).unwrap();
    let moved = frame(&runtime);
    submit(&mut runtime, &moved, 2);
    advance(&mut runtime, [pointer_move([80.0, 88.0])]);
    assert_eq!(value(&runtime), 1.5);
    assert_eq!(
        ui_surface_window_input(runtime.world(), surface())
            .unwrap()
            .cursor,
        UiCursorHint::Pointer
    );
    advance(
        &mut runtime,
        [
            mouse(Phase::Released, [135.0, 113.0]),
            pointer_move([10.0, 9.0]),
        ],
    );
    assert_eq!(value(&runtime), 2.0);
    assert_eq!(
        ui_surface_window_input(runtime.world(), surface())
            .unwrap()
            .cursor,
        UiCursorHint::Default
    );

    advance(&mut runtime, [mouse(Phase::Pressed, [140.0, 55.0])]);
    assert_eq!(value(&runtime), 1.0);
    in_world(&mut runtime, |world| {
        world.spawn(UiRoot::new(UiLayer::Modal));
    });
    runtime.drive(Duration::ZERO).unwrap();
    let covered = frame(&runtime);
    assert!(covered.blocks_unhandled_input());
    submit(&mut runtime, &covered, 3);
    advance(
        &mut runtime,
        [
            pointer_move([185.0, 80.0]),
            mouse(Phase::Released, [185.0, 105.0]),
        ],
    );
    assert_eq!(value(&runtime), 1.0);
    assert_eq!(focused(&runtime), None);
    runtime.finish().unwrap();
}

#[test]
fn slider_capture_holds_hover_until_release_even_across_presentation() {
    let mut app = default_app();
    let world = app.world_mut().unwrap();
    let root = world.spawn(UiRoot::default()).id();
    let slider = world.spawn((ChildOf(root), UiSlider::default())).id();
    let field = world.spawn((ChildOf(root), UiTextInput::default())).id();
    set_position(world, slider, [20.0, 20.0, 80.0, 28.0]);
    set_position(world, field, [110.0, 20.0, 75.0, 28.0]);
    let mut runtime = started(app);
    advance(&mut runtime, [mouse(Phase::Pressed, [40.0, 55.0])]);
    let mut events = runtime
        .world()
        .resource::<Messages<UiWidgetEvent>>()
        .get_cursor_current();

    advance(&mut runtime, [pointer_move([140.0, 30.0])]);
    let dragging = frame(&runtime);
    assert_eq!(
        dragging
            .hit_test(UiPoint::new(140.0, 30.0))
            .map(|hit| hit.key()),
        Some(&key(root, field)),
    );
    submit(&mut runtime, &dragging, 2);
    assert!(!events.read(runtime.world().resource()).any(|event| {
        matches!(event, UiWidgetEvent::Hovered { target, .. } if *target == field)
    }));
    assert_eq!(
        ui_surface_window_input(runtime.world(), surface())
            .unwrap()
            .cursor,
        UiCursorHint::Pointer
    );

    advance(&mut runtime, [mouse(Phase::Released, [140.0, 55.0])]);
    assert!(events.read(runtime.world().resource()).any(|event| {
        matches!(event, UiWidgetEvent::Hovered { target, .. } if *target == field)
    }));
    assert_eq!(
        ui_surface_window_input(runtime.world(), surface())
            .unwrap()
            .cursor,
        UiCursorHint::Text
    );
    runtime.finish().unwrap();
}

#[test]
fn option_arrows_wrap_using_live_options_and_the_presented_geometry() {
    let mut app = default_app();
    let world = app.world_mut().unwrap();
    let root = world.spawn(UiRoot::default()).id();
    let picker = world
        .spawn((
            ChildOf(root),
            UiOptionPicker {
                wrap: true,
                ..UiOptionPicker::new(["A", "B", "C"], 0)
            },
        ))
        .id();
    set_position(world, picker, [20.0, 20.0, 80.0, 28.0]);
    let mut runtime = started(app);
    let accepted = frame(&runtime);
    let pick_key = key(root, picker);
    assert_eq!(
        accepted
            .hit_test(UiPoint::new(27.0, 30.0))
            .map(|hit| hit.key()),
        Some(&pick_key),
        "picker frame diagnostics: {:?}, layouts: {:?}",
        accepted.diagnostics(),
        accepted.layouts(),
    );
    let selected = |runtime: &RuntimeInstance| {
        runtime
            .world()
            .get::<UiOptionPicker>(picker)
            .unwrap()
            .selected
    };
    advance(&mut runtime, click([27.0, 55.0]));
    assert_eq!(selected(&runtime), 2, "focused {:?}", focused(&runtime));
    in_world(&mut runtime, |world| {
        world
            .get_mut::<UiOptionPicker>(picker)
            .unwrap()
            .options
            .truncate(2);
        set_position(world, picker, [100.0, 20.0, 80.0, 28.0]);
    });
    advance(&mut runtime, click([96.0, 55.0]));
    assert_eq!(selected(&runtime), 0);
    advance(&mut runtime, click([65.0, 55.0]));
    assert_eq!(selected(&runtime), 0);
    advance(&mut runtime, press_key(KeyCode::ArrowLeft));
    assert_eq!(selected(&runtime), 1);
    in_world(&mut runtime, |world| {
        world
            .get_mut::<UiOptionPicker>(picker)
            .unwrap()
            .options
            .clear();
    });
    advance(&mut runtime, press_key(KeyCode::ArrowRight));
    assert_eq!(focused(&runtime), None);
    runtime.finish().unwrap();
}

#[test]
fn directional_focus_visits_the_adjacent_row_before_keeping_the_column() {
    let mut app = default_app();
    let world = app.world_mut().unwrap();
    let root = world.spawn(UiRoot::new(UiLayer::Modal)).id();
    let [first, middle, last_left, last_right] = [
        [10.0, 8.0, 56.0, 20.0],
        [116.0, 34.0, 50.0, 18.0],
        [10.0, 58.0, 56.0, 24.0],
        [116.0, 60.0, 50.0, 20.0],
    ]
    .map(|bounds| {
        let entity = world
            .spawn((ChildOf(root), UiToggle::new("Row", false)))
            .id();
        set_position(world, entity, bounds);
        entity
    });
    let mut runtime = started(app);
    advance(&mut runtime, press_key(KeyCode::Tab));
    assert_eq!(focused(&runtime), Some(first));
    advance(&mut runtime, press_key(KeyCode::ArrowDown));
    assert_eq!(focused(&runtime), Some(middle));
    for (direction, expected) in [
        (GamepadButton::DPadDown, last_right),
        (GamepadButton::DPadLeft, last_left),
        (GamepadButton::DPadUp, middle),
    ] {
        advance(&mut runtime, press_pad(direction));
        assert_eq!(focused(&runtime), Some(expected));
    }
    runtime.finish().unwrap();
}

#[test]
fn stick_drift_and_held_deflections_do_not_navigate_new_pages() {
    use GamepadAxis::{LeftStickX as X, LeftStickY as Y};

    let mut runtime = started(default_app());
    advance(&mut runtime, [stick(X, 0.89), stick(Y, -0.72)]);
    let (modal, first) = in_world(&mut runtime, |world| {
        let modal = world.spawn(UiRoot::new(UiLayer::Modal)).id();
        (modal, button(world, modal, 12.0))
    });
    runtime.drive(Duration::ZERO).unwrap();
    let menu = frame(&runtime);
    submit(&mut runtime, &menu, 2);

    for edges in [
        [stick(X, 0.92), stick(Y, -0.84)],
        [stick(X, 0.0), stick(Y, -0.78)],
        [stick(Y, 0.0), stick(X, 0.62)],
    ] {
        advance(&mut runtime, edges);
        assert_eq!(focused(&runtime), None);
    }
    advance(&mut runtime, [stick(X, 0.0)]);
    advance(&mut runtime, [stick(X, 0.84)]);
    assert_eq!(focused(&runtime), Some(first));

    let next = in_world(&mut runtime, |world| {
        assert!(world.despawn(modal));
        let modal = world.spawn(UiRoot::new(UiLayer::Modal)).id();
        button(world, modal, 12.0)
    });
    runtime.drive(Duration::ZERO).unwrap();
    let page = frame(&runtime);
    submit(&mut runtime, &page, 3);
    advance(&mut runtime, [stick(X, 0.87)]);
    runtime.drive(Duration::from_millis(500)).unwrap();
    assert_eq!(focused(&runtime), None);
    advance(&mut runtime, [stick(X, 0.2), stick(Y, -0.9)]);
    assert_eq!(focused(&runtime), None);
    advance(&mut runtime, [stick(Y, 0.0)]);
    advance(&mut runtime, [stick(X, 0.87)]);
    assert_eq!(focused(&runtime), Some(next));
    runtime.finish().unwrap();
}

#[test]
fn stick_uses_wall_time_hysteresis_and_adjustment_does_not_move_focus() {
    let mut app = default_app();
    let world = app.world_mut().unwrap();
    let root = world.spawn(UiRoot::new(UiLayer::Modal)).id();
    let slider = world
        .spawn((
            ChildOf(root),
            UiSlider {
                step: Some(1.0),
                ..UiSlider::new(0.0, 0.0, 10.0)
            },
        ))
        .id();
    set_position(world, slider, [15.0, 10.0, 100.0, 24.0]);
    let picker = world
        .spawn((ChildOf(root), UiOptionPicker::new(["A", "B"], 0)))
        .id();
    set_position(world, picker, [15.0, 44.0, 100.0, 28.0]);
    let mut runtime = started(app);
    let value = |runtime: &RuntimeInstance| runtime.world().get::<UiSlider>(slider).unwrap().value;
    advance(&mut runtime, press_pad(GamepadButton::DPadDown));
    assert_eq!(focused(&runtime), Some(slider));
    advance(&mut runtime, [stick(GamepadAxis::LeftStickX, 0.83)]);
    advance(
        &mut runtime,
        press_pad(GamepadButton::South)
            .into_iter()
            .chain(press_pad(GamepadButton::DPadRight)),
    );
    assert_eq!(value(&runtime), 1.0);
    runtime.drive(Duration::from_millis(350)).unwrap();
    assert_eq!(value(&runtime), 1.0);
    advance(&mut runtime, [stick(GamepadAxis::LeftStickX, 0.0)]);
    advance(
        &mut runtime,
        [
            stick(GamepadAxis::LeftStickX, 0.38),
            stick(GamepadAxis::LeftStickX, 0.83),
        ],
    );
    assert_eq!(value(&runtime), 2.0);
    advance(&mut runtime, [stick(GamepadAxis::LeftStickX, 0.42)]);
    for (ms, expected) in [(349, 2.0), (1, 3.0), (109, 3.0), (1, 4.0)] {
        runtime.drive(Duration::from_millis(ms)).unwrap();
        assert_eq!(value(&runtime), expected);
        assert_eq!(focused(&runtime), Some(slider));
    }
    advance(&mut runtime, [stick(GamepadAxis::LeftStickX, 0.12)]);
    runtime.drive(Duration::from_millis(200)).unwrap();
    assert_eq!(value(&runtime), 4.0);
    advance(&mut runtime, press_pad(GamepadButton::East));
    advance(&mut runtime, [stick(GamepadAxis::LeftStickY, -0.8)]);
    assert_eq!(focused(&runtime), Some(picker));
    assert_eq!(value(&runtime), 4.0);
    advance(
        &mut runtime,
        press_pad(GamepadButton::South)
            .into_iter()
            .chain(press_pad(GamepadButton::DPadRight)),
    );
    assert_eq!(
        runtime
            .world()
            .get::<UiOptionPicker>(picker)
            .unwrap()
            .selected,
        1
    );
    runtime.finish().unwrap();
}

fn scroll_setup() -> (App, Entity, Entity, Entity, Entity) {
    let mut app = default_app();
    let world = app.world_mut().unwrap();
    let root = world.spawn(UiRoot::new(UiLayer::Modal)).id();
    let scroll = world.spawn((ChildOf(root), UiScrollView::default())).id();
    set_position(world, scroll, [10.0, 10.0, 110.0, 58.0]);
    let first = world
        .spawn((ChildOf(scroll), UiToggle::new("First", false)))
        .id();
    let second = world
        .spawn((ChildOf(scroll), UiToggle::new("Second", false)))
        .id();
    set_position(world, first, [4.0, 4.0, 90.0, 26.0]);
    set_position(world, second, [4.0, 99.0, 90.0, 26.0]);
    (app, root, scroll, first, second)
}

#[test]
fn wheel_and_thumb_drag_update_the_ecs_offset_using_presented_geometry() {
    let (app, root, scroll, _, _) = scroll_setup();
    let mut runtime = started(app);
    let offset =
        |runtime: &RuntimeInstance| runtime.world().get::<UiScrollView>(scroll).unwrap().offset;
    advance(
        &mut runtime,
        [
            wheel([0.0, -1.0], MouseWheelUnit::Lines),
            wheel([0.0, 12.0], MouseWheelUnit::Pixels),
        ],
    );
    assert_eq!(offset(&runtime), Vec2::new(0.0, 24.0));
    let accepted = frame(&runtime);
    submit(&mut runtime, &accepted, 2);
    let scroll_key = key(root, scroll);
    let fact = accepted
        .layouts()
        .iter()
        .find(|fact| fact.key() == Some(&scroll_key))
        .unwrap()
        .scroll()
        .unwrap();
    let maximum = fact.max_offset()[1];
    let thumb = fact.vertical().unwrap().thumb();
    let x = thumb.origin().x() + thumb.size().width() * 0.5;
    let y = thumb.origin().y() + thumb.size().height() * 0.5;
    advance(&mut runtime, [mouse(Phase::Pressed, [x, y + 25.0])]);
    advance(&mut runtime, [pointer_move([180.0, 95.0])]);
    assert_eq!(offset(&runtime), Vec2::new(0.0, maximum));
    let moved = frame(&runtime);
    submit(&mut runtime, &moved, 3);
    advance(
        &mut runtime,
        [
            mouse(Phase::Released, [180.0, 120.0]),
            pointer_move([x, 10.0]),
        ],
    );
    assert_eq!(offset(&runtime), Vec2::new(0.0, maximum));
    runtime.finish().unwrap();
}

#[test]
fn a_clipped_focus_target_stays_unconfirmable_until_the_revealed_frame_is_accepted() {
    let (app, root, scroll, first, second) = scroll_setup();
    let mut runtime = started(app);
    let accepted = frame(&runtime);
    let second_key = key(root, second);
    assert!(
        !accepted
            .focus_order()
            .iter()
            .find(|fact| fact.key() == &second_key)
            .unwrap()
            .is_visible()
    );
    assert!(
        !accepted
            .hit_regions()
            .iter()
            .any(|hit| hit.key() == &second_key)
    );
    advance(&mut runtime, press_key(KeyCode::Tab));
    assert_eq!(focused(&runtime), Some(first));
    advance(
        &mut runtime,
        press_pad(GamepadButton::DPadDown)
            .into_iter()
            .chain(press_pad(GamepadButton::South)),
    );
    assert!(
        runtime
            .world()
            .get::<UiScrollView>(scroll)
            .unwrap()
            .offset
            .y
            > 0.0
    );
    assert_eq!(focused(&runtime), Some(first));
    let revealed = frame(&runtime);
    assert!(
        revealed
            .focus_order()
            .iter()
            .find(|fact| fact.key() == &second_key)
            .unwrap()
            .is_visible()
    );
    submit(&mut runtime, &accepted, 2);
    advance(&mut runtime, press_pad(GamepadButton::South));
    assert_eq!(focused(&runtime), Some(first));
    for target in [first, second] {
        assert!(!runtime.world().get::<UiToggle>(target).unwrap().checked);
    }
    submit(&mut runtime, &revealed, 3);
    assert_eq!(focused(&runtime), Some(second));
    advance(&mut runtime, press_pad(GamepadButton::South));
    assert!(runtime.world().get::<UiToggle>(second).unwrap().checked);
    runtime.finish().unwrap();
}

#[test]
fn pending_reveal_blocks_submission_from_the_previous_text_focus() {
    let (mut app, _, _, first, second) = scroll_setup();
    let world = app.world_mut().unwrap();
    world
        .entity_mut(first)
        .remove::<UiToggle>()
        .insert(UiTextInput::default());
    let mut runtime = started(app);
    let mut events = runtime
        .world()
        .resource::<Messages<UiWidgetEvent>>()
        .get_cursor();
    advance(&mut runtime, press_key(KeyCode::Tab));
    assert_eq!(focused(&runtime), Some(first));
    advance(
        &mut runtime,
        press_key(KeyCode::ArrowDown)
            .into_iter()
            .chain(press_key(KeyCode::Enter)),
    );
    assert_eq!(focused(&runtime), Some(first));
    assert!(
        !events
            .read(runtime.world().resource())
            .any(|event| matches!(event, UiWidgetEvent::TextSubmitted { .. }))
    );
    let revealed = frame(&runtime);
    submit(&mut runtime, &revealed, 2);
    assert_eq!(focused(&runtime), Some(second));
    runtime.finish().unwrap();
}

#[test]
fn focused_text_owns_key_presses_and_their_releases_after_tab() {
    let mut app = default_app();
    observe_consumption(&mut app);
    let world = app.world_mut().unwrap();
    let root = world.spawn(UiRoot::default()).id();
    let field = world.spawn((ChildOf(root), UiTextInput::default())).id();
    set_position(world, field, [10.0, 10.0, 100.0, 30.0]);
    let next = world
        .spawn((ChildOf(root), UiToggle::new("Next", false)))
        .id();
    set_position(world, next, [10.0, 50.0, 100.0, 25.0]);
    let mut runtime = started(app);
    advance(&mut runtime, press_key(KeyCode::Tab));
    assert_eq!(focused(&runtime), Some(field));

    let physical_key = |phase| InputEdgeKind::Key {
        key: KeyCode::KeyW,
        phase,
    };
    advance(
        &mut runtime,
        [
            physical_key(Phase::Pressed),
            InputEdgeKind::Text("w".into()),
        ],
    );
    assert_eq!(
        runtime.world().resource::<ObservedConsumption>().0,
        [true, true]
    );
    assert_eq!(
        runtime.world().get::<UiTextInput>(field).unwrap().value,
        "w"
    );

    advance(&mut runtime, press_key(KeyCode::Tab));
    assert_eq!(focused(&runtime), Some(next));
    assert_eq!(
        runtime.world().resource::<ObservedConsumption>().0,
        [true, true]
    );
    advance(&mut runtime, [physical_key(Phase::Released)]);
    assert_eq!(runtime.world().resource::<ObservedConsumption>().0, [true]);
    advance(&mut runtime, press_key(KeyCode::KeyW));
    assert_eq!(
        runtime.world().resource::<ObservedConsumption>().0,
        [false, false]
    );
    runtime.finish().unwrap();
}

#[test]
fn capture_text_and_adjustment_precede_the_modal_back_binding() {
    let mut app = default_app();
    let world = app.world_mut().unwrap();
    let root = world
        .spawn((
            UiRoot::new(UiLayer::Modal),
            UiBackAction::new(
                UiActionId::new("resume").unwrap(),
                [
                    InputBinding::Key(KeyCode::Escape),
                    InputBinding::GamepadButton(GamepadButton::East.code()),
                ],
            ),
        ))
        .id();
    let field = world.spawn((ChildOf(root), UiTextInput::default())).id();
    set_position(world, field, [10.0, 10.0, 105.0, 28.0]);
    let slider = world.spawn((ChildOf(root), UiSlider::default())).id();
    set_position(world, slider, [10.0, 50.0, 105.0, 28.0]);
    let mut runtime = started(app);
    let mut actions = runtime
        .world()
        .resource::<Messages<UiActionEvent>>()
        .get_cursor();
    advance(&mut runtime, press_key(KeyCode::Tab));
    assert_eq!(focused(&runtime), Some(field));
    in_world(&mut runtime, |world| {
        world
            .resource_mut::<InputCapture>()
            .begin_button_capture(WINDOW, InputSeatId::PRIMARY);
    });
    advance(&mut runtime, press_key(KeyCode::Escape));
    assert_eq!(focused(&runtime), Some(field));
    assert_eq!(
        in_world(&mut runtime, |world| world
            .resource_mut::<InputCapture>()
            .take_result()),
        Some(InputCaptureResult::Cancelled)
    );
    assert_eq!(actions.read(runtime.world().resource()).count(), 0);
    advance(&mut runtime, press_key(KeyCode::Escape));
    assert_eq!(focused(&runtime), None);
    assert_eq!(actions.read(runtime.world().resource()).count(), 0);
    advance(&mut runtime, press_pad(GamepadButton::DPadDown));
    advance(&mut runtime, press_pad(GamepadButton::DPadDown));
    assert_eq!(focused(&runtime), Some(slider));
    advance(&mut runtime, press_pad(GamepadButton::South));
    advance(&mut runtime, press_pad(GamepadButton::East));
    assert_eq!(focused(&runtime), Some(slider));
    assert_eq!(actions.read(runtime.world().resource()).count(), 0);
    in_world(&mut runtime, |world| {
        world.get_mut::<UiBackAction>(root).unwrap().bindings =
            vec![InputBinding::GamepadButton(GamepadButton::Start.code())];
    });
    advance(&mut runtime, press_key(KeyCode::Escape));
    assert_eq!(actions.read(runtime.world().resource()).count(), 0);
    advance(&mut runtime, press_pad(GamepadButton::Start));
    let action = actions.read(runtime.world().resource()).next().unwrap();
    assert_eq!(
        (action.target(), action.action().as_str(), action.source()),
        (root, "resume", UiActivationSource::Gamepad)
    );

    in_world(&mut runtime, |world| {
        set_position(world, slider, [10.0, 50.0, f32::NAN, 28.0])
    });
    runtime.drive(Duration::ZERO).unwrap();
    let retained = frame(&runtime);
    assert_eq!(
        retained.root_outcomes()[0].status(),
        UiRootStatus::RetainedVisual
    );
    assert!(retained.blocks_unhandled_input());
    submit(&mut runtime, &retained, 2);
    advance(&mut runtime, press_pad(GamepadButton::Start));
    assert_eq!(actions.read(runtime.world().resource()).count(), 0);
    runtime.finish().unwrap();
}

#[test]
fn presenting_a_modal_cancels_preedit_without_overwriting_the_committed_value() {
    let mut app = default_app();
    let world = app.world_mut().unwrap();
    let base = world.spawn(UiRoot::default()).id();
    let field = world
        .spawn((
            ChildOf(base),
            UiTextInput {
                value: "Kite".into(),
                ..UiTextInput::default()
            },
        ))
        .id();
    set_position(world, field, [10.0, 12.0, 110.0, 32.0]);
    let mut runtime = started(app);
    let mut events = runtime
        .world()
        .resource::<Messages<UiWidgetEvent>>()
        .get_cursor();
    advance(&mut runtime, press_key(KeyCode::Tab));
    advance(
        &mut runtime,
        [InputEdgeKind::Ime(ImeEventKind::Preedit {
            text: "temp".into(),
            cursor: None,
        })],
    );
    let modal = in_world(&mut runtime, |world| {
        world.spawn(UiRoot::new(UiLayer::Modal)).id()
    });
    runtime.drive(Duration::ZERO).unwrap();
    let covered = frame(&runtime);
    submit(&mut runtime, &covered, 2);
    assert_eq!(focused(&runtime), None);
    assert!(
        !ui_surface_window_input(runtime.world(), surface())
            .unwrap()
            .ime_enabled
    );
    in_world(&mut runtime, |world| {
        assert!(world.despawn(modal));
    });
    runtime.drive(Duration::ZERO).unwrap();
    let restored = frame(&runtime);
    submit(&mut runtime, &restored, 3);
    advance(
        &mut runtime,
        press_key(KeyCode::Tab)
            .into_iter()
            .chain(press_key(KeyCode::Enter)),
    );
    assert!(events.read(runtime.world().resource()).any(|event| {
        matches!(event, UiWidgetEvent::TextSubmitted { target, value, .. } if *target == field && value == "Kite")
    }));
    assert_eq!(
        runtime.world().get::<UiTextInput>(field).unwrap().value,
        "Kite"
    );
    runtime.finish().unwrap();
}
