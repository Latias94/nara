use naga::{
    TypeInner,
    back::{hlsl, msl, spv, wgsl},
    valid::{Capabilities, ValidationFlags, Validator},
};
use wesl::{CompileOptions, Feature, Features, ManglerKind, resolver::VirtualResolver};

// WESL 0.6 requires naga-ext at parse time, even for a disabled branch. The
// conditional enable works with both binding_array<T, 16> and binding_array<T>.
const SOURCE: &str = r#"
@if(BINDLESS_MATERIALS) enable wgpu_binding_array;
struct Surface { color: vec4f, packed: u32 }
@group(1) @binding(0) var<storage, read> surfaces: array<Surface>;
@if(BINDLESS_MATERIALS) @group(2) @binding(0) var bindless_textures: binding_array<texture_2d<f32>, 16>;
@if(BINDLESS_MATERIALS) @group(2) @binding(1) var bindless_samplers: binding_array<sampler, 16>;
@if(!BINDLESS_MATERIALS) @group(2) @binding(0) var base_texture: texture_2d<f32>;
@if(!BINDLESS_MATERIALS) @group(2) @binding(1) var base_sampler: sampler;

@fragment fn shade(@location(0) uv: vec2f, @location(1) @interpolate(flat) surface_index: u32) -> @location(0) vec4f {
    let surface = surfaces[surface_index];
    @if(BINDLESS_MATERIALS) {
        let tex_idx = surface.packed & 15u;
        let samp_idx = (surface.packed >> 16u) & 15u;
        return surface.color * textureSampleGrad(bindless_textures[tex_idx], bindless_samplers[samp_idx], uv, dpdx(uv), dpdy(uv));
    }
    @if(!BINDLESS_MATERIALS) {
        return surface.color * textureSampleGrad(base_texture, base_sampler, uv, dpdx(uv), dpdy(uv));
    }
}
"#;

fn emit_wgsl(source: &str, arrays: bool) -> String {
    let mut options = CompileOptions {
        strip: false,
        validate: false,
        mangler: ManglerKind::None,
        features: Features {
            default: Feature::Error,
            ..Default::default()
        },
        ..Default::default()
    };
    options.features.set("BINDLESS_MATERIALS", arrays);
    let mut resolver = VirtualResolver::new();
    let root: wesl::syntax::ModulePath = "package::material".parse().unwrap();
    resolver.add_module(root.clone(), source.into());
    let compiled = wesl::compile(&root, &options, &resolver).unwrap_or_else(|err| panic!("{err}"));
    nara_shader_build::lowering::emit(&compiled.syntax, |_, _, _| {})
}

fn lower(source: &str, arrays: bool) {
    let text = emit_wgsl(source, arrays);
    assert_eq!(text.contains("binding_array"), arrays, "{text}");
    assert_eq!(
        text.contains("enable wgpu_binding_array;"),
        arrays,
        "{text}"
    );
    lower_wgsl(&text, arrays, source.contains(", 16>").then_some(16));
}

fn lower_wgsl(text: &str, arrays: bool, expected: Option<u32>) {
    let module = naga::front::wgsl::parse_str(text)
        .unwrap_or_else(|err| panic!("{}", err.emit_to_string(text)));
    let caps = if arrays {
        Capabilities::default()
            | Capabilities::TEXTURE_AND_SAMPLER_BINDING_ARRAY
            | Capabilities::TEXTURE_AND_SAMPLER_BINDING_ARRAY_NON_UNIFORM_INDEXING
    } else {
        Capabilities::empty()
    };
    if arrays {
        assert!(
            Validator::new(ValidationFlags::all(), Capabilities::empty())
                .validate(&module)
                .is_err()
        );
        let sizes: Vec<_> = module
            .global_variables
            .iter()
            .filter_map(|(_, var)| {
                let naga::TypeInner::BindingArray { size, .. } = module.types[var.ty].inner else {
                    return None;
                };
                Some(match size {
                    naga::ArraySize::Constant(n) => Some(n.get()),
                    naga::ArraySize::Dynamic => None,
                    naga::ArraySize::Pending(_) => panic!("unexpected override"),
                })
            })
            .collect();
        assert_eq!(sizes, [expected; 2]);
    }
    let info = Validator::new(ValidationFlags::all(), caps)
        .validate(&module)
        .unwrap();
    // Naga 30's WGSL writer cannot serialize ray queries.
    assert!(
        !module
            .types
            .iter()
            .any(|(_, ty)| matches!(ty.inner, TypeInner::RayQuery { .. }))
    );
    let wgsl = wgsl::write_string(&module, &info, wgsl::WriterFlags::empty()).unwrap();
    assert_eq!(wgsl.contains("binding_array"), arrays);
    check_native_backends(&module, &info, NativeCase::Material { arrays });
}

