use nara_pbr_shader::binding_budget::{assert_webgpu_core, assert_webgpu_core_counts};
use wgpu::{BindingType, BufferBindingType, ShaderStages};

use super::{gpu_particles::particle_layout_entries, pipeline};

#[test]
fn webgpu_core_vfx_layouts() {
    // Includes the auto-layout decals and checks every shader entry point in both MSAA modes.
    for &(name, source) in crate::shader::builtin::ALL_BUILTINS {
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
        }
    }
}
