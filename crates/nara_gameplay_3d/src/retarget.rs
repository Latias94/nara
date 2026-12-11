//! Rest-pose retargeting between skeletons in palette order.

mod clip;
mod rig;
mod runtime;

pub use clip::SkeletalAnimationClip;
pub use nara_render_data::retarget3d::{
    AnimationRetargetError, AnimationRetargetMap, BoneRetargetRule, BoundAnimationRetargetMap,
    HumanoidBone, RetargetRootMotion, RetargetTwist,
};
pub use runtime::{
    ANIMATION_RETARGET_PLUGIN_ID, AnimationRetarget3d, AnimationRetargetBindFailed,
    AnimationRetargetClock, AnimationRetargetPlugin, AnimationRetargetSet, AnimationRetargetSource,
};
