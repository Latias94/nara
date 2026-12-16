use super::mock_audio::add_tone;
use nara_app::{App, FixedBytes};
use nara_audio::prelude::*;
use nara_ecs::Entity;
use nara_scene::spatial::{Spatial3dPlugin, Transform3d};
use std::time::Duration;

const STEP: Duration = Duration::from_millis(10);

fn digest(app: &App, emitters: &[Entity]) -> Vec<u8> {
    let ordinal = |e: Entity| Some(e.to_bits());
    let mut bytes = FixedBytes::new(&ordinal);
    app.encode_fixed_checkpoints(emitters, &mut bytes);
    bytes.try_finish().unwrap()
}

#[test]
fn harbor_500_spatial_loops_keep_phase_and_replay_every_allocation() {
    for limit in [32, 64] {
        let mut app = App::new();
        app.add_plugins((Spatial3dPlugin, AudioPlugin::mock()))
            .unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(AudioVoiceBudget {
            max_physical_voices: limit,
            audibility_threshold: 0.001,
        });
        let clip = add_tone(world, 173);
        let listener = world.spawn((AudioListener3d, Transform3d::IDENTITY)).id();
        let emitters: Vec<_> = (0..500)
            .map(|i| {
                world
                    .spawn((
                        AudioPlayer::new(clip).with_looping(true),
                        SpatialAudio3d {
                            min_distance: 1.0,
                            max_distance: 180.0,
                            doppler_factor: 0.0,
                        },
                        Transform3d::from_xyz(i as f32 * 1000.0 / 499.0, 0.0, 0.0),
                    ))
                    .id()
            })
            .collect();
        // Start at the west shore. The first step admits the players at phase zero.
        app.step_fixed(STEP).unwrap();
        let checkpoint = app.capture_fixed_timeline().unwrap();
        let baseline = digest(&app, &emitters);
        let mut frames = Vec::new();
        for replay in [false, true] {
            if replay {
                app.restore_fixed_timeline(&checkpoint).unwrap();
                assert_eq!(digest(&app, &emitters), baseline);
            }
            let mut promoted = 0;
            let mut demoted = 0;
            let mut physical = [false; 500];
            for tick in 0..=120u32 {
                if tick > 0 {
                    let x = tick.min(120 - tick) as f32 * (1000.0 / 60.0);
                    app.world_mut()
                        .unwrap()
                        .get_mut::<Transform3d>(listener)
                        .unwrap()
                        .translation
                        .x = x;
                    if replay {
                        app.step_fixed_simulation(STEP).unwrap();
                    } else {
                        app.step_fixed(STEP).unwrap();
                    }
                }
                let expected = Duration::from_millis(u64::from(tick) * 10 % 173);
                let diagnostics = *app.world().resource::<AudioVoiceDiagnostics>();
                assert_eq!(
                    (diagnostics.physical_voices, diagnostics.virtual_voices),
                    (limit, 500 - limit)
                );
                for (i, &entity) in emitters.iter().enumerate() {
                    let p = app.world().get::<AudioPlayback>(entity).unwrap();
                    assert_eq!(p.position(), Some(expected), "tick {tick}, emitter {i}");
                    assert!(matches!(
                        p.state(),
                        PlaybackState::Playing | PlaybackState::Virtual
                    ));
                    let active = p.state() == PlaybackState::Playing;
                    if tick > 0 && active != physical[i] {
                        if active {
                            promoted += 1;
                        } else {
                            demoted += 1;
                        }
                    }
                    physical[i] = active;
                }
                assert_eq!(physical.iter().filter(|&&v| v).count(), limit);
                assert_eq!(
                    (diagnostics.promotions, diagnostics.demotions),
                    (promoted, demoted)
                );
                match tick {
                    0 | 120 => assert!(physical[0] && !physical[499]),
                    30 | 90 => assert!(physical[250] && !physical[0] && !physical[499]),
                    60 => assert!(physical[499] && !physical[0]),
                    _ => (),
                }
                let bytes = digest(&app, &emitters);
                if replay {
                    assert!(bytes == frames[tick as usize], "replay diverged at {tick}");
                } else {
                    frames.push(bytes);
                }
            }
            assert!(promoted >= 2 * (500 - limit) as u64);
            if !replay {
                println!(
                    "harbor ticks=120 emitters=500 physical={limit} virtual={} promotions={promoted} demotions={demoted} west_phase_ms={}",
                    500 - limit,
                    1200 % 173
                );
            }
        }
    }
}

