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
#[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
pub use loader::GraphClipHandle;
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
pub(super) use playback::advance;
#[cfg(feature = "runtime")]
pub(super) use root_motion::publish_fixed_root_motion;

/// Role of a node inside a named BlendSpace sync group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize, serde::Serialize))]
pub enum SyncGroupRole {
    /// Highest-influence active member leads the group clock; all others follow its phase.
    #[default]
    Auto,
    /// Explicitly leads the named sync group's cycle clock whenever active.
    Leader,
    /// Always follows the active leader's normalized foot-cycle phase.
    Follower,
}

/// Binding of a blend space or clip slot to a named phase-aligned sync group.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize, serde::Serialize))]
pub struct SyncGroupBinding {
    pub group: String,
    pub role: SyncGroupRole,
}

impl SyncGroupBinding {
    #[must_use]
    pub fn new(group: impl Into<String>, role: SyncGroupRole) -> Self {
        Self {
            group: group.into(),
            role,
        }
    }
}

/// Time interval on a clip that emits rollback-safe `Begin` / `Tick` / `End` state events.
#[cfg(feature = "runtime")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnimNotifyStateWindow {
    pub name: String,
    pub start: Duration,
    pub end: Duration,
}

#[cfg(feature = "runtime")]
impl AnimNotifyStateWindow {
    #[must_use]
    pub fn new(name: impl Into<String>, start: Duration, end: Duration) -> Self {
        Self {
            name: name.into(),
            start,
            end,
        }
    }
}

/// Lifecycle phase of a rollback-safe [`AnimNotifyStateEvent`].
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnimNotifyStatePhase {
    Begin,
    Tick,
    End,
}

/// Rollback-safe animation notify state event emitted for [`AnimNotifyStateWindow`] intervals.
#[cfg(feature = "runtime")]
#[derive(Clone, Debug, PartialEq, Message)]
pub struct AnimNotifyStateEvent {
    pub entity: Entity,
    pub clock: SimClock,
    pub play_id: AnimationPlayId,
    pub name: String,
    pub phase: AnimNotifyStatePhase,
    /// Clip-relative playback position when the phase fired.
    pub clip_time: Duration,
    /// Normalized progress within `[start, end]` in `0.0..=1.0`.
    pub normalized_time: f32,
}

/// Update Rate Optimization (URO) cadence for decimating pose evaluation on distant or
/// offscreen characters while keeping clocks, state transitions, notify events, sync groups,
/// and Root Motion 100% deterministic.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnimationUpdateCadence {
    /// Refresh the display pose once every `eval_interval` ticks (`>= 1`).
    pub eval_interval: u32,
    /// Deterministic tick phase offset to stagger crowd updates across frames.
    pub phase_offset: u32,
    /// Skip presentation updates. Fixed ECS and skin poses still advance every tick.
    pub offscreen: bool,
}

#[cfg(feature = "runtime")]
impl Default for AnimationUpdateCadence {
    fn default() -> Self {
        Self::EVERY_TICK
    }
}

#[cfg(feature = "runtime")]
impl AnimationUpdateCadence {
    pub const EVERY_TICK: Self = Self {
        eval_interval: 1,
        phase_offset: 0,
        offscreen: false,
    };

    /// Evaluates poses once every `interval` ticks (`interval` is clamped to at least 1).
    #[must_use]
    pub const fn every(interval: u32) -> Self {
        Self {
            eval_interval: if interval == 0 { 1 } else { interval },
            phase_offset: 0,
            offscreen: false,
        }
    }

    #[must_use]
    pub const fn with_phase_offset(mut self, phase_offset: u32) -> Self {
        self.phase_offset = phase_offset;
        self
    }

    #[must_use]
    pub const fn offscreen() -> Self {
        Self {
            eval_interval: 1,
            phase_offset: 0,
            offscreen: true,
        }
    }
}

/// Selects how state-machine transitions blend between outgoing and incoming animations.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum TransitionBlendMode {
    /// Classic dual-sample linear crossfade over the authored transition duration.
    #[default]
    CrossFade,
    /// Single-cut critically damped spring inertialization powered by `afterpose`.
    /// Samples only the destination state after the cut and smoothly decays pose/velocity offsets.
    Inertialize { halflife_secs: f32 },
}

/// Identifies one activation of a clip node in an animation graph player.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AnimationPlayId(SimClock, u64);

#[cfg(feature = "runtime")]
impl AnimationPlayId {
    fn allocate(clock: SimClock, last: &mut u64) -> Result<Self, AnimationGraphError> {
        *last = last
            .checked_add(1)
            .ok_or(AnimationGraphError::InvalidGraph(
                "animation play IDs exhausted",
            ))?;
        Ok(Self(clock, *last))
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
    #[error("invalid animation notify state window: {0}")]
    InvalidNotifyWindow(&'static str),
    #[error("notify scan or event budget exceeded")]
    NotifyBudgetExceeded,
    #[error("invalid sync group binding: {0}")]
    InvalidSyncGroup(&'static str),
    #[error("inertialization halflife must be finite and positive")]
    InvalidInertializeHalflife,
    #[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
    #[error("skeletal animation clip {0:?} failed to load")]
    FailedSkeletalClip(Handle<crate::SkeletalClipAsset>),
    #[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
    #[error("skeletal clip sample error: {0}")]
    SkeletalSample(String),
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
