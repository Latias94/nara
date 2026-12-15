//! Rest-pose retargeting between skeletons in palette order.

mod checkpoint;
mod clip;
mod rig;
mod runtime;

pub use crate::retarget3d::{
    AnimationRetargetError, AnimationRetargetMap, BoneRetargetRule, BoundAnimationRetargetMap,
    HumanoidBone, RetargetRootMotion, RetargetTwist,
};
pub use clip::SkeletalAnimationClip;
pub use runtime::{
    ANIMATION_RETARGET_PLUGIN_ID, AnimationRetarget3d, AnimationRetargetBindFailed,
    AnimationRetargetClock, AnimationRetargetPlugin, AnimationRetargetSet, AnimationRetargetSource,
};
