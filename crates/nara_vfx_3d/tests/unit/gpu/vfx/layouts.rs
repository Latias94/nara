use super::{
    gpu_particles::{
        draw_entries, expansion_entries, particle_layout_entries, trail_layout_entries,
    },
    pipeline,
};
use crate::shader::builtin::{GPU_PARTICLES, VFX};
use nara_pbr_shader::binding_budget::{assert_webgpu_core, assert_webgpu_core_counts};
use wgpu::{BindGroupLayoutEntry, BindingType, BufferBindingType, ShaderStages};

fn budget(groups: &[&[BindGroupLayoutEntry]], stage: ShaderStages) -> [u32; 5] {
    assert!(groups.len() <= 4);
    use nara_render_core::gpu::{PipelineRequirements, PipelineRequirementsExt};
    let manual = manual_counts(groups, stage).expect("unexpected VFX binding type or array");
    let requirements = PipelineRequirements::from_bind_group_layouts(groups);
    let stage = match stage {
        ShaderStages::VERTEX => requirements.vertex,
        ShaderStages::FRAGMENT => requirements.fragment,
        ShaderStages::COMPUTE => requirements.compute,
        _ => panic!("expected one shader stage"),
    };
    let counts = [
        stage.sampled_textures,
        stage.samplers,
        stage.storage_buffers + stage.writable_storage_buffers,
        stage.storage_textures + stage.writable_storage_textures,
        stage.uniform_buffers,
    ];
    assert_eq!(counts, manual);
    assert_webgpu_core_counts("3d effects", counts);
    counts
}
#[test]
fn webgpu_core_vfx_layouts() {
    for (name, source) in crate::shader::builtin::all_builtins() {
        assert_webgpu_core(name, source, false);
    }
    let (compute, draw) = particle_layout_entries();
    let trail = trail_layout_entries();
    let expansion = expansion_entries();
    assert_eq!(
        budget(&[&expansion], ShaderStages::COMPUTE),
        [0, 0, 3, 0, 1]
    );
    let scene = nara_render_3d::scene_lighting_layout_entries();
    let fog = [draw[4]];
    use nara_render_core::gpu::PipelineTarget::{Compute, Raster};
    use nara_render_core::gpu::adapter_matrix::check;
    check(Compute, &[&compute], (7, 0), "Native-7");
    check(Compute, &[&expansion], (3, 0), "Mali-like-3");
    check(Compute, &[&trail], (6, 0), "Native-6");
    for samples in [1, 4] {
        let msaa = samples > 1;
        for vertex_buffers in [0, 1, 2] {
            let target = Raster {
                colors: &[wgpu::TextureFormat::Rgba16Float],
                depth: Some(wgpu::TextureFormat::Depth32Float),
                samples,
                vertex_buffers,
            };
            if vertex_buffers < 2 {
                for ribbon in [false, true] {
                    check(target, &[&scene, &draw_entries(ribbon)], (5, 2), "Native-6");
                    let (count, first) = if ribbon {
                        (3, "Mali-like-3")
                    } else {
                        (2, "Restricted-2")
                    };
                    check(target, &[&fog, &draw_entries(ribbon)], (count, 1), first);
                }
            }
            if vertex_buffers > 0 {
                check(
                    target,
                    &[&pipeline::view_layout(msaa), &pipeline::image_layout()],
                    (0, 1),
                    "Restricted-1",
                );
                check(
                    target,
                    &[&scene, &pipeline::lit_layout(msaa)],
                    (5, 2),
                    "Native-6",
                );
            }
        }
    }
    assert_eq!(budget(&[&compute], ShaderStages::COMPUTE), [6, 2, 7, 0, 1]);
    assert_eq!(budget(&[&trail], ShaderStages::COMPUTE), [0, 0, 6, 0, 1]);
    for ribbon in [false, true] {
        let draw = draw_entries(ribbon);
        let groups = [&scene[..], &draw];
        let counts = budget(&groups, ShaderStages::FRAGMENT);
        assert_eq!(counts, [7, 3, 5, 2, 4]);
        assert_eq!(
            budget(&groups, ShaderStages::VERTEX),
            [0, 0, if ribbon { 3 } else { 2 }, 0, 2]
        );
    }
    for msaa in [false, true] {
        assert_eq!(
            budget(
                &[&pipeline::view_layout(msaa), &pipeline::image_layout()],
                ShaderStages::FRAGMENT
            ),
            [2, 1, 0, 1, 1]
        );
        assert_eq!(
            budget(
                &[&scene, &pipeline::lit_layout(msaa)],
                ShaderStages::FRAGMENT
            ),
            [7, 3, 5, 2, 4]
        );
    }
    for (gpu, source) in [(false, VFX()), (true, GPU_PARTICLES())] {
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let validated = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap();
        for (index, ep) in module.entry_points.iter().enumerate() {
            let name = &ep.name;
            let msaa = name.ends_with("_msaa");
            let lit = name.contains("_lit_");
            let ribbon = name.contains("ribbon");
            let draw = draw_entries(ribbon);
            let cpu = pipeline::view_layout(msaa);
            let image = pipeline::image_layout();
            let combined = pipeline::lit_layout(msaa);
            let groups: Vec<&[BindGroupLayoutEntry]> = if ep.stage == naga::ShaderStage::Compute {
                vec![if name.starts_with("cs_trail_") {
                    &trail[..]
                } else if name == "cs_expand_events" {
                    &expansion[..]
                } else {
                    &compute[..]
                }]
            } else if gpu {
                vec![if lit { &scene } else { &fog[..] }, &draw]
            } else if lit {
                vec![&scene, &combined]
            } else {
                vec![&cpu, &image]
            };
            let stage = match ep.stage {
                naga::ShaderStage::Vertex => ShaderStages::VERTEX,
                naga::ShaderStage::Fragment => ShaderStages::FRAGMENT,
                naga::ShaderStage::Compute => ShaderStages::COMPUTE,
                _ => unreachable!(),
            };
            budget(&groups, stage);
            let info = validated.get_entry_point(index);
            for (h, v) in module.global_variables.iter() {
                if let Some(b) = v.binding.filter(|_| !info[h].is_empty()) {
                    let entry = groups[b.group as usize]
                        .iter()
                        .find(|e| e.binding == b.binding && e.visibility.contains(stage))
                        .unwrap_or_else(|| panic!("{name} missing {b:?}"));
                    if let BindingType::Buffer { ty, .. } = entry.ty {
                        match ty {
                            BufferBindingType::Storage { read_only } => assert!(
                                matches!(v.space,naga::AddressSpace::Storage{access} if read_only == (access==naga::StorageAccess::LOAD)),
                                "{name}/{b:?}"
                            ),
                            BufferBindingType::Uniform => {
                                assert_eq!(v.space, naga::AddressSpace::Uniform)
                            }
                        }
                    }
                }
            }
        }
    }
}

