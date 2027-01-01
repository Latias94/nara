use crate::{
    MasteringProfile, VoiceId,
    realtime::{
        AudioRenderControl, AudioRenderEffect, COMMAND_CAPACITY, CRITICAL_RESERVE,
        RETIREMENT_CAPACITY, RenderAdmissionError as Error, RenderCommand as Op, RenderEvent,
    },
};
use kira::{
    AudioManager, AudioManagerSettings, Frame,
    backend::{Backend, Renderer},
    track::MainTrackBuilder,
};
use std::{convert::Infallible, time::Duration};

struct Capture(Option<Renderer>);
impl Backend for Capture {
    type Settings = ();
    type Error = Infallible;
    fn setup(_: (), _: usize) -> Result<(Self, u32), Self::Error> {
        Ok((Self(None), 48000))
    }

    fn start(&mut self, renderer: Renderer) -> Result<(), Self::Error> {
        self.0 = Some(renderer);
        Ok(())
    }
}

fn setup(profile: MasteringProfile) -> (AudioManager<Capture>, AudioRenderControl) {
    let mut main = MainTrackBuilder::new();
    let control = AudioRenderEffect::install_with_profile(&mut main, profile).unwrap();
    let manager = AudioManager::new(AudioManagerSettings {
        main_track_builder: main,
        internal_buffer_size: 128,
        ..Default::default()
    })
    .unwrap();
    (manager, control)
}

fn render(manager: &mut AudioManager<Capture>, frames: usize) -> Vec<f32> {
    let renderer = manager.backend_mut().0.as_mut().unwrap();
    let mut out = vec![0.; frames * 2];
    renderer.on_start_processing();
    renderer.process(&mut out, 2);
    renderer.on_start_processing();
    out.into_iter().step_by(2).collect()
}

fn voice(generation: u32) -> VoiceId {
    VoiceId {
        slot: 0,
        generation,
    }
}

fn pcm(value: f32) -> Box<[Frame]> {
    vec![Frame::from_mono(value); 2048].into()
}

fn event(control: &AudioRenderControl, target: u64, command: Op) -> RenderEvent {
    RenderEvent {
        stamp: control.stamp(target),
        command,
    }
}

#[test]
fn ordered_seek_stop_and_gain_split_short_unaligned_blocks() {
    let (mut backend, mut control) = setup(MasteringProfile::Measurement);
    let id = voice(1);
    let samples = (0..128)
        .map(|i| Frame::from_mono(i as f32 / 128.))
        .collect();
    control
        .transaction([
            event(&control, 143, Op::Stop(id)),
            event(&control, 131, Op::Seek(id, 64)),
            event(&control, 127, Op::Param(id, 0.5)),
            event(&control, 127, Op::Start(id, samples)),
        ])
        .unwrap();
    let mut out = render(&mut backend, 121);
    out.extend(render(&mut backend, 29));
    assert_eq!(out[..128], [0.; 128]);
    assert_eq!(out[128], 1. / 256.);
    assert_eq!(out[130], 3. / 256.);
    assert_eq!(out[131], 0.25);
    assert_eq!(out[142], 75. / 256.);
    assert_eq!(out[143..], [0.; 7]);
    assert_eq!(control.reclaim(), 1);
    assert_eq!(control.remaining_credits(), 512);
}

#[test]
fn reserve_deadlines_and_emergency_flags_survive_full_fifo() {
    let (mut backend, mut control) = setup(MasteringProfile::Measurement);
    control.replace_pcm(0, pcm(0.5)).unwrap();
    assert_eq!(render(&mut backend, 1), [0.5]);
    let param = |c: &AudioRenderControl| event(c, 5000, Op::Param(voice(1), 0.5));
    let batch = (0..384).map(|_| param(&control)).collect::<Vec<_>>();
    control.transaction(batch).unwrap();
    assert_eq!(
        control.submit(event(&control, 384, Op::Start(voice(2), pcm(1.)))),
        Err(Error::Deadline)
    );
    for _ in 384..480 {
        control.submit(param(&control)).unwrap();
    }
    assert_eq!(control.remaining_credits(), CRITICAL_RESERVE);
    assert_eq!(control.submit(param(&control)), Err(Error::CommandFull));
    for _ in 0..32 {
        control
            .submit(event(&control, 5000, Op::Stop(voice(1))))
            .unwrap();
    }
    assert_eq!(control.snapshot().command_backlog, COMMAND_CAPACITY);
    assert_eq!(
        control.submit(event(&control, 5000, Op::Stop(voice(1)))),
        Err(Error::CommandFull)
    );
    control.emergency_silence(true);
    assert_eq!(render(&mut backend, 1), [0.]);
    assert_eq!(control.snapshot().command_backlog, 384);
    control.emergency_stop(voice(1)).unwrap();
    control.emergency_silence(false);
    assert_eq!(render(&mut backend, 384), [0.; 384]);
    assert_eq!(control.reclaim(), 1);
    assert_eq!(control.remaining_credits(), 0);
    render(&mut backend, 5000);
    assert_eq!(control.remaining_credits(), 512);
}

