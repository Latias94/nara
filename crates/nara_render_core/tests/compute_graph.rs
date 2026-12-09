#![cfg(all(feature = "wgpu", not(target_family = "wasm")))]

use std::{fmt::Write, time::Duration};

use nara_render_core::gpu::{
    ComputeBindGroup, ComputeBinding, ComputeBuffer, ComputePassSpec, ComputePingPongBuffer,
    ComputePipelineSpec, GpuComputeGraph, GpuContext, GpuWorkStatus, OffscreenRunner,
    WgpuRenderError, readback_compute_buffer, wgpu,
};

const DOUBLE: &str = r"
    @group(0) @binding(0) var<storage, read_write> values: array<u32>;
    @group(1) @binding(3) var<uniform> multiplier: u32;
    @compute @workgroup_size(4) fn main(@builtin(global_invocation_id) id: vec3u) {
        if id.x < arrayLength(&values) { values[id.x] *= multiplier; }
    }
";
const STENCIL: &str = r"
    @group(0) @binding(0) var<storage, read> src: array<u32>;
    @group(0) @binding(1) var<storage, read_write> dst: array<u32>;
    @compute @workgroup_size(1) fn main(@builtin(global_invocation_id) id: vec3u) {
        let n = arrayLength(&src);
        dst[id.x] = src[id.x] + src[(id.x + n - 1u) % n];
    }
";

#[test]
fn validates_compute_entry_point_and_workgroup_limits_without_a_device() {
    let limits = wgpu::Limits::default();
    assert_eq!(pipeline(DOUBLE).validate(&limits).unwrap(), [4, 1, 1]);
    let error = ComputePipelineSpec {
        entry_point: "other",
        ..pipeline(DOUBLE)
    }
    .validate(&limits)
    .unwrap_err();
    assert!(
        matches!(error, WgpuRenderError::Validation(message) if message.contains("entry point"))
    );
    for size in ["0", "257", "32, 9", "1, 1, 65"] {
        assert!(matches!(
            pipeline(&format!("@compute @workgroup_size({size}) fn main() {{}}")).validate(&limits),
            Err(WgpuRenderError::Validation(_))
        ));
    }
    assert_eq!(
        pipeline("const size = 8u; @compute @workgroup_size(size) fn main() {}")
            .validate(&limits)
            .unwrap(),
        [8, 1, 1]
    );
}

#[test]
fn validates_webgpu_binding_counts_and_indices_without_a_device() {
    let limits = wgpu::Limits {
        max_storage_buffers_per_shader_stage: 12,
        max_samplers_per_shader_stage: 24,
        max_sampled_textures_per_shader_stage: 24,
        ..Default::default()
    };
    for (declaration, count, limit) in [
        ("var<storage, read> RESOURCE: u32;", 9, 8),
        ("var RESOURCE: texture_2d<f32>;", 17, 16),
        ("var RESOURCE: sampler;", 17, 16),
    ] {
        let make_shader = |count| {
            let mut declarations = String::new();
            let mut body = String::new();
            for index in 0..count {
                let resource = format!("resource_{index}");
                writeln!(
                    declarations,
                    "@group({}) @binding({index}) {}",
                    index % 4,
                    declaration.replace("RESOURCE", &resource)
                )
                .unwrap();
                writeln!(body, "_ = {resource};").unwrap();
            }
            format!("{declarations}\n@compute @workgroup_size(1) fn main() {{ {body} }}")
        };
        assert!(pipeline(&make_shader(limit)).validate(&limits).is_ok());
        assert!(matches!(
            pipeline(&make_shader(count)).validate(&limits),
            Err(WgpuRenderError::Capacity(_))
        ));
    }
    let group_four = DOUBLE.replace("@group(1)", "@group(4)");
    assert!(matches!(
        pipeline(&group_four).validate(&limits),
        Err(WgpuRenderError::Capacity(_))
    ));
    let bad_binding = DOUBLE.replace("@binding(3)", "@binding(1000)");
    assert!(matches!(
        pipeline(&bad_binding).validate(&limits),
        Err(WgpuRenderError::Capacity(_))
    ));
    let limits = wgpu::Limits {
        max_storage_buffers_per_shader_stage: 0,
        ..limits
    };
    assert!(matches!(
        pipeline(DOUBLE).validate(&limits),
        Err(WgpuRenderError::Capacity(_))
    ));
}

