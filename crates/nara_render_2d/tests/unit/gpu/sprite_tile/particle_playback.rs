use std::time::Duration;

use nara_core::Vec2;

use super::*;

fn time(frame: u64) -> VirtualTime {
    VirtualTime {
        frame,
        delta: Duration::from_millis(125),
        elapsed: Duration::from_millis(125 * frame),
    }
}

#[test]
fn origin_shifts_and_steps_wait_for_the_captured_generation_and_retry() {
    let mut playback = Playback::default();
    let settings = GpuParticleEmitter2d::default();
    let mut uniforms = Vec::new();
    let at = |x| Affine2::from_translation(Vec2::X * x);
    playback.enqueue((time(1), 0), &settings, Some(at(2049.0)), 0);
    playback.commit(playback.plan(Some(1), 0, &mut uniforms).unwrap());
    let simulated = playback.simulated;
    playback.enqueue((time(2), 0), &settings, Some(at(2050.0)), 0);
    playback.rebase(1, [-2048.0, 0.0]);
    playback.enqueue((time(3), 1), &settings, Some(at(3.0)), 0);

    uniforms.clear();
    assert!(playback.plan(Some(1), 0, &mut uniforms).is_none());
    assert!(uniforms.is_empty());
    let old = playback.plan(Some(3), 0, &mut uniforms).unwrap();
    assert_eq!(old.steps, 1);
    let [old_birth] = uniforms.as_slice() else {
        panic!("only the old step is eligible")
    };
    let params = |x| SimulationParams::new(&settings, at(x), 0.125, 0);
    assert_eq!(
        bytemuck::bytes_of(old_birth),
        bytemuck::bytes_of(&params(2050.0))
    );

    uniforms.clear();
    let pending = playback.plan(None, 1, &mut uniforms).unwrap();
    assert_eq!(pending.steps, 0);
    let [shift] = uniforms.as_slice() else {
        panic!("only the shift is eligible")
    };
    assert_eq!(
        bytemuck::bytes_of(shift),
        bytemuck::bytes_of(&SimulationParams::origin_shift([-2048.0, 0.0]))
    );
    uniforms.clear();
    let retry = playback.plan(None, 1, &mut uniforms).unwrap();
    playback.commit(retry);
    assert_eq!(playback.simulated.youngest_age, simulated.youngest_age);

    uniforms.clear();
    assert!(playback.plan(None, 1, &mut uniforms).is_none());
    assert!(playback.plan(Some(3), 0, &mut uniforms).is_none());
    let new = playback.plan(Some(3), 1, &mut uniforms).unwrap();
    assert_eq!(new.steps, 2);
    assert_eq!(
        bytemuck::cast_slice::<_, u8>(&uniforms),
        bytemuck::cast_slice::<_, u8>(&[params(2.0), params(3.0)])
    );
}

#[test]
fn replay_keeps_debt_after_rejection_and_never_consumes_newer_frames() {
    let mut playback = Playback::default();
    let settings = GpuParticleEmitter2d::default();
    for frame in [4, 5, 8] {
        playback.enqueue((time(frame), 0), &settings, Some(Affine2::IDENTITY), 0);
    }
    let mut uniforms = Vec::new();
    assert!(playback.plan(Some(3), 0, &mut uniforms).is_none());
    assert!(playback.plan(Some(4), 0, &mut uniforms).is_some());
    assert_eq!(uniforms.len(), 1);
    uniforms.clear();
    let committed = playback.plan(Some(7), 0, &mut uniforms).unwrap();
    assert_eq!(uniforms.len(), 2);
    playback.commit(committed);
    uniforms.clear();
    assert!(playback.plan(Some(7), 0, &mut uniforms).is_none());
    assert!(playback.plan(Some(8), 0, &mut uniforms).is_some());
    assert_eq!(uniforms.len(), 1);
}

