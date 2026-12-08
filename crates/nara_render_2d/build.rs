use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, HookMetadata, MultiRootResolver, dependency_shaders_dir,
    write_builtins,
};

const SPRITE_HOOKS: &[&str] = &["material_fragment"];

const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("LIGHTING_2D", "render2d::lighting"),
    BuiltinShader::stock("TILED_LIGHTS_2D", "render2d::tiled_lights"),
    BuiltinShader::stock("SHADOW_FIELD_2D", "render2d::shadow_field"),
    BuiltinShader::stock("TRAIL_VERTEX_2D", "render2d::trail_vertex"),
    BuiltinShader::stock("SPRITE_QUAD", "render2d::quad"),
    BuiltinShader {
        name: "SPRITE_QUAD_MATERIAL",
        entry: "render2d::quad",
        hooks: SPRITE_HOOKS,
        hook_metadata: HookMetadata::None,
        features: &[],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "TILE_VERTEX_UNIFORM",
        entry: "render2d::tile_vertex",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[("TILE_IMMEDIATE", false)],
        capabilities: BuiltinCapabilities::Empty,
    },
    BuiltinShader {
        name: "TILE_VERTEX_IMMEDIATE",
        entry: "render2d::tile_vertex",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[("TILE_IMMEDIATE", true)],
        capabilities: BuiltinCapabilities::Immediates,
    },
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    let core_shaders = dependency_shaders_dir("DEP_NARA_RENDER_CORE_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::new([shaders, core_shaders]);
    write_builtins(&resolver, SHADERS)?;
    Ok(())
}
