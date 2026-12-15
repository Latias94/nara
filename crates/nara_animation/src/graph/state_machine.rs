use std::{collections::BTreeMap, time::Duration};

use nara_asset::Handle;

use super::{
    AnimCondition, AnimationGraphError, AnimationNode, AnimationState, StateAlias,
    StateMachineNode, StateTransition, TransitionSource, definition::MAX_NAME_BYTES,
};
use crate::PropertyAnimationClip;

/// Builds a state-machine node with named states and transitions. State and transition order
/// follow declaration order, including when multiple transitions are eligible at the same time.
#[derive(Clone, Debug)]
pub struct StateMachineBuilder<C = Handle<PropertyAnimationClip>> {
    states: Vec<AnimationState<C>>,
    indices: BTreeMap<String, usize>,
    transitions: Vec<StateTransition>,
    aliases: Vec<StateAlias>,
}

impl<C> Default for StateMachineBuilder<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C> StateMachineBuilder<C> {
    pub const fn new() -> Self {
        Self {
            states: Vec::new(),
            indices: BTreeMap::new(),
            transitions: Vec::new(),
            aliases: Vec::new(),
        }
    }

    pub fn add_state(
        &mut self,
        state: AnimationState<C>,
    ) -> Result<&mut Self, AnimationGraphError> {
        if state.name.is_empty() || state.name.len() > MAX_NAME_BYTES {
            return Err(AnimationGraphError::InvalidStateName(state.name));
        }
        if self.aliases.iter().any(|alias| alias.name == state.name) {
            return Err(AnimationGraphError::DuplicateState(state.name));
        }
        match self.indices.entry(state.name.clone()) {
            std::collections::btree_map::Entry::Occupied(_) => {
                return Err(AnimationGraphError::DuplicateState(state.name));
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(self.states.len());
            }
        }
        self.states.push(state);
        Ok(self)
    }

    /// Names a group of registered states that share outgoing transitions.
    pub fn alias(
        &mut self,
        name: impl Into<String>,
        states: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<&mut Self, AnimationGraphError> {
        let name = name.into();
        if name.is_empty() || name.len() > MAX_NAME_BYTES {
            return Err(AnimationGraphError::InvalidStateName(name));
        }
        if self.indices.contains_key(&name) || self.aliases.iter().any(|alias| alias.name == name) {
            return Err(AnimationGraphError::DuplicateState(name));
        }
        let states = states
            .into_iter()
            .map(|state| self.index(state.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        let distinct = states
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        if states.is_empty() || distinct.len() != states.len() {
            return Err(AnimationGraphError::InvalidGraph(
                "state alias members must be nonempty and distinct",
            ));
        }
        self.aliases.push(StateAlias { name, states });
        Ok(self)
    }

    pub fn transition_from_alias(
        &mut self,
        alias: &str,
        to: &str,
        conditions: impl IntoIterator<Item = AnimCondition>,
        exit_time: Option<f32>,
        crossfade: Duration,
    ) -> Result<&mut Self, AnimationGraphError> {
        let alias = self
            .aliases
            .iter()
            .position(|entry| entry.name == alias)
            .ok_or_else(|| AnimationGraphError::UnknownState(alias.into()))?;
        self.transitions.push(StateTransition {
            from: TransitionSource::Alias(alias),
            to: self.index(to)?,
            conditions: conditions.into_iter().collect(),
            exit_time,
            crossfade,
        });
        Ok(self)
    }

    /// Adds an immediate rule gated by a trigger parameter.
    pub fn when_trigger(
        &mut self,
        from: Option<&str>,
        to: &str,
        parameter: impl Into<String>,
        crossfade: Duration,
    ) -> Result<&mut Self, AnimationGraphError> {
        self.add_transition(
            from,
            to,
            [AnimCondition::Trigger {
                parameter: parameter.into(),
            }],
            None,
            crossfade,
        )
    }

    /// Adds a transition between registered states. `from = None` matches any other state.
    /// `exit_time` uses clip lengths, and a zero `crossfade` cuts to the destination.
    pub fn add_transition(
        &mut self,
        from: Option<&str>,
        to: &str,
        conditions: impl IntoIterator<Item = AnimCondition>,
        exit_time: Option<f32>,
        crossfade: Duration,
    ) -> Result<&mut Self, AnimationGraphError> {
        let from = from
            .map(|name| self.index(name).map(TransitionSource::State))
            .transpose()?
            .unwrap_or_default();
        self.transitions.push(StateTransition {
            from,
            to: self.index(to)?,
            conditions: conditions.into_iter().collect(),
            exit_time,
            crossfade,
        });
        Ok(self)
    }

    /// Selects the initial state and returns a node for a graph root or a nested graph.
    /// The graph validates conditions and playback values when it is compiled.
    pub fn build(self, initial: &str) -> Result<AnimationNode<C>, AnimationGraphError> {
        Ok(AnimationNode::StateMachine(StateMachineNode {
            initial: self.index(initial)?,
            states: self.states,
            aliases: self.aliases,
            transitions: self.transitions,
        }))
    }

    fn index(&self, name: &str) -> Result<usize, AnimationGraphError> {
        self.indices
            .get(name)
            .copied()
            .ok_or_else(|| AnimationGraphError::UnknownState(name.into()))
    }
}

#[cfg(test)]
mod tests {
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
}
