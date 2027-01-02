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
fn pressure_reclaims_idle_pairs_without_invalidating_recording() {
    use nara_core::MemoryPressureLevel::*;
    let gpu = gpu();
    let mut ring = FrameRingBuffer::default();
    for (pressure, allocations, retained) in [
        (Nominal, 8, 512),
        (Elevated, 4, 512),
        (Critical, 8, 0),
        (Nominal, 8, 512),
        (Nominal, 0, 512),
    ] {
        ring.set_pressure(pressure);
        let mut encoder = encoder(&gpu);
        let mut work = WgpuNativeWorkStats::default();
        for _ in 0..4 {
            ring.upload(
                &gpu,
                &mut encoder,
                &mut work,
                "pressure",
                wgpu::BufferUsages::STORAGE,
                &[1; 64],
            )
            .unwrap();
        }
        assert_eq!(work.created_buffer_calls, allocations);
        assert_eq!(ring.cached_bytes(), 512);
        wait(&gpu, submit(&mut ring, &gpu, encoder));
        ring.begin_frame(gpu.epoch());
        assert_eq!(ring.cached_bytes(), retained);
    }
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

// A small device limit exercises the real validation path without allocating a
// device-sized payload.
fn limited_gpu() -> GpuContext {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    let mut requirements = crate::gpu::GpuDeviceRequirements::default();
    requirements.required_limits.max_buffer_size = 1024;
    GpuContext::request_with_requirements(wgpu::Instance::new(descriptor), None, requirements)
        .unwrap()
}

const STREAMS: [(&str, wgpu::BufferUsages, &[u8]); 3] = [
    ("vertices", wgpu::BufferUsages::VERTEX, &[1; 12]),
    ("indices", wgpu::BufferUsages::INDEX, &[2; 8]),
    ("instances", wgpu::BufferUsages::VERTEX, &[3; 32]),
];

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pooled_batch_rejection_preserves_recording_mapping_and_idle_pairs() {
    let gpu = gpu();
    let mut ring = FrameRingBuffer::with_budget(256, 64, 3);
    let mut first = encoder(&gpu);
    let mut work = WgpuNativeWorkStats::default();
    ring.upload_pooled_batch(&gpu, &mut first, &mut work, STREAMS)
        .unwrap();
    let submission = submit(&mut ring, &gpu, first);
    let mut cmd = encoder(&gpu);
    let mut work = WgpuNativeWorkStats::default();
    assert!(matches!(
        ring.upload_pooled_batch(&gpu, &mut cmd, &mut work, STREAMS),
        Err(WgpuRenderError::Capacity(_))
    ));
    assert_eq!(ring.mapping.len(), 3);
    assert_eq!(work, WgpuNativeWorkStats::default());
    wait(&gpu, submission);
    ring.begin_frame(gpu.epoch());
    ring.upload(
        &gpu,
        &mut cmd,
        &mut work,
        "sprites",
        wgpu::BufferUsages::VERTEX,
        &[0; 16],
    )
    .unwrap();
    let idle = |ring: &FrameRingBuffer| {
        ring.idle
            .iter()
            .map(|slot| slot.allocation.id())
            .collect::<Vec<_>>()
    };
    let before = idle(&ring);
    assert_eq!(before.len(), 2);
    let mut work = WgpuNativeWorkStats::default();
    assert!(matches!(
        ring.upload_pooled_batch(&gpu, &mut cmd, &mut work, STREAMS),
        Err(WgpuRenderError::Capacity(_))
    ));
    assert_eq!(work, WgpuNativeWorkStats::default());
    assert_eq!(idle(&ring), before);
    assert_eq!(ring.recording.len(), 1);
    assert_eq!(ring.cached_bytes(), 112);
    assert_eq!(ring.active_bytes(), 112);
    assert_eq!(ring.use_counter, 4);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pooled_batch_reuses_distinct_pairs_and_can_replace_oversized_idle() {
    let gpu = gpu();
    let mut ring = FrameRingBuffer::with_budget(112, 32, 3);
    let mut cmd = encoder(&gpu);
    let mut work = WgpuNativeWorkStats::default();
    let first = ring
        .upload_pooled_batch(&gpu, &mut cmd, &mut work, STREAMS)
        .unwrap();
    assert_ne!(first[0], first[2]);
    wait(&gpu, submit(&mut ring, &gpu, cmd));
    ring.begin_frame(gpu.epoch());
    let mut cmd = encoder(&gpu);
    let mut work = WgpuNativeWorkStats::default();
    let second = ring
        .upload_pooled_batch(&gpu, &mut cmd, &mut work, STREAMS)
        .unwrap();
    assert_eq!(second, first);
    assert_eq!(work.created_buffer_calls, 0);
    assert_eq!(ring.recording.len(), 3);
    assert!(ring.idle.is_empty());
    wait(&gpu, submit(&mut ring, &gpu, cmd));
    ring.begin_frame(gpu.epoch());
    // Growing indices consumes the slack needed to reuse the large vertex pair.
    let mut cmd = encoder(&gpu);
    let third = ring
        .upload_pooled_batch(
            &gpu,
            &mut cmd,
            &mut work,
            [
                STREAMS[0],
                ("indices", wgpu::BufferUsages::INDEX, &[0; 16]),
                STREAMS[0],
            ],
        )
        .unwrap();
    assert_ne!(third[0], third[2]);
    assert!(third.contains(&first[0]));
    assert!(!third.contains(&first[2]));
    assert_eq!(ring.active_bytes(), 96);
    assert_eq!(ring.recording.len(), 3);
}

#[test]
#[ignore = "frame ring GPU suite with a limited WGPU noop device"]
fn pooled_batch_checks_all_byte_limits_before_recording() {
    let gpu = limited_gpu();
    assert_eq!(gpu.device().limits().max_buffer_size, 1024);
    let mut cmd = encoder(&gpu);
    let mut work = WgpuNativeWorkStats::default();
    // Rounded pairs need 112 bytes. The final stream alone needs 32 bytes.
    for (budget, single, last) in [(111, 32, 32), (112, 31, 32), (8192, 2048, 1028)] {
        let mut ring = FrameRingBuffer::with_budget(budget, single, 3);
        let mut streams = STREAMS;
        streams[2].2 = &[0; 1028][..last];
        assert!(matches!(
            ring.upload_pooled_batch(&gpu, &mut cmd, &mut work, streams),
            Err(WgpuRenderError::Capacity(_))
        ));
        assert!(ring.epoch.is_none());
        assert!(ring.recording.is_empty());
        assert_eq!(ring.active_bytes(), 0);
    }
    let mut ring = FrameRingBuffer::with_budget(112, 32, 3);
    ring.begin_frame(gpu.epoch());
    // The hard limit allows 64 additional bytes. Neither charge alone exceeds it.
    ring.uncached_recording_bytes = 32;
    ring.uncached_in_flight_bytes = 40;
    assert!(matches!(
        ring.upload_pooled_batch(&gpu, &mut cmd, &mut work, STREAMS),
        Err(WgpuRenderError::Capacity(_))
    ));
    assert_eq!(ring.active_bytes(), 72);
    assert_eq!(ring.cached_bytes(), 0);
    assert_eq!(work, WgpuNativeWorkStats::default());
}

#[test]
#[ignore = "frame ring GPU suite with a limited WGPU noop device"]
fn noop_upload_range_packs_suballocations_and_reuses_arenas_across_frames() {
    let gpu = limited_gpu();
    let mut ring = FrameRingBuffer::with_budget(2048, 1024, 4);
    let mut work = WgpuNativeWorkStats::default();

    // Multiple small VERTEX suballocations pack into one shared arena buffer.
    let (buf1, r1) = ring
        .upload_range(
            &gpu,
            &mut work,
            "slots",
            wgpu::BufferUsages::VERTEX,
            &[1; 16],
        )
        .unwrap();
    let (buf2, r2) = ring
        .upload_range(
            &gpu,
            &mut work,
            "slots",
            wgpu::BufferUsages::VERTEX,
            &[2; 32],
        )
        .unwrap();
    let (buf3, r3) = ring
        .upload_range(
            &gpu,
            &mut work,
            "slots",
            wgpu::BufferUsages::VERTEX,
            &[3; 16],
        )
        .unwrap();
    assert_eq!(buf1, buf2);
    assert_eq!(buf2, buf3);
    assert_eq!(r1, 0..16);
    assert_eq!(r2, 16..48);
    assert_eq!(r3, 48..64);
    assert_eq!(ring.range_recording.len(), 1);

    // Different usage gets its own arena and respects uniform offset alignment.
    let align = u64::from(gpu.device().limits().min_uniform_buffer_offset_alignment);
    let (u1, ur1) = ring
        .upload_range(
            &gpu,
            &mut work,
            "uniforms",
            wgpu::BufferUsages::UNIFORM,
            &[4; 16],
        )
        .unwrap();
    let (u2, ur2) = ring
        .upload_range(
            &gpu,
            &mut work,
            "uniforms",
            wgpu::BufferUsages::UNIFORM,
            &[5; 16],
        )
        .unwrap();
    assert_ne!(buf1, u1);
    assert_eq!(u1, u2);
    assert_eq!(ur1, 0..16);
    assert_eq!(ur2, align..align + 16);
    assert_eq!(ring.range_recording.len(), 2);

    // Completing the frame returns cached arenas to `range_idle` for zero-create reuse.
    let owner = gpu.owner().unwrap();
    let (ticket, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
    ring.end_frame(&gpu, &owner, Some(&ticket));
    drop(owner);
    wait(&gpu, ticket);
    ring.begin_frame(gpu.epoch());
    assert_eq!(ring.range_idle.len(), 2);

    let (reused, rr) = ring
        .upload_range(
            &gpu,
            &mut work,
            "slots",
            wgpu::BufferUsages::VERTEX,
            &[6; 16],
        )
        .unwrap();
    assert_eq!(reused, buf1);
    assert_eq!(rr, 0..16);
}