#[test]
fn a_long_gap_keeps_excess_steps_for_the_next_submission() {
    let mut playback = Playback::default();
    let settings = GpuParticleEmitter2d::default();
    for frame in 1..=45 {
        playback.enqueue((time(frame), 0), &settings, Some(Affine2::IDENTITY), 0);
    }
    let mut uniforms = Vec::new();
    let first = playback.plan(Some(45), 0, &mut uniforms).unwrap();
    assert_eq!(uniforms.len(), 32);
    playback.commit(first);
    uniforms.clear();
    let second = playback.plan(Some(45), 0, &mut uniforms).unwrap();
    assert_eq!(uniforms.len(), 13);
    playback.commit(second);
    uniforms.clear();
    assert!(playback.plan(Some(45), 0, &mut uniforms).is_none());
}

#[test]
fn drained_one_shot_uses_the_birth_lifetime_and_waits_for_new_emission() {
    let mut playback = Playback::default();
    let mut settings = GpuParticleEmitter2d {
        initial_burst: 2,
        one_shot: true,
        lifetime_min: 0.25,
        lifetime_max: 0.25,
        ..Default::default()
    };
    playback.enqueue((time(1), 0), &settings, Some(Affine2::IDENTITY), 0);
    settings.lifetime_min = 0.001;
    settings.lifetime_max = 0.001;
    for frame in 2..=4 {
        playback.enqueue((time(frame), 0), &settings, Some(Affine2::IDENTITY), 0);
    }
    let mut uniforms = Vec::new();
    let drained = playback.plan(Some(4), 0, &mut uniforms).unwrap();
    assert_eq!(uniforms.len(), 3);
    playback.commit(drained);
    uniforms.clear();
    settings.initial_burst = 40;
    playback.enqueue((time(5), 0), &settings, Some(Affine2::IDENTITY), 0);
    assert!(playback.plan(Some(5), 0, &mut uniforms).is_none());
    settings.one_shot = false;
    playback.enqueue((time(6), 0), &settings, Some(Affine2::IDENTITY), 0);
    assert!(playback.plan(Some(6), 0, &mut uniforms).is_some());
    assert_eq!(uniforms.len(), 1);
}

#[test]
fn moving_frames_keep_pending_steps_bounded_during_paused_rendering() {
    let mut playback = Playback::default();
    let settings = GpuParticleEmitter2d::default();
    for frame in 1..=10_000 {
        playback.enqueue(
            (time(frame), 0),
            &settings,
            Some(Affine2::from_translation(nara_core::Vec2::new(
                frame as f32,
                0.0,
            ))),
            0,
        );
    }

    assert_eq!(playback.pending.len(), MAX_PENDING_STEPS as usize);
    assert_eq!(
        playback.pending.iter().map(|run| run.steps).sum::<u64>(),
        MAX_PENDING_STEPS
    );
}

#[test]
fn bounded_backlog_preserves_the_initial_one_shot_burst() {
    let mut playback = Playback::default();
    let mut settings = GpuParticleEmitter2d {
        initial_burst: 8,
        one_shot: true,
        ..Default::default()
    };
    for frame in 1..=10_000 {
        playback.enqueue(
            (time(frame), 0),
            &settings,
            Some(Affine2::from_translation(nara_core::Vec2::new(
                frame as f32,
                0.0,
            ))),
            0,
        );
        settings.initial_burst = 0;
    }

    let first = playback.pending.front().unwrap();
    assert_eq!(first.first_frame, 1);
    assert_eq!(first.steps, 1);
    assert!(first.params.bursts());
    assert_eq!(
        playback.pending.iter().map(|run| run.steps).sum::<u64>(),
        MAX_PENDING_STEPS
    );

    let mut uniforms = Vec::new();
    let recorded = playback.plan(Some(10_000), 0, &mut uniforms).unwrap();
    assert!(uniforms.len() <= MAX_STEPS_PER_SUBMISSION);
    assert_eq!(uniforms.iter().filter(|params| params.bursts()).count(), 1);
    assert!(uniforms[0].bursts());
    playback.commit(recorded);
    assert!(playback.simulated.started);
}