fn manual_counts(groups: &[&[BindGroupLayoutEntry]], stage: ShaderStages) -> Option<[u32; 5]> {
    let mut counts = [0; 5];
    for entry in groups
        .iter()
        .flat_map(|g| g.iter())
        .filter(|e| e.visibility.contains(stage))
    {
        if entry.count.is_some() {
            return None;
        }
        let index = match entry.ty {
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
            _ => return None,
        };
        counts[index] += 1;
    }
    Some(counts)
}

#[test]
fn sparse_vertex_inputs_storage_access_and_non_vfx_bindings_are_checked() {
    use nara_render_core::gpu::{
        PipelineRequirementViolation as V, PipelineRequirements as Req, PipelineRequirementsExt,
        storage_access_supported,
    };
    use wgpu::{
        DownlevelFlags, Features, Limits, StorageTextureAccess as Access,
        TextureFormatFeatureFlags as Flags,
    };
    let layout = wgpu::VertexBufferLayout {
        array_stride: 32,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &wgpu::vertex_attr_array![15=>Float32x4],
    };
    let req = Req::default().with_vertex_layouts(&[layout]);
    let check = |n, stride| {
        req.check_against_device(
            &Limits {
                max_vertex_attributes: n,
                max_vertex_buffer_array_stride: stride,
                ..Default::default()
            },
            DownlevelFlags::all(),
            Features::empty(),
        )
    };
    assert_eq!(
        check(15, 32),
        Err(V::VertexLocation {
            location: 15,
            exclusive_limit: 15
        })
    );
    assert_eq!(
        check(0, 32),
        Err(V::VertexAttributes {
            required: 1,
            available: 0
        })
    );
    assert_eq!(
        check(16, 16),
        Err(V::VertexStride {
            required: 32,
            available: 16
        })
    );
    check(16, 32).unwrap();
    let mut caps = wgpu::TextureFormat::Rgba16Float.guaranteed_format_features(Features::empty());
    assert!(storage_access_supported(caps, Access::WriteOnly));
    caps.flags.remove(Flags::STORAGE_WRITE_ONLY);
    assert!(!storage_access_supported(caps, Access::WriteOnly));
    let mut entry = pipeline::image_layout()[0];
    entry.count = std::num::NonZeroU32::new(2);
    assert_eq!(manual_counts(&[&[entry]], ShaderStages::FRAGMENT), None);
    entry.count = None;
    entry.ty = BindingType::ExternalTexture;
    assert_eq!(manual_counts(&[&[entry]], ShaderStages::FRAGMENT), None);
}

