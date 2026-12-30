use super::*;
use crate::wgsl::{parse_wgsl, validate_wgsl};

#[test]
fn reflects_only_reachable_bindings_and_rounds_each_shared_variable() {
    let source = r"
        @group(0) @binding(1) var<uniform> params: vec4u;
        @group(1) @binding(1) var<storage, read> src: array<vec3u>;
        @group(1) @binding(3) var<storage, read_write> dst: array<u32>;
        var<workgroup> word: u32;
        var<workgroup> scratch: array<u32, 5>;
        fn read_word() -> u32 { return src[params.x].y; }
        @compute @workgroup_size(8, 2) fn step() {
            word = read_word();
            scratch[0] = word;
            dst[0] = scratch[0];
        }
        @compute @workgroup_size(1) fn clear_all() { dst[0] = 0u; }
        @fragment fn fragment() -> @location(0) vec4f { return vec4f(1.0); }
    ";
    let module = parse_wgsl(source).unwrap();
    let info = validate_wgsl(&module, source).unwrap();
    let step = reflect(&module, &info, "step").unwrap();
    assert_eq!(step.workgroup_size, [8, 2, 1]);
    assert_eq!(step.workgroup_storage_bytes, 48);
    let dst = ReflectedBinding {
        group: 1,
        binding: 3,
        abi: ResourceAbi::Buffer,
        kind: Resource::StorageBuffer {
            read_only: false,
            min_size: 4,
        },
    };
    assert_eq!(
        step.bindings,
        [
            ReflectedBinding {
                group: 0,
                binding: 1,
                abi: ResourceAbi::Buffer,
                kind: Resource::UniformBuffer { min_size: 16 }
            },
            ReflectedBinding {
                group: 1,
                binding: 1,
                abi: ResourceAbi::Buffer,
                kind: Resource::StorageBuffer {
                    read_only: true,
                    min_size: 16
                }
            },
            dst,
        ]
    );
    let clear = reflect(&module, &info, "clear_all").unwrap();
    assert_eq!(clear.workgroup_storage_bytes, 0);
    assert_eq!(clear.bindings, [dst]);
    for name in ["fragment", "missing"] {
        assert!(reflect(&module, &info, name).is_err());
    }
}

#[test]
fn distinguishes_sampled_images_samplers_and_storage_texture_access() {
    let source = r"
        @group(0) @binding(0) var tex: texture_2d<f32>;
        @group(0) @binding(1) var smp: sampler;
        @group(0) @binding(2) var a: texture_storage_2d<r32float, read>;
        @group(0) @binding(3) var b: texture_storage_2d<r32float, write>;
        @group(0) @binding(4) var c: texture_storage_2d<r32float, read_write>;
        @compute @workgroup_size(1) fn run() {
            let pos = vec2i(0);
            textureStore(b, pos, textureSampleLevel(tex, smp, vec2f(0.5), 0.0));
            textureStore(c, pos, textureLoad(a, pos) + textureLoad(c, pos));
        }
    ";
    let module = parse_wgsl(source).unwrap();
    let info = validate_wgsl(&module, source).unwrap();
    let entry = reflect(&module, &info, "run").unwrap();
    assert_eq!(
        entry.bindings.iter().map(|b| b.kind).collect::<Vec<_>>(),
        [
            Resource::SampledTexture,
            Resource::Sampler,
            Resource::StorageTexture(StorageTextureAccess::ReadOnly),
            Resource::StorageTexture(StorageTextureAccess::WriteOnly),
            Resource::StorageTexture(StorageTextureAccess::ReadWrite),
        ]
    );
}

