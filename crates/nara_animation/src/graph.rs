//! Headless composition of property clips for 3D rigs and morph targets.

mod blend_space;
#[cfg(feature = "cooked")]
mod cooked;
mod definition;
#[cfg(feature = "authoring")]
mod edit;
#[cfg(feature = "authoring")]
pub use edit::*;
#[cfg(feature = "authoring")]
pub mod preview;
#[cfg(all(feature = "authoring", feature = "runtime"))]
pub use preview::{AnimationGraphPreviewSession, AnimationGraphPreviewSnapshot};
#[cfg(all(test, feature = "runtime"))]
#[path = "../tests/support/animation_graph.rs"]
mod fixtures;
#[cfg(feature = "runtime")]
mod loader;
#[cfg(feature = "runtime")]
mod playback;
#[cfg(feature = "runtime")]
mod pose;
#[cfg(feature = "runtime")]
mod root_motion;
#[cfg(feature = "authoring")]
mod source;
mod state_machine;

#[cfg(feature = "runtime")]
use std::time::Duration;

#[cfg(feature = "runtime")]
use nara_app::SimClock;
#[cfg(feature = "runtime")]
use nara_asset::Handle;
#[cfg(feature = "runtime")]
use nara_ecs::{Entity, Message};

#[cfg(feature = "runtime")]
use super::{PropertyAnimationClip, PropertyAnimationError};

#[cfg(feature = "cooked")]
pub use cooked::CookedAnimationGraph;
pub use definition::{
    AddLayerNode, AnimComparison, AnimCondition, AnimParam, AnimParameter, AnimationNode,
    AnimationState, Blend1DNode, Blend2DNode, BlendTimeSync, BoneMask, ClipNode, LayerMode,
    LayerWeight, StateAlias, StateMachineNode, StateTransition, TransitionSource,
};
#[cfg(feature = "runtime")]
pub use loader::{AnimationGraph, AnimationGraphAssetLoader, AnimationGraphLoaderError};
#[cfg(feature = "runtime")]
pub use playback::{AnimationGraphPlayer, AnimationMachine};
#[cfg(feature = "runtime")]
pub use root_motion::{AnimationRootMotionSet, RootMotion3d, RootMotionDelta, RootMotionMode};
#[cfg(feature = "authoring")]
pub use source::{
    AnimationGraphSource, MAX_ANIMATION_GRAPH_SOURCE_BYTES, SpatialGraphMigrationError,
};
pub use state_machine::StateMachineBuilder;

#[cfg(feature = "runtime")]
pub(super) use playback::{advance_fixed, advance_frame};
#[cfg(feature = "runtime")]
pub(super) use root_motion::publish_fixed_root_motion;

/// Identifies one activation of a clip node in an animation graph player.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AnimationPlayId(SimClock, u64);

#[cfg(feature = "runtime")]
impl AnimationPlayId {
    fn allocate(clock: SimClock, last: &mut u64) -> Self {
        *last = last.checked_add(1).expect("animation play IDs exhausted");
        Self(clock, *last)
    }
}

/// A baked or overlay clip marker crossed by an active graph node.
#[cfg(feature = "runtime")]
#[derive(Clone, Debug, PartialEq, Eq, Message)]
pub struct AnimationEvent {
    pub entity: Entity,
    pub clip: Handle<PropertyAnimationClip>,
    pub clock: SimClock,
    pub play_id: AnimationPlayId,
    pub marker_name: String,
    /// The marker's authored time within the clip.
    pub time: Duration,
}

/// An event from a committed state activation or transition.
#[cfg(feature = "runtime")]
#[derive(Clone, Debug, PartialEq, Eq, Message)]
pub struct AnimationStateEvent {
    pub entity: Entity,
    pub clock: SimClock,
    pub state: String,
    pub kind: AnimationStateEventKind,
    pub name: String,
}

#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimationStateEventKind {
    Enter,
    Exit,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
#[derive(Clone)]
pub enum AnimationGraphError {
    #[error("invalid animation graph: {0}")]
    InvalidGraph(&'static str),
    #[error("invalid animation state name '{0}'")]
    InvalidStateName(String),
    #[error("duplicate animation state '{0}'")]
    DuplicateState(String),
    #[error("unknown animation state '{0}'")]
    UnknownState(String),
    #[error("unknown animation state machine '{0}'")]
    UnknownMachine(String),
    #[error("unknown animation parameter or mismatched type for '{0}'")]
    Parameter(String),
    #[error("invalid value for animation parameter '{0}'")]
    ParameterValue(String),
    #[cfg(feature = "authoring")]
    #[error("animation graph source exceeds the byte limit")]
    SourceTooLarge,
    #[cfg(feature = "authoring")]
    #[error("animation graph RON: {0}")]
    Source(#[from] ron::error::SpannedError),
    #[cfg(feature = "authoring")]
    #[error("animation graph export: {0}")]
    Export(#[from] ron::Error),
    #[cfg(feature = "cooked")]
    #[error("invalid cooked animation graph: {0}")]
    InvalidCooked(&'static str),
    #[cfg(feature = "cooked")]
    #[error("unsupported NAGR version {0}")]
    UnsupportedVersion(u16),
    #[error("animation marker threshold must be in 0..=1")]
    InvalidMarkerThreshold,
    #[error("bone mask weight must be in 0..=1")]
    InvalidBoneWeight,
    #[error("animation graph exceeded the transition limit in one update")]
    TransitionLimit,
    #[cfg(feature = "runtime")]
    #[error("graph animation clip {0:?} failed to load")]
    FailedClip(Handle<PropertyAnimationClip>),
    #[cfg(feature = "runtime")]
    #[error("animation graph asset failed to load: {0}")]
    FailedGraph(String),
    #[cfg(feature = "runtime")]
    #[error("animation graph reload is waiting for a clip or target")]
    ReloadPending,
    #[cfg(feature = "runtime")]
    #[error("requesting animation graph clip {reference}: {source}")]
    ClipDependency {
        reference: nara_asset::AssetProductRef,
        source: nara_asset::AssetError,
    },
    #[error("graph animation produced a nonfinite value")]
    NonFiniteSample,
    #[cfg(feature = "runtime")]
    #[error("animation pose targets changed during commit")]
    PoseCommitInterrupted,
    #[error("animation layer cannot read the rest pose for '{component}.{path}'")]
    MissingRestPose {
        component: nara_reflect::ComponentTypeId,
        path: nara_reflect::ComponentFieldPath,
    },
    #[error("root motion requires whole translation and rotation tracks")]
    PartialRootTrack,
    #[error("root motion cannot extract rotation track {0}")]
    UnsupportedRootRotationTrack(nara_reflect::ComponentFieldPath),
    #[error("the root motion hierarchy has an invalid local transform or parent link")]
    InvalidRootMotionBasis,
    #[cfg(feature = "runtime")]
    #[error("animation graph property sample: {0}")]
    Property(#[from] PropertyAnimationError),
}
