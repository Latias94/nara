use super::*;

#[test]
fn pack_reports_renderer_capacity_for_an_undersized_binding() {
    assert!(matches!(
        ClusterLists::default().pack(std::iter::empty(), 0),
        Err(WgpuRenderError::Capacity("3D cluster lists"))
    ));
}

#[test]
fn pack_view_reports_renderer_capacity_when_only_one_table_fits() {
    let mut lists = ClusterLists::default();
    let one_table = std::mem::size_of_val(lists.pack(std::iter::empty(), u64::MAX).unwrap()) as u64;
    assert!(matches!(
        lists.pack_view(
            Some(std::iter::empty()),
            Some(std::iter::empty()),
            one_table
        ),
        Err(WgpuRenderError::Capacity("3D cluster lists"))
    ));
}

#[test]
fn cluster_backend_threshold_and_downlevel_are_explicit() {
    use GpuClusterBackendStatus::*;
    let auto = GpuClusterConfig::default();
    assert_eq!(auto.backend(511, true), CpuParallel);
    assert_eq!(auto.backend(512, true), GpuCompute);
    assert_eq!(auto.backend(2048, false), CpuFallbackDownlevel);
    assert_eq!(GpuClusterConfig::ForceCpu.backend(2048, true), CpuParallel);
    assert_eq!(GpuClusterConfig::ForceGpu.backend(1, true), GpuCompute);
    assert_eq!(
        GpuClusterConfig::ForceGpu.backend(1, false),
        CpuFallbackDownlevel
    );
}

#[test]
fn webgpu_core_cluster_and_skinning_compute_layouts() {
    use crate::shader::builtin::culling::*;
    use nara_render_core::gpu::ComputePipelineSpec;
    let limits = wgpu::Limits::default();
    for (source, entry) in [
        (CLUSTER_CULL(), CLUSTER_CULL_PROJECT_REFLECTION),
        (CLUSTER_CULL(), CLUSTER_CULL_COUNT_CELLS_REFLECTION),
        (CLUSTER_CULL(), CLUSTER_CULL_SCAN_REFLECTION),
        (CLUSTER_CULL(), CLUSTER_CULL_SCATTER_REFLECTION),
        (DEFORM_PRE_SKIN(), DEFORM_PRE_SKIN_PRE_SKIN_REFLECTION),
    ] {
        let spec = ComputePipelineSpec {
            label: entry.entry_point,
            source,
            entry_point: entry.entry_point,
        };
        assert_eq!(
            spec.validate_prereflected(&limits, &entry).unwrap(),
            entry.workgroup_size
        );
        #[cfg(feature = "shader-reflect")]
        assert_eq!(spec.validate(&limits).unwrap(), entry.workgroup_size);
    }
}

#[cfg(not(target_family = "wasm"))]
fn noop_gpu() -> nara_render_core::gpu::GpuContext {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop.enable = true;
    let gpu =
        nara_render_core::gpu::GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    gpu.device()
        .on_uncaptured_error(std::sync::Arc::new(|error: wgpu::Error| panic!("{error}")));
    gpu
}

#[cfg(all(not(target_family = "wasm"), feature = "shader-reflect"))]
#[test]
fn noop_clusters_encode_shared_layout_and_all_four_stages() {
    super::render::check_cluster_dispatch(noop_gpu(), false);
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn noop_skinning_encodes_two_hosts_and_motion_history() {
    use nara_app::tasks::block_on;
    use nara_asset::model::{MeshAsset, MeshAttributes, VertexSkin};
    use nara_core::{Mat4, Vec3};
    use nara_render_core::gpu::{
        GpuComputeGraph, compute::deformed_pool::DeformationKey, mesh_asset::MeshKey,
    };
    let gpu = noop_gpu();
    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1., 0., 0., 0.]
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let mesh = MeshKey(std::sync::Arc::new(mesh));
    let mut pass = block_on(skinning::PreSkinPass::new(&gpu, 4096)).unwrap();
    let mut history = Vec::new();
    for _ in 0..2 {
        let mut graph = GpuComputeGraph::new();
        let mut ranges = Vec::new();
        for index in 0..2 {
            let key = DeformationKey {
                mesh: mesh.clone(),
                lod: 0,
                palette_owner: index as u64,
                palette_generation: 1,
                palette_slot: 0,
                morph_signature: 0,
                output_layout: 0,
                winding: 0,
            };
            let allocation =
                block_on(pass.record(&gpu, &mut graph, &key, &[Mat4::IDENTITY], &[])).unwrap();
            assert_eq!(allocation.previous, history.get(index).cloned());
            ranges.push(allocation.current);
        }
        assert!(ranges[0].end <= ranges[1].start);
        pass.commit(graph.submit(&gpu).unwrap().ticket()).unwrap();
        history = ranges;
    }
}
