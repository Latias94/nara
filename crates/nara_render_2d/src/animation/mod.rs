//! Sprite clips, animation assets, and ECS playback.
//!
//! Sample clips with a game-owned clock or install [`SpriteAnimationPlugin`] to drive
//! [`SpriteAnimator`] components. Clips select normalized regions within the sprite's image.

mod animator;
#[cfg(feature = "animation-scene")]
mod hydration;
mod loader;

pub use animator::{
    SPRITE_ANIMATION_PLUGIN_ID, SpriteAnimationClock, SpriteAnimationEvent, SpriteAnimationPlugin,
    SpriteAnimationSpeedError, SpriteAnimationUpdateSet, SpriteAnimator,
};
#[cfg(feature = "animation-scene")]
pub use hydration::SpriteAnimationHydrationSet;
pub use loader::{SpriteAnimationLoader, SpriteAnimationLoaderError};
pub use nara_render_data::animation::*;
