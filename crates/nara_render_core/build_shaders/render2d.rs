use super::{BuiltinCapabilities, BuiltinShader};

const SPRITE_HOOKS: &[&str] = &["material_fragment"];

pub(super) const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("LIGHTING_2D", "render2d::lighting"),
    BuiltinShader::stock("TILED_LIGHTS_2D", "render2d::tiled_lights"),
    BuiltinShader::stock("SHADOW_FIELD_2D", "render2d::shadow_field"),
    BuiltinShader::stock("TRAIL_VERTEX_2D", "render2d::trail_vertex"),
    BuiltinShader::stock("SPRITE_QUAD", "render2d::quad"),
    BuiltinShader {
        name: "SPRITE_QUAD_MATERIAL",
        entry: "render2d::quad",
        hooks: SPRITE_HOOKS,
        features: &[],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "TILE_VERTEX_UNIFORM",
        entry: "render2d::tile_vertex",
        hooks: &[],
        features: &[("TILE_IMMEDIATE", false)],
        capabilities: BuiltinCapabilities::Empty,
    },
    BuiltinShader {
        name: "TILE_VERTEX_IMMEDIATE",
        entry: "render2d::tile_vertex",
        hooks: &[],
        features: &[("TILE_IMMEDIATE", true)],
        capabilities: BuiltinCapabilities::Immediates,
    },
];
