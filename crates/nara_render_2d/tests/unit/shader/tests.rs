#[test]
fn builtin_float_literals_fit_f32() {
    for (name, wgsl) in super::builtin::all_builtins() {
        nara_shader_build::assert_wgsl_float_literals_fit_f32(name, wgsl);
    }
}

fn assert_msl(name: &str, source: &str) {
    use naga::{
        ImageClass, TypeInner,
        back::{msl, pipeline_constants},
    };
    use nara_shader_build::wgsl::parse_wgsl;

    let module = parse_wgsl(source).unwrap_or_else(|e| panic!("{name}: {e}"));
    // Check the original IR before specialization can remove unused helpers.
    let helpers = module
        .functions
        .iter()
        .map(|(_, function)| (function.name.as_deref().unwrap_or("<unnamed>"), function));
    let entries = module
        .entry_points
        .iter()
        .map(|entry| (entry.name.as_str(), &entry.function));
    for (function, body) in helpers.chain(entries) {
        for (index, argument) in body.arguments.iter().enumerate() {
            assert!(
                !matches!(
                    module.types[argument.ty].inner,
                    TypeInner::Image {
                        class: ImageClass::Storage { .. },
                        ..
                    }
                ),
                "{name}: {function} argument {index} is a storage texture"
            );
        }
    }

    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::default() | naga::valid::Capabilities::IMMEDIATES,
    )
    .validate(&module)
    .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(source)));
    let (module, info) =
        pipeline_constants::process_overrides(&module, &info, None, &Default::default())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut options = msl::Options {
        fake_missing_bindings: false,
        lang_version: (3, 0),
        ..Default::default()
    };

    // Particle compute and draw reuse slots, so bind only globals reachable by this entry.
    for (index, entry) in module.entry_points.iter().enumerate() {
        let usage = info.get_entry_point(index);
        let mut bindings = msl::EntryPointResources::default();
        let (mut buffers, mut textures, mut samplers) = (0.., 0.., 0..);

        for (handle, global) in module.global_variables.iter() {
            if usage[handle].is_empty() {
                continue;
            }
            if global.space == naga::AddressSpace::Immediate {
                bindings.immediates_buffer = buffers.next();
                continue;
            }
            let Some(binding) = global.binding else {
                continue;
            };
            let mut target = msl::BindTarget::default();
            match module.types[global.ty].inner {
                TypeInner::Image { .. } => target.texture = textures.next(),
                TypeInner::Sampler { .. } => {
                    target.sampler = samplers.next().map(msl::BindSamplerTarget::Resource)
                }
                _ => target.buffer = buffers.next(),
            }
            target.mutable = usage[handle].contains(naga::valid::GlobalUse::WRITE);
            assert!(
                bindings.resources.insert(binding, target).is_none(),
                "{name}/{}",
                entry.name
            );
        }
        bindings.sizes_buffer = buffers.next();
        options
            .per_entry_point_map
            .insert(entry.name.clone(), bindings);
    }

    let (_, translation) = msl::write_string(&module, &info, &options, &Default::default())
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    assert!(!module.entry_points.is_empty(), "{name}");
    assert_eq!(
        translation.entry_point_names.len(),
        module.entry_points.len(),
        "{name}"
    );
    for (entry, result) in module
        .entry_points
        .iter()
        .zip(translation.entry_point_names)
    {
        result.unwrap_or_else(|e| panic!("{name}/{}: {e}", entry.name));
    }
}

fn hooked_material_source(name: &str, source: &str) -> String {
    let mut shader = source.to_owned();
    let mut samples = Vec::new();
    for binding in 1..=8 {
        shader.push_str(&format!(
            "\n@group(1) @binding({binding}) var image_{binding}: texture_2d<f32>;"
        ));
        samples.push(format!(
            "textureSampleLevel(image_{binding}, sprite_sampler, uv, 0.0)"
        ));
    }
    shader.push_str(&format!(
        r"
        @group(1) @binding(0) var<uniform> params: vec4f;
        fn all_maps(uv: vec2f) -> vec4f {{ return ({}) * params; }}
        fn material_fragment(sampled:vec4f,tint:vec4f,uv:vec2f)->vec4f {{
            return sampled * tint * all_maps(uv) * nara_view.viewport.z;
        }}",
        samples.join(" + "),
    ));
    if name.contains("DISPLACED") {
        shader.push_str(
            r"
            fn mesh_vertex_displace(position: vec2f, uv: vec2f) -> vec2f {
                return all_maps(uv).xy * nara_view.virtual_elapsed;
            }",
        );
    }
    shader
}

#[test]
fn builtin_shaders_and_material_bases_lower_to_msl() {
    for (name, source) in super::builtin::all_builtins() {
        if name.ends_with("_MATERIAL") {
            assert_msl(name, &hooked_material_source(name, source));
        } else {
            assert_msl(name, source);
        }
    }
}

