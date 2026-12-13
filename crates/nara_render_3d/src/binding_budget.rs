use wgpu::{BindGroupLayoutEntry, BindingType, BufferBindingType, ShaderStages};

/// Checks the total declared visibility across all bind groups in a WebGPU Core pipeline.
/// An unused shader binding still counts when its layout exposes it to a stage.
pub fn assert_webgpu_core_layout(name: &str, groups: &[&[BindGroupLayoutEntry]]) {
    for stage in [
        ShaderStages::VERTEX,
        ShaderStages::FRAGMENT,
        ShaderStages::COMPUTE,
    ] {
        let mut counts = [0; 5];
        for entry in groups.iter().flat_map(|group| group.iter()) {
            if !entry.visibility.contains(stage) {
                continue;
            }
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
                _ => panic!("{name} has an unaccounted layout entry {entry:?}"),
            };
            counts[category] += entry.count.map_or(1, |count| count.get());
        }
        nara_pbr_shader::binding_budget::assert_webgpu_core_counts(
            &format!("{name}/{stage:?} layout"),
            counts,
        );
    }
}
