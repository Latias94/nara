//! Distance fields on a full-UV sprite. One shader generation covers every primitive.
use super::{
    AlphaMode, BlendMode, Material2dAssetError, Material2dDeclaration, Material2dGeneration,
    MaterialParameters, ShaderMaterial2d, shader::decode_with_interface,
};
use nara_core::{Color, Vec2, Vec4};
pub use nara_render_data::{SdfPrimitive2d, SdfShape2d};
use std::sync::OnceLock;

/// Local dimensions correspond to the full sprite quad. Leave room for the
/// outside stroke and glow. Corner radii run clockwise from top left.
#[derive(Clone, Copy, Debug)]
pub struct SdfShapeParams {
    pub shape: SdfShape2d,
    pub quad_size: Vec2,
    pub glow_radius: f32,
    pub glow_color: Color,
}

impl From<SdfShape2d> for SdfShapeParams {
    fn from(shape: SdfShape2d) -> Self {
        use SdfPrimitive2d::*;
        let size = match shape.primitive {
            Circle { radius }
            | RegularPolygon { radius, .. }
            | Ring {
                outer_radius: radius,
                ..
            }
            | Star {
                outer_radius: radius,
                ..
            } => Vec2::splat(radius * 2.),
            Ellipse { radii } => radii * 2.,
            RoundedRect { size, .. } => size,
            Capsule {
                half_length,
                radius,
            } => Vec2::new(half_length + radius, radius) * 2.,
        };
        Self {
            shape,
            quad_size: size + Vec2::splat(2. * shape.stroke_width.max(0.)),
            glow_radius: 0.,
            glow_color: Color::TRANSPARENT,
        }
    }
}

#[derive(Clone, Copy, Debug, MaterialParameters)]
#[material(crate = crate::material)]
struct Uniforms {
    primitive: Vec4,
    corners: Vec4,
    extent: Vec2,
    stroke_width: f32,
    softness: f32,
    fill_color: Color,
    stroke_color: Color,
    glow_color: Color,
    glow_radius: f32,
}

impl From<SdfShapeParams> for Uniforms {
    fn from(params: SdfShapeParams) -> Self {
        use SdfPrimitive2d::*;
        let shape = params.shape;
        let mut corners = Vec4::ZERO;
        let primitive = match shape.primitive {
            Circle { radius } => Vec4::new(0., radius, 0., 0.),
            Ellipse { radii } => Vec4::new(1., radii.x, radii.y, 0.),
            RoundedRect { size, radii } => {
                corners = radii;
                Vec4::new(2., size.x * 0.5, size.y * 0.5, 0.)
            }
            Capsule {
                half_length,
                radius,
            } => Vec4::new(3., half_length, radius, 0.),
            Ring {
                outer_radius,
                inner_radius,
            } => Vec4::new(4., outer_radius, inner_radius, 0.),
            RegularPolygon { radius, sides } => Vec4::new(5., radius, 0., sides.max(3) as f32),
            Star {
                outer_radius,
                inner_radius,
                points,
            } => Vec4::new(6., outer_radius, inner_radius, points.max(3) as f32),
        };
        Self {
            primitive,
            corners,
            extent: params.quad_size,
            stroke_width: shape.stroke_width,
            softness: shape.softness,
            fill_color: shape.fill_color,
            stroke_color: shape.stroke_color,
            glow_color: params.glow_color,
            glow_radius: params.glow_radius,
        }
    }
}

/// Fit the primitive and its stroke to the sprite. Set painter order on the sprite.
pub fn sdf_shape_from(shape: &SdfShape2d) -> Result<ShaderMaterial2d, Material2dAssetError> {
    sdf_shape((*shape).into())
}

pub fn sdf_shape(params: SdfShapeParams) -> Result<ShaderMaterial2d, Material2dAssetError> {
    static GENERATION: OnceLock<Material2dGeneration> = OnceLock::new();
    let generation = if let Some(generation) = GENERATION.get() {
        generation
    } else {
        let declaration = Material2dDeclaration::from_parameters::<Uniforms>(
            "nara.sdf_shape",
            1,
            AlphaMode::Blend(BlendMode::Straight),
            Vec::new(),
        )?;
        let shader = decode_with_interface(
            &declaration,
            include_bytes!(concat!(env!("OUT_DIR"), "/sdf_shape.ns2s")),
            include_bytes!(concat!(env!("OUT_DIR"), "/sdf_shape.blake3")),
        )?;
        GENERATION.get_or_init(|| Material2dGeneration::standalone(declaration, shader))
    };
    Ok(generation.bind(&Uniforms::from(params), Default::default())?)
}
