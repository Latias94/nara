use nara_app::{App, CoreStage, FixedSimSet, FixedTime};
use nara_asset::{Assets, Handle, allocate_anonymous_handle};
use nara_audio::*;
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource};
use nara_input::*;
use nara_net::{
    input::{NaraInputPredictor, QuantizedInputFrame as Frame},
    reelback_core::{
        AdvanceOutcome, BeforeFrame, CompletedTick, DesyncPolicy, EntityKey, NoopTelemetrySink,
        ReconcileOutcome, RollbackConfig, RollbackSession, SessionMode,
    },
    rollback::{NaraEffect, NaraSimulation, NaraSnapshot, RollbackWorldRunner, StagedEffects},
};
use std::time::Duration;

type Session = RollbackSession<NaraSnapshot, Frame, NaraEffect>;
type Simulation = NaraSimulation<Frame>;

// Ephemeral output scratch, deliberately excluded from simulation checkpoints.
#[derive(Default, Resource)]
struct Batch(Vec<(u64, Option<CueId>)>);

fn simulate(
    _simulation: Res<nara_app::FixedSimulation>,
    time: Res<FixedTime>,
    input: Res<FixedActionState>,
    mut batch: ResMut<Batch>,
    mut journal: ResMut<StagedEffects>,
) {
    let tick = time.tick();
    let remote = input.for_seat(InputSeatId::new(1));
    let cue = match tick {
        101..=105 if tick != 103 || !remote.pressed("dodge") => Some(CueId(tick - 100)),
        _ => None,
    };
    batch.0.push((tick, cue));
    let source = EntityKey::try_from_raw(7, 1).unwrap();
    if tick == 105 || tick == 103 && cue.is_some() {
        journal.emit(source, "rumble", vec![7]).unwrap();
    }
    if tick == 104 && remote.pressed("fail") {
        // Force a real failed replay after the cancellation has already been staged.
        assert!(journal.emit(source, "", vec![]).is_err());
    }
}

fn session() -> (Simulation, Session) {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    app.init_resource::<Batch>().unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        simulate.in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    let mut sim = Simulation::new(RollbackWorldRunner::new(app).unwrap()).unwrap();
    let config = RollbackConfig {
        mode: SessionMode::DeterministicRollback,
        player_count: 2,
        local_player: 0,
        max_prediction: 8,
        initial_input_delay: 0,
        max_input_delay: 0,
        snapshot_capacity: 16,
        input_capacity: 16,
        settled_log_capacity: 16,
        digest_interval: 1,
        match_seed: 1,
        desync_policy: DesyncPolicy::Halt,
    };
    let mut session = Session::new(config, Frame::default()).unwrap();
    session.initialize_from_host(&mut sim).unwrap();
    (sim, session)
}

fn key(tick: u64) -> AudioCueKey {
    AudioCueKey {
        sim_tick: tick,
        source: AudioSourceId(7),
        cue: CueId(tick - 100),
    }
}

struct Presentation {
    mixer: AudioMixer,
    ledger: AudioRollbackReconciler,
    handles: [Handle<AudioClip>; 5],
}
impl Presentation {
    fn new(sim: &mut Simulation, clips: &mut Assets<AudioClip>) -> Self {
        sim.runner_mut()
            .app_mut()
            .world_mut()
            .unwrap()
            .resource_mut::<HapticsMixer>()
            .route_device(4, 1, InputSeatId::PRIMARY, HapticCapability::Available);
        // C and E are isolated on the right channel. A/B/D are phase-sensitive on the left.
        let handles = std::array::from_fn(|i| {
            let handle = allocate_anonymous_handle().unwrap();
            let frames: Vec<_> = (0..8192)
                .map(|n| match i {
                    2 | 4 => [0., 0.15],
                    _ => [((n % 23) + 1) as f32 / 500., 0.],
                })
                .collect();
            clips.insert(handle, AudioClip::from_stereo_f32(48000, &frames).unwrap());
            handle
        });
        Self {
            mixer: AudioMixer::mock().unwrap(),
            ledger: Default::default(),
            handles,
        }
    }