#[test]
fn particle_limits_include_sparse_bindings_stage_support_and_rank_scratch() {
    use nara_render_core::gpu::{
        PipelineRequirementViolation as Error, PipelineRequirementsExt, PipelineTarget,
    };
    use wgpu::{DownlevelFlags as Flags, Features, Limits};
    let (compute, draw) = particle_layout_entries();
    let mut req = PipelineTarget::Compute.requirements(&[&compute]);
    let size = crate::shader::builtin::GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE;
    req.workgroup_size = Some(size);
    let shared = size[0] * 4 + 16;
    req.workgroup_storage_bytes = Some(shared);
    let flags = Flags::all();
    let check = |limits: Limits, flags| req.check_against_device(&limits, flags, Features::empty());
    check(Limits::default(), flags).unwrap();
    assert_eq!(
        check(Limits::default(), flags - Flags::COMPUTE_SHADERS),
        Err(Error::Compute)
    );
    for limits in [
        Limits {
            max_compute_workgroup_storage_size: shared - 1,
            ..Default::default()
        },
        Limits {
            max_compute_workgroup_size_x: size[0] - 1,
            ..Default::default()
        },
        Limits {
            max_compute_invocations_per_workgroup: size.iter().product::<u32>() - 1,
            ..Default::default()
        },
    ] {
        assert!(check(limits, flags).is_err());
    }
    let target = PipelineTarget::Raster {
        colors: &[wgpu::TextureFormat::Rgba16Float],
        depth: None,
        samples: 1,
        vertex_buffers: 0,
    };
    let fog = [draw[4]];
    let req = target.requirements(&[&fog]);
    for cap in [8, 9] {
        let limits = Limits {
            max_bindings_per_bind_group: cap,
            ..Default::default()
        };
        assert_eq!(
            req.check_against_device(&limits, flags, Features::empty())
                .is_ok(),
            cap == 9
        );
    }
    let req = target.requirements(&[
        &nara_render_3d::scene_lighting_layout_entries(),
        &draw_entries(false),
    ]);
    for (flag, expected) in [
        (Flags::VERTEX_STORAGE, Error::VertexStorage),
        (Flags::FRAGMENT_STORAGE, Error::FragmentStorage),
    ] {
        assert_eq!(
            req.check_against_device(&Limits::default(), flags - flag, Features::empty()),
            Err(expected)
        );
    }
    let req = target.requirements(&[&pipeline::lit_layout(false)]);
    assert!(matches!(
        req.check_against_device(
            &Limits {
                max_bindings_per_bind_group: 3,
                ..Default::default()
            },
            flags,
            Features::empty()
        ),
        Err(Error::BindingIndex { index: 3, .. })
    ));
}
