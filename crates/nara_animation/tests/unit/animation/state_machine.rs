use super::*;
use crate::graph::ClipNode;

fn state(name: &str) -> AnimationState<()> {
    AnimationState::new(name, ClipNode::new(()).into())
}

#[test]
fn builds_a_machine_in_declaration_order_with_named_edges() {
    let mut builder = StateMachineBuilder::new();
    builder.add_state(state("Walk")).unwrap();
    let mut idle = state("Idle");
    idle.on_enter.push("stopped".into());
    builder.add_state(idle).unwrap();
    let fade = Duration::from_millis(100);
    builder
        .add_transition(
            Some("Idle"),
            "Walk",
            [AnimCondition::Trigger {
                parameter: "move".into(),
            }],
            Some(0.5),
            fade,
        )
        .unwrap()
        .add_transition(None, "Idle", [], None, Duration::ZERO)
        .unwrap();
    let AnimationNode::StateMachine(machine) = builder.build("Idle").unwrap() else {
        panic!("expected a state machine");
    };
    assert_eq!(machine.initial, 1);
    assert_eq!(machine.states[0].name, "Walk");
    assert_eq!(machine.states[1].on_enter, ["stopped"]);
    assert_eq!(machine.transitions.len(), 2);
    let step = &machine.transitions[0];
    assert_eq!(step.from, TransitionSource::State(1));
    assert_eq!(step.to, 0);
    assert_eq!(step.exit_time, Some(0.5));
    assert_eq!(step.crossfade, fade);
    assert!(
        matches!(&step.conditions[..], [AnimCondition::Trigger { parameter }] if parameter == "move")
    );
    assert_eq!(machine.transitions[1].from, TransitionSource::Any);
    assert_eq!(machine.transitions[1].to, 1);
}

#[test]
fn invalid_names_and_edges_leave_the_builder_usable() {
    let mut builder = StateMachineBuilder::new();
    builder.add_state(state("Idle")).unwrap();
    assert!(
        matches!(builder.add_state(state("Idle")), Err(AnimationGraphError::DuplicateState(name)) if name == "Idle")
    );
    for name in [String::new(), "a".repeat(MAX_NAME_BYTES + 1)] {
        assert!(
            matches!(builder.add_state(state(&name)), Err(AnimationGraphError::InvalidStateName(rejected)) if rejected == name)
        );
    }
    for (from, to) in [("Missing", "Idle"), ("Idle", "Missing")] {
        assert!(
            matches!(builder.add_transition(Some(from), to, [], None, Duration::ZERO), Err(AnimationGraphError::UnknownState(name)) if name == "Missing")
        );
    }
    assert!(
        matches!(builder.clone().build("Missing"), Err(AnimationGraphError::UnknownState(name)) if name == "Missing")
    );
    let AnimationNode::StateMachine(machine) = builder.build("Idle").unwrap() else {
        panic!("expected a state machine");
    };
    assert_eq!(machine.states.len(), 1);
    assert!(machine.transitions.is_empty());
}