#[cfg(feature = "sprite-render")]
#[test]
fn cooked_combat_materials_lower_to_msl() {
    for binding in crate::material::combat_fx::samples() {
        let generation = binding.generation();
        let shader = generation.shader();
        let id = generation.declaration().id();
        for (name, source) in [
            ("flat", shader.source()),
            ("normal", shader.normal_shader_source()),
            ("forward", shader.forward_shader_source()),
        ] {
            assert_msl(&format!("{id}/{name}"), source);
        }
    }
}

#[test]
fn builtin_entry_points_survive_lowering() {
    use naga::{
        ShaderStage::{Compute, Fragment, Vertex},
        valid::{Capabilities, ValidationFlags, Validator},
    };

    use super::builtin::*;

    let sprite_material = format!(
        "{}\nfn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {{ return sampled * tint; }}",
        SPRITE_QUAD_MATERIAL()
    );
    let normal_material = format!(
        "{}\nfn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {{ return sampled * tint; }}",
        SPRITE_QUAD_NORMAL_MATERIAL()
    );
    let sprite_entries = &[
        (Vertex, "vs_main"),
        (Fragment, "fs_opaque"),
        (Fragment, "fs_main"),
    ];
    let normal_entries = &[
        (Vertex, "vs_main"),
        (Fragment, "fs_opaque"),
        (Fragment, "fs_main"),
        (Fragment, "fs_coverage_opaque"),
        (Fragment, "fs_coverage_main"),
    ];
    let cases: &[(&str, &str, Capabilities, &[_])] = &[
        (
            "LIGHTING_2D",
            LIGHTING_2D(),
            Capabilities::empty(),
            &[
                (Vertex, "vs_main"),
                (Fragment, "fs_main"),
                (Fragment, "fs_mixed"),
                (Fragment, "fs_alpha"),
            ],
        ),
        (
            "TILED_LIGHTS_2D",
            TILED_LIGHTS_2D(),
            Capabilities::empty(),
            &[(Compute, "bin_lights")],
        ),
        (
            "SHADOW_FIELD_2D",
            SHADOW_FIELD_2D(),
            Capabilities::empty(),
            &[(Compute, "seed"), (Compute, "flood"), (Compute, "evaluate")],
        ),
        (
            "TRAIL_VERTEX_2D",
            TRAIL_VERTEX_2D(),
            Capabilities::empty(),
            &[(Vertex, "vs_main")],
        ),
        (
            "GPU_PARTICLES_2D",
            GPU_PARTICLES_2D(),
            Capabilities::empty(),
            &[
                (Compute, "cs_advance"),
                (Compute, "cs_plan"),
                (Compute, "cs_compact"),
                (Vertex, "vs_particle"),
                (Fragment, "fs_opaque"),
                (Fragment, "fs_main"),
            ],
        ),
        (
            "SPRITE_QUAD",
            SPRITE_QUAD(),
            Capabilities::empty(),
            sprite_entries,
        ),
        (
            "SPRITE_QUAD_MATERIAL",
            &sprite_material,
            Capabilities::empty(),
            sprite_entries,
        ),
        (
            "SPRITE_QUAD_NORMAL",
            SPRITE_QUAD_NORMAL(),
            Capabilities::empty(),
            normal_entries,
        ),
        (
            "SPRITE_QUAD_NORMAL_MATERIAL",
            &normal_material,
            Capabilities::empty(),
            normal_entries,
        ),
        (
            "TILE_VERTEX_UNIFORM",
            TILE_VERTEX_UNIFORM(),
            Capabilities::empty(),
            &[(Vertex, "vs_tile")],
        ),
        (
            "TILE_VERTEX_IMMEDIATE",
            TILE_VERTEX_IMMEDIATE(),
            Capabilities::IMMEDIATES,
            &[(Vertex, "vs_tile")],
        ),
        (
            "TILE_NORMAL_VERTEX_IMMEDIATE",
            TILE_NORMAL_VERTEX_IMMEDIATE(),
            Capabilities::IMMEDIATES,
            &[(Vertex, "vs_tile")],
        ),
    ];
    for &(name, source, capabilities, entries) in cases {
        let module = naga::front::wgsl::parse_str(source)
            .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(source)));
        Validator::new(ValidationFlags::all(), capabilities)
            .validate(&module)
            .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(source)));
        assert_eq!(module.entry_points.len(), entries.len(), "{name}");
        for &(stage, entry) in entries {
            assert!(
                module
                    .entry_points
                    .iter()
                    .any(|point| point.stage == stage && point.name == entry),
                "{name} is missing {stage:?} entry point {entry}"
            );
        }
    }
}

#[test]
fn radiance_compiles_with_a_defined_polar_angle_at_the_origin() {
    use naga::{Expression, MathFunction};
    let module = nara_shader_build::wgsl::parse_wgsl(super::builtin::GI_2D_RADIANCE()).unwrap();
    let mut angles = 0;
    for (_, function) in module.functions.iter() {
        for (_, expr) in function.expressions.iter() {
            if let Expression::Math {
                fun: MathFunction::Atan2,
                arg1: Some(y),
                ..
            } = expr
            {
                assert!(matches!(
                    function.expressions[*y],
                    Expression::Select { .. }
                ));
                angles += 1;
            }
        }
    }
    assert_eq!(angles, 1);
}
