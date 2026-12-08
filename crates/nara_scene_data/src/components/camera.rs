use bevy_ecs::component::Component;
use nara_core::Color;
use nara_reflect::Schema;

use crate::spatial::Transform2d;

/// A scene camera projected into the primary window by the renderer.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform2d)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Camera2dSource",
    version = 1,
    default,
    alias = "Camera 2D",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct Camera2dSource {
    /// Vertical size of the orthographic projection in camera units.
    #[schema(alias = "Viewport Height", range(min_exclusive = 0.0))]
    pub viewport_height: f32,
    /// Optional linear RGBA clear for the target.
    #[schema(alias = "Clear Color")]
    pub clear_color: Option<Color>,
    #[schema(alias = "Order")]
    pub order: i32,
    /// Controls whether the camera contributes a view.
    #[schema(alias = "Active")]
    pub active: bool,
}

impl Default for Camera2dSource {
    fn default() -> Self {
        Self {
            viewport_height: 720.0,
            clear_color: None,
            order: 0,
            active: true,
        }
    }
}
