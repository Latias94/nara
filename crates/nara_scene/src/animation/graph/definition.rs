use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use nara_asset::{Handle, model::ModelAsset};
use nara_core::{EntityUuid, Vec2};

use super::AnimationGraphError;
use crate::animation::{PropertyAnimationClip, PropertyPlaybackMode};

pub(super) const MAX_NODES: usize = 1024;
pub(super) const MAX_PARAMETERS: usize = 1024;
pub(super) const MAX_TRANSITIONS: usize = 4096;
pub(super) const MAX_CONDITIONS: usize = 128;
pub(super) const MAX_MASK_JOINTS: usize = 4096;
pub(super) const MAX_STATE_EVENTS: usize = 128;
pub(super) const MAX_NAME_BYTES: usize = 256;
pub(super) const MAX_DEPTH: usize = 32;

/// A named runtime parameter. A trigger starts clear and stays set until a transition uses it.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum AnimParam {
    Bool(bool),
    Float(f32),
    Int(i32),
    Trigger,
}

impl AnimParam {
    pub(super) fn same_kind(self, other: Self) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }

    pub(super) fn is_finite(self) -> bool {
        !matches!(self, Self::Float(value) if !value.is_finite())
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct AnimParameter {
    pub name: String,
    pub default: AnimParam,
}

impl AnimParameter {
    pub fn new(name: impl Into<String>, default: AnimParam) -> Self {
        Self {
            name: name.into(),
            default,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum AnimComparison {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

impl AnimComparison {
    #[cfg(feature = "runtime")]
    pub(super) fn test<T: PartialOrd>(self, left: T, right: T) -> bool {
        match self {
            Self::Equal => left == right,
            Self::NotEqual => left != right,
            Self::Less => left < right,
            Self::LessOrEqual => left <= right,
            Self::Greater => left > right,
            Self::GreaterOrEqual => left >= right,
        }
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub enum AnimCondition {
    Bool {
        parameter: String,
        value: bool,
    },
    Float {
        parameter: String,
        comparison: AnimComparison,
        value: f32,
    },
    Int {
        parameter: String,
        comparison: AnimComparison,
        value: i32,
    },
    Trigger {
        parameter: String,
    },
}

/// One immutable clip reference with a per-node playback policy.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct ClipNode<C = Handle<PropertyAnimationClip>> {
    pub clip: C,
    /// `None` plays the clip's authored mode.
    #[cfg_attr(feature = "authoring", serde(default))]
    pub mode: Option<PropertyPlaybackMode>,
    #[cfg_attr(feature = "authoring", serde(default = "default_clip_speed"))]
    pub speed: f32,
    /// Reflect local translations and rotations across the rig's X plane.
    #[cfg_attr(feature = "authoring", serde(default))]
    pub mirror: bool,
}

impl<C> ClipNode<C> {
    pub const fn new(clip: C) -> Self {
        Self {
            clip,
            mode: None,
            speed: 1.0,
            mirror: false,
        }
    }

    #[must_use]
    pub const fn with_mode(mut self, mode: PropertyPlaybackMode) -> Self {
        self.mode = Some(mode);
        self
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct Blend1DNode<C = Handle<PropertyAnimationClip>> {
    pub parameter: String,
    /// Finite, distinct coordinates in ascending order.
    pub samples: Vec<(f32, AnimationNode<C>)>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub time_sync: BlendTimeSync,
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct Blend2DNode<C = Handle<PropertyAnimationClip>> {
    pub x_parameter: String,
    pub y_parameter: String,
    /// Finite, distinct points. Outside the hull, sampling projects onto its nearest edge.
    pub samples: Vec<(Vec2, AnimationNode<C>)>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub time_sync: BlendTimeSync,
}

/// Clock policy for a blend space.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum BlendTimeSync {
    /// Each child advances at its own speed while it contributes to the blend.
    #[default]
    Independent,
    /// Direct clip children share normalized phase. Their weighted playback periods set the
    /// rate. A stopped or zero-length clip can contribute a stationary pose.
    Phase,
}

/// Selects the authored joints affected by a layer, including their indexed morph fields.
#[derive(Clone, Debug, Default)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct BoneMask {
    #[cfg_attr(
        feature = "authoring",
        serde(default, deserialize_with = "deserialize_mask_joints")
    )]
    pub(super) joints: BTreeMap<EntityUuid, f32>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub(super) owner: f32,
}

#[cfg(feature = "authoring")]
fn deserialize_mask_joints<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<EntityUuid, f32>, D::Error> {
    use serde::de::{Error, MapAccess, Visitor};

    struct Joints;

    impl<'de> Visitor<'de> for Joints {
        type Value = BTreeMap<EntityUuid, f32>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of unique joint UUIDs to bone weights")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut joints = BTreeMap::new();
            while let Some((joint, weight)) = map.next_entry()? {
                if joints.insert(joint, weight).is_some() {
                    return Err(A::Error::custom(format_args!(
                        "duplicate bone mask joint {joint}"
                    )));
                }
                if joints.len() > MAX_MASK_JOINTS {
                    return Err(A::Error::custom("too many bone mask joints"));
                }
            }
            Ok(joints)
        }
    }

    deserializer.deserialize_map(Joints)
}

impl BoneMask {
    pub fn new(joints: impl IntoIterator<Item = EntityUuid>) -> Self {
        Self {
            joints: joints.into_iter().map(|joint| (joint, 1.0)).collect(),
            owner: 0.0,
        }
    }

    /// Builds a full-weight mask for the named model node and all of its descendants.
    #[must_use]
    pub fn from_subtree(model: &ModelAsset, root: EntityUuid) -> Option<Self> {
        let nodes = model.nodes();
        let root = nodes.iter().position(|node| node.id == root)?;
        let mut children = vec![Vec::new(); nodes.len()];
        for (index, node) in nodes.iter().enumerate() {
            if let Some(parent) = node.parent {
                children[parent as usize].push(index);
            }
        }
        let mut pending = vec![root];
        let mut mask = Self::default();
        while let Some(index) = pending.pop() {
            mask.joints.insert(nodes[index].id, 1.0);
            pending.extend(children[index].iter().copied());
        }
        Some(mask)
    }

    /// Sets a joint's contribution to a value in `0..=1`. Zero excludes the joint.
    pub fn with_joint_weight(
        mut self,
        joint: EntityUuid,
        weight: f32,
    ) -> Result<Self, AnimationGraphError> {
        if !(0.0..=1.0).contains(&weight) {
            return Err(AnimationGraphError::InvalidBoneWeight);
        }
        self.joints.insert(joint, weight);
        Ok(self)
    }

    #[must_use]
    pub const fn with_owner(mut self) -> Self {
        self.owner = 1.0;
        self
    }

    #[must_use]
    pub fn weight(&self, target: Option<EntityUuid>) -> f32 {
        target.map_or(self.owner, |id| {
            self.joints.get(&id).copied().unwrap_or_default()
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum LayerMode {
    /// Adds the layer's change relative to its time-zero sample.
    /// `Transform3d` scale multiplies by the blended change in magnitude.
    Additive,
    Override,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum LayerWeight {
    Constant(f32),
    /// A float parameter clamped to `0..=1`.
    Parameter(String),
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct AddLayerNode<C = Handle<PropertyAnimationClip>> {
    pub base: Box<AnimationNode<C>>,
    pub layer: Box<AnimationNode<C>>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub mask: Option<BoneMask>,
    pub mode: LayerMode,
    pub weight: LayerWeight,
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct AnimationState<C = Handle<PropertyAnimationClip>> {
    pub name: String,
    pub node: AnimationNode<C>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub on_enter: Vec<String>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub on_exit: Vec<String>,
}

impl<C> AnimationState<C> {
    pub fn new(name: impl Into<String>, node: AnimationNode<C>) -> Self {
        Self {
            name: name.into(),
            node,
            on_enter: Vec::new(),
            on_exit: Vec::new(),
        }
    }
}

/// Named, nonempty set of state indices local to one machine.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct StateAlias {
    pub name: String,
    pub states: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum TransitionSource {
    /// Any state other than the destination.
    #[default]
    Any,
    State(usize),
    Alias(usize),
}

#[cfg(feature = "authoring")]
fn default_clip_speed() -> f32 {
    1.0
}

#[cfg(feature = "authoring")]
fn duration_ns<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    serde::Deserialize::deserialize(deserializer).map(Duration::from_nanos)
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct StateTransition {
    #[cfg_attr(feature = "authoring", serde(default))]
    pub from: TransitionSource,
    pub to: usize,
    /// All conditions must match, in addition to the optional exit time.
    #[cfg_attr(feature = "authoring", serde(default))]
    pub conditions: Vec<AnimCondition>,
    /// Minimum state age in clip lengths, including values above one for looping states.
    /// An independent blend uses its longest contributing child. A phase-synchronized blend
    /// accumulates cycles using its weighted period during each state activation. Resuming an
    /// outgoing state's clip phase starts a new exit clock. A layer uses its base.
    #[cfg_attr(feature = "authoring", serde(default))]
    pub exit_time: Option<f32>,
    /// A zero-duration cut starts the destination from the beginning. A crossfade can
    /// resume a destination that still contributes to the current mixture.
    #[cfg_attr(
        feature = "authoring",
        serde(default, rename = "crossfade_ns", deserialize_with = "duration_ns")
    )]
    pub crossfade: Duration,
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct StateMachineNode<C = Handle<PropertyAnimationClip>> {
    pub initial: usize,
    pub states: Vec<AnimationState<C>>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub aliases: Vec<StateAlias>,
    /// Takes the earliest eligible transition, with ties ordered by declaration. Rules without
    /// a positive exit time are considered on the first visit in each update. Timed exits can
    /// advance multiple states. An interruption starts from the current mixture of states.
    #[cfg_attr(feature = "authoring", serde(default))]
    pub transitions: Vec<StateTransition>,
}

/// Each placement owns its playback state. Several placements can share the same clip handle.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub enum AnimationNode<C = Handle<PropertyAnimationClip>> {
    Clip(ClipNode<C>),
    Blend1D(Blend1DNode<C>),
    Blend2D(Blend2DNode<C>),
    AddLayer(AddLayerNode<C>),
    StateMachine(StateMachineNode<C>),
}

impl<C> From<ClipNode<C>> for AnimationNode<C> {
    fn from(node: ClipNode<C>) -> Self {
        Self::Clip(node)
    }
}

#[derive(Debug)]
pub(super) struct GraphData<C, S> {
    pub(super) parameters: Vec<AnimParameter>,
    pub(super) nodes: Vec<NodeEntry<C, S>>,
}

#[derive(Debug)]
pub(super) struct NodeEntry<C, S> {
    pub(super) kind: Node<C, S>,
    /// The first slot in this subtree. The node itself follows its children.
    pub(super) start: usize,
}

#[derive(Debug)]
pub(super) enum Node<C, S> {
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

#[derive(Debug)]
pub(super) enum Weight {
    Constant(f32),
    Parameter(usize),
}

#[derive(Debug)]
pub(super) struct State {
    pub(super) name: String,
    pub(super) node: usize,
    pub(super) on_enter: Vec<String>,
    pub(super) on_exit: Vec<String>,
}

#[derive(Debug)]
pub(super) struct Machine {
    pub(super) initial: usize,
    pub(super) states: Vec<State>,
    pub(super) aliases: Vec<StateAlias>,
    pub(super) transitions: Vec<Transition>,
}

#[derive(Debug)]
pub(super) struct Transition {
    pub(super) from: TransitionSource,
    pub(super) to: usize,
    pub(super) conditions: Vec<Condition>,
    pub(super) exit_time: Option<f32>,
    pub(super) crossfade: Duration,
}

#[derive(Debug)]
pub(super) struct Condition {
    pub(super) parameter: usize,
    pub(super) comparison: AnimComparison,
    pub(super) value: AnimParam,
}

use AnimationGraphError::InvalidGraph;

impl<C, S> GraphData<C, S> {
    pub(super) fn root(&self) -> usize {
        self.nodes.len() - 1
    }

    #[cfg(any(feature = "authoring", feature = "runtime"))]
    pub(super) fn parameter(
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
    pub(super) fn compile<I>(
        root: AnimationNode<I>,
        mut parameters: Vec<AnimParameter>,
        clip: impl Fn(I) -> C,
        space: impl Fn(Vec<Vec2>) -> Result<S, AnimationGraphError>,
        point_count: impl Fn(&S) -> usize,
    ) -> Result<Self, AnimationGraphError> {
        parameters.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let mut data = Self {
            parameters,
            nodes: Vec::new(),
        };
        data.compile_node(root, 1, &clip, &space)?;
        data.validate(point_count)?;
        Ok(data)
    }

    #[cfg(feature = "cooked")]
    pub(super) fn from_nodes(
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
    pub(super) fn map<D, T, E>(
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
