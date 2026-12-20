use nara_input::InputLimits;
use nara_input::prelude::*;

fn defaults() -> ActionMapDefinition {
    let mut builder = ActionMapBuilder::new(InputLimits::default());
    for context in ["gameplay", "menu"] {
        let context = ActionContext::new(context).unwrap();
        builder.declare_context(context.clone(), true).unwrap();
        for (name, action, key) in [
            ("jump", "jump", KeyCode::Space),
            ("jump_alt", "jump", KeyCode::KeyJ),
            ("use", "use", KeyCode::KeyE),
        ] {
            builder
                .bind_with_id(
                    BindingId::new(format!("{context}.{name}")).unwrap(),
                    ActionBinding::key(ActionId::new(action).unwrap(), key)
                        .with_context(context.clone()),
                )
                .unwrap();
        }
    }
    builder.compile().unwrap()
}

fn model() -> InputSettingsModel {
    InputSettingsModel::new(InputSeatId::new(2), defaults())
}

#[test]
fn escape_and_cancel_leave_both_slots_unchanged() {
    let mut model = model();
    let rows = model.rows();
    assert_eq!(rows.len(), 4);
    let jump = &rows[0];
    assert_eq!(jump.slot(RebindSlot::Primary).unwrap().label, "Space");
    assert_eq!(jump.slot(RebindSlot::Alternate).unwrap().label, "J");
    for cancel in [
        InputCaptureResult::Cancelled,
        InputBinding::GamepadButton(GamepadButton::East.code()).into(),
        InputBinding::Key(KeyCode::Escape).into(),
    ] {
        model
            .begin_rebind(&jump.key, RebindSlot::Alternate)
            .unwrap();
        assert_eq!(model.feed_input(cancel), RebindResult::Cancelled);
        assert!(model.session().is_none());
    }
    model.begin_rebind(&jump.key, RebindSlot::Primary).unwrap();
    assert!(matches!(
        model.feed_input(InputBinding::Key(KeyCode::KeyE)),
        RebindResult::Conflict(_)
    ));
    assert_eq!(
        model.resolve_conflict(ConflictResolution::Cancel),
        RebindResult::Cancelled
    );
    assert_eq!(model.rows(), rows);
}

#[test]
fn conflict_decisions_are_atomic_and_context_local() {
    for resolution in [ConflictResolution::Swap, ConflictResolution::Replace] {
        let mut model = model();
        let rows = model.rows();
        model
            .begin_rebind(&rows[0].key, RebindSlot::Alternate)
            .unwrap();
        let input = InputBinding::Key(KeyCode::KeyE);
        assert_eq!(
            model.feed_input(input),
            RebindResult::Conflict(ConflictInfo {
                input,
                conflicts: vec![(rows[1].key.clone(), RebindSlot::Primary)],
            })
        );
        assert_eq!(model.rows(), rows);
        assert_eq!(model.resolve_conflict(resolution), RebindResult::Applied);
        let updated = model.rows();
        assert_eq!(updated[0].slots[1].input, Some(input));
        assert_eq!(
            updated[1].slots[0].input,
            (resolution == ConflictResolution::Swap).then_some(InputBinding::Key(KeyCode::KeyJ))
        );
        assert_eq!(updated[2..], rows[2..]);
        model.reset_action(&rows[0].key).unwrap();
        assert_eq!(model.rows()[0], rows[0]);
        assert!(model.rows()[1].overridden());
        model.reset_all().unwrap();
        assert_eq!(model.rows(), rows);
    }
}

#[test]
fn direct_policies_and_wrong_seat() {
    let mut model = model();
    let rows = model.rows();
    let mut other = rows[0].key.clone();
    other.seat = InputSeatId::new(1);
    assert!(model.begin_rebind(&other, RebindSlot::Primary).is_err());
    for policy in [
        RebindConflictPolicy::Reject,
        RebindConflictPolicy::Swap,
        RebindConflictPolicy::Replace,
    ] {
        model.conflict_policy = policy;
        model
            .begin_rebind(&rows[0].key, RebindSlot::Primary)
            .unwrap();
        let result = model.feed_input(InputBinding::Key(KeyCode::KeyE));
        if policy == RebindConflictPolicy::Reject {
            assert_eq!(result, RebindResult::Rejected);
            assert_eq!(model.rows(), rows);
        } else {
            assert_eq!(result, RebindResult::Applied);
            assert_eq!(
                model.rows()[1].slots[0].input.is_some(),
                policy == RebindConflictPolicy::Swap
            );
        }
        model.reset_all().unwrap();
    }
}

