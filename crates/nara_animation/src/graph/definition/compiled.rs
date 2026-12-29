#[cfg(feature = "runtime")]
use std::collections::BTreeMap;
use std::{collections::BTreeSet, time::Duration};

#[cfg(any(feature = "authoring", feature = "runtime"))]
use nara_core::Vec2;

use super::{
    AnimComparison, AnimParam, AnimParameter, AnimationGraphError, BlendTimeSync, BoneMask,
    ClipNode, LayerMode, MAX_CONDITIONS, MAX_DEPTH, MAX_MASK_JOINTS, MAX_NAME_BYTES, MAX_NODES,
    MAX_PARAMETERS, MAX_STATE_EVENTS, MAX_TRANSITIONS, StateAlias, TransitionSource,
};
#[cfg(any(feature = "authoring", feature = "runtime"))]
use super::{AnimCondition, AnimationNode, LayerWeight};

#[derive(Clone, Debug)]
pub(in crate::graph) struct GraphData<C, S> {
    pub(in crate::graph) parameters: Vec<AnimParameter>,
    pub(in crate::graph) nodes: Vec<NodeEntry<C, S>>,
    #[cfg(feature = "runtime")]
    pub(in crate::graph) sync_groups: BTreeMap<usize, crate::graph::SyncGroupBinding>,
}

#[derive(Clone, Debug)]
pub(in crate::graph) struct NodeEntry<C, S> {
    pub(in crate::graph) kind: Node<C, S>,
    /// The first slot in this subtree. The node itself follows its children.
    pub(in crate::graph) start: usize,
}

#[derive(Clone, Debug)]
pub(in crate::graph) enum Node<C, S> {
    Clip(ClipNode<C>),
    Blend1D {
        parameter: usize,
        positions: Vec<f32>,
        children: Vec<usize>,
        time_sync: BlendTimeSync,
    },
    Blend2D {
        x: usize,
        y: usize,
        space: S,
        children: Vec<usize>,
        time_sync: BlendTimeSync,
    },
    Layer {
        base: usize,
        layer: usize,
        mask: Option<BoneMask>,
        mode: LayerMode,
        weight: Weight,
    },
    Machine(Machine),
}

#[derive(Clone, Debug)]
pub(in crate::graph) enum Weight {
    Constant(f32),
    Parameter(usize),
}

#[derive(Clone, Debug)]
pub(in crate::graph) struct State {
    pub(in crate::graph) name: String,
    pub(in crate::graph) node: usize,
    pub(in crate::graph) on_enter: Vec<String>,
    pub(in crate::graph) on_exit: Vec<String>,
}

#[derive(Clone, Debug)]
pub(in crate::graph) struct Machine {
    pub(in crate::graph) initial: usize,
    pub(in crate::graph) states: Vec<State>,
    pub(in crate::graph) aliases: Vec<StateAlias>,
    pub(in crate::graph) transitions: Vec<Transition>,
}

#[derive(Clone, Debug)]
pub(in crate::graph) struct Transition {
    pub(in crate::graph) from: TransitionSource,
    pub(in crate::graph) to: usize,
    pub(in crate::graph) conditions: Vec<Condition>,
    pub(in crate::graph) exit_time: Option<f32>,
    pub(in crate::graph) crossfade: Duration,
}

#[derive(Clone, Debug)]
pub(in crate::graph) struct Condition {
    pub(in crate::graph) parameter: usize,
    pub(in crate::graph) comparison: AnimComparison,
    pub(in crate::graph) value: AnimParam,
}

use AnimationGraphError::InvalidGraph;

impl<C, S> GraphData<C, S> {
    pub(in crate::graph) fn root(&self) -> usize {
        self.nodes.len() - 1
    }

    #[cfg(any(feature = "authoring", feature = "runtime"))]
    pub(in crate::graph) fn parameter(
        &self,
        name: &str,
        kind: AnimParam,
    ) -> Result<usize, AnimationGraphError> {
        self.parameters
            .binary_search_by(|parameter| parameter.name.as_str().cmp(name))
            .ok()
            .filter(|&index| self.parameters[index].default.same_kind(kind))
            .ok_or_else(|| AnimationGraphError::Parameter(name.to_owned()))
    }

