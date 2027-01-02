use std::time::Duration;

use nara_render_core::gpu::{
    ComputeBindGroup, ComputeBinding, ComputeBuffer, ComputePassSpec, ComputePipelineSpec,
    GpuComputeGraph, readback_compute_buffer,
};
use nara_render_host::OffscreenRunner;
use wgpu::{BufferUsages, TextureFormat, TextureUsages};

mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn taa_resolve_saturates_half_float_after_karis_clipping() {
    const ONE: u16 = 0x3c00;
    const MAX: u16 = 0x7bff;
    const YELLOW: [u16; 4] = [MAX, MAX, 0, ONE];
    const WHITE: [u16; 4] = [MAX, MAX, MAX, ONE];
    const MAGENTA: [u16; 4] = [MAX, 0, MAX, ONE];
    const RED: [u16; 4] = [MAX, 0, 0, ONE];

    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let device = gpu.device();
    let extent = wgpu::Extent3d {
        width: 3,
        height: 3,
        depth_or_array_layers: 1,
    };
    let texture = |format, usage| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("TAA regression input"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    };
    let rgba16 = |pixels: &[[u16; 4]; 9]| {
        let texture = texture(
            TextureFormat::Rgba16Float,
            TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
        );
        gpu.queue().write_texture(
            texture.as_image_copy(),
            bytemuck::cast_slice(pixels),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(3 * 8),
                rows_per_image: None,
            },
            extent,
        );
        texture.create_view(&Default::default())
    };
    let scene = rgba16(&[
        YELLOW, YELLOW, YELLOW, WHITE, WHITE, WHITE, MAGENTA, MAGENTA, MAGENTA,
    ]);
    let history = rgba16(&[RED; 9]);
    let zero = rgba16(&[[0; 4]; 9]);
    let depth = texture(TextureFormat::Depth32Float, TextureUsages::TEXTURE_BINDING)
        .create_view(&Default::default());
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        min_filter: wgpu::FilterMode::Linear,
        mag_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });

    // A valid, unmoving sky sample exercises YCoCg clipping without a geometry projection.
    let motion = rgba16(&[[0, 0, 0, 0x4000]; 9]);
    let mut camera = [[0.0_f32; 4]; 10];
    for region in camera[..6].as_chunks_mut::<2>().0 {
        region[0] = [0, 0, 3, 3].map(f32::from_bits);
        region[1] = [3, 3, 0, 0].map(f32::from_bits);
    }
    camera[7] = [1., 1., 0., 1.];
    camera[8] = [0.9, 4., 0.06, 0.04];
    let uniform = ComputeBuffer::new(
        &gpu,
        "TAA regression camera",
        size_of_val(&camera) as u64,
        BufferUsages::UNIFORM | BufferUsages::COPY_DST,
    )
    .unwrap();
    uniform.write_pod(&gpu, 0, &camera).unwrap();
    let result = ComputeBuffer::new(
        &gpu,
        "TAA regression result",
        size_of::<[f32; 4]>() as u64,
        BufferUsages::STORAGE | BufferUsages::COPY_SRC,
    )
    .unwrap();

    // Inspect the actual resolve shader's f32 output before the attachment converts to half.
    let source = format!(
        "{}\n{}",
        builtin::RECONSTRUCT(),
        r#"
@group(0) @binding(10) var<storage, read_write> resolved_test_color: vec4f;
@compute @workgroup_size(1)
fn test_resolve() {
    resolved_test_color = reconstruct(vec2f(1.5)).color;
}
"#,
    );
    let pipeline = ComputePipelineSpec {
        label: "TAA overflow regression",
        source: &source,
        entry_point: "test_resolve",
    }
    .compile(&gpu)
    .unwrap();
    let sampled = |binding, view| ComputeBinding::TextureView {
        binding,
        view,
        storage: false,
    };
    let mut graph = GpuComputeGraph::new();
    graph
        .add_pass(
            &gpu,
            ComputePassSpec {
                label: "resolve TAA test vector",
                pipeline: &pipeline,
                workgroups: [1, 1, 1],
                bind_groups: &[ComputeBindGroup {
                    group: 0,
                    bindings: &[
                        ComputeBinding::UniformBuffer {
                            binding: 0,
                            buffer: &uniform,
                        },
                        ComputeBinding::Sampler {
                            binding: 1,
                            sampler: &sampler,
                        },
                        sampled(2, &scene),
                        sampled(3, &depth),
                        sampled(4, &motion),
                        sampled(5, &zero),
                        sampled(6, &zero),
                        sampled(7, &history),
                        sampled(8, &zero),
                        ComputeBinding::StorageBuffer {
                            binding: 10,
                            buffer: &result,
                            read_only: false,
                        },
                    ],
                }],
            },
        )
        .unwrap();
    graph.submit(&gpu).unwrap();
    let bytes = readback_compute_buffer(&gpu, &result, Duration::from_secs(10)).unwrap();
    let [r, g, b, a]: [f32; 4] = bytemuck::pod_read_unaligned(&bytes);
    // The inverse YCoCg of the clipped history is (69598, 20470, 20470). The green and blue
    // values distinguish clamping history before calculating its Karis weight.
    assert!((65_503.95..=65_504.0).contains(&r), "{r}");
    let previous_luma = 0.2126 * 65504.0 + 0.7874 * 20470.0;
    let confidence = 1.0 - (65504.0 - previous_luma) / (1.0 + 65504.0 + previous_luma);
    let expected = 65504.0 + 0.9 * confidence * (20470.0 - 65504.0);
    assert!((g - expected).abs() < 2.0, "{g}");
    assert!((b - expected).abs() < 2.0, "{b}");
    assert_eq!(a, 1.0);
}

#[path = "pipelined.rs"]
mod pipelined;
