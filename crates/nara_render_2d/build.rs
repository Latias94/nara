use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, HookMetadata, MultiRootResolver, dependency_shaders_dir,
    write_builtins_dedup, write_builtins_dedup_with_compute_reflections,
};

const SPRITE_HOOKS: &[&str] = &["material_fragment"];
const FLAT: &[(&str, bool); 3] = &[
    ("NORMAL_LIGHTING", false),
    ("FORWARD_LIGHTING", false),
    ("SKINNED", false),
];
const NORMAL: &[(&str, bool); 3] = &[
    ("NORMAL_LIGHTING", true),
    ("FORWARD_LIGHTING", false),
    ("SKINNED", false),
];
const FORWARD: &[(&str, bool); 3] = &[
    ("NORMAL_LIGHTING", false),
    ("FORWARD_LIGHTING", true),
    ("SKINNED", false),
];
const SKIN: &[(&str, bool)] = &[
    ("NORMAL_LIGHTING", false),
    ("FORWARD_LIGHTING", false),
    ("SKINNED", true),
];
const SKIN_NORMAL: &[(&str, bool); 3] = &[
    ("NORMAL_LIGHTING", true),
    ("FORWARD_LIGHTING", false),
    ("SKINNED", true),
];

const fn stock(name: &'static str, entry: &'static str) -> BuiltinShader {
    BuiltinShader {
        features: FLAT,
        ..BuiltinShader::stock(name, entry)
    }
}

const fn quad_features(base: &[(&'static str, bool); 3], stock: bool) -> [(&'static str, bool); 4] {
    [base[0], base[1], base[2], ("STOCK_TEXTURE_ALPHA", stock)]
}

const SHADERS: &[BuiltinShader] = &[
    stock("LIGHTING_2D", "render2d::lighting"),
    stock("TILED_LIGHTS_2D", "render2d::tiled_lights"),
    stock("SHADOW_FIELD_2D", "render2d::shadow_field"),
    stock("TRAIL_VERTEX_2D", "render2d::trail_vertex"),
    stock("CANVAS_COMPOSITE_2D", "render2d::canvas_composite"),
    stock("CLIP_MASK_2D", "render2d::clip_mask"),
    stock("GPU_PARTICLES_2D", "render2d::gpu_particles_2d"),
    BuiltinShader {
        features: &quad_features(FLAT, true),
        ..BuiltinShader::stock("SPRITE_QUAD", "render2d::quad")
    },
    BuiltinShader {
        features: &quad_features(FORWARD, true),
        ..BuiltinShader::stock("SPRITE_QUAD_FORWARD", "render2d::quad")
    },
    BuiltinShader {
        name: "SPRITE_QUAD_FORWARD_MATERIAL",
        entry: "render2d::quad",
        hooks: SPRITE_HOOKS,
        hook_metadata: HookMetadata::None,
        features: &quad_features(FORWARD, false),
        capabilities: BuiltinCapabilities::Default,
    },
    stock("MULTI_MESH_VERTEX", "render2d::multi_mesh_vertex"),
    stock("MESH_VERTEX_2D", "render2d::mesh_vertex"),
    BuiltinShader {
        features: SKIN,
        ..BuiltinShader::stock("SKIN_VERTEX_2D", "render2d::mesh_vertex")
    },
    BuiltinShader {
        features: SKIN_NORMAL,
        ..BuiltinShader::stock("SKIN_NORMAL_VERTEX_2D", "render2d::mesh_vertex")
    },
    BuiltinShader {
        features: &quad_features(SKIN_NORMAL, true),
        ..BuiltinShader::stock("SPRITE_QUAD_SKIN_NORMAL", "render2d::quad")
    },
    BuiltinShader {
        features: NORMAL,
        ..BuiltinShader::stock("MULTI_MESH_NORMAL_VERTEX", "render2d::multi_mesh_vertex")
    },
    BuiltinShader {
        name: "SPRITE_QUAD_MATERIAL",
        entry: "render2d::quad",
        hooks: SPRITE_HOOKS,
        hook_metadata: HookMetadata::None,
        features: &quad_features(FLAT, false),
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        features: &quad_features(NORMAL, true),
        ..BuiltinShader::stock("SPRITE_QUAD_NORMAL", "render2d::quad")
    },
    BuiltinShader {
        name: "SPRITE_QUAD_NORMAL_MATERIAL",
        entry: "render2d::quad",
        hooks: SPRITE_HOOKS,
        hook_metadata: HookMetadata::None,
        features: &quad_features(NORMAL, false),
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "TILE_VERTEX_UNIFORM",
        entry: "render2d::tile_vertex",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[
            ("TILE_IMMEDIATE", false),
            ("NORMAL_LIGHTING", false),
            ("SKINNED", false),
        ],
        capabilities: BuiltinCapabilities::Empty,
    },
    BuiltinShader {
        name: "TILE_VERTEX_IMMEDIATE",
        entry: "render2d::tile_vertex",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[
            ("TILE_IMMEDIATE", true),
            ("NORMAL_LIGHTING", false),
            ("SKINNED", false),
        ],
        capabilities: BuiltinCapabilities::Immediates,
    },
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    let core_shaders = dependency_shaders_dir("DEP_NARA_RENDER_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::new([shaders, core_shaders]);
    if env::var_os("CARGO_FEATURE_WGPU").is_some() {
        write_builtins_dedup_with_compute_reflections(&resolver, SHADERS, "::nara_render_core")?;
    } else {
        write_builtins_dedup(&resolver, SHADERS)?;
    }
    Ok(())
}