#[test]
fn bindings_and_seat_calibration_round_trip_and_reset() {
    let mut model = model();
    let original = model.overrides().unwrap();
    model
        .begin_rebind(&model.rows()[0].key, RebindSlot::Alternate)
        .unwrap();
    assert_eq!(
        model.feed_input(InputBinding::GamepadButton(0)),
        RebindResult::Applied
    );
    model.set_mouse_sensitivity(1.5).unwrap();
    model.set_stick_deadzone(0.25).unwrap();
    assert!(model.set_mouse_sensitivity(f32::NAN).is_err());
    assert!(model.set_stick_deadzone(1.0).is_err());
    let saved = model.overrides().unwrap();
    #[cfg(feature = "serde")]
    let saved = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
    let mut restored = InputSettingsModel::from_overrides(&defaults(), saved).unwrap();
    assert_eq!(restored.rows(), model.rows());
    assert_eq!(restored.calibration().pointer.sensitivity.x, 1.5);
    assert_eq!(restored.calibration().right_stick.inner_deadzone, 0.25);
    restored.reset_all().unwrap();
    assert_eq!(restored.overrides().unwrap(), original);
}

#[test]
fn editing_a_live_seat_preserves_other_seats_and_inherited_calibration() {
    let mut maps = ActionMaps::default();
    let mut profiles = DeviceCalibrations::default();
    let seat = InputSeatId::new(2);
    let mut inherited = DeviceCalibrationProfile::default();
    inherited.left_stick.inner_deadzone = 0.15;
    profiles
        .set(DeviceCalibrationKey::DefaultGamepad, inherited)
        .unwrap();
    let mut model = model();
    assert!(!model.apply(&mut maps, &mut profiles).unwrap());
    maps.insert(seat, ActionMap::default()).unwrap();
    assert!(model.apply(&mut maps, &mut profiles).unwrap());
    let mut edit = InputSettingsModel::from_seat(seat, &maps, &profiles).unwrap();
    let bindings = maps.get(seat).unwrap().bindings_handle();
    edit.set_mouse_sensitivity(2.0).unwrap();
    edit.apply(&mut maps, &mut profiles).unwrap();
    assert!(
        maps.get(seat)
            .unwrap()
            .bindings_handle()
            .shares_owner_with(&bindings)
    );
    assert_eq!(
        profiles
            .resolve_for_seat(seat, InputDeviceKind::Gamepad(1))
            .unwrap()
            .left_stick
            .inner_deadzone,
        0.15
    );
    assert!(
        profiles
            .get(DeviceCalibrationKey::Seat(InputSeatId::PRIMARY))
            .is_none()
    );
    edit.reset_all().unwrap();
    edit.apply(&mut maps, &mut profiles).unwrap();
    assert!(profiles.get(DeviceCalibrationKey::Seat(seat)).is_none());
    assert_eq!(edit.calibration(), inherited);
}

#[test]
fn stale_live_edits_cannot_mutate_bindings_or_calibration() {
    let seat = InputSeatId::new(2);
    for change in 0..3 {
        let mut maps = ActionMaps::default();
        let mut profiles = DeviceCalibrations::default();
        maps.insert(seat, ActionMap::default()).unwrap();
        model().apply(&mut maps, &mut profiles).unwrap();
        let mut edit = InputSettingsModel::from_seat(seat, &maps, &profiles).unwrap();
        let key = edit.rows()[0].key.clone();
        edit.begin_rebind(&key, RebindSlot::Primary).unwrap();
        assert_eq!(
            edit.feed_input(InputBinding::Key(KeyCode::KeyQ)),
            RebindResult::Applied
        );
        edit.apply(&mut maps, &mut profiles).unwrap();
        edit.apply(&mut maps, &mut profiles).unwrap();
        let original = maps.get(seat).unwrap().bindings_handle();
        edit.reset_all().unwrap();
        edit.set_mouse_sensitivity(3.0).unwrap();
        edit.begin_rebind(&key, RebindSlot::Primary).unwrap();
        match change {
            0 => maps
                .get_mut(seat)
                .unwrap()
                .replace_bindings(original.clone()),
            1 => {
                maps.remove(seat);
            }
            _ => {
                let removed = maps.remove(seat).unwrap();
                maps.insert(seat, removed).unwrap();
            }
        }
        assert_eq!(
            edit.apply(&mut maps, &mut profiles),
            Err(InputSettingsError::StaleSeat(seat))
        );
        assert!(edit.session().is_none());
        assert_eq!(profiles, DeviceCalibrations::default());
        if let Some(map) = maps.get(seat) {
            assert!(original.shares_owner_with(&map.bindings_handle()));
        }
    }
}

