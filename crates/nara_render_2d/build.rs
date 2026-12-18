use std::{env, error::Error, fs, path::PathBuf};

use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, HookMetadata, MultiRootResolver, dependency_shaders_dir,
    write_builtins, write_builtins_dedup, write_builtins_dedup_with_compute_reflections,
};
use nara_shader_build::wgsl::{parse_wgsl, validate_wgsl};

#[path = "src/material/shader/interface.rs"]
mod shader_interface;
#[path = "src/material/sprite_shader_format.rs"]
mod sprite_shader_format;

use sprite_shader_format::{
    MATERIAL_BIND_GROUP, MATERIAL_UNIFORM_BINDING, SPRITE_COLOR_FIELD, hash_string,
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

const FLAT_MATERIAL: BuiltinShader =
    material_base("SPRITE_QUAD_MATERIAL", &quad_features(FLAT, false));
const NORMAL_MATERIAL: BuiltinShader =
    material_base("SPRITE_QUAD_NORMAL_MATERIAL", &quad_features(NORMAL, false));
const FORWARD_MATERIAL: BuiltinShader = material_base(
    "SPRITE_QUAD_FORWARD_MATERIAL",
    &quad_features(FORWARD, false),
);

const fn material_base(
    name: &'static str,
    features: &'static [(&'static str, bool)],
) -> BuiltinShader {
    BuiltinShader {
        name,
        entry: "render2d::quad",
        hooks: SPRITE_HOOKS,
        hook_metadata: HookMetadata::None,
        features,
        capabilities: BuiltinCapabilities::Default,
    }
}

const SHADERS: &[BuiltinShader] = &[
    stock("LIGHTING_2D", "render2d::lighting"),
    stock("TILED_LIGHTS_2D", "render2d::tiled_lights"),
    stock("SHADOW_FIELD_2D", "render2d::shadow_field"),
    stock("TRAIL_VERTEX_2D", "render2d::trail_vertex"),
    stock("CANVAS_COMPOSITE_2D", "render2d::canvas_composite"),
    stock("SPRITE_MASK_2D", "render2d::sprite_mask"),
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
    FORWARD_MATERIAL,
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
    FLAT_MATERIAL,
    BuiltinShader {
        features: &quad_features(NORMAL, true),
        ..BuiltinShader::stock("SPRITE_QUAD_NORMAL", "render2d::quad")
    },
    NORMAL_MATERIAL,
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
    if env::var_os("CARGO_FEATURE_MATERIAL").is_some() {
        write_sprite_shader_metadata(&resolver)?;
    }
    if env::var_os("CARGO_FEATURE_WGPU").is_some() {
        write_builtins_dedup_with_compute_reflections(&resolver, SHADERS, "::nara_render_core")?;
    } else {
        write_builtins_dedup(&resolver, SHADERS)?;
    }
    Ok(())
}

fn write_sprite_shader_metadata(resolver: &MultiRootResolver) -> Result<(), Box<dyn Error>> {
    use sprite_shader_format::{encode, program_digests, stock_base_fingerprint};

    const HOOK: &str = include_str!("tests/fixtures/sprite_hook.txt");
    println!("cargo:rerun-if-changed=tests/fixtures/sprite_hook.txt");
    let variants = [FLAT_MATERIAL, NORMAL_MATERIAL, FORWARD_MATERIAL];
    let out = write_builtins(resolver, &variants)?;
    let bases =
        variants.map(|shader| fs::read_to_string(out.join(format!("{}.wgsl", shader.name))));
    let [flat, normal, forward] = bases;
    let (flat, normal, forward) = (flat?, normal?, forward?);
    let bases = [flat.as_str(), normal.as_str(), forward.as_str()];
    let programs = bases.map(|base| {
        // Match the runtime assembly of the fixed one-field sprite declaration.
        format!(
            "{base}\nstruct MaterialParameters {{\n    {SPRITE_COLOR_FIELD}: vec4<f32>,\n}};\n\n\
             @group({MATERIAL_BIND_GROUP}) @binding({MATERIAL_UNIFORM_BINDING})\n\
             var<uniform> material_parameters: MaterialParameters;\n\n{HOOK}\n"
        )
    });
    let [flat, normal, forward] = programs.each_ref().map(String::as_str);
    let module = parse_wgsl(flat)?;
    validate_wgsl(&module, flat)?;
    for source in [normal, forward] {
        validate_wgsl(&parse_wgsl(source)?, source)?;
    }
    let interface =
        shader_interface::interface_digest(&module, [SPRITE_COLOR_FIELD].into_iter(), |_| None)?;
    let stock_base = stock_base_fingerprint(bases);
    let fixture = encode(
        HOOK,
        &stock_base,
        &interface,
        &program_digests([flat, normal, forward]),
    )
    .ok_or("sprite shader fixture exceeds the cooked format size limit")?;
    fs::write(out.join("sprite_interface.blake3"), interface)?;
    fs::write(out.join("sprite_shader_fixture.ns2s"), fixture)?;
    Ok(())
}
