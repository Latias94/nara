use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_reflect::Schema;
use nara_scene::spatial::Transform2d;

use crate::AlphaMode;

/// Includes a sprite in point and pointer picking.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.Pickable2d",
    version = 1,
    group = "Rendering",
    authoring_initial
)]
pub struct Pickable2d;

/// Includes a visible mesh in ray and pointer picking using its bind-pose geometry.
/// Submitted views use their recorded geometry. Direct world rays use the authored mesh and
/// propagated transform. A picked instance reports its [`crate::MultiMesh3d`] host entity.
#[derive(Component, Schema, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[schema(
    id = "nara.Pickable3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub enum Pickable3d {
    /// Intersects the local AABB. Rays starting inside report the exit surface.
    #[default]
    #[schema(discriminant = 0)]
    Bounds,
    /// Intersects indexed triangles from both sides. Geometric normals oppose the ray.
    #[schema(discriminant = 1)]
    Triangles,
}

/// Moves a visual layer by the displayed camera center multiplied by `factor`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ParallaxLayer2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct ParallaxLayer2d {
    pub factor: Vec2,
    /// Anchor in parent space, or in world space for a root.
    pub offset: Vec2,
}

/// Render settings for a world-space ribbon sampled by the sprite renderer.
#[derive(Debug, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.Trail2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct Trail2d {
    pub lifetime: f32,
    pub min_vertex_distance: f32,
    pub width_start: f32,
    pub width_end: f32,
    pub color_start: Color,
    pub color_end: Color,
    pub alpha_mode: AlphaMode,
    pub layer: i32,
    /// Turning emission off ages the current strip. Resuming begins a new strip.
    pub emitting: bool,
}

impl Default for Trail2d {
    fn default() -> Self {
        Self {
            lifetime: 0.5,
            min_vertex_distance: 4.0,
            width_start: 8.0,
            width_end: 0.0,
            color_start: Color::WHITE,
            color_end: Color::WHITE.with_alpha(0.0),
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
            layer: 0,
            emitting: true,
        }
    }
}

impl Trail2d {
    #[must_use]
    pub const fn with_lifetime(mut self, lifetime: f32) -> Self {
        self.lifetime = lifetime;
        self
    }

    #[must_use]
    pub const fn with_min_vertex_distance(mut self, distance: f32) -> Self {
        self.min_vertex_distance = distance;
        self
    }

    #[must_use]
    pub const fn with_width(mut self, start: f32, end: f32) -> Self {
        self.width_start = start;
        self.width_end = end;
        self
    }

    #[must_use]
    pub const fn with_color(mut self, start: Color, end: Color) -> Self {
        self.color_start = start;
        self.color_end = end;
        self
    }

    #[must_use]
    pub const fn with_alpha_mode(mut self, alpha_mode: AlphaMode) -> Self {
        self.alpha_mode = alpha_mode;
        self
    }

    #[must_use]
    pub const fn with_layer(mut self, layer: i32) -> Self {
        self.layer = layer;
        self
    }

    #[must_use]
    pub const fn with_emitting(mut self, emitting: bool) -> Self {
        self.emitting = emitting;
        self
    }
}
