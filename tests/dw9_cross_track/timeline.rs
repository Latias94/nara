//! Real Reelback backend, with simulation and presentation on opposite sides of commit.
use nara_animation::{KeyframeValue, timeline::*};
use nara_app::{App, CoreStage, FixedSimSet, FixedTime};
use nara_asset::{Assets, Handle, allocate_anonymous_handle};
use nara_audio::*;
use nara_ecs::{Disabled, Entity, IntoScheduleConfigs, Query, Res, ResMut};
use nara_input::*;
use nara_net::{
    input::QuantizedInputFrame as Frame,
    reelback_core::{BeforeFrame, EntityKey, RollbackBackend},
    rollback::{
        NaraSimulation, RollbackAdmissionPolicy, RollbackIdentity, RollbackWorldRunner,
        StagedEffects,
    },
};
use nara_scene::spatial::Transform;
use std::num::NonZeroU32;

type Sim = NaraSimulation<Frame>;
const CLIP: &str = "4c561f2c-c183-4fb3-9bb3-adc00d426e8a";
fn at(tick: u32) -> f32 {
    tick as f32 / 60.0
}
fn audio(tick: u32) -> AudioCueMarker {
    AudioCueMarker {
        time_secs: at(tick),
        clip: CLIP.parse().unwrap(),
        bus: "sfx".into(),
        volume: 0.4,
        pitch: 1.5,
        target: TimelineTarget::SelfEntity,
    }
}
fn sequence() -> TimelineAsset {
    let actor = TimelineTarget::Named("actor".into());
    let asset = TimelineAsset::new(
        at(7),
        vec![
            TimelineTrack::Activation {
                target: actor.clone(),
                intervals: vec![ActivationInterval {
                    start_secs: at(1),
                    end_secs: at(7),
                }],
                restore_on_stop: true,
            },
            TimelineTrack::Property {
                target: actor.clone(),
                component_type: "nara.Transform".into(),
                field_path: "translation.x".into(),
                keyframes: [(0, 0.), (3, 12.), (6, 24.)]
                    .map(|(tick, value)| TimelineKeyframe {
                        time_secs: at(tick),
                        value: KeyframeValue::F32(value),
                        interpolation: TimelineInterpolation::Step,
                    })
                    .into(),
            },
            TimelineTrack::CameraCut {
                markers: vec![CameraCutMarker {
                    time_secs: at(3),
                    camera: actor,
                    blend_secs: 0.125,
                }],
            },
            TimelineTrack::Signal {
                name: "beats".into(),
                markers: [(3, "cut"), (5, "one"), (6, "two"), (6, "three")]
                    .map(|(t, name)| SignalMarker {
                        time_secs: at(t),
                        name: name.into(),
                        payload: None,
                    })
                    .into(),
            },
            TimelineTrack::AudioCue {
                markers: vec![audio(1), audio(4), audio(7)],
            },
        ],
    )
    .unwrap();
    TimelineAsset::from_cooked(&asset.encode_cooked().unwrap()).unwrap()
}
fn controls(
    time: Res<FixedTime>,
    input: Res<FixedActionState>,
    mut players: Query<&mut TimelinePlayer>,
    mut effects: ResMut<StagedEffects>,
) {
    let actions = input.for_seat(InputSeatId::PRIMARY);
    match time.tick() {
        101 => {
            for mut p in &mut players {
                p.resume();
            }
        }
        103 if actions.pressed("dodge") => {
            // Skip the impact without suppressing any later authored markers.
            for mut p in &mut players {
                // Three steps at 3/2 speed, rounded to the nearest nanosecond.
                let impact = (time.delta().as_nanos() * 9).div_ceil(2);
                p.seek_to(impact as f64 * 1e-9, TimelineSeek::Silent);
            }
        }
        104 if actions.pressed("fail") => {
            assert!(
                effects
                    .emit(EntityKey::try_from_raw(7, 3).unwrap(), "", vec![])
                    .is_err()
            );
        }
        _ => {}
    }
}
fn simulation(asset: TimelineAsset, reverse: bool) -> (Sim, Entity, Entity) {
    let handle = allocate_anonymous_handle().unwrap();
    let mut app = App::new();
    app.add_plugins((InputPlugin, StrictTimelinePlugin::new([(handle, asset)])))
        .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        controls.in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    assert!(!app.world().contains_resource::<nara_asset::AssetServer>());
    assert_eq!(app.rollback_message_types().count(), 0);
    let w = app.world_mut().unwrap();
    let mut spawn = |id| {
        let key = RollbackIdentity(EntityKey::try_from_raw(id, 3).unwrap());
        w.spawn((key, key.spatial_identity())).id()
    };
    let (owner, actor) = if reverse {
        let actor = spawn(8);
        (spawn(7), actor)
    } else {
        (spawn(7), spawn(8))
    };
    w.entity_mut(actor).insert((Disabled, Transform::IDENTITY));
    let mut player = TimelinePlayer::new_fixed(handle, 3);
    player.set_fixed_rate(3, NonZeroU32::new(2).unwrap());
    player.pause();
    w.entity_mut(owner).insert((
        player,
        TimelineBindings {
            named: [("actor".into(), actor)].into(),
            ..Default::default()
        },
    ));
    let runner =
        RollbackWorldRunner::new_with_policy(app, RollbackAdmissionPolicy::Strict).unwrap();
    assert!(runner.coverage_audit().is_same_world_ready());
    let mut sim = Sim::new(runner).unwrap();
    for frame in 0..100 {
        sim.step_standalone(BeforeFrame(frame), &[Frame::default()])
            .unwrap();
    }
    (sim, owner, actor)
}
fn pressed(action: &str) -> Frame {
    let actions = RecordedActions::from_parts(
        [(
            InputSeatId::PRIMARY,
            ActionId::new(action).unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        [],
        [],
    )
    .unwrap();
    Frame::from_recorded_actions(&actions, false, vec![]).unwrap()
}

#[derive(Debug, PartialEq)]
struct Tick {
    digest: [u8; 32],
    cursor: FixedTimelineCursor,
    x: u32,
    disabled: bool,
    events: Vec<(TimelineOccurrence, String)>,
    cues: Vec<AudioCueIntent>,
}
fn intent(
    tick: u64,
    id: TimelineOccurrence,
    marker: &AudioCueMarker,
    clip: Handle<AudioClip>,
) -> AudioCueIntent {
    // This host's network UUID reserves its low 32 bits for the source incarnation.
    let source = id.source.as_uuid().as_u128() | u128::from(id.incarnation);
    let track = u16::try_from(id.track_index).unwrap();
    let marker_index = u16::try_from(id.marker_index).unwrap();
    let ordinal = u32::try_from(id.repeat_crossing_ordinal).unwrap();
    let cue = (u64::from(track) << 48) | (u64::from(marker_index) << 32) | u64::from(ordinal);
    assert_eq!(marker.clip, CLIP.parse().unwrap());
    assert_eq!(marker.bus, "sfx");
    let key = AudioCueKey {
        sim_tick: tick,
        source: AudioSourceId(source),
        cue: CueId(cue),
    };
    let policy = if tick == 105 {
        AudioConfirmationPolicy::ConfirmedOnly
    } else {
        AudioConfirmationPolicy::Speculative {
            grace_frames: 0,
            fade_frames: 128,
        }
    };
    AudioCueIntent {
        volume: marker.volume,
        pitch: marker.pitch,
        ..AudioCueIntent::new(key, clip, policy)
    }
}
fn branch(
    sim: &mut Sim,
    owner: Entity,
    actor: Entity,
    clip: Handle<AudioClip>,
    corrected: bool,
    fail: bool,
) -> Result<Vec<Tick>, nara_net::NetError> {
    let mut rows = Vec::new();
    for tick in 101..=105 {
        let input = match tick {
            103 if corrected => pressed("dodge"),
            104 if fail => pressed("fail"),
            _ => Frame::default(),
        };
        sim.step_standalone(BeforeFrame(tick - 1), &[input])?;
        let w = sim.runner().app().world();
        let player = w.get::<TimelinePlayer>(owner).unwrap();
        assert!(player.error().is_none(), "{:?}", player.error());
        let outputs = w.resource::<TimelineOutputs>();
        assert_eq!(outputs.tick(), tick);
        let mut cues = Vec::new();
        let events = outputs
            .events()
            .iter()
            .map(|&(id, ref e)| {
                assert_eq!(id.incarnation, 3);
                assert_eq!(
                    id.source,
                    w.get::<nara_scene::EntityIdentity>(owner).unwrap().0
                );
                let name = match e {
                    TimelineOutput::Signal(e) => &e.marker.name,
                    TimelineOutput::CameraCut(e) => {
                        assert_eq!(e.camera, Some(actor));
                        "camera"
                    }
                    TimelineOutput::Activation(e) => {
                        assert_eq!(e.target, actor);
                        if e.active { "enable" } else { "disable" }
                    }
                    TimelineOutput::Finished(_) => "finished",
                    TimelineOutput::AudioCue(e) => {
                        assert_eq!(e.target, Some(owner));
                        cues.push(intent(tick, id, &e.marker, clip));
                        ["A", "C", "D"][id.marker_index as usize]
                    }
                };
                (id, name.to_owned())
            })
            .collect::<Vec<_>>();
        let expected: &[&str] = match tick {
            101 => &["enable", "A"],
            102 => &["camera", "cut"],
            103 if corrected => &[],
            103 => &["C"],
            104 => &["one", "two", "three"],
            105 => &["disable", "D", "finished"],
            _ => unreachable!(),
        };
        assert!(
            events
                .iter()
                .map(|e| e.1.as_str())
                .eq(expected.iter().copied()),
            "{tick}: {events:?}"
        );
        let x = w.get::<Transform>(actor).unwrap().translation.x.to_bits();
        assert_eq!(x, [0f32, 12., 12., 24., 24.][tick as usize - 101].to_bits());
        let disabled = w.get::<Disabled>(actor).is_some();
        assert_eq!(disabled, tick == 105);
        assert_eq!(
            timeline_activation_owner(w, actor),
            (tick < 105).then_some(owner)
        );
        let cursor = player.fixed_cursor().unwrap();
        let elapsed = (tick - 100) * 3 * 16_666_667;
        assert_eq!(
            cursor.nanos,
            (elapsed / 2 + u64::from(corrected && tick == 103)).min(7 * 16_666_667)
        );
        assert_eq!(
            cursor.remainder,
            if corrected && tick >= 103 {
                ((elapsed + 1) % 2) as u32
            } else {
                (elapsed % 2) as u32
            }
        );
        assert_eq!(
            (cursor.forward, cursor.denominator, cursor.repeats),
            (true, 2, 0)
        );
        rows.push(Tick {
            digest: sim.state_digest()?,
            cursor,
            x,
            disabled,
            events,
            cues,
        });
    }
    Ok(rows)
}
fn render(mixer: &mut AudioMixer) -> Vec<f32> {
    let mut samples = vec![0.; 512];
    assert!(mixer.render_mock_pcm(&mut samples));
    samples
}
struct Host {
    ledger: AudioRollbackReconciler,
    mixer: AudioMixer,
    clips: Assets<AudioClip>,
}
impl Host {
    fn publish(
        &mut self,
        sim: &Sim,
        result: Result<Vec<Tick>, nara_net::NetError>,
    ) -> Option<Vec<Tick>> {
        let Ok(rows) = result else {
            self.ledger.discard_replay_batch();
            return None;
        };
        self.ledger
            .begin_replay_batch(101, 105, sim.restore_generation())
            .unwrap();
        for (tick, row) in (101..=105).zip(&rows) {
            self.ledger.record_tick_cues(tick, &row.cues).unwrap();
        }
        self.ledger
            .finish_replay_batch(&mut self.mixer, &self.clips)
            .unwrap();
        Some(rows)
    }
}
#[test]
fn strict_timeline_five_tick_reelback_matches_clean_branch() {
    let mut host = Host {
        ledger: Default::default(),
        mixer: AudioMixer::mock().unwrap(),
        clips: Assets::default(),
    };
    let clip = allocate_anonymous_handle().unwrap();
    let pcm: Vec<_> = (0..16384).map(|n| (n % 29) as f32 / 512.).collect();
    host.clips
        .insert(clip, AudioClip::from_mono_f32(48000, &pcm).unwrap());
    let (mut clean, e, a) = simulation(sequence(), true);
    let expected = branch(&mut clean, e, a, clip, true, false).unwrap();
    let (mut sim, owner, actor) = simulation(sequence(), false);
    let mut checkpoint = None;
    sim.capture(&mut checkpoint).unwrap();
    let original = sim.state_digest().unwrap();
    let result = branch(&mut sim, owner, actor, clip, false, false);
    let predicted = host.publish(&sim, result).unwrap();
    assert_ne!(predicted[2].digest, expected[2].digest);
    let [a, c, d]: [_; 3] = predicted
        .iter()
        .flat_map(|r| r.cues.iter().map(|c| c.key))
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let mut reference = AudioMixer::mock().unwrap();
    for _ in 0..2 {
        reference
            .play_one_shot_with(
                host.clips.get(clip).unwrap(),
                OneShotOptions::default().with_volume(0.4).with_pitch(1.5),
            )
            .unwrap();
    }
    let mut only_a = AudioMixer::mock().unwrap();
    only_a
        .play_one_shot_with(
            host.clips.get(clip).unwrap(),
            OneShotOptions::default().with_volume(0.4).with_pitch(1.5),
        )
        .unwrap();
    render(&mut only_a);
    let first = render(&mut host.mixer);
    assert!(first.iter().any(|&s| s > 0.));
    assert_eq!(first, render(&mut reference));
    for generation in 1..=4 {
        sim.restore(checkpoint.as_ref().unwrap()).unwrap();
        assert_eq!(sim.restore_generation(), generation);
        assert_eq!(sim.state_digest().unwrap(), original);
        let world = sim.runner().app().world();
        assert!(world.get::<Disabled>(actor).is_some());
        assert_eq!(timeline_activation_owner(world, actor), None);
        assert!(world.resource::<TimelineOutputs>().events().is_empty());
        let before = host.ledger.snapshot();
        let position = host.ledger.voice(a).unwrap().position();
        let frame = host.mixer.master_meter().rendered_frame;
        let result = branch(&mut sim, owner, actor, clip, true, generation == 1);
        let dry = render(&mut only_a);
        if generation == 1 {
            assert!(result.is_err());
            assert_eq!(
                sim.runner().app().world().resource::<FixedTime>().tick(),
                104
            );
            assert!(host.publish(&sim, result).is_none());
            assert_eq!(host.ledger.snapshot(), before);
            assert_eq!(host.mixer.causal_snapshot().rollback, before);
            assert_eq!(host.mixer.master_meter().rendered_frame, frame);
            assert_eq!(host.ledger.voice(a).unwrap().position(), position);
            assert_eq!(render(&mut host.mixer), render(&mut reference));
        } else {
            assert_eq!(host.publish(&sim, result).unwrap(), expected);
            assert_eq!(host.ledger.voice(a).unwrap().position(), position);
            let mixed = render(&mut host.mixer);
            // After C's 128-frame fade only A remains, at its uninterrupted phase.
            if generation == 2 {
                assert_ne!(mixed[..128], dry[..128]);
            }
            assert_eq!(mixed[256..], dry[256..]);
        }
        assert_eq!([a, c, d].map(|k| host.ledger.physical_starts(k)), [1, 1, 0]);
        assert_eq!(host.ledger.snapshot().duplicate_starts, 0);
    }
    assert_eq!(host.ledger.snapshot().grace_fades, 1);

    for _ in 0..2 {
        host.ledger
            .settle_confirmed(105, &mut host.mixer, &host.clips)
            .unwrap();
        render(&mut host.mixer);
        assert_eq!([a, c, d].map(|k| host.ledger.physical_starts(k)), [1, 1, 1]);
        assert_eq!(host.mixer.causal_snapshot().rollback.duplicate_starts, 0);
    }
    sim.recycle_slot(&mut checkpoint);
}

#[test]
fn oversized_timeline_tick_discards_the_entire_audio_batch() {
    let asset = TimelineAsset::new(
        at(1),
        vec![TimelineTrack::AudioCue {
            markers: vec![audio(1); 257],
        }],
    )
    .unwrap();
    let (mut sim, _, _) = simulation(asset, false);
    sim.step_standalone(BeforeFrame(100), &[Frame::default()])
        .unwrap();
    let outputs = sim.runner().app().world().resource::<TimelineOutputs>();
    let clip = allocate_anonymous_handle().unwrap();
    let cues: Vec<_> = outputs
        .events()
        .iter()
        .filter_map(|(id, event)| match event {
            TimelineOutput::AudioCue(e) => Some(intent(101, *id, &e.marker, clip)),
            _ => None,
        })
        .collect();
    assert_eq!(cues.len(), 257);
    let mut ledger = AudioRollbackReconciler::default();
    let mut mixer = AudioMixer::mock().unwrap();
    let mut clips = Assets::default();
    clips.insert(clip, AudioClip::from_mono_f32(48000, &[0.1; 512]).unwrap());
    let before = ledger.snapshot();
    ledger.begin_replay_batch(100, 101, 0).unwrap();
    let mut prior = cues[0].clone();
    prior.key.sim_tick = 100;
    ledger.record_tick_cues(100, &[prior]).unwrap();
    assert!(matches!(
        ledger.record_tick_cues(101, &cues),
        Err(AudioRollbackError::InvalidBatch)
    ));
    assert!(ledger.finish_replay_batch(&mut mixer, &clips).is_err());
    assert_eq!(ledger.snapshot(), before);
    assert!(render(&mut mixer).iter().all(|v| *v == 0.));
    ledger.begin_replay_batch(101, 101, 1).unwrap();
    ledger.record_tick_cues(101, &cues[..256]).unwrap();
    ledger.discard_replay_batch();
}

#[cfg(all(feature = "camera-rig-3d", feature = "net-baryx-3d"))]
#[test]
fn local_camera_rig_preserves_headless_digest_and_portable_coverage() {
    let runner = |camera| {
        let mut app = App::new();
        // The networked physics participant also provides portable coverage
        // for SpatialPlugin's fixed DespawnAfter checkpoint on both peers.
        app.add_plugins((
            InputPlugin,
            nara_scene::SpatialPlugin,
            nara_physics3d::Physics3dPlugin::baryx(),
        ))
        .unwrap();
        app.insert_resource(
            nara_physics3d::PhysicsWorld3d::new_networked_baryx(
                FixedTime::DEFAULT_TIMESTEP.as_secs_f32(),
            )
            .unwrap(),
        )
        .unwrap();
        if camera {
            app.add_plugin(nara_camera_rig::CameraRigPlugin).unwrap();
        }
        let runner =
            RollbackWorldRunner::new_with_policy(app, RollbackAdmissionPolicy::Strict).unwrap();
        runner.require_coverage(true).unwrap();
        runner
    };
    let server = runner(false);
    let client = runner(true);
    assert_eq!(
        server.canonical_digest().unwrap(),
        client.canonical_digest().unwrap()
    );
}

#[test]
fn paused_correction_restores_the_predicted_transform() {
    let h = allocate_anonymous_handle().unwrap();
    let asset = TimelineAsset::new(
        1.,
        vec![TimelineTrack::Property {
            target: TimelineTarget::SelfEntity,
            component_type: "nara.Transform".into(),
            field_path: "translation.x".into(),
            keyframes: vec![TimelineKeyframe {
                time_secs: 0.,
                value: KeyframeValue::F32(12.),
                interpolation: TimelineInterpolation::Step,
            }],
        }],
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugins((InputPlugin, StrictTimelinePlugin::new([(h, asset)])))
        .unwrap();
    let key = RollbackIdentity(EntityKey::try_from_raw(7, 3).unwrap());
    let owner = app
        .world_mut()
        .unwrap()
        .spawn((
            key,
            key.spatial_identity(),
            TimelinePlayer::new_fixed(h, 1),
            Transform::IDENTITY,
        ))
        .id();
    let mut runner =
        RollbackWorldRunner::new_with_policy(app, RollbackAdmissionPolicy::Strict).unwrap();
    let before = runner.capture_checkpoint().unwrap();
    let tick = |runner: &mut RollbackWorldRunner| {
        runner
            .app_mut()
            .step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        runner
            .app()
            .world()
            .get::<Transform>(owner)
            .unwrap()
            .translation
            .x
    };
    assert_eq!(tick(&mut runner), 12.);
    runner.restore_checkpoint(&before).unwrap();
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .get_mut::<TimelinePlayer>(owner)
        .unwrap()
        .pause();
    assert_eq!(tick(&mut runner), 0.);
}
