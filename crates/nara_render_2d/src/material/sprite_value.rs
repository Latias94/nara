use crate::material::{AlphaMode, SamplerDescriptor};
use nara_asset::TextureRef;
use nara_core::Color;

/// Image and blend settings shared by sprites and tilesets.
#[derive(Debug, Clone, PartialEq)]
pub struct SpriteMaterial {
    /// Render targets store premultiplied color. Stock shaders preserve that coverage when sampled.
    pub texture: Option<TextureRef>,
    pub sampler: SamplerDescriptor,
    pub alpha_mode: AlphaMode,
    pub tint: Color,
}

impl SpriteMaterial {
    #[must_use]
    pub fn from_color(tint: Color) -> Self {
        Self {
            texture: None,
            sampler: SamplerDescriptor::default(),
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
            tint,
        }
    }

    #[must_use]
    pub fn from_image(image: impl Into<TextureRef>) -> Self {
        Self {
            texture: Some(image.into()),
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn with_sampler(mut self, sampler: SamplerDescriptor) -> Self {
        self.sampler = sampler;
        self
    }

    #[must_use]
    pub const fn with_alpha_mode(mut self, alpha_mode: AlphaMode) -> Self {
        self.alpha_mode = alpha_mode;
        self
    }

    #[must_use]
    pub const fn with_tint(mut self, tint: Color) -> Self {
        self.tint = tint;
        self
    }
}

impl Default for SpriteMaterial {
    fn default() -> Self {
        Self::from_color(Color::WHITE)
    }
}
