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
    use std::{cell::RefCell, rc::Rc};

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
    let playback = Rc::new(RefCell::new(live));
    let reset = playback
        .borrow()
        .plan(None, 0, &mut simulation.uniforms)
        .unwrap();
    assert!(reset.reset);
    assert!(simulation.uniforms.is_empty());
    simulation.target = Some(pick_key(first));
    simulation.advanced.push((Rc::clone(&playback), reset));

    simulation.discard_target(sibling);
    assert_eq!(simulation.target, Some(pick_key(first)));
    simulation.discard_target(first);
    assert!(simulation.target.is_none());
    assert!(simulation.advanced.is_empty());

    let retry = playback
        .borrow()
        .plan(None, 0, &mut simulation.uniforms)
        .unwrap();
    assert!(retry.reset);
    simulation.target = Some(pick_key(sibling));
    simulation.advanced.push((Rc::clone(&playback), retry));
    simulation.finish(true);
    let mut playback = playback.borrow_mut();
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