    #[cfg(any(feature = "authoring", feature = "runtime"))]
    pub(in crate::graph) fn compile<I>(
        root: AnimationNode<I>,
        mut parameters: Vec<AnimParameter>,
        clip: impl Fn(I) -> C,
        space: impl Fn(Vec<Vec2>) -> Result<S, AnimationGraphError>,
        point_count: impl Fn(&S) -> usize,
    ) -> Result<Self, AnimationGraphError> {
        // Bound recursion before any fallible compilation (including parameter lookup).
        // Drain rejected trees by value so dropping the unvisited tail cannot overflow.
        let mut stack = vec![(&root, 1usize)];
        let mut count = 0;
        while let Some((node, depth)) = stack.pop() {
            count += 1;
            if depth > MAX_DEPTH || count > MAX_NODES {
                let mut pending = vec![root];
                while let Some(node) = pending.pop() {
                    match node {
                        AnimationNode::Clip(_) => {}
                        AnimationNode::Blend1D(n) => {
                            pending.extend(n.samples.into_iter().map(|(_, v)| v))
                        }
                        AnimationNode::Blend2D(n) => {
                            pending.extend(n.samples.into_iter().map(|(_, v)| v))
                        }
                        AnimationNode::AddLayer(n) => pending.extend([*n.base, *n.layer]),
                        AnimationNode::StateMachine(n) => {
                            pending.extend(n.states.into_iter().map(|s| s.node))
                        }
                    }
                }
                return Err(InvalidGraph("node count or nesting depth exceeded"));
            }
            let child = |n| (n, depth + 1);
            match node {
                AnimationNode::Clip(_) => {}
                AnimationNode::Blend1D(n) => stack.extend(n.samples.iter().map(|(_, v)| child(v))),
                AnimationNode::Blend2D(n) => stack.extend(n.samples.iter().map(|(_, v)| child(v))),
                AnimationNode::AddLayer(n) => {
                    stack.extend([child(n.base.as_ref()), child(n.layer.as_ref())])
                }
                AnimationNode::StateMachine(n) => {
                    stack.extend(n.states.iter().map(|s| child(&s.node)))
                }
            }
        }
        parameters.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let mut data = Self {
            parameters,
            nodes: Vec::new(),
            #[cfg(feature = "runtime")]
            sync_groups: BTreeMap::new(),
        };
        data.compile_node(root, 1, &clip, &space)?;
        data.validate(point_count)?;
        Ok(data)
    }

    #[cfg(feature = "cooked")]
    pub(in crate::graph) fn from_nodes(
        parameters: Vec<AnimParameter>,
        nodes: Vec<Node<C, S>>,
        point_count: impl Fn(&S) -> usize,
    ) -> Result<Self, AnimationGraphError> {
        let mut data = Self {
            parameters,
            nodes: nodes
                .into_iter()
                .map(|kind| NodeEntry { kind, start: 0 })
                .collect(),
            #[cfg(feature = "runtime")]
            sync_groups: BTreeMap::new(),
        };
        data.validate(point_count)?;
        Ok(data)
    }

    fn validate(&mut self, point_count: impl Fn(&S) -> usize) -> Result<(), AnimationGraphError> {
        if self.parameters.len() > MAX_PARAMETERS
            || self.parameters.iter().any(|p| !valid_name(&p.name))
            || self.parameters.windows(2).any(|p| p[0].name >= p[1].name)
        {
            return Err(InvalidGraph(
                "parameter names must be bounded, nonempty and unique",
            ));
        }
        for parameter in &self.parameters {
            if !parameter.default.is_finite() {
                return Err(AnimationGraphError::ParameterValue(parameter.name.clone()));
            }
        }
        if self.nodes.is_empty() || self.nodes.len() > MAX_NODES {
            return Err(InvalidGraph("invalid node count"));
        }
        let mut depths = Vec::with_capacity(self.nodes.len());
        for index in 0..self.nodes.len() {
            let node = &self.nodes[index].kind;
            let (mut start, mut depth) = (index, 1);
            for child in node.children().rev() {
                if start.checked_sub(1) != Some(child) {
                    return Err(InvalidGraph(
                        "children must be contiguous postorder subtrees",
                    ));
                }
                start = self.nodes[child].start;
                depth = depth.max(depths[child] + 1);
            }
            if depth > MAX_DEPTH {
                return Err(InvalidGraph("node nesting depth exceeded"));
            }
            self.validate_node(node, &point_count)?;
            depths.push(depth);
            self.nodes[index].start = start;
        }
        if self.nodes[self.root()].start != 0 {
            return Err(InvalidGraph("unreachable nodes"));
        }
        Ok(())
    }

