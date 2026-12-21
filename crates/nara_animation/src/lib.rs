//! Headless property animation over the same field paths used by scene authoring.
//!
//! Fixed systems read animation, tween and timeline events as `nara_app::FixedMessage<E>`.
//! Frame systems read the event type `E` directly, including events from fixed ticks.

#[cfg(all(test, feature = "runtime"))]
extern crate self as nara_animation;

mod clip;
mod material;
pub use material::*;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub mod graph;
#[cfg(feature = "skeletal-3d")]
mod model_instance;
#[cfg(feature = "runtime")]
mod player;
#[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
pub mod pose;
#[cfg(feature = "skeletal-3d")]
mod pose3d;
#[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
pub mod retarget;
#[cfg(feature = "skeletal-3d")]
pub mod retarget3d;
#[cfg(feature = "skeletal-3d")]
mod skin3d;
#[cfg(feature = "runtime")]
mod targets;
pub mod timeline;
#[cfg(feature = "skeletal-3d")]
pub use model_instance::ModelInstance3d;
#[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
pub use pose::{
    POSE_POST_PROCESS_PLUGIN_ID, PoseConstraintStatus, PosePostProcessPlugin, PosePostProcessSet,
};
#[cfg(feature = "skeletal-3d")]
pub use pose3d::{
    BoneSocket, BoneSocketTarget, FabrikIk3d, IkPole3d, LookAtIk3d, PoseEntity3d, SpringBone3d,
    SpringCollider3d, TwoBoneIk3d,
};
#[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
pub use retarget::{
    ANIMATION_RETARGET_PLUGIN_ID, AnimationRetarget3d, AnimationRetargetBindFailed,
    AnimationRetargetClock, AnimationRetargetError, AnimationRetargetPlugin, AnimationRetargetSet,
    AnimationRetargetSource, BoundAnimationRetargetMap, SkeletalAnimationClip,
};
#[cfg(feature = "skeletal-3d")]
pub use retarget3d::{
    AnimationRetargetMap, BoneRetargetRule, HumanoidBone, RetargetRootMotion, RetargetTwist,
};
#[cfg(feature = "skeletal-3d")]
pub use skin3d::{MeshSkin3d, MeshSkinError};

/// The authored skeleton and procedural pose component schemas.
#[cfg(feature = "skeletal-3d")]
pub fn builtin_pose_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    use nara_reflect::Schema;
    Ok(vec![
        TwoBoneIk3d::type_schema()?,
        LookAtIk3d::type_schema()?,
        BoneSocket::type_schema()?,
        FabrikIk3d::type_schema()?,
        SpringBone3d::type_schema()?,
        SpringCollider3d::type_schema()?,
        AnimationRetargetMap::type_schema()?,
    ])
}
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
    #[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
    pub use crate::{
        AnimationRetarget3d, AnimationRetargetBindFailed, AnimationRetargetClock,
        AnimationRetargetError, AnimationRetargetPlugin, AnimationRetargetSet,
        AnimationRetargetSource, PosePostProcessPlugin, PosePostProcessSet, SkeletalAnimationClip,
    };
    #[cfg(feature = "skeletal-3d")]
    pub use crate::{
        AnimationRetargetMap, BoneRetargetRule, BoneSocket, BoneSocketTarget, FabrikIk3d,
        HumanoidBone, IkPole3d, LookAtIk3d, MeshSkin3d, MeshSkinError, ModelInstance3d,
        PoseEntity3d, RetargetRootMotion, RetargetTwist, SpringBone3d, SpringCollider3d,
        TwoBoneIk3d,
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
mod checkpoint;
#[cfg(feature = "runtime")]
mod events;

/// World-owned playback identity counters. Preserve this resource with animation state
/// when restoring a simulation snapshot.
#[cfg(feature = "runtime")]
#[derive(Clone, Debug, Default, nara_ecs::Resource)]
pub struct AnimationIds {
    graph: [u64; 3],
    tween: [u64; 3],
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
