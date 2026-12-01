//! Headless composition of property clips for 3D rigs and morph targets.

mod blend_space;
mod definition;
mod playback;
mod pose;
mod root_motion;
#[cfg(test)]
mod tests;

use std::time::Duration;

use bevy_ecs::{entity::Entity, message::Message};
use nara_asset::Handle;

use super::{PropertyAnimationClip, PropertyAnimationError};

pub use definition::{
    AddLayerNode, AnimComparison, AnimCondition, AnimParam, AnimParameter, AnimationGraph,
    AnimationNode, AnimationState, Blend1DNode, Blend2DNode, BlendTimeSync, BoneMask, ClipNode,
    LayerMode, LayerWeight, StateMachineNode, StateTransition,
};
pub use playback::AnimationGraphPlayer;
pub use root_motion::{RootMotion3d, RootMotionDelta, RootMotionMode};

pub(super) use playback::{advance_fixed, advance_virtual};

/// An authored clip marker crossed by an active graph node.
#[derive(Clone, Debug, PartialEq, Eq, Message)]
pub struct AnimationEvent {
    pub entity: Entity,
    pub clip: Handle<PropertyAnimationClip>,
    pub marker_name: String,
    /// The marker's authored time within the clip.
    pub time: Duration,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AnimationGraphError {
    #[error("invalid animation graph: {0}")]
    InvalidGraph(&'static str),
    #[error("unknown animation parameter or mismatched type for '{0}'")]
    Parameter(String),
    #[error("invalid value for animation parameter '{0}'")]
    ParameterValue(String),
    #[error("animation marker threshold must be in 0..=1")]
    InvalidMarkerThreshold,
    #[error("bone mask weight must be in 0..=1")]
    InvalidBoneWeight,
    #[error("animation graph exceeded the transition limit in one update")]
    TransitionLimit,
    #[error("graph animation clip {0:?} failed to load")]
    FailedClip(Handle<PropertyAnimationClip>),
    #[error("animation graph asset failed to load")]
    FailedGraph,
    #[error("graph animation produced a nonfinite value")]
    NonFiniteSample,
    #[error("animation layer cannot read the rest pose for '{component}.{path}'")]
    MissingRestPose {
        component: nara_reflect::ComponentTypeId,
        path: nara_reflect::ComponentFieldPath,
    },
    #[error("animation graph cannot apply custom property writer for '{0}' transactionally")]
    CustomPropertyWriter(nara_reflect::ComponentTypeId),
    #[error("root motion requires whole translation and rotation tracks")]
    PartialRootTrack,
    #[error("the root motion hierarchy has an invalid local transform or parent link")]
    InvalidRootMotionBasis,
    #[error("animation graph property sample: {0}")]
    Property(#[from] PropertyAnimationError),
}