    fn validate_node(
        &self,
        node: &Node<C, S>,
        point_count: &impl Fn(&S) -> usize,
    ) -> Result<(), AnimationGraphError> {
        let float = |index| self.parameter_kind(index, AnimParam::Float(0.0));
        match node {
            Node::Clip(clip) if !clip.speed.is_finite() || clip.speed < 0.0 => {
                Err(InvalidGraph("clip speed must be finite and nonnegative"))
            }
            Node::Clip(_) => Ok(()),
            Node::Blend1D {
                parameter,
                positions,
                children,
                time_sync,
            } => {
                float(*parameter)?;
                if positions.len() != children.len()
                    || positions.is_empty()
                    || positions.iter().any(|p| !p.is_finite())
                    || positions.windows(2).any(|p| p[0] >= p[1])
                {
                    return Err(InvalidGraph(
                        "1D samples must be finite and strictly increasing",
                    ));
                }
                self.validate_sync(children, *time_sync)
            }
            Node::Blend2D {
                x,
                y,
                space,
                children,
                time_sync,
            } => {
                float(*x)?;
                float(*y)?;
                if point_count(space) != children.len() || children.is_empty() {
                    return Err(InvalidGraph("2D samples and child counts differ"));
                }
                self.validate_sync(children, *time_sync)
            }
            Node::Layer { mask, weight, .. } => {
                if let Some(mask) = mask
                    && (mask.joints.len() > MAX_MASK_JOINTS
                        || !(0.0..=1.0).contains(&mask.owner)
                        || mask
                            .joints
                            .values()
                            .any(|weight| !(0.0..=1.0).contains(weight)))
                {
                    return Err(AnimationGraphError::InvalidBoneWeight);
                }
                match *weight {
                    Weight::Constant(value) if (0.0..=1.0).contains(&value) => Ok(()),
                    Weight::Constant(_) => Err(InvalidGraph("layer weight must be in 0..=1")),
                    Weight::Parameter(index) => float(index),
                }
            }
            Node::Machine(machine) => self.validate_machine(machine),
        }
    }

    #[cfg(feature = "runtime")]
    pub(in crate::graph) fn validate_group_slot(
        &self,
        slot: usize,
    ) -> Result<(), AnimationGraphError> {
        match self.nodes.get(slot).map(|n| &n.kind) {
            Some(Node::Clip(_)) => Ok(()),
            Some(Node::Blend1D { children, .. } | Node::Blend2D { children, .. }) => self
                .validate_sync(children, BlendTimeSync::Phase)
                .map_err(|_| {
                    AnimationGraphError::InvalidSyncGroup(
                        "synchronized blends require direct clip children",
                    )
                }),
            _ => Err(AnimationGraphError::InvalidSyncGroup(
                "sync groups require a clip or blend space node",
            )),
        }
    }

    fn validate_sync(
        &self,
        children: &[usize],
        time_sync: BlendTimeSync,
    ) -> Result<(), AnimationGraphError> {
        if time_sync == BlendTimeSync::Phase
            && children
                .iter()
                .any(|&index| !matches!(self.nodes[index].kind, Node::Clip(_)))
        {
            return Err(InvalidGraph(
                "phase synchronization requires direct clip children",
            ));
        }
        Ok(())
    }

    fn parameter_kind(&self, index: usize, kind: AnimParam) -> Result<(), AnimationGraphError> {
        if self
            .parameters
            .get(index)
            .is_none_or(|parameter| !parameter.default.same_kind(kind))
        {
            return Err(InvalidGraph("invalid parameter index or kind"));
        }
        Ok(())
    }

