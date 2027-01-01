use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nara_app::{App, CoreStage};
use nara_core::{ByteLimit, ItemLimit};
use nara_ecs::{Res, ResMut, Resource, schedule::IntoScheduleConfigs};
use nara_input::{
    ActionBinding, ActionContext, ActionContextDefinition, ActionEdge, ActionId, ActionIdError,
    ActionMap, ActionMapBindings, ActionMapBuilder, ActionMapDefinition, ActionMapError,
    ActionMapLimitKind, ActionMapLimits, ActionMaps, ActionPhase, ActionState, ActionTransform,
    ActionValue, ActionValueKind, AxisDeadZone, AxisDirection, ButtonTransitionPhase, GamepadAxis,
    GamepadButton, InputBinding, InputEdge, InputEdgeKind, InputPlugin, InputSeatId, InputSet,
    KeyCode, MAX_ACTION_BINDINGS, MAX_ACTION_CONTEXTS, MAX_ACTION_IDENTIFIER_BYTES,
    MAX_BINDINGS_PER_INPUT, MouseButton, RebindPolicy,
};

#[cfg(feature = "serde")]
#[test]
fn direct_ron_definition_uses_named_keys_and_the_action_compiler() {
    let ron = r#"(
        contexts: [(context: "gameplay", enabled: true)],
        bindings: [(action: "jump", input: Key(KeyW), context: "gameplay")],
    )"#;
    let definition: ActionMapDefinition = ron::from_str(ron).unwrap();
    assert_eq!(
        definition.bindings()[0].input,
        InputBinding::Key(KeyCode::KeyW)
    );
    let encoded = ron::to_string(&definition).unwrap();
    let roundtrip: ActionMapDefinition = ron::from_str(&encoded).unwrap();
    assert_eq!(definition.bindings(), roundtrip.bindings());
    assert!(ron::from_str::<ActionMapDefinition>(&ron.replace("KeyW", "Character('w')")).is_err());
    assert!(
        ron::from_str::<ActionMapDefinition>(
            &ron.replace("context: \"gameplay\")", "context: \"menu\")")
        )
        .is_err()
    );
}

fn sample_definition(limits: ActionMapLimits) -> Result<ActionMapDefinition, ActionMapError> {
    let mut builder = ActionMapBuilder::new(limits);
    builder.declare_context(ActionContext::gameplay(), true)?;
    let menu = ActionContext::new("menu").unwrap();
    builder.declare_context(menu.clone(), false)?;
    for binding in [
        ActionBinding::key(ActionId::new("confirm").unwrap(), KeyCode::Enter),
        ActionBinding::mouse(ActionId::new("fire").unwrap(), MouseButton::Left),
        ActionBinding::key(ActionId::new("choose").unwrap(), KeyCode::Enter).with_context(menu),
    ] {
        builder.bind(binding)?;
    }
    builder.compile()
}