    // Only the host crosses the presentation boundary, once the entire operation returns.
    fn publish(
        &mut self,
        sim: &mut Simulation,
        successful_interval: Option<(u64, u64)>,
        clips: &Assets<AudioClip>,
    ) {
        let rows = std::mem::take(
            &mut sim
                .runner_mut()
                .app_mut()
                .world_mut()
                .unwrap()
                .resource_mut::<Batch>()
                .0,
        );
        let Some((first, last)) = successful_interval.filter(|_| !sim.is_tainted()) else {
            self.ledger.discard_replay_batch();
            return;
        };
        assert!(
            !sim.runner()
                .app()
                .world()
                .contains_resource::<nara_app::FixedSimulation>()
        );
        assert!(rows.iter().map(|r| r.0).eq(first..=last));
        self.ledger
            .begin_replay_batch(first, last, sim.restore_generation())
            .unwrap();
        for (tick, cue) in rows {
            let intent = cue.map(|cue| AudioCueIntent {
                volume: 1.0,
                pitch: 1.0,
                key: AudioCueKey {
                    sim_tick: tick,
                    source: AudioSourceId(7),
                    cue,
                },
                clip: self.handles[cue.0 as usize - 1],
                bus: AudioBusId::SFX,
                priority: 1,
                policy: if cue == CueId(5) {
                    AudioConfirmationPolicy::ConfirmedOnly
                } else {
                    AudioConfirmationPolicy::Speculative {
                        grace_frames: 40,
                        fade_frames: 80,
                    }
                },
                payload_fingerprint: 1,
            });
            self.ledger
                .record_tick_cues(tick, intent.as_slice())
                .unwrap();
        }
        self.ledger
            .finish_replay_batch(&mut self.mixer, clips)
            .unwrap();
        assert!(
            sim.runner_mut()
                .app_mut()
                .world_mut()
                .unwrap()
                .resource_mut::<HapticsMixer>()
                .finish_frame()
                .is_empty()
        );
    }

    fn settle(
        &mut self,
        sim: &mut Simulation,
        session: &mut Session,
        clips: &Assets<AudioClip>,
    ) -> Result<(), AudioRollbackError> {
        let committed = session.frontier().committed.unwrap();
        // Preserve the journal on an audio failure so the same watermark can be retried.
        self.ledger
            .settle_confirmed(committed.get() + 1, &mut self.mixer, clips)?;
        let mut haptics = sim
            .runner_mut()
            .app_mut()
            .world_mut()
            .unwrap()
            .resource_mut::<HapticsMixer>();
        haptics.end_replay_fence();
        for (_, effect) in session.effects_mut().drain_confirmed(committed) {
            assert_eq!(effect.source, "rumble");
            assert_eq!(effect.settled_nara_tick, 105);
            let id = ConfirmedHapticId {
                session: 1,
                tick: effect.settled_nara_tick,
                source: HapticSourceId(effect.payload[0].into()),
                ordinal: effect.ordinal,
                seat: InputSeatId::PRIMARY,
            };
            assert!(haptics.submit_confirmed_haptic(
                id,
                HapticRequest {
                    target: HapticTarget::Seat(id.seat),
                    source: id.source,
                    priority: 1,
                    strong: 1.,
                    weak: 0.,
                    duration: Duration::from_millis(50),
                }
            ));
        }
        Ok(())
    }
}

fn render(mixer: &mut AudioMixer) -> Vec<f32> {
    let mut pcm = vec![0.; 1024];
    assert!(mixer.render_mock_pcm(&mut pcm));
    pcm
}

