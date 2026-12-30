//! ADR-022 synthetic capability checks shared by shader reflection tests.
use super::{GpuShaderContract, PipelineRequirementsExt, PipelineTarget};
use GpuShaderContract::*;

pub(crate) const ADAPTERS: [(&str, u32, u32, u32, u32, GpuShaderContract); 8] = [
    ("Restricted-1", 1, 1, 8, 1, Restricted),
    ("Restricted-2", 2, 1, 16, 2, Restricted),
    ("Mali-like-3", 3, 2, 16, 3, Restricted),
    ("Mobile-4", 4, 2, 16, 4, Restricted),
    ("Native-6", 6, 2, 16, 4, Restricted),
    ("Native-7", 7, 2, 16, 4, Restricted),
    ("Portable-Core", 8, 4, 16, 8, PortableWebGpu),
    ("Native-High", 16, 8, 32, 8, Native),
];

/// The matrix is monotonic. Pin the first admitted adapter and the exact
/// peak buffer and storage texture counts, including writes, independently.
#[track_caller]
pub fn check(
    target: PipelineTarget<'_>,
    groups: &[&[wgpu::BindGroupLayoutEntry]],
    peak: (u32, u32),
    first: &str,
) {
    let req = target.requirements(groups);
    let stages = [req.vertex, req.fragment, req.compute];
    assert_eq!(
        (
            stages
                .map(|s| s.storage_buffers + s.writable_storage_buffers)
                .into_iter()
                .max()
                .unwrap(),
            stages
                .map(|s| s.storage_textures + s.writable_storage_textures)
                .into_iter()
                .max()
                .unwrap()
        ),
        peak
    );
    let mut expected = false;
    for (name, buffers, storage, sampled, mrt, _) in ADAPTERS {
        expected |= name == first;
        let limits = wgpu::Limits {
            max_storage_buffers_per_shader_stage: buffers,
            max_storage_textures_per_shader_stage: storage,
            max_sampled_textures_per_shader_stage: sampled,
            max_color_attachments: mrt,
            // RT layout checks assume the optional ray-query feature.
            max_acceleration_structures_per_shader_stage: 1,
            ..Default::default()
        };
        let result = req.check_against_device(
            &limits,
            wgpu::DownlevelFlags::all(),
            wgpu::Features::empty(),
        );
        assert_eq!(result.is_ok(), expected, "{name}: {result:?} for {req:?}");
    }
    assert!(expected, "unknown adapter {first}");
}
