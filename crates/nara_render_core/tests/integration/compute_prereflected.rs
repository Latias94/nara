use nara_render_core::{
    ComputeBindingKind as Kind, ComputeBindingReflection as Binding,
    ComputeEntryReflection as Entry, ComputeStorageAccess,
    gpu::{ComputePipelineSpec, WgpuRenderError, wgpu::Limits},
};

const SPEC: ComputePipelineSpec<'static> = ComputePipelineSpec {
    label: "nara_test_prereflected",
    // Static CPU checks must work without parsing a module.
    source: "deliberately invalid WGSL",
    entry_point: "main",
};
const INPUT: Binding = Binding {
    group: 0,
    binding: 0,
    kind: Kind::UniformBuffer { min_size: 16 },
};
const OUTPUT: Binding = Binding {
    group: 1,
    binding: 0,
    kind: Kind::StorageBuffer {
        read_only: false,
        min_size: 32,
    },
};
const ENTRY: Entry = Entry {
    entry_point: "main",
    workgroup_size: [8, 4, 1],
    workgroup_storage_bytes: 256,
    bindings: &[INPUT, OUTPUT],
};

#[test]
fn static_validation_skips_parsing_and_rejects_mismatched_or_duplicate_bindings() {
    let limits = Limits::default();
    #[cfg(feature = "shader-reflect")]
    assert!(SPEC.validate(&limits).is_err());
    assert_eq!(
        SPEC.validate_prereflected(&limits, &ENTRY).unwrap(),
        [8, 4, 1]
    );
    for entry in [
        Entry {
            entry_point: "other",
            ..ENTRY
        },
        Entry {
            bindings: &[INPUT, Binding { group: 0, ..OUTPUT }],
            ..ENTRY
        },
    ] {
        assert!(matches!(
            SPEC.validate_prereflected(&limits, &entry),
            Err(WgpuRenderError::Validation(_))
        ));
    }
}

#[test]
fn checks_core_and_reduced_device_workgroup_limits() {
    let limits = Limits {
        max_compute_workgroup_size_x: 512,
        ..Default::default()
    };
    for workgroup_size in [[0, 1, 1], [257, 1, 1], [1, 257, 1], [1, 1, 65], [32, 9, 1]] {
        assert!(matches!(
            SPEC.validate_prereflected(
                &limits,
                &Entry {
                    workgroup_size,
                    ..ENTRY
                }
            ),
            Err(WgpuRenderError::Validation(_))
        ));
    }
    let limits = Limits {
        max_compute_workgroup_storage_size: 128,
        ..limits
    };
    assert!(matches!(
        SPEC.validate_prereflected(&limits, &ENTRY),
        Err(WgpuRenderError::Capacity("compute workgroup storage"))
    ));
}

#[test]
fn checks_binding_indices_buffer_sizes_and_all_stage_counts() {
    use nara_render_core::{
        gpu::compute::TypedComputeEntry,
        shader::{
            ComputeShaderBinding as B, ComputeShaderBindingKind as K,
            ComputeShaderStorageAccess as A,
        },
    };
    const SLOTS: Entry = Entry {
        bindings: &[
            INPUT,
            OUTPUT,
            Binding {
                group: 0,
                binding: 1,
                kind: Kind::SampledTexture,
            },
            Binding {
                group: 0,
                binding: 2,
                kind: Kind::StorageTexture(ComputeStorageAccess::WriteOnly),
            },
            Binding {
                group: 0,
                binding: 3,
                kind: Kind::Sampler,
            },
        ],
        ..ENTRY
    };
    assert!(matches!(
        SPEC.validate_prereflected(&Limits::default(), &SLOTS),
        Err(WgpuRenderError::Validation(_))
    ));
    const ALL: TypedComputeEntry = TypedComputeEntry::new(
        SLOTS,
        &[
            B {
                group: 0,
                binding: 1,
                kind: K::SampledTexture {
                    view: K::D2,
                    sample: K::FLOAT,
                    multisampled: false,
                },
            },
            B {
                group: 0,
                binding: 2,
                kind: K::StorageTexture {
                    view: K::D2,
                    format: K::RGBA8UNORM,
                    access: A::WriteOnly,
                },
            },
            B {
                group: 0,
                binding: 3,
                kind: K::Sampler { comparison: false },
            },
        ],
        2,
    );
    assert!(SPEC.validate_prereflected(&Limits::default(), &ALL).is_ok());
    for limits in [
        Limits {
            max_bind_groups: 1,
            ..Default::default()
        },
        Limits {
            max_bindings_per_bind_group: 3,
            ..Default::default()
        },
        Limits {
            max_buffer_size: 16,
            ..Default::default()
        },
        Limits {
            max_uniform_buffer_binding_size: 8,
            ..Default::default()
        },
        Limits {
            max_storage_buffer_binding_size: 16,
            ..Default::default()
        },
        Limits {
            max_storage_buffers_per_shader_stage: 0,
            ..Default::default()
        },
        Limits {
            max_uniform_buffers_per_shader_stage: 0,
            ..Default::default()
        },
        Limits {
            max_sampled_textures_per_shader_stage: 0,
            ..Default::default()
        },
        Limits {
            max_storage_textures_per_shader_stage: 0,
            ..Default::default()
        },
        Limits {
            max_samplers_per_shader_stage: 0,
            ..Default::default()
        },
        Limits {
            max_buffers_and_acceleration_structures_per_shader_stage: 1,
            ..Default::default()
        },
    ] {
        assert!(
            matches!(
                SPEC.validate_prereflected(&limits, &ALL),
                Err(WgpuRenderError::Capacity(_))
            ),
            "{limits:?}"
        );
    }
    let browser = Limits {
        max_buffers_and_acceleration_structures_per_shader_stage: 0,
        ..Default::default()
    };
    assert!(SPEC.validate_prereflected(&browser, &ALL).is_ok());
}

