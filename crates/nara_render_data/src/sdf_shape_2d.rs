use nara_core::{Color, Vec2, Vec4};
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};

#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub enum SdfPrimitive2d {
    #[schema(discriminant = 0)]
    Circle { radius: f32 },
    #[schema(discriminant = 1)]
    Ellipse { radii: Vec2 },
    #[schema(discriminant = 2)]
    RoundedRect { size: Vec2, radii: Vec4 },
    #[schema(discriminant = 3)]
    Capsule { half_length: f32, radius: f32 },
    #[schema(discriminant = 4)]
    Ring {
        outer_radius: f32,
        inner_radius: f32,
    },
    #[schema(discriminant = 5)]
    RegularPolygon { radius: f32, sides: u32 },
    #[schema(discriminant = 6)]
    Star {
        outer_radius: f32,
        inner_radius: f32,
        points: u32,
    },
}
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.SdfShape2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct SdfShape2d {
    pub primitive: SdfPrimitive2d,
    pub fill_color: Color,
    pub stroke_color: Color,
    pub stroke_width: f32,
    pub softness: f32,
    pub layer: i32,
    pub z_order: f32,
}
impl Default for SdfShape2d {
    fn default() -> Self {
        Self {
            primitive: SdfPrimitive2d::Circle { radius: 0.5 },
            fill_color: Color::WHITE,
            stroke_color: Color::BLACK,
            stroke_width: 0.,
            softness: 1.,
            layer: 0,
            z_order: 0.,
        }
    }
}
