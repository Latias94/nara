#[cfg(not(any(feature = "wgpu", feature = "material")))]
fn main() {
    // Cargo rejects renaming `naga` in `[build-dependencies]` when `[dependencies]` also uses
    // `naga`, and sharing `optional = true` would leak `naga` into runtime features. Keep
    // `blake3`/`naga` non-optional here while WESL codegen stays gated behind `nara_shader_build`.
    use blake3 as _;
    use naga as _;
    println!("cargo:rerun-if-changed=build.rs");
}

#[cfg(feature = "material")]
#[path = "src/material/shader/interface.rs"]
mod shader_interface;
#[cfg(feature = "material")]
#[path = "src/material/sprite_shader_format.rs"]
mod sprite_shader_format;

#[cfg(feature = "material")]
use sprite_shader_format::{MATERIAL_BIND_GROUP, MATERIAL_UNIFORM_BINDING, hash_string};

#[cfg(any(feature = "wgpu", feature = "material"))]
mod build_shaders {
    use std::{env, error::Error, path::PathBuf};

    #[cfg(feature = "material")]
    use std::fs;

    #[cfg(feature = "material")]
    use nara_shader_build::build::PackedBuiltins;
    #[cfg(not(feature = "wgpu"))]
    use nara_shader_build::build::write_builtins_dedup;
    #[cfg(feature = "wgpu")]
    use nara_shader_build::build::write_builtins_dedup_with_compute_reflections;
    use nara_shader_build::build::{
        BuiltinCapabilities, BuiltinShader, HookMetadata, MultiRootResolver, dependency_shaders_dir,
    };
    #[cfg(feature = "material")]
    use nara_shader_build::wgsl::{parse_wgsl, validate_wgsl};