#[cfg(feature = "shader-reflect")]
#[test]
fn compute_handle_abi_agrees_across_static_dynamic_and_cooked_entries() {
    use nara_render_core::{
        gpu::compute::TypedComputeEntry,
        shader::{
            ComputeShaderAsset, ComputeShaderBinding as B, ComputeShaderBindingKind as K,
            ComputeShaderStorageAccess as A,
        },
    };
    const SOURCE: &str = "
        @group(0) @binding(0) var tex: texture_2d<f32>;
        @group(0) @binding(1) var smp: sampler;
        @group(0) @binding(2) var depth: texture_depth_2d_array;
        @group(0) @binding(3) var cmp: sampler_comparison;
        @group(0) @binding(4) var output_tex: texture_storage_3d<rgba8unorm, write>;
        @group(0) @binding(5) var ms: texture_multisampled_2d<u32>;
        @compute @workgroup_size(1) fn main() {
            _ = depth; _ = cmp; _ = ms;
            textureStore(output_tex,vec3i(0),textureSampleLevel(tex,smp,vec2f(0.),0.));
        }";
    const fn binding(binding: u32, kind: Kind) -> Binding {
        Binding {
            group: 0,
            binding,
            kind,
        }
    }
    const fn handle(binding: u32, kind: K) -> B {
        B {
            group: 0,
            binding,
            kind,
        }
    }
    const TYPED: TypedComputeEntry = TypedComputeEntry::new(
        Entry {
            entry_point: "main",
            workgroup_size: [1; 3],
            workgroup_storage_bytes: 0,
            bindings: &[
                binding(0, Kind::SampledTexture),
                binding(1, Kind::Sampler),
                binding(2, Kind::SampledTexture),
                binding(3, Kind::Sampler),
                binding(4, Kind::StorageTexture(ComputeStorageAccess::WriteOnly)),
                binding(5, Kind::SampledTexture),
            ],
        },
        &[
            handle(
                0,
                K::SampledTexture {
                    view: K::D2,
                    sample: K::FILTERABLE_FLOAT,
                    multisampled: false,
                },
            ),
            handle(1, K::Sampler { comparison: false }),
            handle(
                2,
                K::SampledTexture {
                    view: K::D2_ARRAY,
                    sample: K::DEPTH,
                    multisampled: false,
                },
            ),
            handle(3, K::Sampler { comparison: true }),
            handle(
                4,
                K::StorageTexture {
                    view: K::D3,
                    format: K::RGBA8UNORM,
                    access: A::WriteOnly,
                },
            ),
            handle(
                5,
                K::SampledTexture {
                    view: K::D2,
                    sample: K::UINT,
                    multisampled: true,
                },
            ),
        ],
        1,
    );
    let spec = ComputePipelineSpec {
        source: SOURCE,
        ..SPEC
    };
    let limits = Limits::default();
    let expected = spec.check_static(&limits, &TYPED).unwrap();
    let dynamic = spec.reflect(&limits).unwrap();
    let asset =
        ComputeShaderAsset::from_cooked(&ComputeShaderAsset::cook_wgsl(SOURCE).unwrap()).unwrap();
    assert_eq!(asset.primary_entry().bindings, TYPED.resources);
    let cooked = spec
        .check_asset_entry(&limits, asset.primary_entry())
        .unwrap();
    assert_eq!(expected.resources, dynamic.resources);
    assert_eq!(expected.resources, cooked.resources);
    for (from, to, index) in [
        (
            "textureSampleLevel(tex,smp,vec2f(0.),0.)",
            "textureLoad(tex,vec2i(0),0)",
            0,
        ),
        ("texture_depth_2d_array", "texture_depth_cube", 2),
        ("texture_depth_2d_array", "texture_2d_array<f32>", 2),
        ("sampler_comparison", "sampler", 3),
        ("rgba8unorm", "rgba16float", 4),
        ("texture_multisampled_2d<u32>", "texture_2d<u32>", 5),
        (
            "texture_multisampled_2d<u32>",
            "texture_multisampled_2d<i32>",
            5,
        ),
    ] {
        let source = SOURCE
            .replace(from, to)
            .replace("_ = depth;", "_ = smp; _ = depth;");
        let changed = ComputePipelineSpec {
            source: &source,
            ..spec
        };
        let dynamic = changed.reflect(&limits).unwrap();
        let asset =
            ComputeShaderAsset::from_cooked(&ComputeShaderAsset::cook_wgsl(&source).unwrap())
                .unwrap();
        let cooked = changed
            .check_asset_entry(&limits, asset.primary_entry())
            .unwrap();
        assert_eq!(dynamic.groups, expected.groups);
        assert_eq!(dynamic.resources, cooked.resources);
        assert_ne!(
            dynamic.resources[&(0, index)],
            expected.resources[&(0, index)]
        );
    }
    const BAD: &[&[B]] = &[
        &[],
        &[handle(0, K::Sampler { comparison: false })],
        &[handle(
            4,
            K::StorageTexture {
                view: K::D3,
                format: K::RGBA8UNORM,
                access: A::ReadOnly,
            },
        )],
    ];
    for &resources in BAD {
        assert!(
            spec.check_static(&limits, &TypedComputeEntry::new(*TYPED, resources, 1))
                .is_err()
        );
    }
}
