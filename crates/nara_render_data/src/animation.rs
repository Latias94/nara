//! GPU-independent sprite clips and NSAN data.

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
    PlaybackMode, SpriteAnimationSet,
};
