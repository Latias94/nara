use super::valid_uv_rect;
use nara_asset::AssetProductRef;
use nara_core::{AssetId, Color, Vec2, Vec4};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema};

/// A source quad with linear tint and optional stable texture and material references.
#[derive(Component, Schema, Debug, Clone, PartialEq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.SpriteSource",
    validate = Self::validate,
    version = 1,
    default,
    alias = "Sprite",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct SpriteSource {
    #[schema(alias = "Size")]
    pub size: Vec2,
    #[schema(alias = "Tint", color_srgb)]
    pub tint: Color,
    #[schema(alias = "Layer")]
    pub layer: i32,
    #[schema(alias = "PNG Image")]
    pub image: Option<AssetProductRef>,
    /// Sprite material for the 2D renderer. Animation sources carry no material binding.
    #[schema(alias = "Material")]
    pub material: Option<AssetId>,
    /// Linear tangent-space normal texture using the sprite's UVs, with green pointing up.
    #[schema(alias = "Normal Map")]
    pub normal_map: Option<AssetProductRef>,
    #[schema(alias = "Normal Scale")]
    pub normal_scale: f32,
    #[schema(alias = "Flip X")]
    pub flip_x: bool,
    #[schema(alias = "Flip Y")]
    pub flip_y: bool,
    /// Normalized from the quad center, with positive Y up.
    #[schema(default, alias = "Anchor")]
    pub anchor: Option<Vec2>,
    /// Local foot line in scene units, unaffected by UV mirroring.
    #[schema(default, alias = "Y Sort Offset")]
    pub y_sort_offset: Option<f32>,
    /// Normalized atlas (min U, min V, width, height).
    #[schema(default, alias = "Source Rect")]
    pub source_rect: Option<Vec4>,
    /// Children with the same explicit group and no offset share their parent's foot line.
    #[schema(default, alias = "Sort Group")]
    pub sort_group: Option<i32>,
    /// Nine-slice borders in left, right, top, bottom order.
    #[schema(alias = "Slice Borders")]
    pub slice: Option<Vec4>,
    #[schema(alias = "Additive Blend")]
    pub additive: bool,
}

impl SpriteSource {
    fn validate(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        if !self.size.is_finite() || self.size.min_element() <= 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "size",
                "finite positive sprite dimensions",
            ));
        }
        if self
            .slice
            .is_some_and(|b| !b.is_finite() || b.min_element() < 0.0)
        {
            return Err(ComponentCodecError::invalid_field(
                "slice",
                "finite non-negative borders",
            ));
        }
        if self.anchor.is_some_and(|v| !v.is_finite())
            || self.y_sort_offset.is_some_and(|v| !v.is_finite())
        {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "anchor",
                "finite sprite anchors",
            ));
        }
        if self.source_rect.is_some_and(|r| !valid_uv_rect(r)) {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "source_rect",
                "a positive UV rectangle within the atlas",
            ));
        }
        Ok(())
    }

    #[must_use]
    pub const fn tint(&self) -> Color {
        self.tint
    }
}

impl Default for SpriteSource {
    fn default() -> Self {
        Self {
            size: Vec2::ONE,
            tint: Color::WHITE,
            layer: 0,
            image: None,
            material: None,
            normal_map: None,
            normal_scale: 1.0,
            flip_x: false,
            flip_y: false,
            anchor: None,
            y_sort_offset: None,
            source_rect: None,
            sort_group: None,
            slice: None,
            additive: false,
        }
    }
}

/// Starts property animation from a stable scene dependency.
#[derive(Component, Schema, Clone, Debug, PartialEq, Eq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.AnimationSource",
    version = 1,
    alias = "Property Animation",
    component_capabilities(scene, inspect, edit)
)]
pub struct AnimationSource {
    #[schema(capabilities(scene, inspect, edit, asset_ref))]
    pub clip: AssetId,
}

/// Selects a named sprite clip from a stable scene dependency.
#[derive(Component, Schema, Clone, Debug, PartialEq, Eq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.SpriteAnimatorSource",
    version = 1,
    alias = "Sprite Animation",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct SpriteAnimatorSource {
    #[schema(capabilities(scene, inspect, edit, asset_ref))]
    pub set: AssetId,
    pub clip: String,
}
