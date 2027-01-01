#![cfg(feature = "shader-reflect")]

use crate::CameraProjection;
use nara_core::Vec3;
use nara_render_core::{ViewportRect, gpu::GpuContext};

#[test]
#[ignore = "requires native GPU"]
fn gpu_cluster_cull_matches_cpu_cluster_lists_at_128_and_512_lights() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    check_cluster_dispatch(gpu, true);
}

pub(super) fn check_cluster_dispatch(gpu: GpuContext, readback: bool) {
    use super::{ClusterGrid, ClusterInput, ClusterLists, GpuClusterCuller};
    use nara_core::Mat4;
    use nara_render_core::gpu::{ComputeBuffer, readback_compute_buffer};
    use nara_render_data_3d::view_geometry::{CameraGeometry3d, ViewJitter3d};
    use wgpu::BufferUsages as Usage;
    let culler = GpuClusterCuller::new(&gpu);
    let viewport = ViewportRect::new(3, 7, 1280, 720).unwrap();
    let mut cpu = ClusterLists::default();
    for (count, projection) in [
        (128, CameraProjection::default()),
        (
            512,
            CameraProjection::Orthographic {
                zoom: 1.,
                height: 23.,
                near: 0.2,
                far: 75.,
            },
        ),
    ] {
        let camera =
            CameraGeometry3d::new(projection.view_mapping(Mat4::IDENTITY, viewport).unwrap())
                .unwrap();
        let jitter = ViewJitter3d::default();
        let grid = ClusterGrid::new(camera, viewport, jitter);
        let spheres = (0..count)
            .map(|i| {
                let p = Vec3::new(
                    (i % 19) as f32 * 1.131 - 10.72,
                    (i % 11) as f32 * 1.293 - 6.83,
                    6.12 - i as f32 * 0.183,
                );
                (p, if i % 7 == 0 { 17.42 } else { 1.78 })
            })
            .collect::<Vec<_>>();
        let relative_grid = crate::clusters::RelativeGrid::new(
            camera,
            camera.relative_origin(None),
            viewport,
            jitter,
        );
        let input =
            ClusterInput::new(camera, jitter, &relative_grid, 3, spheres.iter().copied()).unwrap();
        let expected = cpu
            .pack(grid.assign(3, spheres.iter().copied()), 128 << 20)
            .unwrap()
            .to_vec();
        let mut tail = cpu
            .pack(grid.assign(0, [(Vec3::NEG_Z, 2.)].into_iter()), 128 << 20)
            .unwrap()
            .to_vec();
        tail.extend_from_slice(
            cpu.pack_decals(
                grid.assign(0, [(Vec3::NEG_Z, 1.)].into_iter()),
                &[7; 44],
                128 << 20,
            )
            .unwrap(),
        );
        let storage = |bytes| {
            ComputeBuffer::new(
                &gpu,
                "cluster parity",
                bytes,
                Usage::STORAGE | Usage::COPY_SRC | Usage::COPY_DST,
            )
            .unwrap()
        };
        let source = storage(std::mem::size_of_val(input.data.as_slice()) as u64);
        source.write_pod(&gpu, 0, &input.data).unwrap();
        let masks = storage(input.mask_bytes());
        let prefix = input.prefix as usize;
        let output = storage(((prefix + tail.len()) * 4) as u64);
        output.write_pod(&gpu, prefix as u64 * 4, &tail).unwrap();
        let mut encoder = gpu
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("cluster parity"),
            });
        encoder.clear_buffer(masks.buffer(), 0, Some(input.mask_bytes()));
        culler.encode(
            &gpu,
            &mut encoder,
            &input,
            source.buffer(),
            masks.buffer(),
            output.buffer(),
        );
        gpu.submit([encoder.finish()], &[]).unwrap();
        if !readback {
            continue;
        }
        let bytes =
            readback_compute_buffer(&gpu, &output, std::time::Duration::from_secs(10)).unwrap();
        let words: &[u32] = bytemuck::cast_slice(&bytes);
        for (i, word) in expected.iter().enumerate() {
            assert_eq!(words[i], *word, "{count} lights, word {i}");
        }
        assert_eq!(&words[prefix..], tail);
    }
}

/// Compare warm CPU pack + upload and GPU projection + packing on the same adapter.
/// Use a release build. Time batches through queue completion, excluding readback.
#[test]
#[ignore = "requires native GPU"]
fn gpu_cluster_crossover_benchmark() {
    use super::{ClusterGrid, ClusterInput, ClusterLists, GpuClusterCuller};
    use nara_core::Mat4;
    use nara_render_core::gpu::{ComputeBuffer, poll_gpu};
    use nara_render_data_3d::view_geometry::{CameraGeometry3d, ViewJitter3d};
    use std::time::{Duration, Instant};
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let culler = GpuClusterCuller::new(&gpu);
    let viewport = ViewportRect::new(0, 0, 1920, 1080).unwrap();
    let camera = CameraGeometry3d::new(
        CameraProjection::default()
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap(),
    )
    .unwrap();
    let jitter = ViewJitter3d::default();
    let grid = ClusterGrid::new(camera, viewport, jitter);
    let mut cpu = ClusterLists::default();
    let storage = |size| {
        ComputeBuffer::new(
            &gpu,
            "cluster benchmark",
            size,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        )
        .unwrap()
    };
    for count in [64, 128, 256, 512, 1024, 2048] {
        let spheres = (0..count)
            .map(|i| {
                let p = Vec3::new(
                    (i % 31) as f32 - 15.,
                    (i % 17) as f32 - 8.,
                    -1.0 - (i % 73) as f32,
                );
                (p, if i % 7 == 0 { 18.0 } else { 2.5 })
            })
            .collect::<Vec<_>>();
        let relative_grid = crate::clusters::RelativeGrid::new(
            camera,
            camera.relative_origin(None),
            viewport,
            jitter,
        );
        let prepare = || {
            ClusterInput::new(camera, jitter, &relative_grid, 0, spheres.iter().copied()).unwrap()
        };
        let plan = prepare();
        let output = storage(u64::from(plan.prefix) * 4);
        let source = storage(std::mem::size_of_val(plan.data.as_slice()) as u64);
        let masks = storage(plan.mask_bytes());
        for compute in [false, true] {
            let mut samples = Vec::new();
            for batch in 0..6 {
                let start = Instant::now();
                for _ in 0..4 {
                    let mut encoder =
                        gpu.device()
                            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("cluster benchmark"),
                            });
                    if compute {
                        let input = prepare();
                        source.write_pod(&gpu, 0, &input.data).unwrap();
                        encoder.clear_buffer(masks.buffer(), 0, Some(input.mask_bytes()));
                        culler.encode(
                            &gpu,
                            &mut encoder,
                            &input,
                            source.buffer(),
                            masks.buffer(),
                            output.buffer(),
                        );
                    } else {
                        let words = cpu
                            .pack(grid.assign(0, spheres.iter().copied()), 128 << 20)
                            .unwrap();
                        output.write_pod(&gpu, 0, words).unwrap();
                    }
                    gpu.submit([encoder.finish()], &[]).unwrap();
                }
                poll_gpu(&gpu, None, Duration::from_secs(30)).unwrap();
                if batch > 0 {
                    samples.push(start.elapsed() / 4);
                }
            }
            samples.sort_unstable();
            eprintln!(
                "cluster benchmark lights={count} compute={compute} median={:?}",
                samples[2]
            );
        }
    }
}
