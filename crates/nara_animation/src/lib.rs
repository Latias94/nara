//! Headless property animation over the same field paths used by scene authoring.

#[cfg(all(test, feature = "runtime"))]
extern crate self as nara_animation;

mod clip;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub mod graph;
#[cfg(feature = "runtime")]
mod player;
#[cfg(feature = "runtime")]
mod targets;
pub mod timeline;
#[cfg(feature = "runtime")]
mod tween;

pub use clip::*;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use nara_scene_data::AnimationTargetBindings;
#[cfg(feature = "runtime")]
pub use nara_scene_data::AnimationTargetScope;
#[cfg(feature = "runtime")]
pub use player::{
    AnimationClock, AnimationHydrationSet, AnimationPlayer, AnimationPlugin, AnimationSet,
    PreparedPropertyWrite, PropertyAnimationError, PropertyAnimationEvent, PropertyAppliers,
    ReadPropertyRest, SPRITE_COMPONENT_ID, validate_prepared_animation, validate_schema_keyframe,
};
#[cfg(feature = "runtime")]
pub use targets::AnimationTargetEntities;
#[cfg(feature = "runtime")]
pub use tween::{Tween2d, Tween3d, TweenFinished, TweenPlugin, TweenRepeat, TweenSequence, Tweens};

/// Common types for authoring clips, graphs, tweens, and timelines.
pub mod prelude {
    pub use crate::timeline::{
        ActivationInterval, AudioCueMarker, CameraCutMarker, SignalMarker, TimelineAsset,
        TimelineInterpolation, TimelineKeyframe, TimelineTarget, TimelineTrack,
    };
    #[cfg(feature = "runtime")]
    pub use crate::{
        AnimationClock, AnimationPlayer, AnimationPlugin, AnimationTargetEntities,
        AnimationTargetScope, PropertyAnimationEvent, Tween2d, Tween3d, TweenFinished, TweenPlugin,
        TweenRepeat, TweenSequence, Tweens,
        graph::{
            AnimationEvent, AnimationGraph, AnimationGraphPlayer, AnimationStateEvent,
            AnimationStateEventKind, RootMotion3d, RootMotionDelta, RootMotionMode,
        },
        timeline::{
            TimelineActivationEvent, TimelineAudioCueEvent, TimelineBindings,
            TimelineCameraCutEvent, TimelineClock, TimelineFinished, TimelineLoopMode,
            TimelinePlaybackState, TimelinePlayer, TimelinePlugin, TimelineSignalEvent,
        },
    };
    #[cfg(any(feature = "authoring", feature = "cooked"))]
    pub use crate::{
        AnimationTargetBindings,
        graph::{
            AddLayerNode, AnimComparison, AnimCondition, AnimParam, AnimParameter,
            AnimationGraphError, AnimationNode, AnimationState, Blend1DNode, Blend2DNode,
            BlendTimeSync, BoneMask, ClipNode, LayerMode, LayerWeight, StateAlias,
            StateMachineBuilder, StateMachineNode, StateTransition, TransitionSource,
        },
    };
    pub use crate::{
        Easing, KeyframeValue, PropertyAnimationClip, PropertyAnimationClipError, PropertyKeyframe,
        PropertyMarker, PropertyPlaybackMode, PropertyTangents, PropertyTrack,
    };
}
