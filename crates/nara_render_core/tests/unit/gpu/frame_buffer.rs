use std::time::Duration;

use crate::{
    gpu::{GpuContext, GpuSubmission},
    prepare_tests::gpu::wait_for_submission,
};

use super::*;

const MIB: usize = 1024 * 1024;

fn gpu() -> GpuContext {
    crate::prepare_tests::gpu::shared_gpu(None)
}

fn encoder(gpu: &GpuContext) -> wgpu::CommandEncoder {
    gpu.device().create_command_encoder(&Default::default())
}

fn submit(
    ring: &mut FrameRingBuffer,
    gpu: &GpuContext,
    encoder: wgpu::CommandEncoder,
) -> GpuSubmission {
    let owner = gpu.owner().unwrap();
    let (submission, _, maps) = gpu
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

fn wait(gpu: &GpuContext, submission: GpuSubmission) {
    wait_for_submission(gpu, &submission, Duration::from_secs(20));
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

#[test]
#[ignore = "requires a native WGPU adapter"]
fn set_budget_enforces_hard_cap_including_uncached_uploads() {
    let gpu = gpu();
    let mut ring = FrameRingBuffer::default();
    // 2 MiB cached pool + 1 MiB max single => hard cap = 4 MiB total (cached + uncached).
    ring.set_budget(2 * MIB as u64, MIB as u64, 4);
    assert_eq!(ring.hard_limit_bytes(), 4 * MIB as u64);
    let payload = vec![7u8; MIB];
    let mut work = WgpuNativeWorkStats::default();
    let mut cmd = encoder(&gpu);
    // 1st 1 MiB upload -> cached pair (2 MiB).
    ring.upload(
        &gpu,
        &mut cmd,
        &mut work,
        "cached 1 MiB",
        wgpu::BufferUsages::STORAGE,
        &payload,
    )
    .unwrap();
    // 2nd 1 MiB upload -> uncached pair (2 MiB); total active = 4 MiB == hard_limit.
    ring.upload(
        &gpu,
        &mut cmd,
        &mut work,
        "uncached 1 MiB",
        wgpu::BufferUsages::STORAGE,
        &payload,
    )
    .unwrap();
    assert_eq!(ring.cached_bytes(), 2 * MIB as u64);
    assert_eq!(ring.active_bytes(), 4 * MIB as u64);
    // 3rd 1 MiB upload -> exceeds hard cap (6 MiB > 4 MiB), rejected with ByteBudget!
    assert!(matches!(
        ring.upload(
            &gpu,
            &mut cmd,
            &mut work,
            "overflow 1 MiB",
            wgpu::BufferUsages::STORAGE,
            &payload,
        ),
        Err(WgpuRenderError::ByteBudget {
            resource: "frame ring upload buffers",
            ..
        })
    ));
    let sub = submit(&mut ring, &gpu, cmd);
    let owner = gpu.owner().unwrap();
    ring.end_frame(&gpu, &owner, Some(&sub));
    drop(owner);
    wait(&gpu, sub);
    ring.begin_frame(gpu.epoch());
    assert_eq!(ring.active_bytes(), 2 * MIB as u64);
}
