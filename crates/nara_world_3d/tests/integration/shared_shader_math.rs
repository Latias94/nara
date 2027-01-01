use std::{path::PathBuf, time::Duration};

use naga::valid::{Capabilities, ValidationFlags, Validator};
use nara_render_core::gpu::{
    ComputeBindGroup, ComputeBinding, ComputeBuffer, ComputePassSpec, ComputePipelineSpec,
    GpuComputeGraph, readback_compute_buffer,
};
use nara_render_host::OffscreenRunner;
use nara_shader_build::{build::MultiRootResolver, lowering};

fn compiled_math() -> String {
    // Nextest remaps the crate directory when replaying a prebuilt suite.
    let root = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    let resolver = MultiRootResolver::new([
        root.join("tests/integration/shaders"),
        root.join("../nara_render_shaders/shaders"),
        root.join("../nara_pbr_shader/shaders"),
    ]);
    let compiled = wesl::compile(
        &"package::shared_math".parse().unwrap(),
        &wesl::CompileOptions {
            validate: false,
            strip: true,
            mangler: wesl::ManglerKind::None,
            ..Default::default()
        },
        &resolver,
    )
    .unwrap();
    lowering::emit(&compiled.syntax, |_, _, _| {})
}

#[test]
fn shared_shader_math_declares_no_resource_bindings() {
    let source = compiled_math();
    let module = naga::front::wgsl::parse_str(&source).unwrap();
    Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&module)
        .unwrap();
    let bindings: Vec<_> = module
        .global_variables
        .iter()
        .filter_map(|(_, var)| var.binding.as_ref())
        .map(|binding| (binding.group, binding.binding))
        .collect();
    assert_eq!(bindings, [(0, 0)]);
    assert_eq!(module.entry_points[0].workgroup_size, [64, 1, 1]);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shared_shader_math_matches_scalar_references() {
    const LANES: usize = 64;
    const COSINES: [f64; 8] = [-1.01, -1.0, -0.75, -0.25, 0.25, 0.75, 1.0, 1.01];
    const ANISOTROPIES: [f64; 8] = [-1.1, -0.85, -0.45, 0.0, 0.45, 0.85, 0.98, 1.1];
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let source = compiled_math();
    let pipeline = ComputePipelineSpec {
        label: "shared shader math",
        source: &source,
        entry_point: "main",
    }
    .compile(&gpu)
    .unwrap();
    let buffer = ComputeBuffer::new(
        &gpu,
        "shared shader math results",
        ((3 * LANES + 13) * size_of::<[u32; 4]>()) as u64,
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    )
    .unwrap();
    let mut graph = GpuComputeGraph::new();
    graph
        .add_pass(
            &gpu,
            ComputePassSpec {
                label: "evaluate shared shader math",
                pipeline: &pipeline,
                workgroups: [1, 1, 1],
                bind_groups: &[ComputeBindGroup {
                    group: 0,
                    bindings: &[ComputeBinding::StorageBuffer {
                        binding: 0,
                        buffer: &buffer,
                        read_only: false,
                    }],
                }],
            },
        )
        .unwrap();
    graph.submit(&gpu).unwrap();
    let bytes = readback_compute_buffer(&gpu, &buffer, Duration::from_secs(10)).unwrap();
    let rows: Vec<[u32; 4]> = bytes
        .as_chunks::<16>()
        .0
        .iter()
        .map(|chunk| bytemuck::pod_read_unaligned(chunk))
        .collect();

    for (lane, row) in rows[2 * LANES + 13..].iter().enumerate() {
        let [r, g, b, transmission] = row.map(f32::from_bits);
        let u = (lane % 8) as f32 / 7.;
        let v = (lane / 8) as f32 / 7.;
        let bilerp = |a, b, d| (a * (1. - u) + b * u) * (1. - v) + d * u * v;
        let front: f32 = 1. - bilerp(0.25, 0.5, 0.75);
        let back: f32 = 1. - bilerp(0.75, 1., 0.875);
        // Midway through the second slice, Beer-Lambert gives the geometric mean.
        let expected = (front * back.max(front * 1e-6)).sqrt();
        assert!(
            (transmission - expected).abs() < 3e-6,
            "lane {lane}: {transmission} vs {expected}"
        );
        assert!(
            [r, g, b].into_iter().all(|c| c.abs() < 2e-6),
            "halo at lane {lane}"
        );
    }
    let path = |i: usize| rows[2 * LANES + 9 + i].map(f32::from_bits);
    for (i, depth) in [159.5, 160., 160.5, 600.].into_iter().enumerate() {
        let t = [0.001_f32, 0.0015, 0.0025].map(|sigma| (-sigma * (depth - 0.25) * 1.25).exp());
        for (actual, expected) in path(i).into_iter().zip([t[0], t[1], t[2], 1. - t[2]]) {
            assert!(
                (actual - expected).abs() < 2e-6,
                "depth {depth}: {actual} vs {expected}"
            );
        }
    }
    for c in 0..4 {
        let left = path(1)[c] - path(0)[c];
        let right = path(2)[c] - path(1)[c];
        assert!(
            (left - right).abs() < 5e-6,
            "channel {c}: {left} vs {right}"
        );
    }

    let mut prefix = 0;
    for lane in 0..LANES {
        prefix += u32::from(lane < 51 && lane % 3 != 1);
        let [sum, first, second, phase] = rows[lane];
        assert_eq!(sum, prefix, "lane {lane}");
        let mut seed = 0xd523c251 ^ lane as u32;
        assert_eq!(first, particle_random(&mut seed).to_bits(), "lane {lane}");
        assert_eq!(second, particle_random(&mut seed).to_bits(), "lane {lane}");
        let g = ANISOTROPIES[lane / 8].clamp(-0.99, 0.99);
        let cosine = COSINES[lane % 8].clamp(-1.0, 1.0);
        let factor = (1.0 + g * g - 2.0 * g * cosine).max(0.001);
        let expected_phase = (1.0 - g * g) / (4.0 * std::f64::consts::PI * factor.powf(1.5));
        let phase = f64::from(f32::from_bits(phase));
        assert!(
            (phase - expected_phase).abs() < 1e-5 + expected_phase * 4e-4,
            "lane {lane}: {phase} vs {expected_phase}"
        );

        let [pbr, water, hard_edge, layer] = rows[LANES + lane];
        let x = (lane as f32 - 32.0).abs() / 16.0;
        let edge = 1.0 - x.max(0.5);
        let t = (2.0 * edge).clamp(0.0, 1.0);
        assert!(
            (f32::from_bits(pbr) - t * t * (3.0 - 2.0 * t)).abs() < 1e-6,
            "lane {lane}"
        );
        assert_eq!(pbr, water, "lane {lane}");
        assert_eq!(f32::from_bits(hard_edge), f32::from(u8::from(edge > 0.0)));
        assert_eq!(layer, 7);
    }
    assert_eq!(rows[2 * LANES][3], 28);
    let eye = rows[2 * LANES + 5].map(f32::from_bits);
    assert!((eye[0] - 0.0005).abs() < 1e-9);
    assert_eq!(eye[1..], [0.0, 0.0, 1.0]);
    let residual = 1.0 / 4096.0;
    assert_eq!(
        rows[2 * LANES + 6].map(f32::from_bits),
        [0.0625 + residual, -0.25 + residual, residual, 0.0]
    );
    assert_eq!(rows[2 * LANES + 7].map(f32::from_bits), [0.0; 4]);
    assert_eq!(
        rows[2 * LANES + 8].map(f32::from_bits),
        [2_147_483_648.0, -2_147_483_648.0, 4_294_967_296.0, 0.0]
    );
    let [x, y, z, _] = rows[2 * LANES].map(f32::from_bits);
    let expected = nara_core::Vec3::new(1.75, 0.5, -0.125).normalize();
    assert!(nara_core::Vec3::new(x, y, z).abs_diff_eq(expected, 1e-6));

    // Disabled and near-clipped samples skip the LUT, while mid and far use it.
    assert_eq!(rows[2 * LANES + 4], [1, 1, 0, 0]);

    // One froxel covers the whole range. Slice zero starts with no accumulated fog.
    let [near, mid, far] = [1.0_f32, 3.0, 5.0];
    for (row, depth) in rows[2 * LANES + 1..2 * LANES + 4]
        .iter()
        .zip([near, mid, far])
    {
        let [indices, distance, scatter, transmission] = row.map(f32::from_bits);
        assert_eq!(indices, 0.0);
        assert_eq!(distance, depth);
        let fraction = (depth - near) / (far - near);
        assert!((scatter - fraction).abs() < 1e-6);
        assert!((transmission - (1.0 - fraction * 0.0005)).abs() < 1e-6);
    }
}

fn particle_random(seed: &mut u32) -> f32 {
    *seed = seed.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    let word = ((*seed >> ((*seed >> 28) + 4)) ^ *seed).wrapping_mul(277_803_737);
    (((word >> 22) ^ word) >> 8) as f32 / 16_777_216.0
}
