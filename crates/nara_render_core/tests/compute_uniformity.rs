#![cfg(all(feature = "wgpu", feature = "shader-reflect"))]

use nara_render_core::gpu::{ComputePipelineSpec, WgpuRenderError};

#[test]
fn compute_spec_checks_workgroup_uniform_load_before_gpu_creation() {
    let source = "
        var<workgroup> ready: u32;
        @compute @workgroup_size(8)
        fn main(@builtin(local_invocation_index) lane: u32) {
            if lane != 0u { return; }
            let _ready = workgroupUniformLoad(&ready);
        }";
    let spec = ComputePipelineSpec {
        label: "compute uniformity",
        source,
        entry_point: "main",
    };
    let error = spec.validate(&wgpu::Limits::default()).unwrap_err();
    assert!(matches!(error, WgpuRenderError::Validation(reason)
        if reason.contains("workgroupUniformLoad") && reason.contains("uniform workgroup")));

    let source = source.replace("if lane != 0u { return; }", "if lane == 0u { ready = 1u; }");
    let spec = ComputePipelineSpec {
        source: &source,
        ..spec
    };
    assert_eq!(spec.validate(&wgpu::Limits::default()).unwrap(), [8, 1, 1]);
}
