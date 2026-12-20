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
const SKIN: &[(&str, bool); 3] = &[
    ("NORMAL_LIGHTING", false),
    ("FORWARD_LIGHTING", false),
    ("SKINNED", true),
];
const SKIN_FORWARD: &[(&str, bool); 3] = &[FORWARD[0], FORWARD[1], SKIN[2]];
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

const fn quad_features(base: &[(&'static str, bool); 3], stock: bool) -> [(&'static str, bool); 5] {
    [
        base[0],
        base[1],
        base[2],
        ("STOCK_TEXTURE_ALPHA", stock),
        ("DISPLACED", false),
    ]
}

const fn displaced(base: &[(&'static str, bool); 3]) -> [(&'static str, bool); 5] {
    let mut features = quad_features(base, false);
    features[4].1 = true;
    features
}

const fn displaced_base(
    name: &'static str,
    features: &'static [(&'static str, bool)],
) -> BuiltinShader {
    BuiltinShader {
        hooks: &["material_fragment", "mesh_vertex_displace"],
        ..material_base(name, features)
    }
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
    material_base(
        "SPRITE_QUAD_SKIN_NORMAL_MATERIAL",
        &quad_features(SKIN_NORMAL, false),
    ),
    displaced_base("MESH_DISPLACED_MATERIAL", &displaced(FLAT)),
    displaced_base("MESH_DISPLACED_FORWARD_MATERIAL", &displaced(FORWARD)),
    displaced_base("SKIN_DISPLACED_MATERIAL", &displaced(SKIN)),
    displaced_base("SKIN_DISPLACED_FORWARD_MATERIAL", &displaced(SKIN_FORWARD)),
    displaced_base("SKIN_DISPLACED_NORMAL_MATERIAL", &displaced(SKIN_NORMAL)),
    BuiltinShader {
        features: &quad_features(FLAT, true),
        ..BuiltinShader::stock("MESH_VERTEX_2D", "render2d::mesh_vertex")
    },
    BuiltinShader {
        features: &quad_features(SKIN, true),
        ..BuiltinShader::stock("SKIN_VERTEX_2D", "render2d::mesh_vertex")
    },
    BuiltinShader {
        features: &quad_features(SKIN_NORMAL, true),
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
    const HOOK: &str = include_str!("tests/fixtures/sprite_hook.txt");
    println!("cargo:rerun-if-changed=tests/fixtures/sprite_hook.txt");
    let variants = [FLAT_MATERIAL, NORMAL_MATERIAL, FORWARD_MATERIAL];
    let out = write_builtins(resolver, &variants)?;
    let bases =
        variants.map(|shader| fs::read_to_string(out.join(format!("{}.wgsl", shader.name))));
    let [flat, normal, forward] = bases;
    let (flat, normal, forward) = (flat?, normal?, forward?);
    let bases = [flat.as_str(), normal.as_str(), forward.as_str()];
    write_hook(
        &out,
        bases,
        "sprite_shader_fixture",
        HOOK,
        &[(SPRITE_COLOR_FIELD, "vec4<f32>")],
    )?;
    write_combat_hooks(&out, bases)
}

fn write_combat_hooks(out: &std::path::Path, bases: [&str; 3]) -> Result<(), Box<dyn Error>> {
    use nara_shader_build::wesl::{WeslSource, lower};

    // Match the field order of the typed MaterialParameters in material::combat_fx.
    const COLOR: &str = "vec4<f32>";
    const UV: &str = "vec2<f32>";
    type Fields = &'static [(&'static str, &'static str)];
    const EFFECTS: &[(&str, Fields)] = &[
        (
            "flash_white",
            &[("flash_color", COLOR), ("flash_amount", "f32")],
        ),
        ("outline", &[("outline_color", COLOR), ("thickness_uv", UV)]),
        (
            "dissolve",
            &[
                ("progress", "f32"),
                ("edge_width", "f32"),
                ("edge_color", COLOR),
            ],
        ),
        (
            "hsv_shift",
            &[
                ("hue_shift", "f32"),
                ("saturation_scale", "f32"),
                ("value_scale", "f32"),
            ],
        ),
        ("uv_scroll", &[("uv_offset", UV), ("uv_scale", UV)]),
        (
            "back_buffer_distort",
            &[
                ("strength", "f32"),
                ("ripple_freq", "f32"),
                ("phase", "f32"),
                ("tint", COLOR),
            ],
        ),
    ];
    for &(name, fields) in EFFECTS {
        let path = format!("shaders/render2d/combat/{name}.wesl");
        println!("cargo:rerun-if-changed={path}");
        let source = fs::read_to_string(&path)?;
        let hook = lower(
            WeslSource::new(&path, &source),
            &[],
            |_| true,
            |path, _| Err(format!("unexpected combat hook import {path}")),
            false,
        )?;
        write_hook(out, bases, name, hook.wgsl(), fields)?;
    }
    Ok(())
}

fn write_hook(
    out: &std::path::Path,
    bases: [&str; 3],
    name: &str,
    hook: &str,
    fields: &[(&str, &str)],
) -> Result<(), Box<dyn Error>> {
    use sprite_shader_format::{encode, program_digests, stock_base_fingerprint};
    use std::fmt::Write;

    let mut members = String::new();
    for (field, ty) in fields {
        writeln!(members, "    {field}: {ty},")?;
    }
    let programs = bases.map(|base| {
        format!(
            "{base}\nstruct MaterialParameters {{\n{members}}};\n\n\
             @group({MATERIAL_BIND_GROUP}) @binding({MATERIAL_UNIFORM_BINDING})\n\
             var<uniform> material_parameters: MaterialParameters;\n\n{hook}\n"
        )
    });
    let [flat, normal, forward] = programs.each_ref().map(String::as_str);
    let module = parse_wgsl(flat)?;
    validate_wgsl(&module, flat)?;
    for source in [normal, forward] {
        validate_wgsl(&parse_wgsl(source)?, source)?;
    }
    let interface =
        shader_interface::interface_digest(&module, fields.iter().map(|field| field.0), |_| None)?;
    let product = encode(
        hook,
        &stock_base_fingerprint(bases),
        &interface,
        &program_digests([flat, normal, forward]),
    )
    .ok_or("sprite shader exceeds the cooked format size limit")?;
    fs::write(out.join(format!("{name}.blake3")), interface)?;
    fs::write(out.join(format!("{name}.ns2s")), product)?;
    Ok(())
}