#[test]
fn duplicates_require_different_actions_even_after_confirmation() {
    for ask in [false, true] {
        let mut edit = model();
        if !ask {
            edit.conflict_policy = RebindConflictPolicy::AllowDuplicate;
        }
        let key = edit.rows()[0].key.clone();
        for (input, expected) in [
            (KeyCode::KeyJ, RebindResult::Rejected),
            (KeyCode::KeyE, RebindResult::Applied),
        ] {
            edit.begin_rebind(&key, RebindSlot::Primary).unwrap();
            let mut result = edit.feed_input(InputBinding::Key(input));
            if ask {
                assert!(matches!(result, RebindResult::Conflict(_)));
                result = edit.resolve_conflict(ConflictResolution::AllowDuplicate);
            }
            assert_eq!(result, expected);
        }
        assert_eq!(edit.rows()[0].slots[0].input, edit.rows()[1].slots[0].input);
    }
}

#[test]
fn secondary_axis_and_chord_modifier_conflicts_are_never_silently_replaced() {
    let mut builder = ActionMapBuilder::new(InputLimits::default());
    builder
        .declare_context(ActionContext::gameplay(), true)
        .unwrap();
    let id = |name| ActionId::new(name).unwrap();
    let modifier = InputBinding::Key(KeyCode::ShiftLeft);
    builder
        .bind(ActionBinding::key(id("chord"), KeyCode::KeyA).with_chord(&[modifier]))
        .unwrap();
    builder
        .bind(ActionBinding::key(id("jump"), KeyCode::Space))
        .unwrap();
    builder
        .bind_axis_2d(
            id("look"),
            Axis2dBinding::MouseMotion {
                x: MouseAxis::X,
                y: MouseAxis::Y,
                dead_zone: RadialDeadZone::NONE,
            },
        )
        .unwrap();
    builder
        .bind(ActionBinding::mouse_wheel_axis(id("wheel"), MouseAxis::Y))
        .unwrap();
    let mut edit = InputSettingsModel::new(InputSeatId::PRIMARY, builder.compile().unwrap());
    let rows = edit.rows();
    for (row, conflict, input) in [
        (1, 0, modifier),
        (3, 2, InputBinding::MouseMotionAxis(MouseAxis::Y)),
    ] {
        for decision in [ConflictResolution::Swap, ConflictResolution::Replace] {
            edit.begin_rebind(&rows[row].key, RebindSlot::Primary)
                .unwrap();
            assert_eq!(
                edit.feed_input(input),
                RebindResult::Conflict(ConflictInfo {
                    input,
                    conflicts: vec![(rows[conflict].key.clone(), RebindSlot::Primary)]
                })
            );
            assert_eq!(edit.resolve_conflict(decision), RebindResult::Rejected);
            assert_eq!(edit.rows(), rows);
        }
    }
}

#[cfg(feature = "serde")]
#[test]
fn misspelled_settings_are_rejected() {
    let mut json = serde_json::to_value(model().overrides().unwrap()).unwrap();
    json["calibraton"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<InputSettingsOverrides>(json).is_err());
}

#[test]
fn default_resets_do_not_interrupt_a_held_button() {
    use nara_app::App;
    use std::time::Duration;

    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    let map = ActionMap::from_bindings([ActionBinding::key(
        ActionId::new("jump").unwrap(),
        KeyCode::Space,
    )])
    .unwrap();
    app.insert_resource(ActionMaps::new(map)).unwrap();
    app.world_mut()
        .unwrap()
        .write_message(InputEdge::primary(InputEdgeKind::Key {
            key: KeyCode::Space,
            phase: ButtonTransitionPhase::Pressed,
        }));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<ActionState>().pressed("jump"));
    let mut profiles = DeviceCalibrations::default();
    let mut edit =
        InputSettingsModel::from_seat(InputSeatId::PRIMARY, app.world().resource(), &profiles)
            .unwrap();
    for all in [false, true] {
        if all {
            edit.reset_all().unwrap();
        } else {
            edit.reset_action(&edit.rows()[0].key).unwrap();
        }
        edit.apply(
            &mut app.world_mut().unwrap().resource_mut::<ActionMaps>(),
            &mut profiles,
        )
        .unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        let actions = app.world().resource::<ActionState>();
        assert!(actions.pressed("jump"));
        assert!(!actions.just_released("jump"));
    }
}