#[test]
fn ray_query_wesl_lowers_to_msl_spirv_and_hlsl() {
    let text = emit_wgsl(
        r"
        enable wgpu_ray_query;
        @group(0) @binding(0) var acc: acceleration_structure;
        @group(0) @binding(1) var<storage, read_write> hits: array<vec4f, 4>;
        @compute @workgroup_size(4)
        fn trace(@builtin(local_invocation_index) i: u32) {
            let origin = vec3f(0.0, 0.0, 1.0);
            var rq: ray_query;
            rayQueryInitialize(&rq, acc, RayDesc(0u, 5u, 0.001, 10.0, origin, -origin));
            while rayQueryProceed(&rq) {}
            let hit = rayQueryGetCommittedIntersection(&rq);
            if hit.kind == 1u {
                hits[i] = vec4f(hit.t, hit.barycentrics, select(0.0, 1.0, hit.front_face));
            }
        }
    ",
        false,
    );
    let module = naga::front::wgsl::parse_str(&text)
        .unwrap_or_else(|err| panic!("{}", err.emit_to_string(&text)));
    let info = Validator::new(
        ValidationFlags::all(),
        Capabilities::default() | Capabilities::RAY_QUERY,
    )
    .validate(&module)
    .unwrap();
    check_native_backends(&module, &info, NativeCase::RayQuery);
}

enum NativeCase {
    Material { arrays: bool },
    RayQuery,
}

