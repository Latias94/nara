//! Headless property animation over the same field paths used by scene authoring.

mod clip;
#[cfg(feature = "runtime")]
pub mod graph;
#[cfg(feature = "runtime")]
mod player;
mod targets;
#[cfg(feature = "runtime")]
mod tween;

pub use clip::*;
#[cfg(feature = "runtime")]
pub use player::{
    AnimationClock, AnimationHydrationSet, AnimationPlayer, AnimationPlugin, AnimationSet,
    ApplyProperty, PreparedPropertyWrite, PropertyAnimationError, PropertyAnimationEvent,
    PropertyAppliers, PropertyWrite, ReadPropertyRest, SPRITE_COMPONENT_ID,
    validate_prepared_animation, validate_schema_keyframe,
};
pub use targets::AnimationTargetBindings;
#[cfg(feature = "runtime")]
pub use targets::AnimationTargetEntities;
#[cfg(feature = "runtime")]
pub(crate) use targets::AnimationTargetScope;
#[cfg(feature = "runtime")]
pub use tween::{Tween2d, TweenFinished, TweenPlugin};

#[cfg(feature = "runtime")]
pub(crate) use player::{
    PrepareSchemaProperty, ReadSchemaProperty, prepare_schema_field, read_schema_field,
};