    fn validate_machine(&self, machine: &Machine) -> Result<(), AnimationGraphError> {
        let count = machine.states.len();
        if machine.initial >= count
            || machine.aliases.len() > MAX_NODES
            || machine.transitions.len() > MAX_TRANSITIONS
        {
            return Err(InvalidGraph(
                "invalid state machine initial state or table size",
            ));
        }
        let mut names = BTreeSet::new();
        for state in &machine.states {
            if !valid_name(&state.name) || !names.insert(&state.name) {
                return Err(InvalidGraph(
                    "state names must be bounded, nonempty and unique",
                ));
            }
            for events in [&state.on_enter, &state.on_exit] {
                if events.len() > MAX_STATE_EVENTS || events.iter().any(|name| !valid_name(name)) {
                    return Err(InvalidGraph("invalid state event list"));
                }
            }
        }
        for alias in &machine.aliases {
            if !valid_name(&alias.name) || !names.insert(&alias.name) {
                return Err(InvalidGraph(
                    "state alias names must be bounded, nonempty and unique",
                ));
            }
            let mut members = BTreeSet::new();
            if alias.states.is_empty()
                || alias
                    .states
                    .iter()
                    .any(|&state| state >= count || !members.insert(state))
            {
                return Err(InvalidGraph(
                    "state alias members must be nonempty, distinct and valid",
                ));
            }
        }
        for rule in &machine.transitions {
            let includes_destination = match rule.from {
                TransitionSource::Any => false,
                TransitionSource::State(index) if index < count => index == rule.to,
                TransitionSource::Alias(index) if index < machine.aliases.len() => {
                    machine.aliases[index].states.contains(&rule.to)
                }
                _ => return Err(InvalidGraph("invalid transition source")),
            };
            if rule.to >= count || rule.conditions.len() > MAX_CONDITIONS {
                return Err(InvalidGraph(
                    "invalid transition destination or condition count",
                ));
            }
            if includes_destination && !rule.crossfade.is_zero() {
                return Err(InvalidGraph(
                    "a self-transition must have a zero-duration crossfade",
                ));
            }
            if rule
                .exit_time
                .is_some_and(|time| !time.is_finite() || time < 0.0)
            {
                return Err(InvalidGraph(
                    "transition exit time must be finite and nonnegative",
                ));
            }
            for condition in &rule.conditions {
                self.parameter_kind(condition.parameter, condition.value)?;
                if !condition.value.is_finite()
                    || (matches!(condition.value, AnimParam::Bool(_) | AnimParam::Trigger)
                        && condition.comparison != AnimComparison::Equal)
                {
                    return Err(InvalidGraph("invalid transition condition"));
                }
            }
        }
        Ok(())
    }

    #[cfg(any(feature = "authoring", feature = "runtime"))]
    fn compile_node<I>(
        &mut self,
        spec: AnimationNode<I>,
        depth: usize,
        clip: &impl Fn(I) -> C,
        space: &impl Fn(Vec<Vec2>) -> Result<S, AnimationGraphError>,
    ) -> Result<usize, AnimationGraphError> {
        if self.nodes.len() >= MAX_NODES || depth > MAX_DEPTH {
            return Err(InvalidGraph("node count or nesting depth exceeded"));
        }
        let child = |this: &mut Self, child| this.compile_node(child, depth + 1, clip, space);
        let kind = match spec {
            AnimationNode::Clip(node) => Node::Clip(node.map(clip)),
            AnimationNode::Blend1D(node) => {
                let parameter = self.parameter(&node.parameter, AnimParam::Float(0.0))?;
                let (positions, children): (Vec<_>, Vec<_>) = node.samples.into_iter().unzip();
                Node::Blend1D {
                    parameter,
                    positions,
                    children: children
                        .into_iter()
                        .map(|node| child(self, node))
                        .collect::<Result<_, _>>()?,
                    time_sync: node.time_sync,
                }
            }
            AnimationNode::Blend2D(node) => {
                let x = self.parameter(&node.x_parameter, AnimParam::Float(0.0))?;
                let y = self.parameter(&node.y_parameter, AnimParam::Float(0.0))?;
                let (positions, children): (Vec<_>, Vec<_>) = node.samples.into_iter().unzip();
                Node::Blend2D {
                    x,
                    y,
                    space: space(positions)?,
                    children: children
                        .into_iter()
                        .map(|node| child(self, node))
                        .collect::<Result<_, _>>()?,
                    time_sync: node.time_sync,
                }
            }
            AnimationNode::AddLayer(node) => {
                let weight = match node.weight {
                    LayerWeight::Constant(value) => Weight::Constant(value),
                    LayerWeight::Parameter(name) => {
                        Weight::Parameter(self.parameter(&name, AnimParam::Float(0.0))?)
                    }
                };
                Node::Layer {
                    base: child(self, *node.base)?,
                    layer: child(self, *node.layer)?,
                    mask: node.mask,
                    mode: node.mode,
                    weight,
                }
            }
            AnimationNode::StateMachine(node) => {
                let transitions = node
                    .transitions
                    .into_iter()
                    .map(|rule| {
                        let conditions = rule
                            .conditions
                            .into_iter()
                            .map(|condition| self.compile_condition(condition))
                            .collect::<Result<_, _>>()?;
                        Ok(Transition {
                            from: rule.from,
                            to: rule.to,
                            conditions,
                            exit_time: rule.exit_time,
                            crossfade: rule.crossfade,
                        })
                    })
                    .collect::<Result<_, AnimationGraphError>>()?;
                let states = node
                    .states
                    .into_iter()
                    .map(|state| {
                        Ok(State {
                            name: state.name,
                            node: child(self, state.node)?,
                            on_enter: state.on_enter,
                            on_exit: state.on_exit,
                        })
                    })
                    .collect::<Result<_, AnimationGraphError>>()?;
                Node::Machine(Machine {
                    initial: node.initial,
                    states,
                    aliases: node.aliases,
                    transitions,
                })
            }
        };
        let index = self.nodes.len();
        if index >= MAX_NODES {
            return Err(InvalidGraph("node count exceeded"));
        }
        self.nodes.push(NodeEntry { kind, start: 0 });
        Ok(index)
    }

