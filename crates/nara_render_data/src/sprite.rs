use nara_core::Vec2;
use nara_reflect::SchemaValue;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum AlphaMode2d {
    #[schema(discriminant = 0)]
    Opaque,
    #[default]
    #[schema(discriminant = 1)]
    Blend,
    /// Adds source RGB weighted by its alpha. Target alpha uses source-over coverage.
    #[schema(discriminant = 2)]
    Additive,
}

#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TextureRegion {
    pub min: Vec2,
    pub size: Vec2,
}

impl TextureRegion {
    pub const FULL: Self = Self {
        min: Vec2::ZERO,
        size: Vec2::ONE,
    };

    #[must_use]
    pub const fn new(min: Vec2, size: Vec2) -> Self {
        Self { min, size }
    }

    #[must_use]
    pub fn from_pixels(min: Vec2, size: Vec2, image_size: Vec2) -> Option<Self> {
        if image_size.x <= 0.0
            || image_size.y <= 0.0
            || !image_size.is_finite()
            || !min.is_finite()
            || !size.is_finite()
            || size.x <= 0.0
            || size.y <= 0.0
        {
            return None;
        }
        let region = Self::new(min / image_size, size / image_size);
        region.is_valid_uv().then_some(region)
    }

    #[must_use]
    pub fn max(self) -> Vec2 {
        self.min + self.size
    }

    #[must_use]
    pub fn is_valid_uv(self) -> bool {
        self.min.is_finite()
            && self.size.is_finite()
            && self.size.x > 0.0
            && self.size.y > 0.0
            && self.min.x >= 0.0
            && self.min.y >= 0.0
            && self.max().x <= 1.0
            && self.max().y <= 1.0
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SpriteAnchor {
    pub normalized: Vec2,
}

impl SpriteAnchor {
    pub const CENTER: Self = Self {
        normalized: Vec2::ZERO,
    };
}