#[test]
fn validates_upload_buffer_and_dispatch_limits_without_a_device() {
    let limits = wgpu::Limits::default();
    for bytes in [0, 2, 6] {
        assert!(matches!(
            ComputeBuffer::validate(bytes, wgpu::BufferUsages::STORAGE, &limits),
            Err(WgpuRenderError::Validation(_))
        ));
    }
    assert!(ComputeBuffer::validate(4, wgpu::BufferUsages::STORAGE, &limits).is_ok());
    assert!(ComputeBuffer::validate(4, wgpu::BufferUsages::COPY_DST, &limits).is_err());
    assert!(
        ComputeBuffer::validate(
            4,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::MAP_READ,
            &limits
        )
        .is_err()
    );
    assert!(
        ComputeBuffer::validate(
            limits.max_buffer_size + 4,
            wgpu::BufferUsages::STORAGE,
            &limits
        )
        .is_err()
    );
    let max = limits.max_compute_workgroups_per_dimension;
    assert!(ComputePassSpec::validate_dispatch([1, max, 1], &limits).is_ok());
    for workgroups in [
        [0, 1, 1],
        [1, 0, 1],
        [1, 1, 0],
        [max + 1, 1, 1],
        [1, 1, max + 1],
    ] {
        assert!(matches!(
            ComputePassSpec::validate_dispatch(workgroups, &limits),
            Err(WgpuRenderError::Validation(_))
        ));
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_doubles_storage_in_a_standalone_submission() {
    let gpu = vulkan_gpu();
    let shader = pipeline(DOUBLE).compile(&gpu).unwrap();
    let data = storage(&gpu, 20);
    data.write_pod(&gpu, 0, &[1_u32, 2, 4, 8, 9]).unwrap();
    let multiplier = ComputeBuffer::new(
        &gpu,
        "multiplier",
        4,
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    )
    .unwrap();
    multiplier.write_pod(&gpu, 0, &[2_u32]).unwrap();
    let mut graph = GpuComputeGraph::new();
    graph
        .add_pass(
            &gpu,
            ComputePassSpec {
                label: "double",
                pipeline: &shader,
                workgroups: [2, 1, 1],
                bind_groups: &[
                    ComputeBindGroup {
                        group: 0,
                        bindings: &[storage_binding(0, &data, false)],
                    },
                    ComputeBindGroup {
                        group: 1,
                        bindings: &[ComputeBinding::UniformBuffer {
                            binding: 3,
                            buffer: &multiplier,
                        }],
                    },
                ],
            },
        )
        .unwrap();
    let ticket = graph.submit(&gpu).unwrap();
    drop((graph, shader, multiplier));
    assert_words(&gpu, &data, &[2, 4, 8, 16, 18]);
    assert_eq!(ticket.status(), GpuWorkStatus::Complete);
    assert!(!gpu.callbacks().has_pending_work());
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_ping_pong_passes_observe_previous_writes_in_an_existing_encoder() {
    let gpu = vulkan_gpu();
    let shader = pipeline(STENCIL).compile(&gpu).unwrap();
    let mut pair = ComputePingPongBuffer::new(&gpu, "stencil", 16, storage_usage()).unwrap();
    pair.current()
        .write_pod(&gpu, 0, &[1_u32, 2, 3, 4])
        .unwrap();
    let mut graph = GpuComputeGraph::new();
    for _ in 0..3 {
        graph
            .add_pass(
                &gpu,
                ComputePassSpec {
                    label: "stencil",
                    pipeline: &shader,
                    workgroups: [4, 1, 1],
                    bind_groups: &[ComputeBindGroup {
                        group: 0,
                        bindings: &[
                            storage_binding(0, pair.current(), true),
                            storage_binding(1, pair.next(), false),
                        ],
                    }],
                },
            )
            .unwrap();
        pair.swap();
    }
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    graph.record_into(&gpu, &mut encoder).unwrap();
    drop((graph, shader));
    let ticket = gpu.submit([encoder.finish()], &[]).unwrap();
    assert_words(&gpu, pair.current(), &[24, 20, 16, 20]);
    assert_words(&gpu, pair.next(), &[12, 8, 8, 12]);
    assert_eq!(ticket.status(), GpuWorkStatus::Complete);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_rejects_invalid_bindings_writes_and_stale_epochs() {
    let gpu = vulkan_gpu();
    let other_gpu = vulkan_gpu();
    let data = storage(&gpu, 16);
    for (offset, bytes) in [(2, &[0; 4][..]), (0, &[0; 2][..]), (16, &[0; 4][..])] {
        assert!(matches!(
            data.write_bytes(&gpu, offset, bytes),
            Err(WgpuRenderError::Validation(_))
        ));
    }
    assert!(matches!(
        data.write_pod(&other_gpu, 0, &[0_u32; 4]),
        Err(WgpuRenderError::StaleSubmission)
    ));
    let storage_only =
        ComputeBuffer::new(&gpu, "storage only", 16, wgpu::BufferUsages::STORAGE).unwrap();
    assert!(storage_only.write_pod(&gpu, 0, &[0_u32]).is_err());
    assert!(readback_compute_buffer(&gpu, &storage_only, Duration::from_secs(1)).is_err());
    let shader = pipeline(STENCIL).compile(&gpu).unwrap();
    let other = storage(&other_gpu, 16);
    let next = storage(&gpu, 16);
    let mut graph = GpuComputeGraph::new();
    let mut append = |bindings: &[ComputeBinding<'_>]| {
        graph.add_pass(
            &gpu,
            ComputePassSpec {
                label: "validation",
                pipeline: &shader,
                workgroups: [1; 3],
                bind_groups: &[ComputeBindGroup { group: 0, bindings }],
            },
        )
    };
    assert!(matches!(
        append(&[storage_binding(0, &data, true)]),
        Err(WgpuRenderError::Validation(_))
    ));
    assert!(matches!(
        append(&[
            storage_binding(0, &data, true),
            storage_binding(0, &next, true)
        ]),
        Err(WgpuRenderError::Validation(_))
    ));
    assert!(matches!(
        append(&[
            storage_binding(0, &data, false),
            storage_binding(1, &next, false)
        ]),
        Err(WgpuRenderError::Validation(_))
    ));
    assert!(matches!(
        append(&[
            storage_binding(0, &data, true),
            storage_binding(1, &data, false)
        ]),
        Err(WgpuRenderError::Validation(_))
    ));
    assert!(matches!(
        append(&[
            storage_binding(0, &other, true),
            storage_binding(1, &next, false)
        ]),
        Err(WgpuRenderError::StaleSubmission)
    ));
    append(&[
        storage_binding(0, &data, true),
        storage_binding(1, &next, false),
    ])
    .unwrap();
    assert!(matches!(
        graph.submit(&other_gpu),
        Err(WgpuRenderError::StaleSubmission)
    ));
    gpu.retire().unwrap();
    assert!(matches!(
        graph.submit(&gpu),
        Err(WgpuRenderError::DeviceUnavailable)
    ));
}

fn pipeline(source: &str) -> ComputePipelineSpec<'_> {
    ComputePipelineSpec {
        label: "compute test",
        source,
        entry_point: "main",
    }
}

fn storage_usage() -> wgpu::BufferUsages {
    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC
}

fn storage(gpu: &GpuContext, size: u64) -> ComputeBuffer {
    ComputeBuffer::new(gpu, "test storage", size, storage_usage()).unwrap()
}

fn storage_binding(binding: u32, buffer: &ComputeBuffer, read_only: bool) -> ComputeBinding<'_> {
    ComputeBinding::StorageBuffer {
        binding,
        buffer,
        read_only,
    }
}

fn vulkan_gpu() -> GpuContext {
    let gpu = OffscreenRunner::request_gpu(Some(wgpu::Backends::VULKAN), None).unwrap();
    let info = gpu.adapter().get_info();
    assert_eq!(info.backend, wgpu::Backend::Vulkan);
    eprintln!("Compute adapter: {} ({:?})", info.name, info.device_type);
    gpu
}

fn assert_words(gpu: &GpuContext, buffer: &ComputeBuffer, expected: &[u32]) {
    let bytes = readback_compute_buffer(gpu, buffer, Duration::from_secs(10)).unwrap();
    assert_eq!(bytes, bytemuck::cast_slice::<u32, u8>(expected));
}