    #[cfg(any(feature = "authoring", feature = "runtime"))]
    fn compile_condition(
        &self,
        condition: AnimCondition,
    ) -> Result<Condition, AnimationGraphError> {
        let (name, comparison, value) = match condition {
            AnimCondition::Bool { parameter, value } => {
                (parameter, AnimComparison::Equal, AnimParam::Bool(value))
            }
            AnimCondition::Float {
                parameter,
                comparison,
                value,
            } => (parameter, comparison, AnimParam::Float(value)),
            AnimCondition::Int {
                parameter,
                comparison,
                value,
            } => (parameter, comparison, AnimParam::Int(value)),
            AnimCondition::Trigger { parameter } => {
                (parameter, AnimComparison::Equal, AnimParam::Trigger)
            }
        };
        if !value.is_finite() {
            return Err(AnimationGraphError::ParameterValue(name));
        }
        Ok(Condition {
            parameter: self.parameter(&name, value)?,
            comparison,
            value,
        })
    }

    #[cfg(any(feature = "cook", feature = "runtime"))]
    pub(in crate::graph) fn map<D, T, E>(
        self,
        clip: impl Fn(C) -> D,
        space: impl Fn(S) -> Result<T, E>,
    ) -> Result<GraphData<D, T>, E> {
        let nodes = self
            .nodes
            .into_iter()
            .map(|entry| {
                let kind = match entry.kind {
                    Node::Clip(node) => Node::Clip(node.map(&clip)),
                    Node::Blend1D {
                        parameter,
                        positions,
                        children,
                        time_sync,
                    } => Node::Blend1D {
                        parameter,
                        positions,
                        children,
                        time_sync,
                    },
                    Node::Blend2D {
                        x,
                        y,
                        space: points,
                        children,
                        time_sync,
                    } => Node::Blend2D {
                        x,
                        y,
                        space: space(points)?,
                        children,
                        time_sync,
                    },
                    Node::Layer {
                        base,
                        layer,
                        mask,
                        mode,
                        weight,
                    } => Node::Layer {
                        base,
                        layer,
                        mask,
                        mode,
                        weight,
                    },
                    Node::Machine(machine) => Node::Machine(machine),
                };
                Ok(NodeEntry {
                    kind,
                    start: entry.start,
                })
            })
            .collect::<Result<_, E>>()?;
        Ok(GraphData {
            parameters: self.parameters,
            nodes,
            #[cfg(feature = "runtime")]
            sync_groups: self.sync_groups,
        })
    }
}

impl<C> ClipNode<C> {
    #[cfg(any(feature = "authoring", feature = "runtime"))]
    fn map<D>(self, convert: &impl Fn(C) -> D) -> ClipNode<D> {
        ClipNode {
            clip: convert(self.clip),
            mode: self.mode,
            speed: self.speed,
            mirror: self.mirror,
        }
    }
}

impl<C, S> Node<C, S> {
    fn children(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        let (samples, states, layer): (&[usize], &[State], _) = match self {
            Self::Blend1D { children, .. } | Self::Blend2D { children, .. } => {
                (children, &[], [None; 2])
            }
            Self::Machine(machine) => (&[], &machine.states, [None; 2]),
            Self::Layer { base, layer, .. } => (&[], &[], [Some(*base), Some(*layer)]),
            Self::Clip(_) => (&[], &[], [None; 2]),
        };
        samples
            .iter()
            .copied()
            .chain(states.iter().map(|state| state.node))
            .chain(layer.into_iter().flatten())
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME_BYTES
}
