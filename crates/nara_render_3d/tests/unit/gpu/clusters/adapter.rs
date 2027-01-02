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

#[cfg(all(not(target_family = "wasm"), feature = "shader-reflect"))]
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
    super::gpu_native::check_cluster_dispatch(noop_gpu(), false);
}