#[test]
fn atomic_transaction_reserves_sliding_boundaries_including_short_tails() {
    let (mut backend, mut c) = setup(MasteringProfile::Measurement);
    let batch = (119..150)
        .map(|f| event(&c, f, Op::Param(voice(1), 1.)))
        .collect::<Vec<_>>();
    c.transaction(batch).unwrap();
    assert_eq!(
        c.transaction([
            event(&c, 151, Op::Start(voice(1), pcm(0.5))),
            event(&c, 152, Op::Start(voice(2), pcm(1.)))
        ]),
        Err(Error::BoundaryFull)
    );
    assert_eq!(c.remaining_credits(), 481);
    assert_eq!(c.outstanding_resources(), 0);
    c.transaction([
        event(&c, 151, Op::Start(voice(1), pcm(0.5))),
        event(&c, 151, Op::Start(voice(2), pcm(1.))),
    ])
    .unwrap();
    render(&mut backend, 118);
    assert_eq!(render(&mut backend, 34)[33], 1.);
}

#[test]
fn cancellation_in_next_batch_suppresses_first_sample() {
    for stop in [Op::Stop, Op::Cancel] {
        for target in [2, 3, 4] {
            let (mut backend, mut c) = setup(MasteringProfile::Measurement);
            let batch = (0..127)
                .map(|_| event(&c, 1000, Op::Param(voice(1), 1.)))
                .chain([event(&c, 3, Op::Start(voice(1), pcm(0.75)))])
                .collect::<Vec<_>>();
            c.transaction(batch).unwrap();
            c.submit(event(&c, target, stop(voice(1)))).unwrap();
            let block = render(&mut backend, 8);
            assert_eq!(block[3], if target > 3 { 0.75 } else { 0. });
            assert_eq!(c.snapshot().command_backlog, 1);
            assert_eq!(render(&mut backend, 128), [0.; 128]);
            assert_eq!(c.reclaim(), 1);
        }
    }
}

#[test]
fn stale_generation_epoch_and_plan_cannot_replace_or_stop_a_live_voice() {
    let (mut backend, mut c) = setup(MasteringProfile::Measurement);
    let mut epoch = event(&c, 2, Op::Start(voice(3), pcm(0.1)));
    epoch.stamp.epoch += 1;
    let mut plan = event(&c, 3, Op::Start(voice(4), pcm(0.2)));
    plan.stamp.plan_revision += 1;
    c.transaction([
        event(&c, 0, Op::Start(voice(2), pcm(0.5))),
        event(&c, 1, Op::Start(voice(1), pcm(1.))),
        epoch,
        plan,
        event(&c, 4, Op::Stop(voice(1))),
        event(&c, 5, Op::Param(voice(1), 0.)),
    ])
    .unwrap();
    assert_eq!(render(&mut backend, 8), [0.5; 8]);
    assert_eq!(c.stale_commands(), 5);
    c.submit(event(&c, 8, Op::Invalidate(2))).unwrap();
    assert_eq!(render(&mut backend, 2), [0.; 2]);
    assert_eq!(c.stamp(10).epoch, 2);
    assert_eq!(c.reclaim(), 4);
}

#[test]
fn retirement_credit_is_held_until_control_reclaims_every_tree() {
    let (mut backend, mut c) = setup(MasteringProfile::Measurement);
    for _ in 0..RETIREMENT_CAPACITY {
        c.replace_pcm(0, vec![Frame::ZERO].into()).unwrap();
    }
    render(&mut backend, 256);
    assert_eq!(c.snapshot().retirement_backlog, 256);
    assert_eq!(c.replace_pcm(0, pcm(1.)), Err(Error::RetirementFull));
    assert!(!c.fatal());
    assert_eq!(c.reclaim(), 256);
    assert_eq!(c.outstanding_resources(), 0);
    c.replace_pcm(0, pcm(1.)).unwrap();
    assert!(!c.try_finish_shutdown());
    drop(backend);
    assert!(c.try_finish_shutdown());
    assert_eq!(c.outstanding_resources(), 0);
    assert_eq!(c.replace_pcm(0, pcm(1.)), Err(Error::Closed));
}

