//! Dimension-independent sprite clips, NSAN data and CPU playback.

mod region;
pub use region::TextureRegion;

mod asset;
mod clip;
#[cfg(feature = "authoring")]
mod source;

pub use asset::{
    MAX_SPRITE_ANIMATION_SOURCE_BYTES, SpriteAnimationAssetError, SpriteAnimationReferenceError,
    validate_sprite_animation_clip,
};
pub use clip::{
    Clip, ClipError, Frame, FrameLayout, FrameSample, MAX_CLIP_NAME_BYTES, MAX_CLIPS,
    MAX_FRAME_MARKER_BYTES, MAX_FRAMES_PER_CLIP, MAX_MARKERS_PER_STEP, MAX_TOTAL_FRAMES,
    MAX_TOTAL_SOCKETS, PlaybackMode, SpriteAnimationSet,
};

#[cfg(feature = "scene")]
mod hydration;
#[cfg(feature = "runtime")]
mod loader;

#[cfg(feature = "scene")]
pub use animator::{AnimatorOrigin, AnimatorSourceToken};
#[cfg(feature = "runtime")]
pub use animator::{
    MAX_STEP_MARKERS, SPRITE_ANIMATION_PLUGIN_ID, SampledSpriteFrames, SpriteAnimationClock,
    SpriteAnimationEvent, SpriteAnimationPlugin, SpriteAnimationSpeedError,
    SpriteAnimationUpdateSet, SpriteAnimator, SpriteFrameSampleSet, SpriteFrameState,
    SpriteMarkerOverflow, SpriteProjectionHooks,
};
#[cfg(feature = "scene")]
pub use hydration::{SpriteAnimationHydrationSet, effective_flipbook_binding};
#[cfg(feature = "runtime")]
pub use loader::{SpriteAnimationLoader, SpriteAnimationLoaderError};
#[cfg(feature = "runtime")]
mod animator;
