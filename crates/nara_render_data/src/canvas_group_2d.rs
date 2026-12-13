use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};
use nara_scene::spatial::Transform2d;

/// How a flattened canvas group joins its parent's premultiplied color.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, SchemaValue)]
pub enum CanvasBlendMode2d {
    #[default]
    #[schema(discriminant = 0)]
    Normal,
    #[schema(discriminant = 1)]
    Additive,
    #[schema(discriminant = 2)]
    Multiply,
}

/// Composites the entity and its descendants as one painter-ordered layer.
/// The first eligible descendant in painter order anchors the layer before viewport culling.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[require(Transform2d)]
#[schema(
    id = "nara.CanvasGroup2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct CanvasGroup2d {
    /// Applied once to the flattened group's coverage and clamped to 0–1.
    #[schema(default = 1.0)]
    pub opacity: f32,
    #[schema(default = Color::WHITE)]
    pub tint: Color,
    #[schema(default)]
    pub blend_mode: CanvasBlendMode2d,
    /// Optional local rectangle extent centered on the entity's origin.
    #[schema(default)]
    pub clip_rect: Option<Vec2>,
}

impl Default for CanvasGroup2d {
    fn default() -> Self {
        Self {
            opacity: 1.0,
            tint: Color::WHITE,
            blend_mode: CanvasBlendMode2d::Normal,
            clip_rect: None,
        }
    }
}

impl CanvasGroup2d {
    #[must_use]
    pub const fn with_opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;
        self
    }

    #[must_use]
    pub const fn with_tint(mut self, tint: Color) -> Self {
        self.tint = tint;
        self
    }

    #[must_use]
    pub const fn with_blend_mode(mut self, blend_mode: CanvasBlendMode2d) -> Self {
        self.blend_mode = blend_mode;
        self
    }

    #[must_use]
    pub fn with_clip_rect(mut self, clip_rect: impl Into<Option<Vec2>>) -> Self {
        self.clip_rect = clip_rect.into();
        self
    }
}

/// Clips the entity and its descendants to a rectangle in the entity's 2D transform.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[require(Transform2d)]
#[schema(
    id = "nara.ClipMask2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct ClipMask2d {
    /// Local rectangle extent centered on the entity's origin.
    #[schema(default = Vec2::splat(64.0))]
    pub size: Vec2,
    /// Local radius, clamped to half the smaller extent.
    #[schema(default)]
    pub corner_radius: f32,
    /// Retains the area outside the rectangle within the active view.
    #[schema(default)]
    pub inverted: bool,
}

impl Default for ClipMask2d {
    fn default() -> Self {
        Self {
            size: Vec2::splat(64.0),
            corner_radius: 0.0,
            inverted: false,
        }
    }
}

impl ClipMask2d {
    /// Sets the full rectangle size in local scene units.
    #[must_use]
    pub const fn rect(mut self, size: Vec2) -> Self {
        self.size = size;
        self
    }

    #[must_use]
    pub const fn with_corner_radius(mut self, corner_radius: f32) -> Self {
        self.corner_radius = corner_radius;
        self
    }

    #[must_use]
    pub const fn with_inverted(mut self, inverted: bool) -> Self {
        self.inverted = inverted;
        self
    }
}