#[test]
fn rate_switch_cancels_old_format_events_and_preserves_rational_position() {
    let (mut backend, mut c) = setup(MasteringProfile::ProductionSafe);
    c.submit(event(&c, 1500, Op::Start(voice(1), pcm(0.4))))
        .unwrap();
    render(&mut backend, 481);
    assert_eq!(c.meter().limiter_delay_frames, 240);
    c.submit(event(&c, 1800, Op::Start(voice(2), pcm(0.6))))
        .unwrap();
    for (rate, count, delay, revision) in [(96000, 958, 480, 1), (44100, 441, 221, 2)] {
        backend
            .backend_mut()
            .0
            .as_mut()
            .unwrap()
            .on_change_sample_rate(rate);
        assert_eq!(c.stamp(0).format_revision, revision);
        assert_eq!(c.sample_rate(), rate);
        assert_eq!(render(&mut backend, count), vec![0.; count]);
        assert_eq!(c.meter().limiter_delay_frames, delay);
    }
    assert_eq!(c.position(), Duration::from_millis(30));
    assert_eq!(c.stale_commands(), 2);
    assert_eq!(c.reclaim(), 2);
}

#[test]
fn production_master_limits_128_correlated_sources_before_device_conversion() {
    let (mut backend, mut c) = setup(MasteringProfile::ProductionSafe);
    for i in 0..128 {
        c.replace_pcm(i, pcm(0.5)).unwrap();
    }
    let out = render(&mut backend, 1024);
    let meter = c.meter();
    assert_eq!(meter.pre_limiter_peak, 64.);
    assert!(meter.post_limiter_peak <= 0.89125094 + 1e-6);
    assert!(meter.post_limiter_peak > 0.88);
    assert!(meter.gain_reduction_db > 0.);
    assert_eq!((meter.nonfinite_samples, meter.hard_clip_samples), (0, 0));
    assert_eq!(out[..240], [0.; 240]);
    assert!(out[240..].iter().all(|v| *v <= 0.89125094 + 1e-6));
}

#[test]
fn measurement_counts_kira_clamp_and_custom_profiles_are_validated() {
    let (mut backend, mut c) = setup(MasteringProfile::Measurement);
    c.replace_pcm(0, pcm(2.)).unwrap();
    assert_eq!(render(&mut backend, 7), [1.; 7]);
    assert_eq!(c.meter().post_limiter_peak, 2.);
    assert_eq!(c.meter().hard_clip_samples, 14);
    assert_eq!(c.meter().limiter_delay_frames, 0);
    let mut main = MainTrackBuilder::new();
    assert!(
        AudioRenderEffect::install_with_profile(
            &mut main,
            MasteringProfile::Custom(crate::LookaheadLimiterSettings {
                attack_ms: f32::NAN,
                ..Default::default()
            })
        )
        .is_err()
    );
}

#[test]
fn invalidated_far_future_events_release_all_credits_without_waiting_for_their_target() {
    let invalidate = Op::Invalidate(2);
    let (mut backend, mut control) = setup(MasteringProfile::Measurement);
    let mut batch = vec![event(&control, 17, invalidate)];
    for slot in 0..256 {
        batch.push(event(
            &control,
            1_000_000,
            Op::Start(
                VoiceId {
                    slot,
                    generation: 1,
                },
                vec![Frame::ZERO].into(),
            ),
        ));
    }
    control.transaction(batch).unwrap();
    assert_eq!(render(&mut backend, 384), [0.; 384]);
    assert_eq!(control.stale_commands(), 256);
    assert_eq!(control.reclaim(), 256);
    assert_eq!(control.remaining_credits(), 512);
    assert!(!control.fatal());
}

#[test]
fn maintenance_adopts_the_new_epoch_and_rejects_old_rate_pcm() {
    let (mut backend, mut control) = setup(MasteringProfile::Measurement);
    control.publish_plan();
    control
        .epoch_counter()
        .fetch_add(1, std::sync::atomic::Ordering::Release);
    control.replace_pcm(0, pcm(0.5)).unwrap();
    let renderer = backend.backend_mut().0.as_mut().unwrap();
    renderer.on_change_sample_rate(44_100);
    control.replace_pcm(1, pcm(0.25)).unwrap();
    control.request_maintenance();
    renderer.on_start_processing();
    assert_eq!(control.stale_commands(), 1);
    assert_eq!(control.reclaim(), 1);
    assert_eq!(render(&mut backend, 4), [0.25; 4]);
}