    const SPRITE_HOOKS: &[&str] = &["material_fragment"];
    type Features = [(&'static str, bool); 9];
    const FLAT: &Features = &[
        ("NORMAL_LIGHTING", false),
        ("FORWARD_LIGHTING", false),
        ("SKINNED", false),
        ("RASTER_LIGHTING", false),
        ("STOCK_TEXTURE_ALPHA", false),
        ("DISPLACED", false),
        ("MESH_NORMALS", false),
        ("TWO_COLOR", false),
        ("CLIP_MASK", false),
    ];

    #[derive(Clone, Copy)]
    #[cfg_attr(not(feature = "wgpu"), allow(dead_code))]
    enum ShaderFlag {
        Normal,
        Forward,
        Skinned,
        Raster,
        TextureAlpha,
        Displaced,
        MeshNormals,
        TwoColor,
        ClipMask,
    }

    const fn enable(mut features: Features, flag: ShaderFlag) -> Features {
        features[flag as usize].1 = true;
        features
    }

    const NORMAL: &Features = &enable(*FLAT, ShaderFlag::Normal);
    const FORWARD: &Features = &enable(*FLAT, ShaderFlag::Forward);
    const SKIN: &Features = &enable(*FLAT, ShaderFlag::Skinned);
    const SKIN_FORWARD: &Features = &enable(*FORWARD, ShaderFlag::Skinned);
    const SKIN_NORMAL: &Features = &enable(*NORMAL, ShaderFlag::Skinned);
    #[cfg(feature = "wgpu")]
    const RASTER: &Features = &enable(*FLAT, ShaderFlag::Raster);
    #[cfg(feature = "wgpu")]
    const RASTER_FORWARD: &Features = &enable(*FORWARD, ShaderFlag::Raster);
    #[cfg(feature = "wgpu")]
    const RASTER_NORMAL: &Features = &enable(*NORMAL, ShaderFlag::Raster);
    #[cfg(feature = "wgpu")]
    const RASTER_SKIN_FORWARD: &Features = &enable(*SKIN_FORWARD, ShaderFlag::Raster);
    #[cfg(feature = "wgpu")]
    const RASTER_SKIN_NORMAL: &Features = &enable(*SKIN_NORMAL, ShaderFlag::Raster);

    #[cfg(feature = "wgpu")]
    const fn stock(name: &'static str, entry: &'static str) -> BuiltinShader {
        BuiltinShader {
            features: FLAT,
            ..BuiltinShader::stock(name, entry)
        }
    }

    const fn quad_features(base: &Features, stock: bool) -> Features {
        if stock {
            enable(*base, ShaderFlag::TextureAlpha)
        } else {
            *base
        }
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
    const MESH_DISPLACED_MATERIAL: BuiltinShader = displaced_base(
        "MESH_DISPLACED_MATERIAL",
        &const { enable(*FLAT, ShaderFlag::Displaced) },
    );
    const MESH_DISPLACED_FORWARD_MATERIAL: BuiltinShader = displaced_base(
        "MESH_DISPLACED_FORWARD_MATERIAL",
        &const { enable(*FORWARD, ShaderFlag::Displaced) },
    );
    const SKIN_DISPLACED_MATERIAL: BuiltinShader = displaced_base(
        "SKIN_DISPLACED_MATERIAL",
        &const { enable(*SKIN, ShaderFlag::Displaced) },
    );
    const SKIN_DISPLACED_FORWARD_MATERIAL: BuiltinShader = displaced_base(
        "SKIN_DISPLACED_FORWARD_MATERIAL",
        &const { enable(*SKIN_FORWARD, ShaderFlag::Displaced) },
    );
    const SKIN_DISPLACED_NORMAL_MATERIAL: BuiltinShader = displaced_base(
        "SKIN_DISPLACED_NORMAL_MATERIAL",
        &const { enable(*SKIN_NORMAL, ShaderFlag::Displaced) },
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

    #[cfg(not(feature = "wgpu"))]
    const MATERIAL_SHADERS: &[BuiltinShader] = &[
        FLAT_MATERIAL,
        NORMAL_MATERIAL,
        FORWARD_MATERIAL,
        MESH_DISPLACED_MATERIAL,
        MESH_DISPLACED_FORWARD_MATERIAL,
        SKIN_DISPLACED_MATERIAL,
        SKIN_DISPLACED_FORWARD_MATERIAL,
        SKIN_DISPLACED_NORMAL_MATERIAL,
    ];

    #[cfg(feature = "wgpu")]
    const fn dynamic(name: &'static str, base: &'static Features) -> BuiltinShader {
        BuiltinShader {
            features: base,
            ..BuiltinShader::stock(name, "render2d::quad")
        }
    }
    #[cfg(feature = "wgpu")]
    const SHADERS: &[BuiltinShader] = &[
        dynamic(
            "DYNAMIC_FLAT",
            &enable(quad_features(FLAT, true), ShaderFlag::TwoColor),
        ),
        dynamic(
            "DYNAMIC_FORWARD",
            &enable(quad_features(FORWARD, true), ShaderFlag::TwoColor),
        ),
        dynamic(
            "DYNAMIC_FORWARD_RASTER",
            &enable(quad_features(RASTER_FORWARD, true), ShaderFlag::TwoColor),
        ),
        dynamic(
            "DYNAMIC_NORMAL",
            &enable(
                enable(quad_features(NORMAL, true), ShaderFlag::MeshNormals),
                ShaderFlag::TwoColor,
            ),
        ),
        dynamic(
            "DYNAMIC_NORMAL_RASTER",
            &enable(
                enable(quad_features(RASTER_NORMAL, true), ShaderFlag::MeshNormals),
                ShaderFlag::TwoColor,
            ),
        ),
        dynamic(
            "DYNAMIC_MASKED_FLAT",
            &enable(
                enable(quad_features(FLAT, true), ShaderFlag::TwoColor),
                ShaderFlag::ClipMask,
            ),
        ),
        dynamic(
            "DYNAMIC_MASKED_FORWARD",
            &enable(
                enable(quad_features(FORWARD, true), ShaderFlag::TwoColor),
                ShaderFlag::ClipMask,
            ),
        ),
        dynamic(
            "DYNAMIC_MASKED_FORWARD_RASTER",
            &enable(
                enable(quad_features(RASTER_FORWARD, true), ShaderFlag::TwoColor),
                ShaderFlag::ClipMask,
            ),
        ),
        dynamic(
            "DYNAMIC_MASKED_NORMAL",
            &enable(
                enable(
                    enable(quad_features(NORMAL, true), ShaderFlag::MeshNormals),
                    ShaderFlag::TwoColor,
                ),
                ShaderFlag::ClipMask,
            ),
        ),
        dynamic(
            "DYNAMIC_MASKED_NORMAL_RASTER",
            &enable(
                enable(
                    enable(quad_features(RASTER_NORMAL, true), ShaderFlag::MeshNormals),
                    ShaderFlag::TwoColor,
                ),
                ShaderFlag::ClipMask,
            ),
        ),
        stock("LIGHTING_2D", "render2d::lighting"),
        BuiltinShader {
            features: RASTER,
            ..BuiltinShader::stock("LIGHTING_2D_RASTER", "render2d::lighting")
        },
        stock("LIGHT_COOKIE_2D", "render2d::light_cookie"),
        stock("TILED_LIGHTS_2D", "render2d::tiled_lights"),
        stock("GI_2D_RADIANCE", "render2d::gi_2d_radiance"),
        stock("GI_2D_CASCADES", "render2d::gi_2d_cascades"),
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
        BuiltinShader {
            features: &quad_features(RASTER_FORWARD, true),
            ..BuiltinShader::stock("SPRITE_QUAD_FORWARD_RASTER", "render2d::quad")
        },
        BuiltinShader {
            features: &quad_features(RASTER_NORMAL, true),
            ..BuiltinShader::stock("SPRITE_QUAD_NORMAL_RASTER", "render2d::quad")
        },
        BuiltinShader {
            features: &quad_features(RASTER_SKIN_NORMAL, true),
            ..BuiltinShader::stock("SPRITE_QUAD_SKIN_NORMAL_RASTER", "render2d::quad")
        },
        material_base(
            "SPRITE_QUAD_FORWARD_RASTER_MATERIAL",
            &quad_features(RASTER_FORWARD, false),
        ),
        material_base(
            "SPRITE_QUAD_NORMAL_RASTER_MATERIAL",
            &quad_features(RASTER_NORMAL, false),
        ),
        material_base(
            "SPRITE_QUAD_SKIN_NORMAL_RASTER_MATERIAL",
            &quad_features(RASTER_SKIN_NORMAL, false),
        ),
        stock("MULTI_MESH_VERTEX", "render2d::multi_mesh_vertex"),
        material_base(
            "SPRITE_QUAD_SKIN_NORMAL_MATERIAL",
            &quad_features(SKIN_NORMAL, false),
        ),
        MESH_DISPLACED_MATERIAL,
        MESH_DISPLACED_FORWARD_MATERIAL,
        displaced_base(
            "MESH_DISPLACED_NORMAL_MATERIAL",
            &const { enable(*NORMAL, ShaderFlag::Displaced) },
        ),
        displaced_base(
            "MESH_DISPLACED_FORWARD_RASTER_MATERIAL",
            &const { enable(*RASTER_FORWARD, ShaderFlag::Displaced) },
        ),
        displaced_base(
            "MESH_DISPLACED_NORMAL_RASTER_MATERIAL",
            &const { enable(*RASTER_NORMAL, ShaderFlag::Displaced) },
        ),
        SKIN_DISPLACED_MATERIAL,
        SKIN_DISPLACED_FORWARD_MATERIAL,
        SKIN_DISPLACED_NORMAL_MATERIAL,
        displaced_base(
            "SKIN_DISPLACED_FORWARD_RASTER_MATERIAL",
            &const { enable(*RASTER_SKIN_FORWARD, ShaderFlag::Displaced) },
        ),
        displaced_base(
            "SKIN_DISPLACED_NORMAL_RASTER_MATERIAL",
            &const { enable(*RASTER_SKIN_NORMAL, ShaderFlag::Displaced) },
        ),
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
            features: &enable(*NORMAL, ShaderFlag::MeshNormals),
            ..BuiltinShader::stock("MESH_NORMAL_VERTEX_2D", "render2d::mesh_vertex")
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
        tile_vertex("TILE_VERTEX_UNIFORM", false, &tile_features(false, false)),
        tile_vertex("TILE_VERTEX_IMMEDIATE", true, &tile_features(true, false)),
        tile_vertex(
            "TILE_NORMAL_VERTEX_UNIFORM",
            false,
            &tile_features(false, true),
        ),
        tile_vertex(
            "TILE_NORMAL_VERTEX_IMMEDIATE",
            true,
            &tile_features(true, true),
        ),
    ];

    #[cfg(feature = "wgpu")]
    const fn tile_features(immediate: bool, normal: bool) -> [(&'static str, bool); 7] {
        [
            ("TILE_IMMEDIATE", immediate),
            ("NORMAL_LIGHTING", normal),
            ("SKINNED", false),
            ("DISPLACED", false),
            ("MESH_NORMALS", false),
            ("TWO_COLOR", false),
            ("CLIP_MASK", false),
        ]
    }

    #[cfg(feature = "wgpu")]
    const fn tile_vertex(
        name: &'static str,
        immediate: bool,
        features: &'static [(&'static str, bool)],
    ) -> BuiltinShader {
        BuiltinShader {
            features,
            capabilities: if immediate {
                BuiltinCapabilities::Immediates
            } else {
                BuiltinCapabilities::Empty
            },
            ..BuiltinShader::stock(name, "render2d::tile_vertex")
        }
    }

    pub(super) fn run() -> Result<(), Box<dyn Error>> {
        let shaders =
            PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
                .join("shaders");
        let core_shaders = dependency_shaders_dir("DEP_NARA_RENDER_SHADERS_SHADERS_DIR")?;
        let resolver = MultiRootResolver::default()
            .mount_namespaces(shaders, &["render2d"])
            .mount_namespaces(core_shaders, &["core", "post"]);
        #[cfg(feature = "wgpu")]
        let builtins = write_builtins_dedup_with_compute_reflections(
            &resolver,
            SHADERS,
            "::nara_render_core",
        )?;
        #[cfg(not(feature = "wgpu"))]
        let builtins = write_builtins_dedup(&resolver, MATERIAL_SHADERS)?;
        #[cfg(feature = "material")]
        write_sprite_shader_metadata(&resolver, &builtins)?;
        Ok(())
    }

    #[cfg(feature = "material")]
    fn write_sprite_shader_metadata(
        resolver: &MultiRootResolver,
        builtins: &PackedBuiltins,
    ) -> Result<(), Box<dyn Error>> {
        const HOOK: &str = include_str!("tests/fixtures/sprite_hook.txt");
        println!("cargo:rerun-if-changed=tests/fixtures/sprite_hook.txt");
        let bases = [
            builtins.source(FLAT_MATERIAL.name)?,
            builtins.source(NORMAL_MATERIAL.name)?,
            builtins.source(FORWARD_MATERIAL.name)?,
        ];
        write_hook(
            &builtins.out,
            bases,
            "sprite_shader_fixture",
            HOOK,
            &[("color", "vec4<f32>")],
            &[],
        )?;
        println!("cargo:rerun-if-changed=tests/fixtures/dissolve_hook.txt");
        write_hook(
            &builtins.out,
            bases,
            "dissolve_fixture",
            include_str!("tests/fixtures/dissolve_hook.txt"),
            &[("edge_color", "vec4<f32>"), ("progress", "f32")],
            &["noise"],
        )?;
        write_stock_hooks(resolver, &builtins.out, bases)?;
        resolver.emit_dependencies()?;
        Ok(())
    }

    #[cfg(feature = "material")]
    fn write_stock_hooks(
        resolver: &MultiRootResolver,
        out: &std::path::Path,
        bases: [&str; 3],
    ) -> Result<(), Box<dyn Error>> {
        use nara_shader_build::wesl::{WeslSource, lower};

        // Match the field order of the typed MaterialParameters in the stock presets.
        const COLOR: &str = "vec4<f32>";
        const UV: &str = "vec2<f32>";
        type Fields = &'static [(&'static str, &'static str)];
        const EFFECTS: &[(&str, Fields)] = &[
            (
                "flash_white",
                &[("flash_color", COLOR), ("flash_amount", "f32")],
            ),
            (
                "water_2d",
                &[
                    ("shallow_color", COLOR),
                    ("deep_color", COLOR),
                    ("foam_color", COLOR),
                    ("refraction_strength", "f32"),
                    ("reflection_strength", "f32"),
                    ("caustics_strength", "f32"),
                    ("foam_thickness", "f32"),
                    ("wave_freq", "f32"),
                    ("phase", "f32"),
                    ("surface_screen_y", "f32"),
                    ("screen_height_uv", "f32"),
                ],
            ),
            (
                "sdf_shape",
                &[
                    ("primitive", COLOR),
                    ("corners", COLOR),
                    ("extent", UV),
                    ("stroke_width", "f32"),
                    ("softness", "f32"),
                    ("fill_color", COLOR),
                    ("stroke_color", COLOR),
                    ("glow_color", COLOR),
                    ("glow_radius", "f32"),
                ],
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
            let path = if matches!(name, "sdf_shape" | "water_2d") {
                format!("shaders/render2d/{name}.wesl")
            } else {
                format!("shaders/render2d/combat/{name}.wesl")
            };
            let source = resolver.read_fragment(std::path::Path::new(&path))?;
            let hook = lower(
                WeslSource::new(&path, &source),
                &[],
                |_| true,
                |path, _| Err(format!("unexpected stock hook import {path}")),
                false,
            )?;
            write_hook(out, bases, name, hook.wgsl(), fields, &[])?;
        }
        Ok(())
    }

    #[cfg(feature = "material")]
    fn write_hook(
        out: &std::path::Path,
        bases: [&str; 3],
        name: &str,
        hook: &str,
        fields: &[(&str, &str)],
        textures: &[&str],
    ) -> Result<(), Box<dyn Error>> {
        use super::{
            MATERIAL_BIND_GROUP, MATERIAL_UNIFORM_BINDING, shader_interface,
            sprite_shader_format::{encode, program_digests, stock_base_fingerprint},
        };
        use std::fmt::Write;

        let mut members = String::new();
        for (field, ty) in fields {
            writeln!(members, "    {field}: {ty},")?;
        }
        let mut bindings = String::new();
        for (index, texture) in textures.iter().enumerate() {
            writeln!(
                bindings,
                "\n@group({MATERIAL_BIND_GROUP}) @binding({})\nvar {texture}: texture_2d<f32>;",
                index + 1
            )?;
        }
        let programs = bases.map(|base| {
            format!(
                "{base}\nstruct MaterialParameters {{\n{members}}};\n\n\
                 @group({MATERIAL_BIND_GROUP}) @binding({MATERIAL_UNIFORM_BINDING})\n\
                 var<uniform> material_parameters: MaterialParameters;\n{bindings}\n{hook}\n"
            )
        });
        let [flat, normal, forward] = programs.each_ref().map(String::as_str);
        let module = parse_wgsl(flat)?;
        validate_wgsl(&module, flat)?;
        for source in [normal, forward] {
            validate_wgsl(&parse_wgsl(source)?, source)?;
        }
        let interface = shader_interface::interface_digest(
            &module,
            fields.iter().map(|field| field.0),
            |binding| textures.get(binding as usize - 1).copied(),
        )?;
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
}

#[cfg(any(feature = "wgpu", feature = "material"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    build_shaders::run()
}
