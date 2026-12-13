use crate::gpu::GpuContext;

use super::*;

const MIB: usize = 1024 * 1024;

fn gpu() -> GpuContext {
    GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap()
}

fn encoder(gpu: &GpuContext) -> wgpu::CommandEncoder {
    gpu.device().create_command_encoder(&Default::default())
}

fn submit(
    ring: &mut FrameRingBuffer,
    gpu: &GpuContext,
    encoder: wgpu::CommandEncoder,
) -> wgpu::SubmissionIndex {
    let owner = gpu.owner().unwrap();
    let (_, submission, maps) = gpu
        .submit_owned_with_staging(
            &owner,
            [encoder.finish()],
            Vec::new(),
            ring.recording_staging(),
        )
        .unwrap();
    ring.finish_mapped(maps);
    submission
}

fn wait(gpu: &GpuContext, submission: wgpu::SubmissionIndex) {
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(std::time::Duration::from_secs(20)),
        })
        .unwrap();
    gpu.poll().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn nine_eight_mib_uploads_reuse_all_pairs() {
    let gpu = gpu();
    let bytes = vec![42; 8 * MIB];
    let mut ring = FrameRingBuffer::default();
    for allocations in [18, 0, 0] {
        ring.begin_frame(gpu.epoch());
        let mut encoder = encoder(&gpu);
        let mut work = WgpuNativeWorkStats::default();
        for _ in 0..9 {
            ring.upload(
                &gpu,
                &mut encoder,
                &mut work,
                "8 MiB upload",
                wgpu::BufferUsages::STORAGE,
                &bytes,
            )
            .unwrap();
        }
        assert_eq!(work.created_buffer_calls, allocations);
        assert_eq!(ring.cached_bytes, 144 * MIB as u64);
        wait(&gpu, submit(&mut ring, &gpu, encoder));
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn thirty_two_overlapping_small_uploads_reuse_all_pairs() {
    let gpu = gpu();
    let mut ring = FrameRingBuffer::default();
    // 32 simultaneous uploads within one submission always occupy 32 pairs (64 buffers)
    // regardless of whether the driver completes prior frames synchronously (e.g. Lavapipe).
    for allocations in [64, 0] {
        let mut work = WgpuNativeWorkStats::default();
        ring.begin_frame(gpu.epoch());
        let mut commands = encoder(&gpu);
        for _ in 0..32 {
            ring.upload(
                &gpu,
                &mut commands,
                &mut work,
                "small overlapping upload",
                wgpu::BufferUsages::UNIFORM,
                &[42; 16],
            )
            .unwrap();
        }
        let submission = submit(&mut ring, &gpu, commands);
        wait(&gpu, submission);
        assert_eq!(work.created_buffer_calls, allocations);
        assert_eq!(ring.cached_bytes, 32 * 32);
    }
    // Four sequential overlapping frames of 8 uploads must reuse the warmed 32-pair pool with 0 creates.
    let mut work = WgpuNativeWorkStats::default();
    for frame in 0..4 {
        ring.begin_frame(gpu.epoch());
        let mut commands = encoder(&gpu);
        for _ in 0..8 {
            ring.upload(
                &gpu,
                &mut commands,
                &mut work,
                "small overlapping upload",
                wgpu::BufferUsages::UNIFORM,
                &[42; 16],
            )
            .unwrap();
        }
        let submission = submit(&mut ring, &gpu, commands);
        if frame == 3 {
            wait(&gpu, submission);
        }
    }
    assert_eq!(work.created_buffer_calls, 0);
    assert_eq!(ring.cached_bytes, 32 * 32);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn byte_budget_counts_in_flight_pairs_and_evicts_the_least_recently_used() {
    let gpu = gpu();
    let bytes = vec![42; 32 * MIB];
    let mut ring = FrameRingBuffer::default();
    let mut work = WgpuNativeWorkStats::default();
    let mut first = encoder(&gpu);
    let mut buffers = Vec::new();
    for _ in 0..3 {
        buffers.push(
            ring.upload(
                &gpu,
                &mut first,
                &mut work,
                "32 MiB upload",
                wgpu::BufferUsages::STORAGE,
                &bytes,
            )
            .unwrap(),
        );
    }
    submit(&mut ring, &gpu, first);
    let mut second = encoder(&gpu);
    for _ in 0..4 {
        ring.upload(
            &gpu,
            &mut second,
            &mut work,
            "32 MiB upload",
            wgpu::BufferUsages::STORAGE,
            &bytes,
        )
        .unwrap();
    }
    assert_eq!(ring.recording.len(), 3);
    assert_eq!(ring.mapping.len(), 3);
    assert_eq!(ring.cached_bytes, MAX_CACHED_BYTES);
    wait(&gpu, submit(&mut ring, &gpu, second));
    ring.begin_frame(gpu.epoch());
    assert_eq!(ring.idle.len(), 6);

    let mut third = encoder(&gpu);
    ring.upload(
        &gpu,
        &mut third,
        &mut work,
        "8 MiB upload with different usage",
        wgpu::BufferUsages::UNIFORM,
        &bytes[..8 * MIB],
    )
    .unwrap();
    assert!(!ring.idle.iter().any(|slot| slot.destination == buffers[0]));
    assert!(ring.idle.iter().any(|slot| slot.destination == buffers[1]));
    assert_eq!(ring.idle.len(), 5);
    assert_eq!(ring.recording.len(), 1);
    assert_eq!(ring.cached_bytes, 336 * MIB as u64);
    wait(&gpu, submit(&mut ring, &gpu, third));
}
