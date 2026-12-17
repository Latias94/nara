use nara_pbr_shader::binding_budget::{assert_webgpu_core, assert_webgpu_core_counts};
use wgpu::{BindingType, BufferBindingType, ShaderStages};

use super::{gpu_particles::particle_layout_entries, pipeline};
use crate::shader::builtin::GPU_PARTICLES;

#[test]
fn webgpu_core_vfx_layouts() {
    // Includes the auto-layout decals and checks every shader entry point in both MSAA modes.
    for (name, source) in crate::shader::builtin::all_builtins() {
        assert_webgpu_core(name, source, false);
    }
    let (compute, draw) = particle_layout_entries();
    for (label, groups) in [
        (
            "VFX",
            [&pipeline::view_layout(false)[..], &pipeline::image_layout()],
        ),
        (
            "VFX MSAA",
            [&pipeline::view_layout(true)[..], &pipeline::image_layout()],
        ),
        ("GPU particle simulation", [&compute[..], &[]]),
        ("GPU particle draw", [&draw[..], &[]]),
    ] {
        for stage in [
            ShaderStages::VERTEX,
            ShaderStages::FRAGMENT,
            ShaderStages::COMPUTE,
        ] {
            let mut counts = [0; 5];
            for entry in groups
                .into_iter()
                .flatten()
                .filter(|entry| entry.visibility.contains(stage))
            {
                let category = match entry.ty {
                    BindingType::Texture { .. } => 0,
                    BindingType::Sampler(_) => 1,
                    BindingType::Buffer {
                        ty: BufferBindingType::Storage { .. },
                        ..
                    } => 2,
                    BindingType::StorageTexture { .. } => 3,
                    BindingType::Buffer {
                        ty: BufferBindingType::Uniform,
                        ..
                    } => 4,
                    other => panic!("{label}: unaccounted binding {other:?}"),
                };
                counts[category] += entry.count.map_or(1, |count| count.get());
            }
            assert_webgpu_core_counts(&format!("{label}/{stage:?}"), counts);
            if label.starts_with("GPU particle") {
                println!("{label}/{stage:?}: {counts:?}");
            }
        }
    }
    // The stock mesh, billboard and atlas pipelines share the draw layout. Check every
    // statically used shader binding is visible to its entry point on that actual layout.
    let module = naga::front::wgsl::parse_str(GPU_PARTICLES()).unwrap();
    let validated = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .unwrap();
    for (index, entry) in module.entry_points.iter().enumerate() {
        let (stage, layout) = match entry.stage {
            naga::ShaderStage::Compute => (ShaderStages::COMPUTE, &compute[..]),
            naga::ShaderStage::Vertex => (ShaderStages::VERTEX, &draw[..]),
            naga::ShaderStage::Fragment => (ShaderStages::FRAGMENT, &draw[..]),
            other => panic!("unexpected particle shader stage {other:?}"),
        };
        let info = validated.get_entry_point(index);
        for (handle, var) in module.global_variables.iter() {
            if let Some(binding) = var.binding.filter(|_| !info[handle].is_empty()) {
                assert_eq!(binding.group, 0, "{}", entry.name);
                assert!(
                    layout
                        .iter()
                        .any(|slot| slot.binding == binding.binding
                            && slot.visibility.contains(stage)),
                    "{} is missing stage visibility for {binding:?}",
                    entry.name
                );
            }
        }
    }
}
