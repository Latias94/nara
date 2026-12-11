//! Scene authoring documents, component schemas, and headless spatial propagation.

#[cfg(any(feature = "authoring", feature = "cooked"))]
mod animation_targets;
#[cfg(feature = "authoring")]
pub mod authoring;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub mod components;
mod easing;
mod lifecycle;
#[cfg(any(feature = "authoring", feature = "runtime"))]
#[path = "components/links3d.rs"]
pub mod links3d;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub mod prefab_identity;
pub mod spatial;

#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use animation_targets::AnimationTargetBindings;
#[cfg(feature = "runtime")]
pub use animation_targets::AnimationTargetScope;
pub use easing::Easing;
pub use lifecycle::{DespawnAfter, Tags};
pub use spatial::{SPATIAL_PLUGIN_ID, SpatialPlugin, SpatialSet, Visibility};
