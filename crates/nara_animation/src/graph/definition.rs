use std::{collections::BTreeMap, time::Duration};

use nara_asset::{Handle, model::ModelAsset};
use nara_core::{EntityUuid, Vec2};

use super::AnimationGraphError;

mod compiled;

use crate::{PropertyAnimationClip, PropertyPlaybackMode};
#[cfg(feature = "cooked")]
pub(super) use compiled::{Condition, Machine, State, Transition};
pub(super) use compiled::{GraphData, Node, Weight};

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
#[cfg_attr(feature = "authoring", derive(serde::Deserialize, serde::Serialize))]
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
    derive(serde::Deserialize, serde::Serialize),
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
#[cfg_attr(feature = "authoring", derive(serde::Deserialize, serde::Serialize))]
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
    derive(serde::Deserialize, serde::Serialize),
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
    derive(serde::Deserialize, serde::Serialize),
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

    #[must_use]
    pub const fn with_speed(mut self, speed: f32) -> Self {
        self.speed = speed;
        self
    }

    #[must_use]
    pub const fn with_mirror(mut self, mirror: bool) -> Self {
        self.mirror = mirror;
        self
    }
}

#[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
impl ClipNode<super::GraphClipHandle> {
    /// Builds a graph clip node referencing a compressed `prepose` [`crate::SkeletalClipAsset`].
    #[must_use]
    pub const fn skeletal(clip: Handle<crate::SkeletalClipAsset>) -> Self {
        Self::new(super::GraphClipHandle::Skeletal(clip))
    }

    /// Builds a graph clip node referencing an `NPAN` [`PropertyAnimationClip`].
    #[must_use]
    pub const fn property(clip: Handle<PropertyAnimationClip>) -> Self {
        Self::new(super::GraphClipHandle::Property(clip))
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize, serde::Serialize),
    serde(deny_unknown_fields)
)]
pub struct Blend1DNode<C = Handle<PropertyAnimationClip>> {
    pub parameter: String,
    /// Finite, distinct coordinates in ascending order.
    pub samples: Vec<(f32, AnimationNode<C>)>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub time_sync: BlendTimeSync,
}

impl<C> Blend1DNode<C> {
    #[must_use]
    pub fn new(parameter: impl Into<String>) -> Self {
        Self {
            parameter: parameter.into(),
            samples: Vec::new(),
            time_sync: BlendTimeSync::Independent,
        }
    }

    /// Inserts a sample by coordinate. Graph compilation validates distinct, finite coordinates.
    #[must_use]
    pub fn sample(mut self, coordinate: f32, node: impl Into<AnimationNode<C>>) -> Self {
        let index = self
            .samples
            .partition_point(|(value, _)| value.total_cmp(&coordinate).is_lt());
        self.samples.insert(index, (coordinate, node.into()));
        self
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize, serde::Serialize),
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
#[cfg_attr(feature = "authoring", derive(serde::Deserialize, serde::Serialize))]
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
    derive(serde::Deserialize, serde::Serialize),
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
#[cfg_attr(feature = "authoring", derive(serde::Deserialize, serde::Serialize))]
pub enum LayerMode {
    /// Adds the layer's change relative to its time-zero sample.
    /// `Transform` scale multiplies by the blended change in magnitude.
    Additive,
    Override,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize, serde::Serialize))]
pub enum LayerWeight {
    Constant(f32),
    /// A float parameter clamped to `0..=1`.
    Parameter(String),
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize, serde::Serialize),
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
    derive(serde::Deserialize, serde::Serialize),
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
    derive(serde::Deserialize, serde::Serialize),
    serde(deny_unknown_fields)
)]
pub struct StateAlias {
    pub name: String,
    pub states: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize, serde::Serialize))]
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
    derive(serde::Deserialize, serde::Serialize),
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
        serde(
            default,
            rename = "crossfade_ns",
            deserialize_with = "duration_ns",
            serialize_with = "serialize_ns"
        )
    )]
    pub crossfade: Duration,
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize, serde::Serialize),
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
    derive(serde::Deserialize, serde::Serialize),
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

#[cfg(feature = "authoring")]
fn serialize_ns<S: serde::Serializer>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u64(
        value
            .as_nanos()
            .try_into()
            .map_err(serde::ser::Error::custom)?,
    )
}
