use nara_core::Vec2;
use nara_reflect::SchemaValue;

#[derive(Debug, Default, Clone, Copy, PartialEq, SchemaValue)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SpriteAnchor {
    pub normalized: Vec2,
}

impl SpriteAnchor {
    pub const TOP_LEFT: Self = Self::new(-0.5, 0.5);
    pub const TOP_CENTER: Self = Self::new(0.0, 0.5);
    pub const TOP_RIGHT: Self = Self::new(0.5, 0.5);
    pub const CENTER_LEFT: Self = Self::new(-0.5, 0.0);
    pub const CENTER: Self = Self::new(0.0, 0.0);
    pub const CENTER_RIGHT: Self = Self::new(0.5, 0.0);
    pub const BOTTOM_LEFT: Self = Self::new(-0.5, -0.5);
    pub const BOTTOM_CENTER: Self = Self::new(0.0, -0.5);
    pub const BOTTOM_RIGHT: Self = Self::new(0.5, -0.5);

    const fn new(x: f32, y: f32) -> Self {
        Self {
            normalized: Vec2::new(x, y),
        }
    }
}
