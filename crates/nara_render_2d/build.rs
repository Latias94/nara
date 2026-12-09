use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, HookMetadata, MultiRootResolver, dependency_shaders_dir,
    write_builtins,
};

const SPRITE_HOOKS: &[&str] = &["material_fragment"];
const FLAT: &[(&str, bool)] = &[("NORMAL_LIGHTING", false), ("FORWARD_LIGHTING", false)];
const NORMAL: &[(&str, bool)] = &[("NORMAL_LIGHTING", true), ("FORWARD_LIGHTING", false)];
const FORWARD: &[(&str, bool)] = &[("NORMAL_LIGHTING", false), ("FORWARD_LIGHTING", true)];

const fn stock(name: &'static str, entry: &'static str) -> BuiltinShader {
    BuiltinShader {
        features: FLAT,
        ..BuiltinShader::stock(name, entry)
    }
}

const SHADERS: &[BuiltinShader] = &[
    stock("LIGHTING_2D", "render2d::lighting"),
    stock("TILED_LIGHTS_2D", "render2d::tiled_lights"),
    stock("SHADOW_FIELD_2D", "render2d::shadow_field"),
    stock("TRAIL_VERTEX_2D", "render2d::trail_vertex"),
    stock("CANVAS_COMPOSITE_2D", "render2d::canvas_composite"),
    stock("CLIP_MASK_2D", "render2d::clip_mask"),
    stock("SPRITE_QUAD", "render2d::quad"),
    BuiltinShader {
        features: FORWARD,
        ..BuiltinShader::stock("SPRITE_QUAD_FORWARD", "render2d::quad")
    },
    BuiltinShader {
        name: "SPRITE_QUAD_FORWARD_MATERIAL",
        entry: "render2d::quad",
        hooks: SPRITE_HOOKS,
        hook_metadata: HookMetadata::None,
        features: FORWARD,
        capabilities: BuiltinCapabilities::Default,
    },
    stock("MULTI_MESH_VERTEX", "render2d::multi_mesh_vertex"),
    BuiltinShader {
        features: NORMAL,
        ..BuiltinShader::stock("MULTI_MESH_NORMAL_VERTEX", "render2d::multi_mesh_vertex")
    },
    BuiltinShader {
        name: "SPRITE_QUAD_MATERIAL",
        entry: "render2d::quad",
        hooks: SPRITE_HOOKS,
        hook_metadata: HookMetadata::None,
        features: FLAT,
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        features: NORMAL,
        ..BuiltinShader::stock("SPRITE_QUAD_NORMAL", "render2d::quad")
    },
    BuiltinShader {
        name: "SPRITE_QUAD_NORMAL_MATERIAL",
        entry: "render2d::quad",
        hooks: SPRITE_HOOKS,
        hook_metadata: HookMetadata::None,
        features: NORMAL,
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "TILE_VERTEX_UNIFORM",
        entry: "render2d::tile_vertex",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[("TILE_IMMEDIATE", false), ("NORMAL_LIGHTING", false)],
        capabilities: BuiltinCapabilities::Empty,
    },
    BuiltinShader {
        name: "TILE_VERTEX_IMMEDIATE",
        entry: "render2d::tile_vertex",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[("TILE_IMMEDIATE", true), ("NORMAL_LIGHTING", false)],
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