#[test]
fn discarded_target_releases_a_paused_reset_for_the_next_target() {
    use std::sync::{Arc, Mutex};

    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket,
    };

    use super::super::SimulationFrame;
    use crate::gpu::sprite_tile::pick_key;

    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    for _ in 0..2 {
        let image = RenderImage2d::allocate_handle().unwrap();
        builder.add_image(RenderImagePacket::new(image, Extent2d::new(1, 1).unwrap()).unwrap());
    }
    let frame = builder.build().unwrap();
    let [first, sibling] = frame.packets() else {
        panic!("expected two targets");
    };

    let mut simulation = SimulationFrame::default();
    let settings = GpuParticleEmitter2d {
        initial_burst: 3,
        one_shot: true,
        ..Default::default()
    };
    let mut live = Playback::default();
    live.enqueue((time(1), 0), &settings, Some(Affine2::IDENTITY), 0);
    live.commit(live.plan(Some(1), 0, &mut simulation.uniforms).unwrap());
    simulation.uniforms.clear();
    live.enqueue((time(2), 0), &settings, Some(Affine2::IDENTITY), 7);
    live.restart();
    let playback = Arc::new(Mutex::new(live));
    let reset = playback
        .lock()
        .unwrap()
        .plan(None, 0, &mut simulation.uniforms)
        .unwrap();
    assert!(reset.reset);
    assert!(simulation.uniforms.is_empty());
    simulation.target = Some(pick_key(first));
    simulation.advanced.push((Arc::clone(&playback), reset));

    simulation.discard_target(sibling);
    assert_eq!(simulation.target, Some(pick_key(first)));
    simulation.discard_target(first);
    assert!(simulation.target.is_none());
    assert!(simulation.advanced.is_empty());

    let retry = playback
        .lock()
        .unwrap()
        .plan(None, 0, &mut simulation.uniforms)
        .unwrap();
    assert!(retry.reset);
    simulation.target = Some(pick_key(sibling));
    simulation.advanced.push((Arc::clone(&playback), retry));
    simulation.finish(true);
    let mut playback = playback.lock().unwrap();
    assert!(
        playback
            .plan(Some(2), 0, &mut simulation.uniforms)
            .is_none()
    );
    playback.enqueue((time(3), 0), &settings, Some(Affine2::IDENTITY), 0);
    let resumed = playback.plan(Some(3), 0, &mut simulation.uniforms).unwrap();
    assert!(!resumed.reset);
    let [params] = simulation.uniforms.as_slice() else {
        panic!("expected one step")
    };
    assert!(params.bursts());
    assert_eq!(params.immediate_burst(), 0);
}

#[test]
fn evicted_manual_burst_waits_for_an_eligible_pose() {
    for resume in [3, 66] {
        let mut playback = Playback::default();
        let settings = GpuParticleEmitter2d {
            initial_burst: 0,
            ..Default::default()
        };
        for frame in 1..=resume.max(65) {
            let valid = frame == 1 || frame >= resume;
            playback.enqueue(
                (time(frame), 0),
                &settings,
                valid.then_some(Affine2::IDENTITY),
                if frame == 1 { 7 } else { 0 },
            );
        }
        let mut uniforms = Vec::new();
        playback.plan(Some(66), 0, &mut uniforms).unwrap();
        assert_eq!(uniforms[0].immediate_burst(), 7);
        assert_eq!(
            uniforms
                .iter()
                .map(SimulationParams::immediate_burst)
                .sum::<u32>(),
            7
        );
    }
}

#[test]
fn rebases_retain_only_pending_origin_boundaries() {
    let mut playback = Playback::default();
    for origin in 0..4096 {
        if origin % 512 == 0 {
            playback.enqueue(
                (time(origin + 1), origin),
                &Default::default(),
                Some(Affine2::IDENTITY),
                0,
            );
        }
        playback.rebase(origin + 1, [1.0, -1.0]);
        assert!(playback.shifts.len() <= playback.pending.len() + 1);
    }
    for run in &playback.pending {
        let distance = (4096 - run.origin) as f64;
        assert_eq!(
            shift_between(&playback.shifts, run.origin, 4096),
            [distance, -distance]
        );
    }
}