fn run(fail: bool) {
    let (mut sim, mut session) = session();
    let mut clips = Assets::default();
    let mut host = Presentation::new(&mut sim, &mut clips);
    let mut control = AudioMixer::mock().unwrap();
    for tick in 1..=105 {
        let (frame, _) = session.submit_local_input(Frame::default()).unwrap();
        if tick <= 100 {
            session
                .try_receive_remote_input(1, frame, Frame::default())
                .unwrap();
        }
        let result = session.execute_advance_effectful(
            &mut sim,
            &NaraInputPredictor,
            &mut NoopTelemetrySink,
        );
        let interval = match &result {
            Ok(AdvanceOutcome::Advanced {
                stepped_frame,
                replayed_steps,
                ..
            }) => {
                let last = stepped_frame.get() + 1;
                Some((last - u64::from(*replayed_steps), last))
            }
            _ => None,
        };
        host.publish(&mut sim, interval, &clips);
        assert_eq!(interval, Some((tick, tick)), "{result:?}");
        if matches!(tick, 101 | 102 | 104) {
            control
                .play_one_shot(
                    clips.get(host.handles[tick as usize - 101]).unwrap(),
                    &AudioBusId::SFX,
                )
                .unwrap();
        }
        if tick >= 101 {
            render(&mut host.mixer);
            render(&mut control);
        }
    }
    assert_eq!(session.frontier().committed, Some(CompletedTick(99)));
    assert_eq!(session.effects_mut().pending_len(), 2);
    assert_eq!(host.ledger.physical_starts(key(105)), 0);
    let before = host.ledger.snapshot();
    for frame in 100..105 {
        let action = if fail && frame == 103 {
            "fail"
        } else {
            "dodge"
        };
        let actions = RecordedActions::from_parts(
            [(
                InputSeatId::new(1),
                ActionId::new(action).unwrap(),
                ActionContext::gameplay(),
                ActionValue::pressed(),
            )],
            [],
            [],
        )
        .unwrap();
        session
            .try_receive_remote_input(
                1,
                BeforeFrame(frame),
                Frame::from_recorded_actions(&actions, false, vec![]).unwrap(),
            )
            .unwrap();
    }
    let result =
        session.execute_reconcile_effectful(&mut sim, &NaraInputPredictor, &mut NoopTelemetrySink);
    let replay = match &result {
        Ok(ReconcileOutcome::Replayed {
            restore_frame,
            replayed_steps,
            ..
        }) => Some((
            restore_frame.get() + 1,
            restore_frame.get() + u64::from(*replayed_steps),
        )),
        _ => None,
    };
    if fail {
        let partial = &sim.runner().app().world().resource::<Batch>().0;
        assert!(partial.iter().map(|r| r.0).eq(101..=104));
        assert_eq!(partial[2], (103, None));
    }
    host.publish(&mut sim, replay, &clips);
    assert!(
        sim.runner_mut()
            .app_mut()
            .world_mut()
            .unwrap()
            .resource_mut::<HapticsMixer>()
            .finish_frame()
            .is_empty()
    );
    if fail {
        assert!(result.is_err());
        assert_eq!(host.ledger.snapshot(), before);
        assert_eq!(session.effects_mut().pending_len(), 2);
        assert!(sim.runner().app().world().resource::<Batch>().0.is_empty());
        session.close(&mut sim);
        return;
    }
    assert_eq!(replay, Some((101, 105)));
    assert_eq!(sim.restore_generation(), 1);
    assert!(matches!(
        host.ledger.begin_replay_batch(101, 105, 0),
        Err(AudioRollbackError::InvalidBatch)
    ));
    assert_eq!(session.frontier().committed, Some(CompletedTick(104)));
    assert_eq!(session.effects_mut().pending_len(), 1);
    for tick in 101..=104 {
        assert_eq!(host.ledger.physical_starts(key(tick)), 1);
    }
    let stats = host.ledger.snapshot();
    assert_eq!(
        (stats.cancelled, stats.grace_fades, stats.duplicate_starts),
        (1, 1, 0)
    );
    let pcm = render(&mut host.mixer);
    let reference = render(&mut control);
    assert!(reference.iter().any(|&v| v > 0.));
    assert!(pcm.iter().step_by(2).eq(reference.iter().step_by(2)));
    let right: Vec<_> = pcm.into_iter().skip(1).step_by(2).collect();
    assert!(right[0] > 0. && right[..40].iter().all(|v| *v == right[0]));
    assert!(right[0] > right[80] && right[80] > 0.);
    assert!(right[120..].iter().all(|s| s.abs() < 1e-6));
    assert!(matches!(
        host.settle(&mut sim, &mut session, &Assets::default()),
        Err(AudioRollbackError::NotResident)
    ));
    assert_eq!(host.ledger.physical_starts(key(105)), 0);
    assert!(
        sim.runner_mut()
            .app_mut()
            .world_mut()
            .unwrap()
            .resource_mut::<HapticsMixer>()
            .finish_frame()
            .is_empty()
    );
    host.settle(&mut sim, &mut session, &clips).unwrap();
    assert!(matches!(
        sim.runner_mut()
            .app_mut()
            .world_mut()
            .unwrap()
            .resource_mut::<HapticsMixer>()
            .finish_frame(),
        [GamepadRumble::Pulse {
            gamepad: Some(4),
            ..
        }]
    ));
    assert!(
        render(&mut host.mixer)
            .iter()
            .skip(1)
            .step_by(2)
            .any(|&s| s > 0.)
    );
    host.settle(&mut sim, &mut session, &clips).unwrap();
    assert!(
        sim.runner_mut()
            .app_mut()
            .world_mut()
            .unwrap()
            .resource_mut::<HapticsMixer>()
            .finish_frame()
            .is_empty()
    );
    assert_eq!(host.ledger.physical_starts(key(105)), 1);
    assert_eq!(host.ledger.snapshot().confirmed_tick, Some(105));
    session.close(&mut sim);
}

#[test]
fn five_tick_correction_preserves_phase_and_settles_once() {
    run(false);
}
#[test]
fn failed_replay_discards_the_partial_interval() {
    run(true);
}
