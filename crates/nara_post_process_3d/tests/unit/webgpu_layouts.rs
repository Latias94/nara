use nara_pbr_shader::binding_budget::{assert_webgpu_core, assert_webgpu_core_counts};
use wgpu::{BindingType, BufferBindingType, ShaderStages};

use super::{input_layout, ssr::ssr_layout_entries};

#[test]
fn webgpu_core_post_process_layouts() {
    for &(name, source) in crate::builtin::ALL_BUILTINS {
        assert_webgpu_core(name, source, false);
    }
    for (label, entries) in [
        (
            "TAA, motion blur and depth of field",
            &input_layout(ShaderStages::FRAGMENT)[..],
        ),
        ("SSR", &ssr_layout_entries()[..]),
    ] {
        for stage in [
            ShaderStages::VERTEX,
            ShaderStages::FRAGMENT,
            ShaderStages::COMPUTE,
        ] {
            let mut counts = [0; 5];
            for entry in entries
                .iter()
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