#[test]
fn particle_limits_reject_missing_capabilities_before_gpu_creation() {
    use super::super::ParticleLimits;
    use wgpu::DownlevelFlags as F;
    let flags = F::VERTEX_STORAGE | F::INDIRECT_EXECUTION | F::COMPUTE_SHADERS;
    let mut limits = wgpu::Limits::default();
    let check = |compute, flags, limits: &wgpu::Limits| {
        ParticleLimits::admit(compute, flags, wgpu::Features::empty(), limits)
            .and_then(|caps| caps.capacity(512))
    };
    assert!(check(true, flags, &limits).is_ok());
    assert!(check(false, flags, &limits).is_err());
    for partial in [
        flags - F::VERTEX_STORAGE,
        flags - F::INDIRECT_EXECUTION,
        flags - F::COMPUTE_SHADERS,
    ] {
        assert!(check(true, partial, &limits).is_err());
    }
    limits.max_inter_stage_shader_variables = 7;
    assert!(matches!(
        check(true, flags, &limits),
        Err(nara_render_core::gpu::WgpuRenderError::Capacity(_))
    ));
    limits.max_inter_stage_shader_variables = 8;
    check(true, flags, &limits).unwrap();
    limits.max_storage_buffers_per_shader_stage = 3;
    assert!(check(true, flags, &limits).is_err());
    limits.max_storage_buffers_per_shader_stage = 4;
    limits.max_storage_buffer_binding_size = 512 * 32 - 1;
    assert!(check(true, flags, &limits).is_err());
    limits.max_storage_buffer_binding_size += 1;
    limits.max_compute_workgroups_per_dimension = 1;
    assert!(check(true, flags, &limits).is_err());
}

#[test]
#[cfg(panic = "unwind")]
fn poisoned_playback_retires_buffers_and_ignores_a_late_commit() {
    use super::super::{Job, Resident, SimulationFrame, WgpuRenderError};
    let mut resident = Resident {
        ready: Some(Job::Ready(Err(WgpuRenderError::GpuBoundaryBusy))),
        ..Default::default()
    };
    let old = resident.playback.clone();
    let mut frame = SimulationFrame::default();
    let recorded = {
        let mut live = old.lock().unwrap();
        live.restart();
        live.plan(None, 0, &mut frame.uniforms).unwrap()
    };
    frame.advanced.push((old.clone(), recorded));
    assert!(
        std::panic::catch_unwind(|| {
            let _guard = old.lock().unwrap();
            panic!("interrupted playback");
        })
        .is_err()
    );
    resident.recover_playback();
    assert!(resident.ready.is_none());
    assert!(!std::sync::Arc::ptr_eq(&old, &resident.playback));
    resident.playback.lock().unwrap().restart();
    frame.finish(true);
    assert!(frame.advanced.is_empty());
    assert!(
        resident
            .playback
            .lock()
            .unwrap()
            .plan(None, 0, &mut frame.uniforms)
            .unwrap()
            .reset
    );
}

