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
