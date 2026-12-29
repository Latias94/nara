use naga::{
    ResourceBinding,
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

fn lower(source: &str, arrays: bool) {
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
    let text = nara_shader_build::lowering::emit(&compiled.syntax, |_, _, _| {});
    assert_eq!(text.contains("binding_array"), arrays, "{text}");
    assert_eq!(
        text.contains("enable wgpu_binding_array;"),
        arrays,
        "{text}"
    );
    let module = naga::front::wgsl::parse_str(&text)
        .unwrap_or_else(|err| panic!("{}", err.emit_to_string(&text)));
    let caps = if arrays {
        Capabilities::TEXTURE_AND_SAMPLER_BINDING_ARRAY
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
        let expected = if source.contains(", 16>") {
            Some(16)
        } else {
            None
        };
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
    let wgsl = wgsl::write_string(&module, &info, wgsl::WriterFlags::empty()).unwrap();
    assert_eq!(wgsl.contains("binding_array"), arrays);

    let mut metal = msl::Options {
        lang_version: (3, 0),
        fake_missing_bindings: false,
        ..Default::default()
    };
    let mut resources = msl::EntryPointResources {
        sizes_buffer: Some(3),
        ..Default::default()
    };
    let mut dx = hlsl::Options {
        shader_model: hlsl::ShaderModel::V6_0,
        fake_missing_bindings: false,
        ..Default::default()
    };
    let mut vk = spv::Options {
        fake_missing_bindings: false,
        ..Default::default()
    };
    for (group, binding) in [(1, 0), (2, 0), (2, 1)] {
        let key = ResourceBinding { group, binding };
        let binding_array_size = (group == 2 && arrays).then_some(16);
        vk.binding_map.insert(
            key,
            spv::BindingInfo {
                descriptor_set: group,
                binding,
                binding_array_size,
            },
        );
        dx.binding_map.insert(
            key,
            hlsl::BindTarget {
                space: group as u8,
                register: 0,
                binding_array_size,
                ..Default::default()
            },
        );
        // Metal uses argument buffer slots for both arrays. Naga 30 only takes
        // explicit binding_array_size overrides on the SPIR-V and HLSL targets.
        let mut target = msl::BindTarget::default();
        match (group, binding, arrays) {
            (1, _, _) => target.buffer = Some(0),
            (_, _, true) => target.buffer = Some(1 + binding as u8),
            (_, 0, _) => target.texture = Some(0),
            _ => target.sampler = Some(msl::BindSamplerTarget::Resource(0)),
        }
        resources.resources.insert(key, target);
    }
    metal.per_entry_point_map.insert("shade".into(), resources);
    let (msl, entry) = msl::write_string(&module, &info, &metal, &Default::default()).unwrap();
    assert!(
        entry.entry_point_names[0].is_ok() && msl.contains("gradient2d"),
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
    dx.sampler_buffer_binding_map.insert(
        hlsl::SamplerIndexBufferKey { group: 2 },
        hlsl::BindTarget {
            space: 3,
            ..Default::default()
        },
    );
    let mut hlsl = String::new();
    let entry = hlsl::Writer::new(&mut hlsl, &dx, &Default::default())
        .write(&module, &info, None)
        .unwrap();
    assert!(
        entry.entry_point_names[0].is_ok() && hlsl.contains("SampleGrad"),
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
