use std::{collections::BTreeMap, sync::Arc, time::Duration};

use nara_asset::{Handle, model::ModelAsset};
use nara_core::{EntityUuid, Vec2};

use super::{AnimationGraphError, blend_space::BlendSpace2d};
use crate::animation::{PropertyAnimationClip, PropertyPlaybackMode};

const MAX_NODES: usize = 1024;
pub(super) const MAX_DEPTH: usize = 32;

/// A named runtime parameter. A trigger starts clear and stays set until a transition uses it.
#[derive(Clone, Copy, Debug, PartialEq)]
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
pub enum AnimComparison {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

impl AnimComparison {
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
pub struct ClipNode {
    pub clip: Handle<PropertyAnimationClip>,
    /// `None` plays the clip's authored mode.
    pub mode: Option<PropertyPlaybackMode>,
    pub speed: f32,
    /// Reflect local translations and rotations across the rig's X plane.
    pub mirror: bool,
}

impl ClipNode {
    pub const fn new(clip: Handle<PropertyAnimationClip>) -> Self {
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
pub struct Blend1DNode {
    pub parameter: String,
    /// Finite, distinct coordinates in ascending order.
    pub samples: Vec<(f32, AnimationNode)>,
    pub time_sync: BlendTimeSync,
}

#[derive(Clone, Debug)]
pub struct Blend2DNode {
    pub x_parameter: String,
    pub y_parameter: String,
    /// Finite, distinct points. Outside the hull, sampling projects onto its nearest edge.
    pub samples: Vec<(Vec2, AnimationNode)>,
    pub time_sync: BlendTimeSync,
}

/// Clock policy for a blend space.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
pub struct BoneMask {
    joints: BTreeMap<EntityUuid, f32>,
    owner: f32,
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
pub enum LayerMode {
    /// Adds the layer's change relative to its time-zero sample.
    /// `Transform3d` scale multiplies by the blended change in magnitude.
    Additive,
    Override,
}

#[derive(Clone, Debug)]
pub enum LayerWeight {
    Constant(f32),
    /// A float parameter clamped to `0..=1`.
    Parameter(String),
}

#[derive(Clone, Debug)]
pub struct AddLayerNode {
    pub base: Box<AnimationNode>,
    pub layer: Box<AnimationNode>,
    pub mask: Option<BoneMask>,
    pub mode: LayerMode,
    pub weight: LayerWeight,
}

#[derive(Clone, Debug)]
pub struct AnimationState {
    pub name: String,
    pub node: AnimationNode,
}

#[derive(Clone, Debug)]
pub struct StateTransition {
    /// `None` allows the transition from any other state. An explicit transition from a state
    /// to itself restarts that state with a zero-duration crossfade.
    pub from: Option<usize>,
    pub to: usize,
    /// All conditions must match, in addition to the optional exit time.
    pub conditions: Vec<AnimCondition>,
    /// Minimum state age in clip lengths, including values above one for looping states.
    /// An independent blend uses its longest contributing child. A phase-synchronized blend
    /// accumulates cycles using its weighted period during each state activation. Resuming an
    /// outgoing state's clip phase starts a new exit clock. A layer uses its base.
    pub exit_time: Option<f32>,
    /// A zero-duration cut starts the destination from the beginning. A crossfade can
    /// resume a destination that still contributes to the current mixture.
    pub crossfade: Duration,
}

#[derive(Clone, Debug)]
pub struct StateMachineNode {
    pub initial: usize,
    pub states: Vec<AnimationState>,
    /// Takes the earliest eligible transition, with ties ordered by declaration. Rules without
    /// a positive exit time are considered on the first visit in each update. Timed exits can
    /// advance multiple states. An interruption starts from the current mixture of states.
    pub transitions: Vec<StateTransition>,
}

/// Each placement owns its playback state. Several placements can share the same clip handle.
#[derive(Clone, Debug)]
pub enum AnimationNode {
    Clip(ClipNode),
    Blend1D(Blend1DNode),
    Blend2D(Blend2DNode),
    AddLayer(AddLayerNode),
    StateMachine(StateMachineNode),
}

impl From<ClipNode> for AnimationNode {
    fn from(node: ClipNode) -> Self {
        Self::Clip(node)
    }
}

/// A validated, shareable runtime asset. Add it with `nara_asset::add_asset`.
#[derive(Clone, Debug)]
pub struct AnimationGraph(pub(super) Arc<GraphData>);

impl AnimationGraph {
    /// Builds a graph with at most 1,024 nodes and 32 nested levels.
    pub fn new(
        root: AnimationNode,
        parameters: impl IntoIterator<Item = AnimParameter>,
    ) -> Result<Self, AnimationGraphError> {
        let mut parameters: Vec<_> = parameters.into_iter().collect();
        parameters.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        if parameters.iter().any(|parameter| parameter.name.is_empty())
            || parameters
                .windows(2)
                .any(|pair| pair[0].name == pair[1].name)
        {
            return Err(AnimationGraphError::InvalidGraph(
                "parameter names must be nonempty and unique",
            ));
        }
        for parameter in &parameters {
            if !parameter.default.is_finite() {
                return Err(AnimationGraphError::ParameterValue(parameter.name.clone()));
            }
        }
        let mut data = GraphData {
            parameters,
            nodes: Vec::new(),
        };
        data.compile(root, 1)?;
        Ok(Self(Arc::new(data)))
    }

    #[must_use]
    pub fn parameters(&self) -> &[AnimParameter] {
        &self.0.parameters
    }
}

#[derive(Debug)]
pub(super) struct GraphData {
    pub(super) parameters: Vec<AnimParameter>,
    pub(super) nodes: Vec<NodeEntry>,
}

#[derive(Debug)]
pub(super) struct NodeEntry {
    pub(super) kind: Node,
    /// The first index in the subtree. The node itself follows all its children.
    pub(super) start: usize,
}

#[derive(Debug)]
pub(super) enum Node {
    Clip(ClipNode),
    Blend1D {
        parameter: usize,
        positions: Vec<f32>,
        children: Vec<usize>,
        time_sync: BlendTimeSync,
    },
    Blend2D {
        x: usize,
        y: usize,
        space: BlendSpace2d,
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
pub(super) struct Machine {
    pub(super) initial: usize,
    pub(super) states: Vec<(String, usize)>,
    pub(super) transitions: Vec<Transition>,
}

#[derive(Debug)]
pub(super) struct Transition {
    pub(super) from: Option<usize>,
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

impl GraphData {
    pub(super) fn root(&self) -> usize {
        self.nodes.len() - 1
    }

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

    fn compile(&mut self, spec: AnimationNode, depth: usize) -> Result<usize, AnimationGraphError> {
        use AnimationGraphError::InvalidGraph;

        if self.nodes.len() >= MAX_NODES || depth > MAX_DEPTH {
            return Err(InvalidGraph("node count or nesting depth exceeded"));
        }
        let start = self.nodes.len();
        let kind = match spec {
            AnimationNode::Clip(node) => {
                if !node.speed.is_finite() || node.speed < 0.0 {
                    return Err(InvalidGraph("clip speed must be finite and nonnegative"));
                }
                Node::Clip(node)
            }
            AnimationNode::Blend1D(node) => {
                let parameter = self.parameter(&node.parameter, AnimParam::Float(0.0))?;
                let (positions, children): (Vec<_>, Vec<_>) = node.samples.into_iter().unzip();
                if positions.is_empty()
                    || positions.iter().any(|p| !p.is_finite())
                    || positions.windows(2).any(|p| p[0] >= p[1])
                {
                    return Err(InvalidGraph(
                        "1D samples must be finite and strictly increasing",
                    ));
                }
                Node::Blend1D {
                    parameter,
                    positions,
                    children: self.blend_children(children, depth, node.time_sync)?,
                    time_sync: node.time_sync,
                }
            }
            AnimationNode::Blend2D(node) => {
                let x = self.parameter(&node.x_parameter, AnimParam::Float(0.0))?;
                let y = self.parameter(&node.y_parameter, AnimParam::Float(0.0))?;
                let (positions, children): (Vec<_>, Vec<_>) = node.samples.into_iter().unzip();
                let space = BlendSpace2d::new(&positions).ok_or(InvalidGraph(
                    "2D samples must be finite, nonempty and distinct",
                ))?;
                Node::Blend2D {
                    x,
                    y,
                    space,
                    children: self.blend_children(children, depth, node.time_sync)?,
                    time_sync: node.time_sync,
                }
            }
            AnimationNode::AddLayer(node) => {
                let weight = match node.weight {
                    LayerWeight::Constant(value) if (0.0..=1.0).contains(&value) => {
                        Weight::Constant(value)
                    }
                    LayerWeight::Constant(_) => {
                        return Err(InvalidGraph("layer weight must be in 0..=1"));
                    }
                    LayerWeight::Parameter(name) => {
                        Weight::Parameter(self.parameter(&name, AnimParam::Float(0.0))?)
                    }
                };
                Node::Layer {
                    base: self.compile(*node.base, depth + 1)?,
                    layer: self.compile(*node.layer, depth + 1)?,
                    mask: node.mask,
                    mode: node.mode,
                    weight,
                }
            }
            AnimationNode::StateMachine(node) => Node::Machine(self.compile_machine(node, depth)?),
        };
        let index = self.nodes.len();
        if index >= MAX_NODES {
            return Err(InvalidGraph("node count exceeded"));
        }
        self.nodes.push(NodeEntry { kind, start });
        Ok(index)
    }

    fn blend_children(
        &mut self,
        children: Vec<AnimationNode>,
        depth: usize,
        time_sync: BlendTimeSync,
    ) -> Result<Vec<usize>, AnimationGraphError> {
        if time_sync == BlendTimeSync::Phase
            && children
                .iter()
                .any(|child| !matches!(child, AnimationNode::Clip(_)))
        {
            return Err(AnimationGraphError::InvalidGraph(
                "phase synchronization requires direct clip children",
            ));
        }
        children
            .into_iter()
            .map(|node| self.compile(node, depth + 1))
            .collect()
    }

    fn compile_machine(
        &mut self,
        node: StateMachineNode,
        depth: usize,
    ) -> Result<Machine, AnimationGraphError> {
        use AnimationGraphError::InvalidGraph;

        let count = node.states.len();
        if node.initial >= count {
            return Err(InvalidGraph("state machine initial state is absent"));
        }
        let transitions = node
            .transitions
            .into_iter()
            .map(|rule| {
                if rule.from.is_some_and(|from| from >= count) || rule.to >= count {
                    return Err(InvalidGraph("transition has an invalid endpoint"));
                }
                if rule.from == Some(rule.to) && !rule.crossfade.is_zero() {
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
            .collect::<Result<_, _>>()?;
        let mut states = Vec::with_capacity(count);
        for state in node.states {
            if state.name.is_empty() || states.iter().any(|(name, _)| name == &state.name) {
                return Err(InvalidGraph("state names must be nonempty and unique"));
            }
            states.push((state.name, self.compile(state.node, depth + 1)?));
        }
        Ok(Machine {
            initial: node.initial,
            states,
            transitions,
        })
    }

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
}
