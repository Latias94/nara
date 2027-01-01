use nara_core::{ByteLimit, ItemLimit};
use nara_input::{
    ActionBinding, ActionContext, ActionId, ActionMap, ActionMapBuilder, ActionMapDefinition,
    ActionMapError, ActionMapLimitKind, BindingId, BindingOverride, InputBinding, InputLimits,
    KeyCode, RebindOverrides, RebindPolicy,
};

fn defaults(entries: &[(&str, KeyCode)]) -> ActionMapDefinition {
    let mut builder = ActionMapBuilder::new(InputLimits::default());
    builder
        .declare_context(ActionContext::gameplay(), true)
        .unwrap();
    for &(name, key) in entries {
        builder
            .bind_with_id(
                BindingId::new(name).unwrap(),
                ActionBinding::key(ActionId::new(name).unwrap(), key),
            )
            .unwrap();
    }
    builder.compile().unwrap()
}

#[test]
fn persisted_replace_follows_named_bindings_across_default_map_changes() {
    let original = defaults(&[("jump", KeyCode::Space), ("open", KeyCode::KeyE)]);
    let mut map = ActionMap::new(
        original.into_bindings(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap();
    let jump = BindingId::new("jump").unwrap();
    let open = BindingId::new("open").unwrap();
    let expected = map.binding_at(0).unwrap().clone();
    map.rebind(
        0,
        &expected,
        InputBinding::Key(KeyCode::KeyE),
        RebindPolicy::Replace,
    )
    .unwrap();
    let overrides = map.definition().rebind_overrides().unwrap();
    assert_eq!(
        overrides.get(&jump),
        Some(BindingOverride::Input(InputBinding::Key(KeyCode::KeyE)))
    );
    assert_eq!(overrides.get(&open), Some(BindingOverride::Unbound));
    #[cfg(feature = "serde")]
    let overrides: RebindOverrides = ron::from_str(&ron::to_string(&overrides).unwrap()).unwrap();

    let evolved = defaults(&[
        ("open", KeyCode::KeyF),
        ("pause", KeyCode::Escape),
        ("jump", KeyCode::KeyJ),
    ]);
    let loaded = evolved
        .compile_overrides(&overrides, InputLimits::default())
        .unwrap();
    assert_eq!(loaded.binding_slot(&open), Some(0));
    assert_eq!(loaded.binding_slot(&jump), Some(2));
    assert!(!loaded.is_binding_active(0));
    assert_eq!(
        loaded.bindings()[1].input,
        InputBinding::Key(KeyCode::Escape)
    );
    assert_eq!(loaded.bindings()[2].input, InputBinding::Key(KeyCode::KeyE));
    assert_eq!(loaded.rebind_overrides().unwrap(), overrides);
}

#[test]
fn override_admission_is_atomic_and_retains_the_loaders_fanout_policy() {
    let defaults = defaults(&[("jump", KeyCode::Space), ("open", KeyCode::KeyE)]);
    let jump = BindingId::new("jump").unwrap();
    let open = BindingId::new("open").unwrap();
    let limits = InputLimits::default().with_bindings_per_input(ItemLimit::ONE);
    let mut overrides = RebindOverrides::default();
    overrides
        .insert(
            jump.clone(),
            BindingOverride::Input(InputBinding::Key(KeyCode::KeyE)),
        )
        .unwrap();
    let fanout = ActionMapError::LimitExceeded {
        kind: ActionMapLimitKind::BindingsPerInput,
        required: 2,
        limit: 1,
    };
    assert_eq!(
        defaults.compile_overrides(&overrides, limits).unwrap_err(),
        fanout
    );
    let recovery = defaults.recover_overrides(Ok(&overrides), limits).unwrap();
    assert_eq!(recovery.rejected, Some(fanout.clone()));
    assert_eq!(recovery.definition.bindings(), defaults.bindings());

    overrides
        .insert(
            open,
            BindingOverride::Input(InputBinding::Key(KeyCode::Space)),
        )
        .unwrap();
    let loaded = defaults.compile_overrides(&overrides, limits).unwrap();
    assert_eq!(loaded.bindings()[0].input, InputBinding::Key(KeyCode::KeyE));
    assert_eq!(
        loaded.bindings()[1].input,
        InputBinding::Key(KeyCode::Space)
    );
    assert_eq!(
        loaded
            .rebind(
                0,
                &loaded.bindings()[0],
                loaded.bindings()[1].input,
                RebindPolicy::AllowDuplicate
            )
            .unwrap_err(),
        fanout
    );
}

#[cfg(feature = "serde")]
#[test]
fn corrupt_saved_overrides_recover_defaults_under_the_same_limits() {
    let defaults = defaults(&[("jump", KeyCode::Space), ("open", KeyCode::KeyE)]);
    let limits = InputLimits::default().with_bindings_per_input(ItemLimit::ONE);
    for corrupt in [
        r#"{"jump":{"Input":{"Key":"MissingKey"}}}"#,
        r#"{"jump":"Unbound","jump":"Unbound"}"#,
        r#"{"jump":"Unbound","removed":"Unbound"}"#,
        r#"{"jump":"Unbound","open":{"Input":{"GamepadAxis":0}}}"#,
    ] {
        let overrides = serde_json::from_str::<RebindOverrides>(corrupt)
            .map_err(|error| ActionMapError::InvalidOverrides(error.to_string()));
        let loaded = defaults
            .recover_overrides(overrides.as_ref().map_err(Clone::clone), limits)
            .unwrap();
        assert!(loaded.rejected.is_some(), "accepted {corrupt}");
        assert_eq!(loaded.definition.bindings(), defaults.bindings());
        assert!(loaded.definition.is_binding_active(0));
        assert!(loaded.definition.is_binding_active(1));
        assert_eq!(loaded.definition.limits(), limits);
    }
}

#[cfg(feature = "serde")]
#[test]
fn definition_round_trip_retains_limits_and_an_explicit_loader_can_tighten_them() {
    let base = defaults(&[("jump", KeyCode::Space), ("open", KeyCode::KeyE)]);
    let strict = InputLimits::default().with_bindings_per_input(ItemLimit::ONE);
    let strict_definition = base
        .compile_overrides(&RebindOverrides::default(), strict)
        .unwrap();
    let encoded = ron::to_string(&strict_definition).unwrap();
    let decoded: ActionMapDefinition = ron::from_str(&encoded).unwrap();
    assert_eq!(decoded.limits(), strict);
    assert_eq!(
        decoded.binding_id(0),
        Some(&BindingId::new("jump").unwrap())
    );
    let edit = |definition: &ActionMapDefinition| {
        definition.rebind(
            0,
            &definition.bindings()[0],
            InputBinding::Key(KeyCode::KeyE),
            RebindPolicy::AllowDuplicate,
        )
    };
    let shared = edit(&base).unwrap();
    let encoded = serde_json::to_string(&shared).unwrap();
    let mut reader = serde_json::Deserializer::from_str(&encoded);
    let error = ActionMapDefinition::deserialize_with_limits(&mut reader, strict).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("BindingsPerInput requires 2, limit 1")
    );
    assert!(matches!(
        edit(&decoded),
        Err(ActionMapError::LimitExceeded {
            kind: ActionMapLimitKind::BindingsPerInput,
            ..
        })
    ));
}

#[test]
fn loaded_override_that_matches_current_defaults_survives_future_default_changes() {
    let id = BindingId::new("jump").unwrap();
    let mut overrides = RebindOverrides::default();
    overrides
        .insert(
            id.clone(),
            BindingOverride::Input(InputBinding::Key(KeyCode::Space)),
        )
        .unwrap();
    let current = defaults(&[("jump", KeyCode::Space)])
        .compile_overrides(&overrides, InputLimits::default())
        .unwrap();
    assert_eq!(current.rebind_overrides().unwrap(), overrides);
    let current = current
        .rebind(
            0,
            &current.bindings()[0],
            InputBinding::Key(KeyCode::Space),
            nara_input::RebindPolicy::Replace,
        )
        .unwrap();
    assert_eq!(current.rebind_overrides().unwrap(), overrides);
    let next = defaults(&[("jump", KeyCode::KeyJ)])
        .compile_overrides(&current.rebind_overrides().unwrap(), InputLimits::default())
        .unwrap();
    assert_eq!(next.bindings()[0].input, InputBinding::Key(KeyCode::Space));
    overrides.remove(&id);
    let reset = next
        .compile_overrides(&overrides, InputLimits::default())
        .unwrap();
    assert_eq!(reset.bindings()[0].input, InputBinding::Key(KeyCode::KeyJ));
}

#[cfg(feature = "serde")]
#[test]
fn definition_decode_rejects_out_of_budget_vectors_and_invalid_default_inputs() {
    let definition = defaults(&[("jump", KeyCode::Space), ("open", KeyCode::KeyE)]);
    let value = serde_json::to_value(&definition).unwrap();
    let text = value.to_string();
    let mut deserializer = serde_json::Deserializer::from_str(&text);
    let result = ActionMapDefinition::deserialize_with_limits(
        &mut deserializer,
        InputLimits::default().with_bindings(ItemLimit::ONE),
    );
    assert!(result.unwrap_err().to_string().contains("sequence exceeds"));
    let mut invalid = value;
    invalid["slots"][0]["default_input"] =
        serde_json::to_value(InputBinding::MouseWheelAxis(nara_input::MouseAxis::Y)).unwrap();
    assert!(
        serde_json::from_value::<ActionMapDefinition>(invalid)
            .unwrap_err()
            .to_string()
            .contains("transform")
    );
}

#[test]
fn recovery_groups_swaps_rejects_corruption_and_keeps_independent_calibration() {
    use nara_input::{
        CalibrationScope, DeviceCalibrationProfile, InputSettingsModel, InputSettingsOverrides,
        OverrideRejection,
    };
    let d = defaults(&[
        ("a", KeyCode::KeyA),
        ("b", KeyCode::KeyB),
        ("c", KeyCode::KeyC),
        ("d", KeyCode::KeyD),
    ]);
    let mut bindings = RebindOverrides::default();
    for (id, input) in [
        ("a", InputBinding::Key(KeyCode::KeyB)),
        ("b", InputBinding::Key(KeyCode::KeyA)),
        ("c", InputBinding::GamepadAxis(0)),
        ("d", InputBinding::GamepadButton(999)),
        ("unknown", InputBinding::Key(KeyCode::Space)),
    ] {
        bindings
            .insert(BindingId::new(id).unwrap(), BindingOverride::Input(input))
            .unwrap();
    }
    assert!(d.compile_overrides(&bindings, d.limits()).is_err());
    let mut profile = DeviceCalibrationProfile::default();
    profile.left_stick.curve = f32::NAN;
    profile.pointer.sensitivity = nara_core::Vec2::splat(2.);
    let recovery = InputSettingsModel::recover_overrides(
        &d,
        InputSettingsOverrides {
            seat: Default::default(),
            bindings,
            calibration: Some(profile),
            calibration_scope: CalibrationScope::Both,
        },
    )
    .unwrap();
    assert_eq!(
        recovery.accepted,
        ["a", "b"].map(|id| BindingId::new(id).unwrap())
    );
    assert!(recovery.calibration_rejected);
    assert_eq!(recovery.model.calibration().pointer.sensitivity.x, 2.);
    assert_eq!(recovery.rejected.len(), 3);
    for reason in [
        OverrideRejection::UnknownBinding,
        OverrideRejection::InvalidControl,
        OverrideRejection::IncompatibleTransform,
    ] {
        assert!(recovery.rejected.iter().any(|r| r.reason == reason));
    }
    assert_eq!(
        recovery.model.definition().bindings()[0].input,
        InputBinding::Key(KeyCode::KeyB)
    );
    assert_eq!(
        recovery.model.definition().bindings()[1].input,
        InputBinding::Key(KeyCode::KeyA)
    );
}