#[test]
fn threshold_priority_and_path_gain_control_residency() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(AudioVoiceBudget {
        max_physical_voices: 1,
        audibility_threshold: 0.2,
    });
    let clip = add_tone(world, 100);
    let child = AudioBusId::new("port");
    world
        .resource_mut::<AudioMixer>()
        .create_sub_bus(child.clone(), AudioBusId::SFX)
        .unwrap();
    let player = AudioPlayer::new(clip)
        .with_virtualization(VoiceVirtualization::Virtualize)
        .with_looping(true);
    let first = world.spawn(player.clone().with_bus(child)).id();
    let second = world
        .spawn(player.with_volume(0.8).with_bus(AudioBusId::VOICE))
        .id();
    let check = |app: &mut App, expected: Option<Entity>| {
        app.step_fixed(STEP).unwrap();
        for entity in [first, second] {
            let p = app.world().get::<AudioPlayback>(entity).unwrap();
            assert_eq!(p.is_virtual(), Some(entity) != expected);
        }
    };
    check(&mut app, Some(first));
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .set_bus_volume(&AudioBusId::SFX, 0.5)
        .unwrap();
    check(&mut app, Some(second));
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayer>(first)
        .unwrap()
        .priority = 1;
    check(&mut app, Some(first));
    app.world_mut()
        .unwrap()
        .entity_mut(first)
        .insert(AudioOcclusion {
            factor: 1.0,
            min_gain: 0.25,
        });
    check(&mut app, Some(second));
    for (volume, expected) in [
        (0.2, None),
        (0.255, None),
        (0.27, Some(second)),
        (0.255, Some(second)),
    ] {
        app.world_mut()
            .unwrap()
            .resource_mut::<AudioMixer>()
            .set_bus_volume(&AudioBusId::MASTER, volume)
            .unwrap();
        check(&mut app, expected);
    }
}

#[test]
fn virtual_clocks_pause_seek_wrap_and_finish() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 0;
    let clip = add_tone(world, 37);
    let player = AudioPlayer::new(clip).with_virtualization(VoiceVirtualization::Virtualize);
    let once = world.spawn(player.clone()).id();
    let [game, real] = [AudioClockMode::Gameplay, AudioClockMode::Realtime].map(|mode| {
        world
            .spawn(
                player
                    .clone()
                    .with_clock_mode(mode)
                    .with_looping(true)
                    .with_pitch(2.0),
            )
            .id()
    });
    let phase = |app: &App, e| {
        app.world()
            .get::<AudioPlayback>(e)
            .unwrap()
            .position()
            .unwrap()
    };
    app.step_fixed(STEP).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_app::RuntimeTimeSettings>()
        .set_paused(true);
    let before = phase(&app, game);
    app.update_with_delta(STEP * 5).unwrap();
    assert_eq!(phase(&app, game), before);
    assert_eq!(phase(&app, real), Duration::from_millis(26));
    let mut playback = app
        .world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(real)
        .unwrap();
    playback.pause();
    playback.seek(Duration::from_millis(17));
    app.update_with_delta(STEP).unwrap();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(phase(&app, real), Duration::from_millis(17));
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(real)
        .unwrap()
        .resume();
    app.update_with_delta(STEP).unwrap();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(phase(&app, real), Duration::ZERO);
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .pause_all();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(phase(&app, real), Duration::ZERO);
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .resume_all();
    app.step_fixed(STEP * 5).unwrap();
    assert!(
        app.world()
            .get::<AudioPlayback>(once)
            .unwrap()
            .is_finished()
    );
    assert_eq!(phase(&app, game), before + Duration::from_millis(26));
}

#[test]
fn a_real_track_steal_returns_at_the_current_phase_after_the_shot_finishes() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 93);
    let shot = add_tone(world, 25);
    let emitters: Vec<_> = (0..128)
        .map(|_| {
            world
                .spawn(
                    AudioPlayer::new(clip)
                        .with_looping(true)
                        .with_virtualization(VoiceVirtualization::Virtualize),
                )
                .id()
        })
        .collect();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    let shot = world
        .resource::<nara_asset::Assets<AudioClip>>()
        .get(shot)
        .unwrap()
        .clone();
    world
        .resource_mut::<AudioMixer>()
        .play_one_shot_with(&shot, OneShotOptions::default().with_priority(8))
        .unwrap();
    app.step_fixed(STEP).unwrap();
    let displaced = emitters
        .iter()
        .copied()
        .find(|&e| app.world().get::<AudioPlayback>(e).unwrap().is_virtual())
        .unwrap();
    let diagnostics = app.world().resource::<AudioVoiceDiagnostics>();
    assert_eq!(
        (diagnostics.physical_voices, diagnostics.virtual_voices),
        (127, 1)
    );
    for _ in 0..3 {
        app.step_fixed(STEP).unwrap();
    }
    let playback = app.world().get::<AudioPlayback>(displaced).unwrap();
    assert_eq!(playback.state(), PlaybackState::Playing);
    assert_eq!(playback.position(), Some(STEP * 4));
    let diagnostics = app.world().resource::<AudioVoiceDiagnostics>();
    assert_eq!((diagnostics.promotions, diagnostics.demotions), (1, 1));
}

#[test]
fn equal_scores_use_entity_order_and_only_a_clear_challenger_displaces_the_winner() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 1;
    let clip = add_tone(world, 45);
    let player = AudioPlayer::new(clip)
        .with_looping(true)
        .with_virtualization(VoiceVirtualization::Virtualize);
    let mut pair = [world.spawn(player.clone()).id(), world.spawn(player).id()];
    pair.sort_by_key(|e| e.to_bits());
    let [incumbent, challenger] = pair;
    for (gain, displaced) in [(1.0, false), (1.04, false), (1.06, true)] {
        app.world_mut()
            .unwrap()
            .get_mut::<AudioPlayer>(challenger)
            .unwrap()
            .volume = gain;
        app.step_fixed(STEP).unwrap();
        assert_eq!(
            app.world()
                .get::<AudioPlayback>(incumbent)
                .unwrap()
                .is_virtual(),
            displaced
        );
    }
}