#[test]
fn rebind_replace_keeps_each_slot_and_only_disables_conflicts_in_its_context() {
    let gameplay = ActionContext::gameplay();
    let menu = ActionContext::new("menu").unwrap();
    let movement = ActionId::new("move.y").unwrap();
    let bindings = [
        ActionBinding::key_axis(movement.clone(), KeyCode::KeyS, AxisDirection::Negative),
        ActionBinding::key_axis(movement.clone(), KeyCode::KeyW, AxisDirection::Positive),
        ActionBinding::key_axis(movement.clone(), KeyCode::ArrowUp, AxisDirection::Positive),
        ActionBinding::key(ActionId::new("restart").unwrap(), KeyCode::KeyS),
        ActionBinding::key(ActionId::new("select").unwrap(), KeyCode::KeyS)
            .with_context(menu.clone()),
        ActionBinding::key_axis(movement, KeyCode::ArrowDown, AxisDirection::Negative),
    ];
    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    builder.declare_context(gameplay, true).unwrap();
    builder.declare_context(menu, false).unwrap();
    for binding in &bindings {
        builder.bind(binding.clone()).unwrap();
    }
    let original = builder.compile().unwrap();
    let input = bindings[0].input;
    let candidate = original
        .rebind(1, &bindings[1], input, RebindPolicy::Replace)
        .unwrap();
    let mut rebound = bindings[1].clone();
    rebound.input = input;
    assert_eq!(candidate.bindings().len(), bindings.len());
    assert_eq!(candidate.bindings()[0], bindings[0]);
    assert_eq!(candidate.bindings()[1], rebound);
    assert_eq!(candidate.bindings()[2..], bindings[2..]);
    assert_eq!(candidate.contexts(), original.contexts());
    let mut map = ActionMap::new(
        candidate.into_bindings(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        map.binding_indices_for_input(input).collect::<Vec<_>>(),
        [1, 4]
    );
    assert!(map.binding_at(0).is_none());
    assert!(map.binding_at(3).is_none());
    map.rebind(
        3,
        &bindings[3],
        InputBinding::Key(KeyCode::KeyR),
        RebindPolicy::Swap,
    )
    .unwrap();
    assert_eq!(
        map.binding_at(3).unwrap().input,
        InputBinding::Key(KeyCode::KeyR)
    );
    assert_eq!(map.binding_at(5), Some(&bindings[5]));
    assert_eq!(original.bindings(), bindings);
}

#[test]
fn rebind_swap_keeps_opposite_axis_transforms_and_preserves_other_slots() {
    let movement = ActionId::new("move.y").unwrap();
    let up = ActionBinding::key_axis(movement.clone(), KeyCode::KeyW, AxisDirection::Positive);
    let down = ActionBinding::key_axis(movement.clone(), KeyCode::KeyS, AxisDirection::Negative);
    let alternate = ActionBinding::key_axis(movement, KeyCode::ArrowUp, AxisDirection::Positive);
    let shared = ActionBinding::key(ActionId::new("boost").unwrap(), KeyCode::KeyW);
    let mut map =
        ActionMap::from_bindings([up.clone(), down.clone(), alternate.clone(), shared.clone()])
            .unwrap();

    map.rebind(0, &up, down.input, RebindPolicy::Swap).unwrap();
    let mut swapped_up = up;
    let mut swapped_down = down;
    std::mem::swap(&mut swapped_up.input, &mut swapped_down.input);
    assert_eq!(
        map.bindings(),
        [
            swapped_up.clone(),
            swapped_down.clone(),
            alternate.clone(),
            shared.clone(),
        ]
    );

    let free = InputBinding::GamepadButton(0);
    map.rebind(0, &swapped_up, free, RebindPolicy::Swap)
        .unwrap();
    swapped_up.input = free;
    assert_eq!(
        map.bindings(),
        [swapped_up, swapped_down, alternate, shared]
    );
}

#[test]
fn rebind_allow_duplicate_shares_inputs_across_actions_and_swap_rejects_ambiguity() {
    let movement = ActionId::new("move.y").unwrap();
    let up = ActionBinding::key_axis(movement.clone(), KeyCode::KeyW, AxisDirection::Positive);
    let down = ActionBinding::key_axis(movement.clone(), KeyCode::KeyS, AxisDirection::Negative);
    let mut restart = ActionBinding::key(ActionId::new("restart").unwrap(), KeyCode::KeyR);
    let mut map = ActionMap::from_bindings([up.clone(), down.clone(), restart.clone()]).unwrap();

    map.rebind(2, &restart, down.input, RebindPolicy::AllowDuplicate)
        .unwrap();
    restart.input = down.input;
    assert_eq!(map.bindings(), [up.clone(), down.clone(), restart]);
    assert_eq!(
        map.binding_indices_for_input(down.input)
            .collect::<Vec<_>>(),
        [1, 2]
    );

    let shared = map.bindings_handle();
    assert_eq!(
        map.rebind(0, &up, down.input, RebindPolicy::AllowDuplicate),
        Err(ActionMapError::DuplicateBinding {
            action: movement,
            context: ActionContext::gameplay(),
            input: down.input,
        })
    );
    assert_eq!(
        map.rebind(0, &up, down.input, RebindPolicy::Swap),
        Err(ActionMapError::AmbiguousSwap {
            context: ActionContext::gameplay(),
            input: down.input,
        })
    );
    let unchanged = shared
        .definition()
        .rebind(1, &down, down.input, RebindPolicy::Replace)
        .unwrap();
    assert_eq!(unchanged.bindings(), shared.definition().bindings());
    assert!(shared.shares_owner_with(&map.bindings_handle()));
}

#[test]
fn rebind_rejects_invalid_slots_transforms_and_fanout_without_changing_the_map() {
    let limits = ActionMapLimits::default().with_bindings_per_input(ItemLimit::new(2).unwrap());
    let original = sample_definition(limits).unwrap().into_bindings();
    let mut map = ActionMap::new(
        original.clone(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap();
    let gameplay = ActionContext::gameplay();
    let menu = ActionContext::new("menu").unwrap();
    map.disable_context(&gameplay).unwrap();
    map.enable_context(&menu).unwrap();
    let key = &original.definition().bindings()[0];
    let mouse = &original.definition().bindings()[1];

    assert_eq!(
        map.rebind(3, mouse, key.input, RebindPolicy::AllowDuplicate),
        Err(ActionMapError::MissingBindingSlot(3))
    );
    assert_eq!(
        map.rebind(1, key, key.input, RebindPolicy::AllowDuplicate),
        Err(ActionMapError::StaleBindingSlot(1))
    );
    assert_eq!(
        map.rebind(1, mouse, key.input, RebindPolicy::AllowDuplicate),
        Err(ActionMapError::LimitExceeded {
            kind: ActionMapLimitKind::BindingsPerInput,
            required: 3,
            limit: 2,
        })
    );
    let axis_input = InputBinding::GamepadAxis(0);
    assert_eq!(
        map.rebind(1, mouse, axis_input, RebindPolicy::Replace),
        Err(ActionMapError::InvalidTransform {
            action: mouse.action.clone(),
            context: gameplay.clone(),
            input: axis_input,
            transform: ActionTransform::Button,
        })
    );
    assert!(original.shares_owner_with(&map.bindings_handle()));
    assert!(!map.is_context_enabled(&gameplay));
    assert!(map.is_context_enabled(&menu));
}

#[test]
fn rebind_and_replace_bindings_preserve_runtime_context_flags_by_name() {
    let original = sample_definition(ActionMapLimits::default())
        .unwrap()
        .into_bindings();
    let mut map = ActionMap::new(
        original.clone(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap();
    let gameplay = ActionContext::gameplay();
    let menu = ActionContext::new("menu").unwrap();
    map.disable_context(&gameplay).unwrap();
    map.enable_context(&menu).unwrap();
    map.rebind(
        2,
        &original.definition().bindings()[2],
        InputBinding::Mouse(MouseButton::Left),
        RebindPolicy::Swap,
    )
    .unwrap();
    assert_eq!(
        map.definition().contexts(),
        original.definition().contexts()
    );
    assert_eq!(map.bindings()[1], original.definition().bindings()[1]);
    assert_eq!(map.bindings()[2].input, map.bindings()[1].input);
    assert!(!map.is_context_enabled(&gameplay));
    assert!(map.is_context_enabled(&menu));

    let overlay = ActionContext::new("overlay").unwrap();
    let debug = ActionContext::new("debug").unwrap();
    let mut replacement = ActionMapBuilder::new(ActionMapLimits::default());
    for (context, enabled) in [
        (&menu, false),
        (&overlay, true),
        (&gameplay, true),
        (&debug, false),
    ] {
        replacement
            .declare_context(context.clone(), enabled)
            .unwrap();
    }
    map.replace_bindings(replacement.compile().unwrap().into_bindings());
    assert!(!map.is_context_enabled(&gameplay));
    assert!(map.is_context_enabled(&menu));
    assert!(map.is_context_enabled(&overlay));
    assert!(!map.is_context_enabled(&debug));
}

#[test]
fn changed_rebind_releases_the_old_held_action_in_a_normal_frame() {
    #[derive(Default, Resource)]
    struct ResolvedEdges(Vec<ActionEdge>);

    let binding = ActionBinding::key(ActionId::new("jump").unwrap(), KeyCode::Space);
    let map = ActionMap::from_bindings([binding.clone()]).unwrap();
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    app.insert_resource(ActionMaps::new(map)).unwrap();
    app.init_resource::<ResolvedEdges>().unwrap();
    let observe = |state: Res<ActionState>, mut edges: ResMut<ResolvedEdges>| {
        edges.0.clear();
        edges.0.extend_from_slice(state.edges());
    };
    app.add_systems(
        CoreStage::PreUpdate,
        observe.after(InputSet::ResolveActions),
    )
    .unwrap();
    let press = |app: &mut App, key| {
        app.world_mut()
            .unwrap()
            .write_message(InputEdge::primary(InputEdgeKind::Key {
                key,
                phase: ButtonTransitionPhase::Pressed,
            }));
        app.update_with_delta(Duration::ZERO).unwrap();
    };
    let rebind = |app: &mut App, input| {
        app.world_mut()
            .unwrap()
            .resource_mut::<ActionMaps>()
            .get_mut(InputSeatId::PRIMARY)
            .unwrap()
            .rebind(0, &binding, input, RebindPolicy::Replace)
    };

    press(&mut app, KeyCode::Space);
    assert!(app.world().resource::<ActionState>().button("jump"));
    assert!(rebind(&mut app, InputBinding::GamepadAxis(0)).is_err());
    rebind(&mut app, binding.input).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<ActionState>().button("jump"));
    assert!(app.world().resource::<ResolvedEdges>().0.is_empty());

    let new_input = InputBinding::Key(KeyCode::KeyJ);
    rebind(&mut app, new_input).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(!app.world().resource::<ActionState>().button("jump"));
    assert_eq!(
        app.world().resource::<ResolvedEdges>().0,
        [ActionEdge {
            seat: InputSeatId::PRIMARY,
            action: binding.action.clone(),
            context: binding.context.clone(),
            phase: ActionPhase::Released,
            value: ActionValue::released(),
            binding: None,
        }]
    );

    press(&mut app, KeyCode::KeyJ);
    assert!(app.world().resource::<ActionState>().button("jump"));
    let observed = &app.world().resource::<ResolvedEdges>().0;
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].phase, ActionPhase::Started);
    assert_eq!(observed[0].binding, Some(new_input));
}

#[test]
fn empty_builder_requires_an_explicit_gameplay_declaration() {
    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    assert_eq!(
        builder
            .bind(ActionBinding::key(
                ActionId::new("jump").unwrap(),
                KeyCode::Space
            ))
            .unwrap_err(),
        ActionMapError::UnknownContext(ActionContext::gameplay())
    );
    let definition = builder.compile().unwrap();
    assert!(definition.contexts().is_empty());
    assert!(definition.bindings().is_empty());

    let mut map = ActionMap::default();
    assert!(map.definition().contexts().is_empty());
    assert!(!map.is_context_enabled(&ActionContext::gameplay()));
    assert_eq!(
        map.enable_context(&ActionContext::gameplay()),
        Err(ActionMapError::UnknownContext(ActionContext::gameplay()))
    );
}

#[test]
fn duplicate_context_does_not_overwrite_the_original_declaration() {
    let menu = ActionContext::new("menu").unwrap();
    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    builder.declare_context(menu.clone(), false).unwrap();
    assert_eq!(
        builder.declare_context(menu.clone(), true).unwrap_err(),
        ActionMapError::DuplicateContext(menu.clone())
    );
    let definition = builder.compile().unwrap();
    assert_eq!(
        definition.contexts(),
        [ActionContextDefinition {
            context: menu,
            enabled: false,
            pause_policy: nara_input::PausePolicy::Freeze,
        }]
    );
    assert!(definition.bindings().is_empty());
}

#[test]
fn unknown_binding_context_is_rejected_without_becoming_a_declaration() {
    let menu = ActionContext::new("menu").unwrap();
    let binding = ActionBinding::key(ActionId::new("choose").unwrap(), KeyCode::Enter)
        .with_context(menu.clone());
    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    builder
        .declare_context(ActionContext::gameplay(), true)
        .unwrap();
    assert_eq!(
        builder.bind(binding.clone()).unwrap_err(),
        ActionMapError::UnknownContext(menu.clone())
    );
    builder.declare_context(menu.clone(), false).unwrap();
    builder.bind(binding.clone()).unwrap();
    let definition = builder.compile().unwrap();
    assert_eq!(definition.bindings(), [binding]);
    assert_eq!(definition.contexts().len(), 2);
    assert_eq!(definition.contexts()[1].context, menu);
    assert!(!definition.contexts()[1].enabled);
}

#[test]
fn duplicate_binding_identities_are_rejected_and_lookup_keeps_declaration_order() {
    let gameplay = ActionContext::gameplay();
    let menu = ActionContext::new("menu").unwrap();
    let action = ActionId::new("confirm").unwrap();
    let first = ActionBinding::key(action.clone(), KeyCode::Enter);
    let expected = [
        first.clone(),
        ActionBinding::key(ActionId::new("accept").unwrap(), KeyCode::Enter),
        ActionBinding::mouse(action.clone(), MouseButton::Left),
        ActionBinding::key(action, KeyCode::Enter).with_context(menu.clone()),
    ];
    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    builder.declare_context(gameplay, true).unwrap();
    builder.declare_context(menu, false).unwrap();
    builder.bind(first.clone()).unwrap();
    assert_eq!(
        builder.bind(first.clone()).unwrap_err(),
        ActionMapError::DuplicateBinding {
            action: first.action,
            context: first.context,
            input: first.input,
        }
    );
    for binding in &expected[1..] {
        builder.bind(binding.clone()).unwrap();
    }
    let definition = builder.compile().unwrap();
    assert_eq!(definition.bindings(), expected);
    let map = ActionMap::new(
        definition.into_bindings(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        map.binding_indices_for_input(InputBinding::Key(KeyCode::Enter))
            .collect::<Vec<_>>(),
        [0, 1, 3]
    );
    assert_eq!(
        map.binding_indices_for_input(InputBinding::Mouse(MouseButton::Left))
            .collect::<Vec<_>>(),
        [2]
    );
    assert!(
        map.binding_indices_for_input(InputBinding::Key(KeyCode::Escape))
            .next()
            .is_none()
    );
    for (index, binding) in expected.iter().enumerate() {
        assert_eq!(map.binding_at(index), Some(binding));
    }
    assert_eq!(map.binding_at(expected.len()), None);
}

#[test]
fn mixed_value_kinds_are_rejected_before_definition_publication() {
    let action = ActionId::new("move").unwrap();
    let button = ActionBinding::key(action.clone(), KeyCode::Space);
    let axis = ActionBinding::gamepad_axis(
        action.clone(),
        GamepadAxis::LeftStickX,
        AxisDeadZone::NONE,
        false,
    );
    for (first, conflicting) in [(button.clone(), axis.clone()), (axis, button)] {
        let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
        builder
            .declare_context(ActionContext::gameplay(), true)
            .unwrap();
        builder.bind(first.clone()).unwrap();
        assert_eq!(
            builder.bind(conflicting.clone()).unwrap_err(),
            ActionMapError::InconsistentValueKind {
                action: action.clone(),
                context: ActionContext::gameplay(),
                expected: first.value_kind(),
                actual: conflicting.value_kind(),
            }
        );
        let definition = builder.compile().unwrap();
        assert_eq!(definition.bindings(), std::slice::from_ref(&first));
        assert_eq!(
            definition.value_kind(&action, &ActionContext::gameplay()),
            Some(first.value_kind())
        );
    }
}

#[test]
fn invalid_input_transforms_cannot_enter_the_compiled_definition() {
    let valid = ActionBinding::key(ActionId::new("jump").unwrap(), KeyCode::Space);
    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    builder
        .declare_context(ActionContext::gameplay(), true)
        .unwrap();
    builder.bind(valid.clone()).unwrap();
    for (input, transform) in [
        (
            InputBinding::Key(KeyCode::ArrowUp),
            ActionTransform::Axis {
                dead_zone: AxisDeadZone::NONE,
                inverted: false,
            },
        ),
        (
            InputBinding::Mouse(MouseButton::Left),
            ActionTransform::Axis {
                dead_zone: AxisDeadZone::NONE,
                inverted: true,
            },
        ),
        (
            InputBinding::GamepadButton(0),
            ActionTransform::Axis {
                dead_zone: AxisDeadZone::NONE,
                inverted: false,
            },
        ),
        (InputBinding::GamepadAxis(0), ActionTransform::Button),
        (
            InputBinding::GamepadAxis(0),
            ActionTransform::AxisButton {
                direction: AxisDirection::Positive,
            },
        ),
    ] {
        let action = ActionId::new("move").unwrap();
        assert_eq!(
            builder
                .bind(ActionBinding {
                    action: action.clone(),
                    input,
                    context: ActionContext::gameplay(),
                    transform: transform.clone(),
                })
                .unwrap_err(),
            ActionMapError::InvalidTransform {
                action,
                context: ActionContext::gameplay(),
                input,
                transform,
            }
        );
    }
    assert_eq!(builder.compile().unwrap().bindings(), [valid]);
}

#[test]
fn changing_a_transform_cannot_duplicate_one_physical_binding_identity() {
    let action = ActionId::new("move").unwrap();
    for (first, conflicting) in [
        (
            ActionBinding::key_axis(action.clone(), KeyCode::ArrowUp, AxisDirection::Positive),
            ActionBinding::key_axis(action.clone(), KeyCode::ArrowUp, AxisDirection::Negative),
        ),
        (
            ActionBinding::key(action.clone(), KeyCode::ArrowUp),
            ActionBinding::key_axis(action.clone(), KeyCode::ArrowUp, AxisDirection::Positive),
        ),
        (
            ActionBinding::gamepad_axis(
                action.clone(),
                GamepadAxis::LeftStickX,
                AxisDeadZone::NONE,
                false,
            ),
            ActionBinding::gamepad_axis(
                action.clone(),
                GamepadAxis::LeftStickX,
                AxisDeadZone::new(0.25).unwrap(),
                true,
            ),
        ),
    ] {
        let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
        builder
            .declare_context(ActionContext::gameplay(), true)
            .unwrap();
        builder.bind(first.clone()).unwrap();
        assert_eq!(
            builder.bind(conflicting).unwrap_err(),
            ActionMapError::DuplicateBinding {
                action: action.clone(),
                context: ActionContext::gameplay(),
                input: first.input,
            }
        );
        assert_eq!(builder.compile().unwrap().bindings(), [first]);
    }
}

#[test]
fn value_kinds_are_shared_within_each_context_and_independent_across_contexts() {
    let action = ActionId::new("move").unwrap();
    let gameplay = ActionContext::gameplay();
    let menu = ActionContext::new("menu").unwrap();
    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    builder.declare_context(gameplay.clone(), true).unwrap();
    builder.declare_context(menu.clone(), false).unwrap();
    for binding in [
        ActionBinding::key_axis(action.clone(), KeyCode::ArrowLeft, AxisDirection::Negative),
        ActionBinding::key_axis(action.clone(), KeyCode::ArrowRight, AxisDirection::Positive),
        ActionBinding::gamepad_axis(
            action.clone(),
            GamepadAxis::LeftStickX,
            AxisDeadZone::new(0.25).unwrap(),
            false,
        ),
        ActionBinding::gamepad_button(action.clone(), GamepadButton::South)
            .with_context(menu.clone()),
    ] {
        builder.bind(binding).unwrap();
    }
    let definition = builder.compile().unwrap();
    assert_eq!(definition.bindings().len(), 4);
    assert_eq!(
        definition.value_kind(&action, &gameplay),
        Some(ActionValueKind::Axis)
    );
    assert_eq!(
        definition.value_kind(&action, &menu),
        Some(ActionValueKind::Button)
    );
    assert_eq!(
        definition.value_kind(&ActionId::new("absent").unwrap(), &gameplay),
        None
    );
    assert_eq!(
        definition.value_kind(&action, &ActionContext::new("absent").unwrap()),
        None
    );
}

#[test]
fn context_declarations_obey_custom_limits_and_the_hard_cap() {
    for (limit, requested) in [(2, 2), (MAX_ACTION_CONTEXTS, MAX_ACTION_CONTEXTS + 1)] {
        let limits = ActionMapLimits::default().with_contexts(ItemLimit::new(requested).unwrap());
        let mut builder = ActionMapBuilder::new(limits);
        let mut expected = Vec::new();
        for index in 0..limit {
            let context = ActionContext::new(format!("context-{index}")).unwrap();
            let enabled = index % 2 == 0;
            builder.declare_context(context.clone(), enabled).unwrap();
            expected.push(ActionContextDefinition {
                context,
                enabled,
                pause_policy: Default::default(),
            });
        }
        assert_eq!(
            builder
                .declare_context(ActionContext::new("overflow").unwrap(), true)
                .unwrap_err(),
            ActionMapError::LimitExceeded {
                kind: ActionMapLimitKind::Contexts,
                required: limit + 1,
                limit,
            }
        );
        let definition = builder.compile().unwrap();
        assert_eq!(definition.contexts(), expected);
        let map = ActionMap::new(
            definition.into_bindings(),
            ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
        )
        .unwrap();
        for entry in &expected {
            assert_eq!(map.is_context_enabled(&entry.context), entry.enabled);
        }
    }
}

#[test]
fn binding_declarations_obey_custom_limits_and_the_hard_cap() {
    for (limit, requested) in [(2, 2), (MAX_ACTION_BINDINGS, MAX_ACTION_BINDINGS + 1)] {
        let limits = ActionMapLimits::default().with_bindings(ItemLimit::new(requested).unwrap());
        let mut builder = ActionMapBuilder::new(limits);
        builder
            .declare_context(ActionContext::gameplay(), true)
            .unwrap();
        let mut expected = Vec::new();
        for index in 0..limit {
            let binding = ActionBinding::mouse(
                ActionId::new(format!("action-{index}")).unwrap(),
                MouseButton::Other(u16::try_from(index).unwrap()),
            );
            builder.bind(binding.clone()).unwrap();
            expected.push(binding);
        }
        assert_eq!(
            builder
                .bind(ActionBinding::key(
                    ActionId::new("overflow").unwrap(),
                    KeyCode::Enter
                ))
                .unwrap_err(),
            ActionMapError::LimitExceeded {
                kind: ActionMapLimitKind::Bindings,
                required: limit + 1,
                limit,
            }
        );
        assert_eq!(builder.compile().unwrap().bindings(), expected);
    }
}

#[test]
fn input_fanout_counts_all_contexts_and_obeys_custom_and_hard_limits() {
    for (limit, requested) in [(2, 2), (MAX_BINDINGS_PER_INPUT, MAX_BINDINGS_PER_INPUT + 1)] {
        let limits =
            ActionMapLimits::default().with_bindings_per_input(ItemLimit::new(requested).unwrap());
        let gameplay = ActionContext::gameplay();
        let menu = ActionContext::new("menu").unwrap();
        let mut builder = ActionMapBuilder::new(limits);
        builder.declare_context(gameplay.clone(), true).unwrap();
        builder.declare_context(menu.clone(), false).unwrap();
        for index in 0..limit {
            builder
                .bind(
                    ActionBinding::key(
                        ActionId::new(format!("action-{index}")).unwrap(),
                        KeyCode::Space,
                    )
                    .with_context(if index % 2 == 0 {
                        gameplay.clone()
                    } else {
                        menu.clone()
                    }),
                )
                .unwrap();
        }
        assert_eq!(
            builder
                .bind(
                    ActionBinding::key(ActionId::new("overflow").unwrap(), KeyCode::Space)
                        .with_context(menu),
                )
                .unwrap_err(),
            ActionMapError::LimitExceeded {
                kind: ActionMapLimitKind::BindingsPerInput,
                required: limit + 1,
                limit,
            }
        );
        let other = ActionBinding::mouse(ActionId::new("independent").unwrap(), MouseButton::Left);
        builder.bind(other.clone()).unwrap();
        let map = ActionMap::new(
            builder.compile().unwrap().into_bindings(),
            ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
        )
        .unwrap();
        assert_eq!(map.bindings().len(), limit + 1);
        assert_eq!(
            map.binding_indices_for_input(InputBinding::Key(KeyCode::Space))
                .collect::<Vec<_>>(),
            (0..limit).collect::<Vec<_>>()
        );
        assert_eq!(
            map.binding_indices_for_input(InputBinding::Mouse(MouseButton::Left))
                .collect::<Vec<_>>(),
            [limit]
        );
        assert_eq!(map.binding_at(limit), Some(&other));
    }
}

#[test]
fn custom_identifier_limits_count_utf8_bytes_for_contexts_and_actions() {
    let limits = ActionMapLimits::default().with_identifier_bytes(ByteLimit::new(8).unwrap());
    let exact = "é".repeat(4);
    let over = "é".repeat(5);
    let context = ActionContext::new(&exact).unwrap();
    let mut builder = ActionMapBuilder::new(limits);
    builder.declare_context(context.clone(), true).unwrap();
    let expected = ActionBinding::key(ActionId::new(&exact).unwrap(), KeyCode::Enter)
        .with_context(context.clone());
    builder.bind(expected.clone()).unwrap();
    let error = ActionMapError::LimitExceeded {
        kind: ActionMapLimitKind::IdentifierBytes,
        required: over.len(),
        limit: exact.len(),
    };
    assert_eq!(
        builder
            .declare_context(ActionContext::new(&over).unwrap(), false)
            .unwrap_err(),
        error
    );
    assert_eq!(
        builder
            .bind(
                ActionBinding::key(ActionId::new(&over).unwrap(), KeyCode::Space)
                    .with_context(context.clone()),
            )
            .unwrap_err(),
        error
    );
    let definition = builder.compile().unwrap();
    assert_eq!(definition.bindings(), [expected]);
    assert_eq!(
        definition.contexts(),
        [ActionContextDefinition {
            context,
            enabled: true,
            pause_policy: nara_input::PausePolicy::Freeze,
        }]
    );
}

#[test]
fn raising_identifier_allowance_cannot_bypass_the_identifier_hard_cap() {
    let exact = format!("{}é", "a".repeat(MAX_ACTION_IDENTIFIER_BYTES - 2));
    assert_eq!(exact.len(), MAX_ACTION_IDENTIFIER_BYTES);
    let over = format!("{exact}a");
    let limits =
        ActionMapLimits::default().with_identifier_bytes(ByteLimit::new(over.len()).unwrap());
    let context = ActionContext::new(&exact).unwrap();
    let binding = ActionBinding::key(ActionId::new(&exact).unwrap(), KeyCode::Enter)
        .with_context(context.clone());
    let mut builder = ActionMapBuilder::new(limits);
    builder.declare_context(context, true).unwrap();
    builder.bind(binding.clone()).unwrap();
    assert_eq!(builder.compile().unwrap().bindings(), [binding]);
    let error = ActionIdError::TooLong {
        bytes: over.len(),
        limit: MAX_ACTION_IDENTIFIER_BYTES,
    };
    assert_eq!(ActionContext::new(&over), Err(error.clone()));
    assert_eq!(ActionId::new(&over), Err(error));
}

#[test]
fn compiled_work_and_retained_allowances_accept_exact_and_reject_one_byte_short() {
    let baseline = sample_definition(ActionMapLimits::default()).unwrap();
    let cost = baseline.cost();
    let exact = ActionMapLimits::default()
        .with_work_bytes(ByteLimit::new(cost.work_bytes()).unwrap())
        .with_retained_bytes(ByteLimit::new(cost.retained_bytes()).unwrap());
    let definition = sample_definition(exact).unwrap();
    assert_eq!(definition.cost(), cost);
    assert_eq!(definition.contexts(), baseline.contexts());
    assert_eq!(definition.bindings(), baseline.bindings());
    assert_eq!(
        cost.runtime_state_bytes(),
        ActionMap::required_state_bytes()
    );
    assert_eq!(
        sample_definition(exact.with_work_bytes(ByteLimit::new(cost.work_bytes() - 1).unwrap()),)
            .unwrap_err(),
        ActionMapError::LimitExceeded {
            kind: ActionMapLimitKind::WorkBytes,
            required: cost.work_bytes(),
            limit: cost.work_bytes() - 1,
        }
    );
    assert_eq!(
        sample_definition(
            exact.with_retained_bytes(ByteLimit::new(cost.retained_bytes() - 1).unwrap()),
        )
        .unwrap_err(),
        ActionMapError::LimitExceeded {
            kind: ActionMapLimitKind::RetainedBytes,
            required: cost.retained_bytes(),
            limit: cost.retained_bytes() - 1,
        }
    );
}

#[test]
fn empty_definition_compile_charges_work_and_retained_ownership() {
    let cost = ActionMapBuilder::new(ActionMapLimits::default())
        .compile()
        .unwrap()
        .cost();
    let exact = ActionMapLimits::default()
        .with_work_bytes(ByteLimit::new(cost.work_bytes()).unwrap())
        .with_retained_bytes(ByteLimit::new(cost.retained_bytes()).unwrap());
    assert_eq!(ActionMapBuilder::new(exact).compile().unwrap().cost(), cost);
    for (limits, kind, required) in [
        (
            exact.with_work_bytes(ByteLimit::new(cost.work_bytes() - 1).unwrap()),
            ActionMapLimitKind::WorkBytes,
            cost.work_bytes(),
        ),
        (
            exact.with_retained_bytes(ByteLimit::new(cost.retained_bytes() - 1).unwrap()),
            ActionMapLimitKind::RetainedBytes,
            cost.retained_bytes(),
        ),
    ] {
        assert_eq!(
            ActionMapBuilder::new(limits).compile().unwrap_err(),
            ActionMapError::LimitExceeded {
                kind,
                required,
                limit: required - 1,
            }
        );
    }
}

#[test]
fn runtime_state_allowance_accepts_exact_and_rejects_one_byte_short() {
    let required = ActionMap::required_state_bytes();
    for definition in [
        ActionMapBuilder::new(ActionMapLimits::default())
            .compile()
            .unwrap(),
        sample_definition(ActionMapLimits::default()).unwrap(),
    ] {
        let bindings = definition.into_bindings();
        assert_eq!(
            ActionMap::new(bindings.clone(), ByteLimit::new(required - 1).unwrap()).unwrap_err(),
            ActionMapError::LimitExceeded {
                kind: ActionMapLimitKind::RuntimeStateBytes,
                required,
                limit: required - 1,
            }
        );
        let map = ActionMap::new(bindings.clone(), ByteLimit::new(required).unwrap()).unwrap();
        assert!(bindings.shares_owner_with(&map.bindings_handle()));
        assert!(std::ptr::eq(
            bindings.definition().bindings(),
            map.definition().bindings()
        ));
        for entry in map.definition().contexts() {
            assert_eq!(map.is_context_enabled(&entry.context), entry.enabled);
        }
    }
}

#[test]
fn unknown_context_operations_cannot_grow_or_reset_world_state() {
    let bindings = sample_definition(ActionMapLimits::default())
        .unwrap()
        .into_bindings();
    let mut map = ActionMap::new(
        bindings.clone(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap();
    let gameplay = ActionContext::gameplay();
    let menu = ActionContext::new("menu").unwrap();
    assert!(map.disable_context(&gameplay).unwrap());
    assert!(map.enable_context(&menu).unwrap());
    for index in 0..=MAX_ACTION_CONTEXTS {
        let unknown = ActionContext::new(format!("unknown-{index}")).unwrap();
        let error = Err(ActionMapError::UnknownContext(unknown.clone()));
        assert_eq!(map.enable_context(&unknown), error);
        assert_eq!(map.disable_context(&unknown), error);
        assert_eq!(map.set_context_enabled(&unknown, true), error);
        assert_eq!(map.set_context_enabled(&unknown, false), error);
        assert!(!map.is_context_enabled(&unknown));
    }
    assert!(bindings.shares_owner_with(&map.bindings_handle()));
    assert!(std::ptr::eq(
        bindings.definition().bindings(),
        map.definition().bindings()
    ));
    assert_eq!(map.definition().contexts().len(), 2);
    assert!(!map.is_context_enabled(&gameplay));
    assert!(map.is_context_enabled(&menu));
    assert!(!map.disable_context(&gameplay).unwrap());
    assert!(!map.enable_context(&menu).unwrap());
    assert!(map.enable_context(&gameplay).unwrap());
    assert!(map.disable_context(&menu).unwrap());
}

struct DefinitionOwner {
    definition: ActionMapDefinition,
    drops: Arc<AtomicUsize>,
}

struct SelectingDefinitionOwner {
    first: ActionMapDefinition,
    second: ActionMapDefinition,
    select_second: AtomicBool,
    projections: AtomicUsize,
}

impl AsRef<ActionMapDefinition> for SelectingDefinitionOwner {
    fn as_ref(&self) -> &ActionMapDefinition {
        self.projections.fetch_add(1, Ordering::SeqCst);
        if self.select_second.load(Ordering::SeqCst) {
            &self.second
        } else {
            &self.first
        }
    }
}

#[test]
fn bindings_capture_the_definition_once_even_when_the_owner_changes_its_projection() {
    let owner = Arc::new(SelectingDefinitionOwner {
        first: sample_definition(ActionMapLimits::default()).unwrap(),
        second: ActionMapBuilder::new(ActionMapLimits::default())
            .compile()
            .unwrap(),
        select_second: AtomicBool::new(false),
        projections: AtomicUsize::new(0),
    });
    let original = ActionMapBindings::from_owner(Arc::clone(&owner));
    let mut map = ActionMap::new(
        original.clone(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap();
    owner.select_second.store(true, Ordering::SeqCst);
    assert_eq!(owner.projections.load(Ordering::SeqCst), 1);
    assert_eq!(original.definition().bindings().len(), 3);
    assert_eq!(map.definition().contexts().len(), 2);
    assert!(map.is_context_enabled(&ActionContext::gameplay()));
    assert_eq!(
        map.binding_indices_for_input(InputBinding::Key(KeyCode::Enter))
            .collect::<Vec<_>>(),
        [0, 2]
    );
    assert_eq!(owner.projections.load(Ordering::SeqCst), 1);
    let successor = ActionMapBindings::from_owner(Arc::clone(&owner));
    assert!(successor.definition().contexts().is_empty());
    assert!(!original.shares_owner_with(&successor));
    assert!(original.shares_owner_with(&map.bindings_handle()));
    assert_eq!(owner.projections.load(Ordering::SeqCst), 2);
    map.replace_bindings(successor.clone());
    assert!(map.definition().contexts().is_empty());
    assert!(!map.is_context_enabled(&ActionContext::gameplay()));
    assert!(successor.shares_owner_with(&map.bindings_handle()));
    assert_eq!(original.definition().contexts().len(), 2);
    assert_eq!(owner.projections.load(Ordering::SeqCst), 2);
    let retained = Arc::downgrade(&owner);
    drop((owner, successor, map));
    assert!(retained.upgrade().is_some());
    assert_eq!(original.definition().bindings().len(), 3);
    drop(original);
    assert!(retained.upgrade().is_none());
}

impl AsRef<ActionMapDefinition> for DefinitionOwner {
    fn as_ref(&self) -> &ActionMapDefinition {
        &self.definition
    }
}

impl Drop for DefinitionOwner {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn cloned_bindings_retain_the_actual_definition_owner_until_the_last_handle_drops() {
    let drops = Arc::new(AtomicUsize::new(0));
    let owner = Arc::new(DefinitionOwner {
        definition: sample_definition(ActionMapLimits::default()).unwrap(),
        drops: Arc::clone(&drops),
    });
    let weak_owner = Arc::downgrade(&owner);
    let definition_address = owner.definition.bindings() as *const [ActionBinding];
    let bindings = ActionMapBindings::from_owner(Arc::clone(&owner));
    let cloned = bindings.clone();
    assert!(bindings.shares_owner_with(&cloned));
    assert!(std::ptr::eq(
        bindings.definition().bindings(),
        definition_address
    ));
    let map = ActionMap::new(
        bindings,
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap();
    let escaped = map.bindings_handle();
    assert!(cloned.shares_owner_with(&escaped));
    drop(owner);
    drop(map);
    assert!(weak_owner.upgrade().is_some());
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    assert!(std::ptr::eq(
        cloned.definition().bindings(),
        definition_address
    ));
    drop(cloned);
    assert!(weak_owner.upgrade().is_some());
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    assert!(std::ptr::eq(
        escaped.definition().bindings(),
        definition_address
    ));
    assert_eq!(escaped.definition().bindings().len(), 3);
    assert_eq!(
        escaped.definition().bindings()[0].action.as_str(),
        "confirm"
    );
    drop(escaped);
    assert!(weak_owner.upgrade().is_none());
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn same_input_rebind_rebuilds_storage_independently_of_the_resource_owner() {
    let drops = Arc::new(AtomicUsize::new(0));
    let owner = Arc::new(DefinitionOwner {
        definition: sample_definition(ActionMapLimits::default()).unwrap(),
        drops: Arc::clone(&drops),
    });
    let weak = Arc::downgrade(&owner);
    let bindings = ActionMapBindings::from_owner(Arc::clone(&owner));
    let original = bindings.definition();
    let selected = &original.bindings()[0];
    let rebound = original
        .rebind(0, selected, selected.input, RebindPolicy::Replace)
        .unwrap()
        .into_bindings();
    assert_eq!(original.bindings(), rebound.definition().bindings());
    assert!(!std::ptr::eq(
        original.bindings(),
        rebound.definition().bindings()
    ));
    drop((owner, bindings));
    assert!(weak.upgrade().is_none());
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(rebound.definition().bindings().len(), 3);
}

struct StateRetention {
    drops: Arc<AtomicUsize>,
}

impl Drop for StateRetention {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn state_constructor_retains_each_original_owner_without_mutating_other_world_state() {
    let bindings = sample_definition(ActionMapLimits::default())
        .unwrap()
        .into_bindings();
    let first_drops = Arc::new(AtomicUsize::new(0));
    let first_owner = Arc::new(StateRetention {
        drops: Arc::clone(&first_drops),
    });
    let first_weak = Arc::downgrade(&first_owner);
    let mut first = ActionMap::new_with_retention_owner(
        bindings.clone(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
        first_owner,
    )
    .unwrap();
    let gameplay = ActionContext::gameplay();
    let menu = ActionContext::new("menu").unwrap();
    first.disable_context(&gameplay).unwrap();
    first.enable_context(&menu).unwrap();

    let second_drops = Arc::new(AtomicUsize::new(0));
    let second_owner = Arc::new(StateRetention {
        drops: Arc::clone(&second_drops),
    });
    let second_weak = Arc::downgrade(&second_owner);
    let mut second = ActionMap::new_with_retention_owner(
        bindings.clone(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
        second_owner,
    )
    .unwrap();
    assert!(
        first
            .bindings_handle()
            .shares_owner_with(&second.bindings_handle())
    );
    assert!(!first.is_context_enabled(&gameplay));
    assert!(first.is_context_enabled(&menu));
    assert!(second.is_context_enabled(&gameplay));
    assert!(!second.is_context_enabled(&menu));
    assert!(second.enable_context(&menu).unwrap());
    assert!(!first.is_context_enabled(&gameplay));
    assert!(bindings.definition().contexts()[0].enabled);
    assert!(!bindings.definition().contexts()[1].enabled);
    assert!(first_weak.upgrade().is_some());
    assert!(second_weak.upgrade().is_some());

    first.replace_bindings(
        ActionMapBuilder::new(ActionMapLimits::default())
            .compile()
            .unwrap()
            .into_bindings(),
    );
    assert!(first.definition().contexts().is_empty());
    assert!(second.is_context_enabled(&gameplay));
    assert!(second.is_context_enabled(&menu));
    assert_eq!(first_drops.load(Ordering::SeqCst), 0);
    assert!(first_weak.upgrade().is_some());
    let escaped = first.bindings_handle();
    drop(second);
    assert!(second_weak.upgrade().is_none());
    assert_eq!(second_drops.load(Ordering::SeqCst), 1);
    assert!(first_weak.upgrade().is_some());
    assert_eq!(first_drops.load(Ordering::SeqCst), 0);
    drop(first);
    assert!(first_weak.upgrade().is_none());
    assert_eq!(first_drops.load(Ordering::SeqCst), 1);
    assert!(escaped.definition().contexts().is_empty());
}

#[test]
fn failed_state_admission_releases_its_owner_and_preserves_existing_state() {
    let bindings = sample_definition(ActionMapLimits::default())
        .unwrap()
        .into_bindings();
    let required = ActionMap::required_state_bytes();
    let mut existing = ActionMap::new(bindings.clone(), ByteLimit::new(required).unwrap()).unwrap();
    existing
        .disable_context(&ActionContext::gameplay())
        .unwrap();
    let drops = Arc::new(AtomicUsize::new(0));
    let owner = Arc::new(StateRetention {
        drops: Arc::clone(&drops),
    });
    let weak_owner = Arc::downgrade(&owner);
    assert_eq!(
        ActionMap::new_with_retention_owner(
            bindings.clone(),
            ByteLimit::new(required - 1).unwrap(),
            owner,
        )
        .unwrap_err(),
        ActionMapError::LimitExceeded {
            kind: ActionMapLimitKind::RuntimeStateBytes,
            required,
            limit: required - 1,
        }
    );
    assert!(weak_owner.upgrade().is_none());
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert!(!existing.is_context_enabled(&ActionContext::gameplay()));
    assert!(!existing.is_context_enabled(&ActionContext::new("menu").unwrap()));
    assert!(bindings.shares_owner_with(&existing.bindings_handle()));
    assert!(std::ptr::eq(
        bindings.definition().bindings(),
        existing.definition().bindings()
    ));
}
