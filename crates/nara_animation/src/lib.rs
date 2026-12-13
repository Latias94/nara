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
#[cfg(feature = "runtime")]
pub use nara_app::SimClock;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use nara_scene_data::AnimationTargetBindings;
#[cfg(feature = "runtime")]
pub use nara_scene_data::AnimationTargetScope;
#[cfg(feature = "runtime")]
pub use player::{
    AnimationHydrationSet, AnimationPlayer, AnimationPlugin, AnimationSet, PreparedPropertyWrite,
    PropertyAnimationError, PropertyAnimationEvent, PropertyAppliers, ReadPropertyRest,
    SPRITE_COMPONENT_ID, validate_prepared_animation, validate_schema_keyframe,
};
#[cfg(feature = "runtime")]
pub use targets::AnimationTargetEntities;
#[cfg(feature = "runtime")]
pub use tween::{
    Tween2d, Tween3d, TweenEvent, TweenId, TweenPlugin, TweenRepeat, TweenSequence, Tweens,
};

/// Common types for authoring clips, graphs, tweens, and timelines.
pub mod prelude {
    pub use crate::timeline::{
        ActivationInterval, AudioCueMarker, CameraCutMarker, SignalMarker, TimelineAsset,
        TimelineInterpolation, TimelineKeyframe, TimelineTarget, TimelineTrack,
    };
    #[cfg(feature = "runtime")]
    pub use crate::{
        AnimationHydrationSet, AnimationPlayer, AnimationPlugin, AnimationSet,
        AnimationTargetEntities, AnimationTargetScope, PropertyAnimationEvent, SimClock, Tween2d,
        Tween3d, TweenEvent, TweenId, TweenPlugin, TweenRepeat, TweenSequence, Tweens,
        graph::{
            AnimationEvent, AnimationGraph, AnimationGraphPlayer, AnimationPlayId,
            AnimationRootMotionSet, AnimationStateEvent, AnimationStateEventKind, RootMotion3d,
            RootMotionDelta, RootMotionMode,
        },
        timeline::{
            TimelineActivationEvent, TimelineAudioCueEvent, TimelineBindings,
            TimelineCameraCutEvent, TimelineFinished, TimelineLoopMode, TimelinePlaybackState,
            TimelinePlayer, TimelinePlugin, TimelineSignalEvent, TimelineUpdateSet,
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

#[cfg(feature = "runtime")]
#[derive(Clone, Copy)]
enum ClockDeltas {
    Fixed(std::time::Duration),
    Frame {
        real: std::time::Duration,
        virtual_time: std::time::Duration,
    },
}

#[cfg(feature = "runtime")]
impl ClockDeltas {
    fn fixed(world: &nara_ecs::World) -> Self {
        Self::Fixed(world.resource::<nara_app::FixedTime>().delta())
    }

    fn frame(world: &nara_ecs::World) -> Self {
        Self::Frame {
            real: world.resource::<nara_app::RealTime>().delta,
            virtual_time: world.resource::<nara_app::VirtualTime>().delta,
        }
    }

    fn get(self, clock: SimClock) -> Option<std::time::Duration> {
        match (self, clock) {
            (Self::Fixed(delta), SimClock::Fixed) => Some(delta),
            (Self::Frame { real, .. }, SimClock::Real) => Some(real),
            (Self::Frame { virtual_time, .. }, SimClock::Virtual) => Some(virtual_time),
            _ => None,
        }
    }
}
