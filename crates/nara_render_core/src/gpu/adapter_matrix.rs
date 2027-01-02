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
    for (name, buffers, storage, sampled, mrt, contract) in ADAPTERS {
        expected |= name == first;
        let limits = wgpu::Limits {
            max_bind_groups: if contract == Native { 8 } else { 4 },
            max_storage_buffers_per_shader_stage: buffers,
            max_storage_buffers_in_vertex_stage: buffers,
            max_storage_buffers_in_fragment_stage: buffers,
            max_storage_textures_per_shader_stage: storage,
            max_storage_textures_in_vertex_stage: storage,
            max_storage_textures_in_fragment_stage: storage,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{
        PipelineRequirementViolation as Violation, resolve_device_limits_for_contract,
    };
    use wgpu::{Backend, DownlevelFlags as Flags, Features, Limits};

    #[test]
    fn wide_layouts_need_negotiated_group_slots_and_combined_capacity() {
        let flags = Flags::all();
        let adapter = Limits {
            max_bind_groups: 12,
            max_bind_groups_plus_vertex_buffers: 32,
            ..Default::default()
        };
        let resolve = |limits: &Limits, contract| {
            resolve_device_limits_for_contract(limits, flags, Backend::Vulkan, contract, false)
                .unwrap()
        };
        let native = resolve(&adapter, Native);
        let core = resolve(&adapter, PortableWebGpu);
        assert_eq!(native.max_bind_groups, 8);
        assert_eq!(native.max_bind_groups_plus_vertex_buffers, 24);
        assert_eq!(core.max_bind_groups, 4);
        let smaller = resolve(
            &Limits {
                max_bind_groups: 6,
                max_bind_groups_plus_vertex_buffers: 9,
                ..adapter
            },
            Native,
        );
        assert_eq!(smaller.max_bind_groups, 6);
        assert_eq!(smaller.max_bind_groups_plus_vertex_buffers, 9);
        for count in 5..=8 {
            let groups = vec![&[][..]; count];
            check(PipelineTarget::Compute, &groups, (0, 0), "Native-High");
            let req = PipelineTarget::Compute.requirements(&groups);
            assert_eq!(
                req.check_against_device(&core, flags, Features::empty()),
                Err(Violation::BindGroups {
                    required: count as u32,
                    available: 4
                })
            );
            req.check_against_device(&native, flags, Features::empty())
                .unwrap();
        }
        let raster = PipelineTarget::Raster {
            colors: &[],
            depth: None,
            samples: 1,
            vertex_buffers: 5,
        }
        .requirements(&[&[][..]; 5]);
        assert_eq!(
            raster.check_against_device(&smaller, flags, Features::empty()),
            Err(Violation::BindGroupsPlusVertexBuffers {
                required: 10,
                available: 9
            })
        );
    }

    #[test]
    fn native_group_promotion_stops_at_each_adapter_limit() {
        let flags = Flags::all();
        for available in 4..=8 {
            let adapter = Limits {
                max_bind_groups: available,
                ..Default::default()
            };
            let limits =
                resolve_device_limits_for_contract(&adapter, flags, Backend::Vulkan, Native, false)
                    .unwrap();
            assert_eq!(limits.max_bind_groups, available);
            let groups = [&[][..]; 9];
            let check = |count: u32| {
                PipelineTarget::Compute
                    .requirements(&groups[..count as usize])
                    .check_against_device(&limits, flags, Features::empty())
            };
            check(available).unwrap();
            assert_eq!(
                check(available + 1),
                Err(Violation::BindGroups {
                    required: available + 1,
                    available
                })
            );
        }
    }

    #[test]
    fn shader_half_is_independent_of_layout_width() {
        for groups in [4, 8] {
            let limits = Limits {
                max_bind_groups: groups,
                ..Default::default()
            };
            let req = PipelineTarget::Compute
                .requirements(&[])
                .with_wgsl("enable f16;");
            assert_eq!(
                req.check_against_device(&limits, Flags::all(), Features::empty()),
                Err(Violation::ShaderF16)
            );
            req.check_against_device(&limits, Flags::all(), Features::SHADER_F16)
                .unwrap();
        }
    }
}
