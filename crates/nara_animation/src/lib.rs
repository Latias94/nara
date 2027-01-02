//! Headless property animation over the same field paths used by scene authoring.
//!
//! Fixed systems read animation, tween and timeline events as `nara_app::FixedMessage<E>`.
//! Frame systems read the event type `E` directly, including events from fixed ticks.

#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(test, deny(unsafe_code))]

#[cfg(all(test, feature = "runtime"))]
extern crate self as nara_animation;

mod clip;
mod material;
pub use material::*;
#[cfg(feature = "skeletal-3d")]
pub mod crowd;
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
#[cfg(any(feature = "authoring", feature = "cooked", feature = "skeletal-3d"))]
mod pose_entity;
#[cfg(feature = "skeletal-3d")]
pub use pose_entity::PoseEntity as PoseEntity3d;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use pose_entity::PoseEntity as PoseEntity2d;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub mod pose2d;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use pose2d::{
    AngleLimit2d, BendDirection2d, FabrikIk2d, IkTarget2d, SpringBone2d, SpringCollider2d,
    TwoBoneIk2d,
};
#[cfg(feature = "runtime")]
pub use pose2d::{POSE_2D_PLUGIN_ID, Pose2dPlugin, Pose2dSet, SpringBone2dState};
#[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
pub mod retarget;
#[cfg(feature = "skeletal-3d")]
pub mod retarget3d;
#[cfg(feature = "skeletal-3d")]
pub mod skeletal_clip;
#[cfg(feature = "skeletal-3d")]
mod skin3d;
#[cfg(feature = "runtime")]
mod targets;
#[cfg(feature = "runtime")]
pub mod time_scale;
#[cfg(feature = "runtime")]
pub use time_scale::{HitStopRequest, TimeScaleBank, TimeScaleBankSnapshot, TimeScaleChannel};
pub mod timeline;
#[cfg(feature = "skeletal-3d")]
pub use afterpose::SpatialQuery;
#[cfg(feature = "skeletal-3d")]
pub use crowd::{
    CrowdAgentAnimState, CrowdEvalError, CrowdEvaluationOutput, CrowdLodPolicy, CrowdLodTier,
    SharedPaletteCacheKey, SkinnedCrowdEvaluator, build_uncompressed_skeletal_clip,
};
#[cfg(feature = "skeletal-3d")]
pub use model_instance::ModelInstance3d;
#[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
pub use pose::spring::{
    AutoColliderRule, AutoSpringBindError, AutoSpringBindReport, AutoSpringRule, AutoSpringRuleSet,
    LocalWindKind, LocalWindVolume3d, build_spring_rig_from_joints, sample_combined_wind,
};
#[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
pub use pose::{
    POSE_POST_PROCESS_PLUGIN_ID, PoseConstraintStatus, PosePostProcessPlugin, PosePostProcessSet,
};
#[cfg(feature = "skeletal-3d")]
pub use pose3d::{
    BoneSocket, BoneSocketTarget, FabrikIk3d, HitImpulse3d, HitReaction3d, IkPole3d, LookAtIk3d,
    MotionWarp3d, NodeConstraint3d, NodeConstraintKind3d, SpringBone3d, SpringCollider3d,
    TwoBoneIk3d,
};
#[cfg(feature = "skeletal-3d")]
pub use prepose::SampleTier as SkeletalSampleTier;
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
pub use skeletal_clip::{
    AfterposePoseWriter, AfterposeVelocityWriter, BulkChunkAsset, DEFAULT_LOD_FAST_LANE_BONES,
    MountedChunkProvider, PoseDatabaseAsset, SkeletalClipAsset, SkeletalLodError,
    SkeletalLodFastLane, afterpose_to_nara_transform, afterpose_to_prepose_transform,
    nara_to_afterpose_transform, nara_to_prepose_transform, prepose_to_afterpose_transform,
    prepose_to_nara_transform,
};
#[cfg(all(feature = "runtime", feature = "skeletal-3d"))]
pub use skeletal_clip::{
    PoseDatabaseLoader, PoseDatabaseLoaderError, SkeletalClipLoader, SkeletalClipLoaderError,
    register_skeletal_asset_loaders,
};
#[cfg(feature = "skeletal-3d")]
pub use skin3d::{
    CompiledSceneSkeleton, CompiledSkinLayout, MeshSkin3d, MeshSkinError, SkinPoseBuffer3d,
};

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
        NodeConstraint3d::type_schema()?,
        MotionWarp3d::type_schema()?,
        HitReaction3d::type_schema()?,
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
        ActivationInterval, AudioCueMarker, CameraCutMarker, SignalMarker, TacticalActionSequence,
        TimelineAsset, TimelineInterpolation, TimelineKeyframe, TimelineTarget, TimelineTrack,
    };
    #[cfg(any(feature = "authoring", feature = "cooked"))]
    pub use crate::{
        AngleLimit2d, AnimationTargetBindings, BendDirection2d, FabrikIk2d, IkTarget2d,
        PoseEntity2d, SpringBone2d, SpringCollider2d, TwoBoneIk2d,
        graph::{
            AddLayerNode, AnimComparison, AnimCondition, AnimParam, AnimParameter,
            AnimationGraphError, AnimationNode, AnimationState, Blend1DNode, Blend2DNode,
            BlendTimeSync, BoneMask, ClipNode, LayerMode, LayerWeight, StateAlias,
            StateMachineBuilder, StateMachineNode, StateTransition, SyncGroupBinding,
            SyncGroupRole, TransitionSource,
        },
    };
    #[cfg(feature = "runtime")]
    pub use crate::{
        AnimationHydrationSet, AnimationPlayer, AnimationPlugin, AnimationSet,
        AnimationTargetEntities, AnimationTargetScope, HitStopRequest, Pose2dPlugin, Pose2dSet,
        PropertyAnimationEvent, SimClock, SpringBone2dState, TimeScaleBank, TimeScaleBankSnapshot,
        TimeScaleChannel, Tween2d, Tween3d, TweenEvent, TweenId, TweenPlugin, TweenRepeat,
        TweenSequence, Tweens,
        graph::{
            AnimNotifyStateEvent, AnimNotifyStatePhase, AnimNotifyStateWindow, AnimationEvent,
            AnimationGraph, AnimationGraphPlayer, AnimationPlayId, AnimationRootMotionSet,
            AnimationStateEvent, AnimationStateEventKind, AnimationUpdateCadence, RootMotion3d,
            RootMotionDelta, RootMotionMode, TransitionBlendMode,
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
        AnimationRetargetSource, AutoColliderRule, AutoSpringBindError, AutoSpringBindReport,
        AutoSpringRule, AutoSpringRuleSet, LocalWindKind, LocalWindVolume3d, PosePostProcessPlugin,
        PosePostProcessSet, SkeletalAnimationClip, build_spring_rig_from_joints,
        graph::GraphClipHandle, sample_combined_wind,
    };
    #[cfg(feature = "skeletal-3d")]
    pub use crate::{
        AnimationRetargetMap, BoneRetargetRule, BoneSocket, BoneSocketTarget,
        CompiledSceneSkeleton, CompiledSkinLayout, CrowdAgentAnimState, CrowdEvalError,
        CrowdEvaluationOutput, CrowdLodPolicy, CrowdLodTier, FabrikIk3d, HitImpulse3d,
        HitReaction3d, HumanoidBone, IkPole3d, LookAtIk3d, MeshSkin3d, MeshSkinError,
        ModelInstance3d, MotionWarp3d, NodeConstraint3d, NodeConstraintKind3d, PoseDatabaseAsset,
        PoseEntity3d, RetargetRootMotion, RetargetTwist, SharedPaletteCacheKey, SkeletalClipAsset,
        SkeletalLodFastLane, SkeletalSampleTier, SkinPoseBuffer3d, SkinnedCrowdEvaluator,
        SpringBone3d, SpringCollider3d, TwoBoneIk3d,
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
    fn read<const FIXED: bool>(world: &nara_ecs::World) -> Self {
        if FIXED {
            Self::Fixed(world.resource::<nara_app::FixedTime>().delta())
        } else {
            Self::Frame {
                real: world.resource::<nara_app::RealTime>().delta,
                virtual_time: world.resource::<nara_app::VirtualTime>().delta,
            }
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

/// Authored UUIDs must be unique for cross-world ordering. Missing or duplicate
/// identities fall back to the local entity, stable only within that world.
#[cfg(feature = "runtime")]
fn animation_order(
    world: &nara_ecs::World,
    entity: nara_ecs::Entity,
) -> (nara_scene_data::EntityOrderKey, nara_ecs::Entity) {
    (
        nara_scene_data::EntityOrderKey::new(entity, world.get(entity)),
        entity,
    )
}

/// Drain the reader even after a gap. A true result invalidates the entire cache.
#[cfg(feature = "runtime")]
fn drain_removed<C: nara_ecs::Component>(
    world: &nara_ecs::World,
    reader: &mut nara_ecs::bevy_ecs::lifecycle::RemovedComponentReader<C>,
    mut remove: impl FnMut(nara_ecs::Entity),
) -> bool {
    let Some(events) = world
        .component_id::<C>()
        .and_then(|id| world.removed_components().get(id))
    else {
        return false;
    };
    let missed = reader.missed_messages(events) != 0;
    for event in reader.read(events).cloned() {
        if !missed {
            remove(event.into());
        }
    }
    missed
}
