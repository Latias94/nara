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

/// Which side of the union of all writers on one channel receives color.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, SchemaValue)]
pub enum SpriteMaskMode {
    #[default]
    #[schema(discriminant = 0)]
    KeepInside,
    #[schema(discriminant = 1)]
    KeepOutside,
}

/// Attach to a sprite to write its textured silhouette, independent of painter order.
/// Solid sprites cover their entire quad. Tint and material hooks only affect color.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.SpriteMask2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct SpriteMask2d {
    /// Channels 1 through 255 are independent. Zero disables the component.
    #[schema(default = 1)]
    pub channel: u8,
    /// Minimum sampled alpha, inclusive. Defaults to 0.5.
    #[schema(default = 0.5)]
    pub alpha_threshold: f32,
    /// Also draw the writer's ordinary color at its painter position.
    #[schema(default)]
    pub visible: bool,
}

impl Default for SpriteMask2d {
    fn default() -> Self {
        Self {
            channel: 1,
            alpha_threshold: 0.5,
            visible: false,
        }
    }
}

/// Tests this sprite against the channel in the current view. Zero disables masking.
/// Views with no visible mask writers render receivers as ordinary sprites.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.SpriteMaskReceiver2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct SpriteMaskReceiver2d {
    #[schema(default = 1)]
    pub channel: u8,
    #[schema(default)]
    pub mode: SpriteMaskMode,
}

impl Default for SpriteMaskReceiver2d {
    fn default() -> Self {
        Self {
            channel: 1,
            mode: SpriteMaskMode::KeepInside,
        }
    }
}

/// Snapshot the whole view after all equal painter keys. Canvas groups are
/// atomic at the root. Later copies replace the snapshot within this view.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.BackBufferCopy2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct BackBufferCopy2d {
    #[schema(default)]
    pub layer: i32,
    #[schema(default)]
    pub z: f32,
    #[schema(default)]
    pub sort_key: i32,
    #[schema(default)]
    pub sort_y: f32,
    #[schema(default = true)]
    pub enabled: bool,
}

impl Default for BackBufferCopy2d {
    fn default() -> Self {
        Self {
            layer: 0,
            z: 0.0,
            sort_key: 0,
            sort_y: 0.0,
            enabled: true,
        }
    }
}

/// Use the latest preceding back-buffer copy as the sprite's main texture.
/// Sprite UVs span the captured viewport. Custom material hooks receive linear,
/// premultiplied scene color. Before the first copy the regular texture is used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.BackBufferSprite2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct BackBufferSprite2d;