#[cfg(all(not(target_family = "wasm"), panic = "unwind"))]
impl super::super::ParticleDevice {
    pub(in crate::gpu::sprite_tile) fn verify_burst_during_device_loss(
        &self,
        runtime: &mut nara_app::RuntimeInstance,
        entity: nara_ecs::Entity,
    ) {
        use super::super::{GpuParticlePlayback, ParticleExtraction};
        let gpu = self.prepared().unwrap().gpu.clone();
        gpu.device().destroy();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while !gpu.is_lost() && std::time::Instant::now() < until {
            let _ = gpu.device().poll(wgpu::PollType::Poll);
            std::thread::yield_now();
        }
        assert!(gpu.is_lost());
        let edited = runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world
                        .get_mut::<GpuParticlePlayback>(entity)
                        .unwrap()
                        .burst(3);
                })
            })
            .unwrap();
        assert!(edited.post_operation_fault.is_none());
        // Keep the lost owner registered across both extractions. The second step
        // must neither discard nor duplicate the first step's immediate births.
        for _ in 0..2 {
            runtime
                .drive(nara_app::FixedTime::DEFAULT_TIMESTEP)
                .unwrap();
        }
        let extraction = runtime
            .world()
            .get_non_send::<ParticleExtraction>()
            .unwrap();
        let mut steps = Vec::new();
        extraction.startup[&entity]
            .value
            .plan(Some(u64::MAX), 0, &mut steps)
            .unwrap();
        assert_eq!(
            steps
                .iter()
                .map(SimulationParams::immediate_burst)
                .sum::<u32>(),
            3
        );
    }

    pub(in crate::gpu::sprite_tile) fn verify_capture_retirement(
        &mut self,
        runtime: &mut nara_app::RuntimeInstance,
        gpu: &nara_render_core::gpu::GpuContext,
        entity: nara_ecs::Entity,
    ) {
        use super::super::SimulationFrame;
        use std::{
            panic::{AssertUnwindSafe, catch_unwind},
            sync::Arc,
        };
        enum Invalidation {
            Playback,
            Device,
            Removal,
        }
        let capture = |device: &Self, runtime: &mut nara_app::RuntimeInstance| {
            for _ in 0..64 {
                runtime
                    .drive(nara_app::FixedTime::DEFAULT_TIMESTEP)
                    .unwrap();
                let state = device.prepared().unwrap();
                assert!(
                    state.error.is_none() && state.skip.is_none(),
                    "{:?} {:?}",
                    state.error,
                    state.skip
                );
                if let Some(emitter) = state.emitters.iter().find(|e| e.entity == entity) {
                    return emitter.clone();
                }
                gpu.device().poll(wgpu::PollType::Poll).unwrap();
            }
            panic!("particle GPU preparation did not finish");
        };
        self.attach(runtime.world(), gpu);
        for invalidation in [
            Invalidation::Playback,
            Invalidation::Device,
            Invalidation::Removal,
        ] {
            let old = capture(self, runtime);
            let buffers = Arc::downgrade(&old.gpu);
            let timeline = Arc::downgrade(&old.playback);
            let mut frame = SimulationFrame::default();
            let recorded = {
                let mut playback = old.playback.lock().unwrap();
                playback.restart();
                playback
                    .plan(None, old.origin, &mut frame.uniforms)
                    .unwrap()
            };
            frame.advanced.push((old.playback.clone(), recorded));
            let mut encoder = gpu.device().create_command_encoder(&Default::default());
            old.gpu.record_reset(&mut encoder);
            match invalidation {
                Invalidation::Playback => assert!(
                    catch_unwind(AssertUnwindSafe(|| {
                        let _guard = old.playback.lock().unwrap();
                        panic!("interrupted playback");
                    }))
                    .is_err()
                ),
                Invalidation::Device => {
                    assert!(
                        catch_unwind(AssertUnwindSafe(|| {
                            let _guard = self.prepared().unwrap();
                            panic!("interrupted device");
                        }))
                        .is_err()
                    );
                    assert!(self.prepared().is_none());
                }
                Invalidation::Removal => {
                    let removed = runtime
                        .with_driver_scope(|scope| {
                            scope.with_world_mut(|world| {
                                world.entity_mut(entity).remove::<GpuParticleEmitter2d>();
                            })
                        })
                        .unwrap();
                    assert!(removed.post_operation_fault.is_none());
                    runtime.drive(Duration::ZERO).unwrap();
                    assert!(!self.prepared().unwrap().residents.contains_key(&entity));
                    let added = runtime
                        .with_driver_scope(|scope| {
                            scope.with_world_mut(|world| {
                                world.entity_mut(entity).insert(old.settings.clone());
                            })
                        })
                        .unwrap();
                    assert!(added.post_operation_fault.is_none());
                }
            }
            self.attach(runtime.world(), gpu);
            let fresh = capture(self, runtime);
            assert!(!Arc::ptr_eq(&fresh.gpu, &buffers.upgrade().unwrap()));
            assert!(!Arc::ptr_eq(&fresh.playback, &timeline.upgrade().unwrap()));
            fresh.playback.lock().unwrap().restart();
            drop(old);
            assert!(timeline.upgrade().is_some());
            let submission = gpu.queue().submit([encoder.finish()]);
            frame.finish(true);
            gpu.device()
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(Duration::from_secs(10)),
                })
                .unwrap();
            assert!(fresh.playback.lock().unwrap().pending_reset);
            assert!(buffers.upgrade().is_none());
            assert!(timeline.upgrade().is_none());
        }
    }
}