fn check_native_backends(module: &naga::Module, info: &naga::valid::ModuleInfo, case: NativeCase) {
    let ray_query = matches!(case, NativeCase::RayQuery);
    let arrays = matches!(case, NativeCase::Material { arrays: true });
    let (module, info) =
        naga::back::pipeline_constants::process_overrides(module, info, None, &Default::default())
            .unwrap();
    let mut metal = msl::Options {
        lang_version: (3, 0),
        fake_missing_bindings: false,
        ..Default::default()
    };
    let mut resources = msl::EntryPointResources {
        sizes_buffer: Some(30),
        ..Default::default()
    };
    let mut dx = hlsl::Options {
        shader_model: if ray_query {
            hlsl::ShaderModel::V6_5
        } else {
            hlsl::ShaderModel::V6_0
        },
        fake_missing_bindings: false,
        ..Default::default()
    };
    let mut vk = spv::Options {
        fake_missing_bindings: false,
        ..Default::default()
    };
    if ray_query {
        vk.lang_version = (1, 4);
    }
    let (mut buffers, mut textures, mut samplers) = (0.., 0.., 0..);
    for (_, var) in module.global_variables.iter() {
        let Some(key) = var.binding else { continue };
        let naga::ResourceBinding { group, binding } = key;
        let ty = &module.types[var.ty].inner;
        let binding_array_size = matches!(ty, TypeInner::BindingArray { .. }).then_some(16);
        dx.sampler_buffer_binding_map.insert(
            hlsl::SamplerIndexBufferKey { group },
            hlsl::BindTarget {
                space: 8 + group as u8,
                ..Default::default()
            },
        );
        vk.binding_map.insert(
            key,
            spv::BindingInfo {
                descriptor_set: group,
                binding,
                binding_array_size,
                external_texture: false,
            },
        );
        dx.binding_map.insert(
            key,
            hlsl::BindTarget {
                space: group as u8,
                register: binding * 16,
                binding_array_size,
                ..Default::default()
            },
        );
        // Metal uses argument buffer slots for both arrays. Naga 30 only takes
        // explicit binding_array_size overrides on the SPIR-V and HLSL targets.
        let mut target = msl::BindTarget::default();
        match ty {
            TypeInner::Image { .. } => target.texture = textures.next(),
            TypeInner::Sampler { .. } => {
                target.sampler = samplers.next().map(msl::BindSamplerTarget::Resource)
            }
            _ => target.buffer = buffers.next(),
        }
        resources.resources.insert(key, target);
    }
    for entry in &module.entry_points {
        metal
            .per_entry_point_map
            .insert(entry.name.clone(), resources.clone());
    }
    let (msl, entry) = msl::write_string(&module, &info, &metal, &Default::default()).unwrap();
    assert!(
        entry.entry_point_names.iter().all(Result::is_ok)
            && msl.contains(if ray_query {
                "intersection_query"
            } else {
                "gradient2d"
            }),
        "{entry:?} {msl}"
    );
    let words = spv::write_vec(&module, &info, &vk, None).unwrap();
    assert_eq!(words[0], 0x07230203);
    // OpCapability has two words. Ensure the extension is actually used.
    assert_eq!(
        words
            .windows(2)
            .any(|pair| pair == [(2 << 16) | 17, spv::Capability::ShaderNonUniform as u32]),
        arrays
    );
    let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert_eq!(
        String::from_utf8_lossy(&bytes).contains("SPV_EXT_descriptor_indexing"),
        arrays
    );
    if ray_query {
        assert_eq!(words[1], 0x0001_0400);
        assert!(String::from_utf8_lossy(&bytes).contains("SPV_KHR_ray_query"));
    }
    let mut hlsl = String::new();
    let entry = hlsl::Writer::new(&mut hlsl, &dx, &Default::default())
        .write(&module, &info, None)
        .unwrap();
    assert!(
        entry.entry_point_names.iter().all(Result::is_ok)
            && hlsl.contains(if ray_query {
                "TraceRayInline"
            } else {
                "SampleGrad"
            }),
        "{hlsl}"
    );
    assert_eq!(hlsl.contains("NonUniformResourceIndex"), arrays, "{hlsl}");
}

#[test]
fn tier_one_core() {
    lower(SOURCE, false);
}
#[test]
fn tier_three_sized() {
    lower(SOURCE, true);
}
#[test]
fn tier_three_unsized() {
    lower(&SOURCE.replace(", 16>", ">"), true);
}

#[test]
fn stock_lean_and_material_replays_lower_to_msl_spirv_and_hlsl() {
    use nara_pbr_shader::{builtin as pbr, replay};
    #[cfg(feature = "wgpu")]
    #[allow(dead_code)]
    mod builtin {
        include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
    }
    for base in [pbr::PBR_LEAN_BINDLESS(), pbr::PBR_LEAN_BINDLESS_NO_CLOUD()] {
        lower_wgsl(base, true, None);
        let surface = "nara_surface_";
        #[cfg(feature = "wgpu")]
        let motion = "nara_motion_";
        for (prefix, extension) in [
            (surface, pbr::oit_material()),
            #[cfg(feature = "wgpu")]
            (surface, builtin::reflectance_lean()),
            #[cfg(feature = "wgpu")]
            (surface, builtin::normal_material()),
            #[cfg(feature = "wgpu")]
            (surface, builtin::transparent_material()),
            #[cfg(feature = "wgpu")]
            (motion, builtin::motion_material()),
            #[cfg(feature = "wgpu")]
            (motion, builtin::motion_material_msaa()),
        ] {
            let (_, source) = replay::append_source(base, prefix, extension);
            lower_wgsl(&source, true, None);
        }
    }
}
