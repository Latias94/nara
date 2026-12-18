//! WebGPU Core resource limits for shader reflection and pipeline layout tests.

#[cfg(feature = "shader-reflect")]
use naga::{AddressSpace, ImageClass, ShaderStage, TypeInner, valid};

pub const WEBGPU_CORE: [u32; 5] = [16, 16, 8, 4, 12];

/// Checks sampled textures, samplers, storage buffers, storage textures and uniform buffers.
pub fn assert_webgpu_core_counts(label: &str, counts: [u32; 5]) {
    assert!(
        counts
            .into_iter()
            .zip(WEBGPU_CORE)
            .all(|(used, max)| used <= max),
        "{label}: {counts:?} exceeds WebGPU Core {WEBGPU_CORE:?}"
    );
}

/// Counts sampled textures, samplers, storage buffers, storage textures and uniform buffers.
/// Material group 3 slots have layout visibility even if the hook leaves them unused.
#[cfg(feature = "shader-reflect")]
pub fn assert_webgpu_core(name: &str, source: &str, material: bool) -> Vec<(String, [u32; 5])> {
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(source)));
    let validated =
        valid::Validator::new(valid::ValidationFlags::all(), valid::Capabilities::all())
            .validate(&module)
            .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(source)));
    let mut layouter = naga::proc::Layouter::default();
    layouter.update(module.to_ctx()).expect("validated types");
    module
        .entry_points
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let info = validated.get_entry_point(index);
            let mut counts = [0; 5];
            let mut workgroup_bytes = 0;
            for (handle, var) in module.global_variables.iter() {
                if var.space == AddressSpace::WorkGroup && !info[handle].is_empty() {
                    let layout = layouter[var.ty];
                    workgroup_bytes = layout.alignment.round_up(workgroup_bytes) + layout.size;
                }
                let Some(binding) = &var.binding else {
                    continue;
                };
                let material_layout = material
                    && binding.group == 3
                    && (entry.stage == ShaderStage::Fragment || !matches!(binding.binding, 2 | 3));
                if info[handle].is_empty() && !material_layout {
                    continue;
                }
                let (ty, length) = match module.types[var.ty].inner {
                    TypeInner::BindingArray {
                        base,
                        size: naga::ArraySize::Constant(length),
                    } => (base, length.get()),
                    _ => (var.ty, 1),
                };
                let category = match (var.space, &module.types[ty].inner) {
                    (
                        AddressSpace::Handle,
                        TypeInner::Image {
                            class: ImageClass::Storage { .. },
                            ..
                        },
                    ) => 3,
                    (AddressSpace::Handle, TypeInner::Image { .. }) => 0,
                    (AddressSpace::Handle, TypeInner::Sampler { .. }) => 1,
                    (AddressSpace::Storage { .. }, _) => 2,
                    (AddressSpace::Uniform, _) => 4,
                    _ => panic!("{name} has an unaccounted binding {binding:?}"),
                };
                counts[category] += length;
            }
            let label = format!("{name}/{}", entry.name);
            assert_webgpu_core_counts(&label, counts);
            if entry.stage == ShaderStage::Compute {
                assert!(
                    workgroup_bytes <= 16_384,
                    "{label}: {workgroup_bytes} workgroup bytes"
                );
                assert!(
                    entry.workgroup_size.into_iter().product::<u32>() <= 256,
                    "{label}: {:?} workgroup size",
                    entry.workgroup_size
                );
            }
            (label, counts)
        })
        .collect()
}