#[test]
fn rejects_variable_dimensions_storage_immediates_and_binding_arrays() {
    use naga::valid::{Capabilities, ValidationFlags, Validator};
    for (source, expected) in [
        (
            "override n: u32 = 4u; @compute @workgroup_size(n) fn run() {}",
            "fixed @workgroup_size",
        ),
        (
            "override n: u32 = 4u; var<workgroup> data: array<u32, n>; @compute @workgroup_size(1) fn run() { data[0] = 1u; }",
            "storage size must be fixed",
        ),
        (
            "var<immediate> data: u32; @compute @workgroup_size(1) fn run() { _ = data; }",
            "immediates",
        ),
        (
            "enable wgpu_binding_array; @group(0) @binding(0) var tex: binding_array<texture_2d<f32>, 2>; @compute @workgroup_size(1) fn run() { _ = textureDimensions(tex[0]); }",
            "binding array",
        ),
    ] {
        let module = parse_wgsl(source).unwrap();
        let info = Validator::new(ValidationFlags::all(), Capabilities::all())
            .validate(&module)
            .unwrap();
        let error = reflect(&module, &info, "run").unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn reflect_all_sorts_entries_and_each_reachable_binding_set() {
    let source = r"
        @group(2) @binding(0) var<uniform> z: u32;
        @group(0) @binding(3) var<uniform> y: u32;
        @group(0) @binding(1) var<uniform> x: u32;
        @compute @workgroup_size(2) fn second() { _ = z + y + x; }
        @fragment fn other() {}
        @compute @workgroup_size(1) fn first() { _ = x; }
    ";
    let module = parse_wgsl(source).unwrap();
    let info = validate_wgsl(&module, source).unwrap();
    let entries = reflect_all(&module, &info).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].entry_point, "first");
    assert_eq!(entries[0].bindings.len(), 1);
    assert_eq!(entries[1].entry_point, "second");
    assert_eq!(
        entries[1]
            .bindings
            .iter()
            .map(|b| (b.group, b.binding))
            .collect::<Vec<_>>(),
        [(0, 1), (0, 3), (2, 0)]
    );
}

#[test]
fn reflect_all_requires_at_least_one_compute_entry() {
    for source in [
        "@fragment fn other() {}",
        "@compute @workgroup_size(1) fn run() {}",
    ] {
        let module = parse_wgsl(source).unwrap();
        let info = validate_wgsl(&module, source).unwrap();
        let entries = reflect_all(&module, &info);
        if source.starts_with("@compute") {
            let entries = entries.unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].entry_point, "run");
        } else {
            assert!(entries.unwrap_err().contains("@compute"));
        }
    }
}

#[test]
fn core_limits_charge_each_variable_and_bound_each_axis_and_product() {
    for (source, reason) in [
        (
            "var<workgroup> a: array<u32,4093>; var<workgroup> b: u32; @compute @workgroup_size(1) fn run(){ a[0]=b; }",
            "16400 workgroup bytes",
        ),
        (
            "@compute @workgroup_size(1,1,128) fn run(){}",
            "workgroup size",
        ),
        (
            "@compute @workgroup_size(16,17,1) fn run(){}",
            "workgroup size",
        ),
    ] {
        let module = parse_wgsl(source).unwrap();
        let info = validate_wgsl(&module, source).unwrap();
        assert!(reflect(&module, &info, "run").unwrap_err().contains(reason));
    }
}

#[test]
fn handle_layouts_at_the_same_slot_are_distinct() {
    let types = [
        "texture_2d<f32>",
        "texture_3d<f32>",
        "texture_2d_array<f32>",
        "texture_2d<u32>",
        "texture_depth_2d",
        "texture_multisampled_2d<f32>",
        "texture_storage_2d<r32float, write>",
        "texture_storage_2d<r32uint, write>",
        "sampler",
        "sampler_comparison",
    ];
    let mut seen = Vec::new();
    for ty in types {
        let source = format!(
            "@group(0) @binding(0) var t: {ty}; @compute @workgroup_size(1) fn run() {{ _ = t; }}"
        );
        let module = parse_wgsl(&source).unwrap();
        let info = validate_wgsl(&module, &source).unwrap();
        let binding = reflect(&module, &info, "run").unwrap().bindings[0];
        assert!(!seen.contains(&binding));
        assert_eq!(
            binding.abi.handle_type().unwrap().replace(' ', ""),
            ty.replace(' ', "")
        );
        seen.push(binding);
    }
}

#[test]
fn entry_sampling_pairs_determine_filterability() {
    let source =
        "@group(0) @binding(0) var t: texture_2d<f32>; @group(0) @binding(1) var s: sampler;
    @compute @workgroup_size(1) fn load(){ _ = textureLoad(t, vec2i(0), 0); _ = s; }
    @compute @workgroup_size(1) fn sample_it(){ _ = textureSampleLevel(t,s,vec2f(0.),0.); }";
    let module = parse_wgsl(source).unwrap();
    let info = validate_wgsl(&module, source).unwrap();
    let entries = reflect_all(&module, &info).unwrap();
    assert_eq!(entries[0].bindings[1], entries[1].bindings[1]);
    for (entry, expected) in entries.iter().zip([false, true]) {
        assert!(
            matches!(entry.bindings[0].abi, ResourceAbi::Texture {filterable,..} if filterable == expected)
        );
    }
}
