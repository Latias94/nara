#![cfg(feature = "wgpu")]

use nara_render_core::{
    ComputeBindingKind as Kind, ComputeBindingReflection as Binding,
    ComputeEntryReflection as Entry, ComputeStorageAccess,
    gpu::{ComputePipelineSpec, WgpuRenderError, wgpu::Limits},
};

const SPEC: ComputePipelineSpec<'static> = ComputePipelineSpec {
    label: "nara_test_prereflected",
    // The static CPU path must never inspect this source.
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
fn static_validation_skips_wgsl_and_rejects_mismatched_or_duplicate_bindings() {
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
    const ALL: Entry = Entry {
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
